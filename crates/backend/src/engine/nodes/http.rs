use async_trait::async_trait;
use boarddo_shared::v2::web::is_local_or_private_host;
use boarddo_shared::v2::{WebPolicy, parse_http_url};
use boarddo_shared::{Node, type_ids};
use serde_json::{Value, json};
use std::time::Duration;

use crate::engine::context::ExecutionContext;
use crate::engine::registry::{NodeHandler, NodeOutput};

/// Methods the `http.request` node may use under the default web policy.
/// `WebPolicy::default()` only allows GET/HEAD (the `web.*` gateway), while
/// a workflow HTTP node legitimately sends POST/PUT/PATCH/DELETE.
fn http_node_policy() -> WebPolicy {
    let mut policy = WebPolicy::default();
    policy.allowed_methods = vec![
        "GET".into(),
        "HEAD".into(),
        "POST".into(),
        "PUT".into(),
        "PATCH".into(),
        "DELETE".into(),
        "OPTIONS".into(),
    ];
    policy
}

/// Maximum redirects followed manually (each hop is policy-checked).
const MAX_REDIRECTS: usize = 5;

/// Apply the SSRF policy to a URL: scheme, host allow/deny lists, and
/// literal local/private addresses (including IPv4-mapped IPv6, decimal and
/// octal IPv4 forms).
fn check_target_url(policy: &WebPolicy, url: &str) -> Result<(), String> {
    policy
        .check_url(url)
        .map_err(|e| format!("http.request blocked: {e}"))?;
    let parsed = parse_http_url(url).map_err(|e| format!("http.request blocked: {e}"))?;
    let host = parsed.host.as_str();
    if policy.allow_local_network {
        return Ok(());
    }
    if is_local_or_private_host(host) {
        return Err(format!(
            "http.request blocked: local/private host `{host}` is not allowed"
        ));
    }
    // Browsers (and some resolvers) accept numeric IPv4 aliases such as
    // `2130706433`, `0x7f000001`, `0177.0.0.1`, `127.1`. Parse every form
    // and reject non-public addresses.
    if let Some(ip) = parse_numeric_host(host)
        && !ip_is_public(ip)
    {
        return Err(format!(
            "http.request blocked: non-public numeric host `{host}` is not allowed"
        ));
    }
    Ok(())
}

/// Parse all inet_aton-style IPv4 forms: `a`, `a.b`, `a.b.c`, `a.b.c.d`
/// with decimal, octal (`0...`) or hex (`0x...`) parts.
fn parse_numeric_host(host: &str) -> Option<std::net::IpAddr> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Some(ip);
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut nums = Vec::with_capacity(parts.len());
    for p in &parts {
        let n = if let Some(hex) = p.strip_prefix("0x").or_else(|| p.strip_prefix("0X")) {
            u32::from_str_radix(if hex.is_empty() { "0" } else { hex }, 16).ok()?
        } else if p.len() > 1 && p.starts_with('0') {
            u32::from_str_radix(&p[1..], 8).ok()?
        } else {
            p.parse::<u32>().ok()?
        };
        nums.push(n);
    }
    let value = match nums.as_slice() {
        [a] => *a,
        [a, b] if *a <= 0xff && *b <= 0xffffff => (*a << 24) | *b,
        [a, b, c] if *a <= 0xff && *b <= 0xff && *c <= 0xffff => (*a << 24) | (*b << 16) | *c,
        [a, b, c, d] if *a <= 0xff && *b <= 0xff && *c <= 0xff && *d <= 0xff => {
            (*a << 24) | (*b << 16) | (*c << 8) | *d
        }
        _ => return None,
    };
    Some(std::net::IpAddr::V4(std::net::Ipv4Addr::from(value)))
}

fn ip_is_public(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.octets()[0] == 0
                || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1])))
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return ip_is_public(std::net::IpAddr::V4(v4));
            }
            !(v6.is_loopback()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.is_unspecified())
        }
    }
}

/// Resolve the host and reject if ANY resolved address is non-public
/// (DNS rebinding protection: check the actual address that will be dialed).
async fn check_resolved_addresses(
    policy: &WebPolicy,
    host: &str,
    port: Option<u16>,
) -> Result<(), String> {
    if policy.allow_local_network {
        return Ok(());
    }
    if host.parse::<std::net::IpAddr>().is_ok() {
        return Ok(());
    }
    let port = port.unwrap_or(80);
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("http.request: DNS resolution failed for `{host}`: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("http.request: `{host}` resolved to no addresses"));
    }
    for addr in &addrs {
        if !ip_is_public(addr.ip()) {
            return Err(format!(
                "http.request blocked: `{host}` resolves to non-public address {}",
                addr.ip()
            ));
        }
    }
    Ok(())
}

