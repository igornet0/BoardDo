//! "Solve this captcha" notifications. Bot checks are never solved automatically: the
//! user opens the page in a visible RustBrowser window that shares the headless
//! profile (`POST /api/browser/solve`), passes the check by hand, and later runs
//! reuse the cookies it leaves behind.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::alertwim::{self, AlertMessage};

/// One notification per host in this window; scheduled runs would otherwise repeat it.
const DEDUPE_WINDOW: Duration = Duration::from_secs(30 * 60);

/// What a caller can show next to a challenge error.
pub fn solve_hint(url: &str) -> String {
    format!("solve it by hand: POST /api/browser/solve {{\"url\":\"{url}\"}}, then retry")
}

/// Tell the user `url` hit a bot check. Fire-and-forget; repeated hosts are dropped.
pub fn notify(url: &str) {
    if cfg!(test) {
        return;
    }
    let host = reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| url.to_string());
    if !first_in_window(&host, Instant::now()) {
        return;
    }
    let url = url.to_string();
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    rt.spawn(async move { deliver(&host, &url).await });
}

fn first_in_window(host: &str, now: Instant) -> bool {
    static SEEN: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    let mut seen = SEEN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    seen.retain(|_, at| now.duration_since(*at) < DEDUPE_WINDOW);
    if seen.contains_key(host) {
        return false;
    }
    seen.insert(host.to_string(), now);
    true
}

async fn deliver(host: &str, url: &str) {
    let title = format!("Captcha on {host}");
    let message = format!(
        "BoardDo could not read {url}: the site asks for a human check. {}",
        solve_hint(url)
    );
    if let Some(ep) = alertwim::running_endpoint().await {
        let alert = AlertMessage {
            level: "warning".into(),
            title: Some(title.clone()),
            message: message.clone(),
            source: Some("boarddo.browser".into()),
            data: Some(json!({ "kind": "challenge", "url": url, "solve": "/api/browser/solve" })),
            show: true,
            focus: true,
        };
        match alertwim::send(&ep.url, &ep.token, &alert).await {
            Ok(_) => return,
            Err(e) => tracing::warn!(error = %e, "captcha alert via AlertWim failed"),
        }
    }
    os_notify(&title, &message).await;
}

#[cfg(target_os = "macos")]
async fn os_notify(title: &str, message: &str) {
    let quote = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        quote(message),
        quote(title)
    );
    if let Err(e) = tokio::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .status()
        .await
    {
        tracing::warn!(error = %e, "captcha notification failed");
    }
}

#[cfg(not(target_os = "macos"))]
async fn os_notify(title: &str, message: &str) {
    tracing::warn!(title, message, "captcha: no notifier available");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedupes_per_host_within_window() {
        let t = Instant::now();
        assert!(first_in_window("dedupe-test.example", t));
        assert!(!first_in_window(
            "dedupe-test.example",
            t + Duration::from_secs(60)
        ));
        assert!(first_in_window("other-dedupe-test.example", t));
        assert!(first_in_window(
            "dedupe-test.example",
            t + DEDUPE_WINDOW + Duration::from_secs(1)
        ));
    }
}
