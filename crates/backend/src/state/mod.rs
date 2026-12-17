use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use boarddo_shared::ExecutionEvent;
use boarddo_shared::v2::GoalRuntimeEvent;
use boarddo_telegram::TelegramEngine;
use parking_lot::Mutex;
use tokio::sync::broadcast;

use crate::connections::StorageConnectionProvider;
use crate::engine::Engine;
use crate::engine::node_state::SqliteNodeStateStore;
use crate::ingress::IngressService;
use crate::integrations::media::MediaStore;
use crate::runtime::RuntimeSupervisor;
use crate::storage::Storage;
use crate::tools::service::{CustomToolGateway, ToolService};

const EVENT_CAPACITY: usize = 256;

/// Per-workflow webhook secret file inside the data directory.
const WEBHOOK_SECRETS_FILE: &str = "webhooks.key";

/// Small fixed-window rate limiter keyed by an arbitrary string (peer IP,
/// route + peer, ...). Not distributed — one process, one instance.
#[derive(Default)]
pub struct RateLimiter {
    windows: Mutex<HashMap<String, VecDeque<Instant>>>,
    limit: usize,
    window: Duration,
}

impl RateLimiter {
    pub fn new(limit: usize, window: Duration) -> Self {
        Self {
            windows: Mutex::new(HashMap::new()),
            limit,
            window,
        }
    }

    /// Record a hit for `key`; returns `false` when the window is exhausted.
    pub fn check(&self, key: &str) -> bool {
        self.check_with_limit(key, self.limit)
    }

    /// Like [`Self::check`] with an explicit per-call limit (the window is
    /// still `self.window`).
    pub fn check_with_limit(&self, key: &str, limit: usize) -> bool {
        let now = Instant::now();
        let mut map = self.windows.lock();
        // Bound memory: drop stale keys occasionally.
        if map.len() > 4096 {
            map.retain(|_, hits| {
                hits.back()
                    .is_some_and(|t| now.duration_since(*t) < self.window)
            });
        }
        let hits = map.entry(key.to_string()).or_default();
        while hits
            .front()
            .is_some_and(|t| now.duration_since(*t) >= self.window)
        {
            hits.pop_front();
        }
        if hits.len() >= limit {
            return false;
        }
        hits.push_back(now);
        true
    }

    /// Default policy: 120 requests per minute per key.
    pub fn default_policy() -> Self {
        Self::new(120, Duration::from_secs(60))
    }
}

/// Per-workflow webhook secrets persisted as a JSON map
/// `workflow_id -> secret` in `<data_dir>/webhooks.key` (mode 0600).
#[derive(Default)]
pub struct WebhookSecrets {
    path: PathBuf,
    secrets: Mutex<HashMap<String, String>>,
}

impl WebhookSecrets {
    pub fn load(data_dir: &std::path::Path) -> Self {
        let path = data_dir.join(WEBHOOK_SECRETS_FILE);
        let secrets = match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str::<HashMap<String, String>>(&raw).unwrap_or_default(),
            Err(_) => HashMap::new(),
        };
        Self {
            path,
            secrets: Mutex::new(secrets),
        }
    }

    pub fn get(&self, workflow_id: &str) -> Option<String> {
        self.secrets.lock().get(workflow_id).cloned()
    }

    /// Return the existing secret or generate one and persist it (0600).
    pub fn get_or_create(&self, workflow_id: &str) -> String {
        {
            let map = self.secrets.lock();
            if let Some(existing) = map.get(workflow_id) {
                return existing.clone();
            }
        }
        let mut bytes = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
        let secret = hex::encode(bytes);
        let mut map = self.secrets.lock();
        // Another thread may have created it concurrently.
        let value = map
            .entry(workflow_id.to_string())
            .or_insert_with(|| secret.clone())
            .clone();
        let _ = self.persist(&map);
        value
    }

    /// Generate a fresh secret (used when a webhook trigger is added) and persist.
    pub fn rotate(&self, workflow_id: &str) -> String {
        let mut bytes = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
        let secret = hex::encode(bytes);
        let mut map = self.secrets.lock();
        map.insert(workflow_id.to_string(), secret.clone());
        let _ = self.persist(&map);
        secret
    }

    pub fn remove(&self, workflow_id: &str) {
        let mut map = self.secrets.lock();
        if map.remove(workflow_id).is_some() {
            let _ = self.persist(&map);
        }
    }

    fn persist(&self, map: &HashMap<String, String>) -> anyhow::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let raw = serde_json::to_string_pretty(map)?;
        crate::auth::write_private(&self.path, raw.as_bytes())?;
        Ok(())
    }
}