/// Outbound HTTP request node.
///
/// Config:
/// ```json
/// {
///   "method": "POST",
///   "url": "https://api.example.com/items",
///   "headers": { "X-Trace": "{{variables.trace}}" },
///   "query": { "limit": "10" },
///   "body": { "name": "{{trigger.name}}" },
///   "timeout_ms": 10000,
///   "auth": { "type": "bearer", "token": "{{variables.token}}" },
///   "retry": { "max": 2, "backoff_ms": 200 }
/// }
/// ```
pub struct HttpRequestNode;

#[async_trait]
impl NodeHandler for HttpRequestNode {
    fn type_id(&self) -> &'static str {
        type_ids::HTTP_REQUEST
    }

    async fn execute(&self, node: &Node, ctx: &mut ExecutionContext) -> Result<NodeOutput, String> {
        let method = node
            .config
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or("GET")
            .to_uppercase();

        // Optional connection_id → credentials from SecretStore (never logged).
        let mut conn_auth: Option<Value> = None;
        let mut conn_headers: Vec<(String, String)> = Vec::new();
        let mut base_url = String::new();

        if let Some(cid) = node.config.get("connection_id").and_then(Value::as_str) {
            if !cid.is_empty() {
                let resolved = ctx.connections.resolve(cid).await?;
                if let Some(base) = resolved
                    .config
                    .get("base_url")
                    .or_else(|| resolved.config.get("url"))
                    .and_then(Value::as_str)
                {
                    base_url = base.trim_end_matches('/').to_string();
                }
                if let Some(auth) = resolved.credentials.get("auth") {
                    conn_auth = Some(auth.clone());
                } else if let Some(token) = resolved
                    .credentials
                    .get("token")
                    .or_else(|| resolved.credentials.get("api_key"))
                    .and_then(Value::as_str)
                {
                    conn_auth = Some(json!({ "type": "bearer", "token": token }));
                }
                if let Some(Value::Object(hdrs)) = resolved.credentials.get("headers") {
                    for (k, v) in hdrs {
                        let s = match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string().trim_matches('"').to_string(),
                        };
                        conn_headers.push((k.clone(), s));
                    }
                }
            }
        }

        let url_raw = node
            .config
            .get("url")
            .cloned()
            .ok_or_else(|| "http.request: missing `url`".to_string())?;
        let path_or_url = match ctx.resolve_value(url_raw)? {
            Value::String(s) => s,
            other => other.to_string().trim_matches('"').to_string(),
        };
        let url = if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
            path_or_url
        } else if !base_url.is_empty() {
            format!("{}/{}", base_url, path_or_url.trim_start_matches('/'))
        } else {
            path_or_url
        };
        if url.is_empty() {
            return Err("http.request: `url` resolved to empty string".into());
        }

        let timeout_ms = node
            .config
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(10_000)
            .max(1);

        let retry_max = node
            .config
            .get("retry")
            .and_then(|r| r.get("max"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let backoff_ms = node
            .config
            .get("retry")
            .and_then(|r| r.get("backoff_ms"))
            .and_then(Value::as_u64)
            .unwrap_or(250);

        let mut headers = conn_headers;
        headers.extend(resolve_string_map(ctx, node.config.get("headers"))?);
        let query = resolve_string_map(ctx, node.config.get("query"))?;
        let body = match node.config.get("body") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(ctx.resolve_template_result(s)?),
            Some(obj) => Some(resolve_json_templates(ctx, obj.clone())?),
        };

        // Node-level auth overrides connection auth when present.
        let auth_raw = node.config.get("auth").cloned().or(conn_auth);
        let auth_header = resolve_auth(ctx, auth_raw.as_ref())?;

        let policy = http_node_policy();
        check_target_url(&policy, &url)?;
        let parsed = parse_http_url(&url).map_err(|e| format!("http.request: {e}"))?;
        check_resolved_addresses(&policy, &parsed.host, parsed.port).await?;

        // Redirects are followed manually so every hop is policy-checked
        // (a public URL must not redirect to 169.254.169.254 / localhost).
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("http.request: client error: {e}"))?;

        let mut attempts = 0u64;

        loop {
            attempts += 1;
            match perform_request(
                &client,
                &policy,
                &method,
                &url,
                &headers,
                &query,
                body.as_ref(),
                auth_header.as_deref(),
            )
            .await
            {
                Ok(result) => {
                    ctx.set_variable(
                        format!("{}_status", node.id),
                        json!(result.get("status").cloned().unwrap_or(Value::Null)),
                    );
                    return Ok(NodeOutput::data(result));
                }
                Err(err) => {
                    if attempts > retry_max {
                        return Err(format!(
                            "http.request failed after {attempts} attempt(s): {err}"
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(backoff_ms * attempts)).await;
                }
            }
        }
    }
}

