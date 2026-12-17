//! Headless browser (RustBrowser) status and control.

use axum::Json;
use serde_json::{Value, json};

use crate::integrations::{browser, browser_supervisor};

/// Where the browser runs, whether it is built / up, pid, idle time.
pub async fn status() -> Json<Value> {
    Json(browser::shared().status().await)
}

/// Stop a BoardDo-managed browser now (it restarts on the next render).
pub async fn stop() -> Json<Value> {
    browser::shared().shutdown().await;
    Json(json!({ "ok": true, "status": browser::shared().status().await }))
}

/// Open `url` in a visible RustBrowser window on the headless profile so the user can
/// pass a captcha by hand. The headless browser is stopped first (the two must not share
/// the profile at once); the cookies the window leaves behind serve the next renders.
pub async fn solve(Json(body): Json<Value>) -> Json<Value> {
    let url = body
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    // Same SSRF policy as the `web.*` nodes: no localhost, RFC1918,
    // link-local or metadata targets, and only http(s).
    let policy = boarddo_shared::v2::WebPolicy::default();
    if let Err(err) = policy.check_url(&url) {
        return Json(json!({ "ok": false, "error": format!("url rejected: {err}") }));
    }
    let Some(bin) = browser_supervisor::find_binary() else {
        return Json(json!({ "ok": false, "error": "RustBrowser is not built (make browser)" }));
    };
    browser::shared().shutdown().await;
    let content_dir = browser_supervisor::default_profile_dir().join("content");
    let spawned = tokio::process::Command::new(&bin)
        .arg("--open")
        .arg(&url)
        .arg("--content-dir")
        .arg(&content_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match spawned {
        Ok(child) => Json(json!({
            "ok": true,
            "pid": child.id(),
            "url": url,
            "note": "pass the check in the window, close it, then rerun the task",
        })),
        Err(e) => Json(json!({ "ok": false, "error": format!("spawn {}: {e}", bin.display()) })),
    }
}