pub struct AppState {
    pub storage: Storage,
    pub engine: Engine,
    pub events: broadcast::Sender<ExecutionEvent>,
    pub goal_events: broadcast::Sender<GoalRuntimeEvent>,
    pub connections: Arc<StorageConnectionProvider>,
    pub secrets: Arc<dyn crate::secrets::SecretStore>,
    pub ingress: Arc<IngressService>,
    pub telegram: Arc<TelegramEngine>,
    pub runtime: RuntimeSupervisor,
    pub custom_tools: Arc<dyn CustomToolGateway>,
    pub media: MediaStore,
    pub data_dir: PathBuf,
    /// Bearer token → principal; empty refuses every authenticated route.
    pub auth: crate::auth::ApiAuth,
    pub rate_limiter: RateLimiter,
    pub webhook_secrets: WebhookSecrets,
}

impl AppState {
    pub fn new(
        storage: Storage,
        secrets: Arc<dyn crate::secrets::SecretStore>,
        connections: Arc<StorageConnectionProvider>,
        telegram: Arc<TelegramEngine>,
        data_dir: PathBuf,
    ) -> Self {
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let (goal_events, _) = broadcast::channel(EVENT_CAPACITY);
        let gateway: Arc<dyn boarddo_telegram::TelegramUserGateway> = telegram.clone();
        let node_state = Arc::new(SqliteNodeStateStore::new(storage.clone()));
        let custom_tools: Arc<dyn CustomToolGateway> = Arc::new(ToolService::new(storage.clone()));
        let media = MediaStore::new(&data_dir);
        let engine = Engine::with_connections(connections.clone())
            .with_telegram_user(gateway)
            .with_node_state(node_state)
            .with_custom_tools(custom_tools.clone())
            .with_media(media.clone())
            .with_journal(Arc::new(storage.clone()));
        let ingress = Arc::new(IngressService::new(storage.clone()));
        let webhook_secrets = WebhookSecrets::load(&data_dir);
        Self {
            storage,
            engine,
            events,
            goal_events,
            connections,
            secrets,
            ingress,
            telegram,
            runtime: RuntimeSupervisor::new(),
            custom_tools,
            media,
            data_dir,
            auth: crate::auth::ApiAuth::empty(),
            rate_limiter: RateLimiter::default_policy(),
            webhook_secrets,
        }
    }

    /// Secret configured for a workflow's webhook trigger, if any.
    pub fn webhook_secret(&self, workflow_id: uuid::Uuid) -> Option<String> {
        self.webhook_secrets.get(&workflow_id.to_string())
    }

    /// Ensure the workflow has a webhook secret (called when a webhook
    /// trigger is present in a saved definition).
    pub fn ensure_webhook_secret(&self, workflow_id: uuid::Uuid) -> String {
        self.webhook_secrets.get_or_create(&workflow_id.to_string())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ExecutionEvent> {
        self.events.subscribe()
    }

    pub fn emit(&self, event: ExecutionEvent) {
        let _ = self.events.send(event);
    }

    pub fn subscribe_goal(&self) -> broadcast::Receiver<GoalRuntimeEvent> {
        self.goal_events.subscribe()
    }

    pub fn emit_goal(&self, event: GoalRuntimeEvent) {
        let _ = self.goal_events.send(event);
    }
}

pub type SharedState = Arc<AppState>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limiter_enforces_limit_and_window() {
        let rl = RateLimiter::new(2, Duration::from_secs(60));
        assert!(rl.check("a"));
        assert!(rl.check("a"));
        assert!(!rl.check("a"));
        assert!(rl.check("b"), "other keys are independent");
    }

    #[test]
    fn rate_limiter_window_expires() {
        let rl = RateLimiter::new(1, Duration::from_millis(1));
        assert!(rl.check("k"));
        std::thread::sleep(Duration::from_millis(5));
        assert!(rl.check("k"));
    }

    #[test]
    fn webhook_secrets_roundtrip_with_private_permissions() {
        let dir = std::env::temp_dir().join(format!("boarddo-wh-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = WebhookSecrets::load(&dir);
        let id = uuid::Uuid::now_v7().to_string();
        let secret = store.get_or_create(&id);
        assert!(secret.len() >= 32);
        assert_eq!(store.get(&id).as_deref(), Some(secret.as_str()));
        // Reload from disk.
        let reloaded = WebhookSecrets::load(&dir);
        assert_eq!(reloaded.get(&id).as_deref(), Some(secret.as_str()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(WEBHOOK_SECRETS_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let rotated = store.rotate(&id);
        assert_ne!(rotated, secret);
        store.remove(&id);
        assert!(store.get(&id).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