async fn perform_request(
    client: &reqwest::Client,
    policy: &WebPolicy,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    query: &[(String, String)],
    body: Option<&Value>,
    auth_header: Option<&str>,
) -> Result<Value, String> {
    let method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|_| format!("http.request: unsupported method `{method}`"))?;

    let mut current_url = url.to_string();
    let mut query = query.to_vec();

    for hop in 0..=MAX_REDIRECTS {
        check_target_url(policy, &current_url)?;
        let parsed = parse_http_url(&current_url).map_err(|e| format!("http.request: {e}"))?;
        check_resolved_addresses(policy, &parsed.host, parsed.port).await?;

        let mut req = client.request(method.clone(), &current_url);
        for (k, v) in &query {
            req = req.query(&[(k.as_str(), v.as_str())]);
        }
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(auth) = auth_header {
            req = req.header(reqwest::header::AUTHORIZATION, auth);
        }
        if let Some(b) = body {
            req = req.json(b);
        }

        let response = req
            .send()
            .await
            .map_err(|e| format!("request error: {e}"))?;

        let status = response.status().as_u16();

        // Manual redirect handling with policy checks per hop.
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("HTTP {status}: redirect without Location header"))?;
            let next = resolve_redirect(&current_url, location);
            check_target_url(policy, &next)?;
            if hop == MAX_REDIRECTS {
                return Err(format!(
                    "http.request: too many redirects (max {MAX_REDIRECTS})"
                ));
            }
            // Do not forward credentials across origins.
            let same_origin = parse_http_url(&current_url)
                .ok()
                .zip(parse_http_url(&next).ok())
                .is_some_and(|(a, b)| a.host == b.host && a.port == b.port && a.scheme == b.scheme);
            if !same_origin {
                return Err(format!(
                    "http.request blocked: redirect to a different origin ({next}) is not allowed with credentials"
                ));
            }
            current_url = next;
            query.clear();
            continue;
        }

        let header_map: serde_json::Map<String, Value> = response
            .headers()
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|s| (k.to_string(), Value::String(s.to_string())))
            })
            .collect();

        let bytes = response
            .bytes()
            .await
            .map_err(|e| format!("read body error: {e}"))?;

        let body_value = if bytes.is_empty() {
            Value::Null
        } else if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
            v
        } else {
            Value::String(String::from_utf8_lossy(&bytes).into_owned())
        };

        if status >= 400 {
            // Do not echo full upstream bodies (may contain secrets / large HTML).
            let redacted = crate::secrets::redact_value(&body_value).to_string();
            let mut snippet = redacted;
            if snippet.chars().count() > 300 {
                snippet = snippet.chars().take(300).collect::<String>() + "…";
            }
            return Err(format!("HTTP {status}: {snippet}"));
        }

        return Ok(json!({
            "status": status,
            "headers": header_map,
            "body": body_value,
        }));
    }
    Err("http.request: too many redirects".into())
}

/// Resolve a `Location` header against the current URL (absolute or relative).
fn resolve_redirect(base: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_string();
    }
    let (scheme, rest) = base.split_once("://").unwrap_or(("https", base));
    let (authority, path_rest) = match rest.split_once('/') {
        Some((a, p)) => (a, format!("/{p}")),
        None => (rest, String::new()),
    };
    if let Some(proto_relative) = location.strip_prefix("//") {
        format!("{scheme}://{proto_relative}")
    } else if location.starts_with('/') {
        format!("{scheme}://{authority}{location}")
    } else {
        let dir = path_rest.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        format!("{scheme}://{authority}{dir}/{location}")
    }
}

fn resolve_string_map(
    ctx: &ExecutionContext,
    raw: Option<&Value>,
) -> Result<Vec<(String, String)>, String> {
    let Some(Value::Object(map)) = raw else {
        return Ok(vec![]);
    };
    let mut out = Vec::new();
    for (k, v) in map {
        let resolved = ctx.resolve_value(v.clone())?;
        let s = match resolved {
            Value::String(s) => s,
            other => value_to_string(&other),
        };
        out.push((k.clone(), s));
    }
    Ok(out)
}

fn resolve_json_templates(ctx: &ExecutionContext, value: Value) -> Result<Value, String> {
    match value {
        Value::String(s) => ctx.resolve_template_result(&s),
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(resolve_json_templates(ctx, item)?);
            }
            Ok(Value::Array(out))
        }
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(k, resolve_json_templates(ctx, v)?);
            }
            Ok(Value::Object(out))
        }
        other => Ok(other),
    }
}

fn resolve_auth(ctx: &ExecutionContext, auth: Option<&Value>) -> Result<Option<String>, String> {
    let Some(auth) = auth else {
        return Ok(None);
    };
    if auth.is_null() {
        return Ok(None);
    }
    let kind = auth.get("type").and_then(Value::as_str).unwrap_or("bearer");
    match kind {
        "bearer" => {
            let token = auth
                .get("token")
                .cloned()
                .ok_or_else(|| "http.request auth.bearer: missing `token`".to_string())?;
            let token = match ctx.resolve_value(token)? {
                Value::String(s) => s,
                other => value_to_string(&other),
            };
            Ok(Some(format!("Bearer {token}")))
        }
        "basic" => {
            let user = auth
                .get("username")
                .cloned()
                .ok_or_else(|| "http.request auth.basic: missing `username`".to_string())?;
            let pass = auth
                .get("password")
                .cloned()
                .unwrap_or(Value::String(String::new()));
            let user = match ctx.resolve_value(user)? {
                Value::String(s) => s,
                other => value_to_string(&other),
            };
            let pass = match ctx.resolve_value(pass)? {
                Value::String(s) => s,
                other => value_to_string(&other),
            };
            let encoded = encode_basic(&user, &pass);
            Ok(Some(format!("Basic {encoded}")))
        }
        "header" => {
            // raw Authorization value
            let value = auth
                .get("value")
                .cloned()
                .ok_or_else(|| "http.request auth.header: missing `value`".to_string())?;
            let value = match ctx.resolve_value(value)? {
                Value::String(s) => s,
                other => value_to_string(&other),
            };
            Ok(Some(value))
        }
        other => Err(format!("http.request: unsupported auth type `{other}`")),
    }
}

fn encode_basic(user: &str, pass: &str) -> String {
    // Minimal base64 for basic auth without adding base64 crate to Phase 2 deps.
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let raw = format!("{user}:{pass}");
    let bytes = raw.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i] as u32;
        let b1 = if i + 1 < bytes.len() {
            bytes[i + 1] as u32
        } else {
            0
        };
        let b2 = if i + 2 < bytes.len() {
            bytes[i + 2] as u32
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if i + 1 < bytes.len() {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < bytes.len() {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string().trim_matches('"').to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_local_private_and_metadata_targets() {
        let policy = http_node_policy();
        for url in [
            "http://localhost:8080/admin",
            "http://127.0.0.1/",
            "http://127.0.0.1:6379/",
            "http://[::1]/",
            "http://10.0.0.1/",
            "http://192.168.1.1/",
            "http://172.16.0.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[fd00::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://2130706433/",
            "http://0x7f000001/",
            "http://0177.0.0.1/",
            "http://127.1/",
            "file:///etc/passwd",
            "gopher://127.0.0.1:6379/_INFO",
        ] {
            assert!(
                check_target_url(&policy, url).is_err(),
                "{url} must be blocked"
            );
        }
        for url in [
            "https://api.example.com/v1/items",
            "http://93.184.216.34/",
            "https://example.com:8443/path",
        ] {
            assert!(
                check_target_url(&policy, url).is_ok(),
                "{url} must be allowed"
            );
        }
    }

    #[test]
    fn redirect_resolution_and_relative_forms() {
        assert_eq!(
            resolve_redirect("https://a.example/x/y", "https://b.example/z"),
            "https://b.example/z"
        );
        assert_eq!(
            resolve_redirect("https://a.example/x/y", "/z"),
            "https://a.example/z"
        );
        assert_eq!(
            resolve_redirect("https://a.example/x/y", "z"),
            "https://a.example/x/z"
        );
        assert_eq!(
            resolve_redirect("https://a.example/x/y", "//b.example/z"),
            "https://b.example/z"
        );
    }
}
