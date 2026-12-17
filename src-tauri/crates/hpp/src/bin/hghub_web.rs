//! Standalone HTTP Web + Server host for HGhub (Hardened).
//! Supports:
//! - Hash-only login (`HGHUB_AUTH_HASH="<salt>$<sha256(salt:user:pass)>"`) so plaintext credentials
//!   are NEVER stored on disk, backed by HMAC-SHA256 signed `HttpOnly` session cookies + brute-force lockout
//! - Optional Basic Auth (`HGHUB_BASIC_AUTH=user:pass`) fallback
//! - Strict CSP, sandboxed `/hpp/*` media responses, MIME downgrade against HTML/SVG injection
//! - Optional SSRF lock (`HGHUB_LOCK_STRICT=1`) and lightweight `/api/ping` for multi-node latency routing
use axum::{
    body::Body,
    extract::{ConnectInfo, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, Response, StatusCode, Uri},
    middleware::{self, Next},
    routing::{any, get, post},
    Json, Router,
};
use base64::Engine;
use futures_util::TryStreamExt;
use hghub_hpp::{ipc, media::MediaSessions, network_policy, proxy, PluginManager};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Component, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

const APP_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self' https://api.github.com; worker-src 'self' blob:; object-src 'none'; base-uri 'none'; form-action 'none'; frame-src 'none'; frame-ancestors 'none'";
const LOGIN_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";
const MEDIA_CSP: &str = "default-src 'none'; sandbox";
const SESSION_COOKIE: &str = "hghub_session";
const SESSION_TTL_SECS: u64 = 30 * 24 * 3600;
const MAX_LOGIN_FAILS: u32 = 5;
const LOCKOUT_SECS: u64 = 15 * 60;

const LOGIN_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>HGhub · 登录</title>
<style>
  :root{color-scheme:dark}
  *{box-sizing:border-box}
  body{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:#0e1014;color:#eef1f6;font-family:-apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif;padding:20px}
  .card{width:100%;max-width:360px;background:#171a21;border:1px solid #262b36;border-radius:16px;padding:28px 24px;box-shadow:0 20px 50px rgba(0,0,0,.45)}
  h1{margin:0 0 6px;font-size:20px;font-weight:600;letter-spacing:.2px}
  p.sub{margin:0 0 22px;font-size:13px;color:#8e96a6}
  label{display:block;font-size:12px;color:#a9b1c2;margin:0 0 6px}
  input{width:100%;height:42px;padding:0 12px;border-radius:10px;border:1px solid #2d3340;background:#101319;color:#f3f5f8;font-size:14px;outline:none;margin-bottom:14px}
  input:focus{border-color:#4c8dff}
  button{width:100%;height:42px;border:0;border-radius:10px;background:#3b82f6;color:#fff;font-size:14px;font-weight:600;cursor:pointer}
  button:disabled{opacity:.6;cursor:default}
  .err{margin-top:12px;font-size:13px;color:#ff7b7b;min-height:18px}
</style>
</head>
<body>
<form class="card" id="f">
  <h1>HGhub</h1>
  <p class="sub">私有实例，请验证身份后访问</p>
  <label for="u">账号</label>
  <input id="u" name="username" type="email" autocomplete="username" required autofocus>
  <label for="p">密码</label>
  <input id="p" name="password" type="password" autocomplete="current-password" required>
  <button type="submit" id="b">登录</button>
  <div class="err" id="e"></div>
</form>
<script>
document.getElementById('f').addEventListener('submit', async (ev) => {
  ev.preventDefault();
  const btn = document.getElementById('b'), err = document.getElementById('e');
  btn.disabled = true; err.textContent = '';
  try {
    const res = await fetch('/api/login', {
      method: 'POST',
      headers: {'Content-Type': 'application/json'},
      body: JSON.stringify({
        username: document.getElementById('u').value.trim(),
        password: document.getElementById('p').value
      })
    });
    const data = await res.json().catch(() => ({}));
    if (res.ok && data.ok) { location.replace('/'); return; }
    err.textContent = data.error || '账号或密码错误';
  } catch {
    err.textContent = '网络请求失败，请重试';
  } finally {
    btn.disabled = false;
  }
});
</script>
</body>
</html>"#;

#[derive(Clone)]
struct AuthHash {
    salt: String,
    digest_hex: String,
}

#[derive(Clone, Default)]
struct FailRecord {
    count: u32,
    blocked_until: Option<Instant>,
}

#[derive(Clone)]
struct AppState {
    manager: Arc<PluginManager>,
    media_base: String,
    http: reqwest::Client,
    dist_dir: PathBuf,
    upload_dir: PathBuf,
    expected_basic_auth: Option<String>,
    auth_hash: Option<AuthHash>,
    session_secret: Vec<u8>,
    cookie_domain: Option<String>,
    cookie_secure: bool,
    lock_strict: bool,
    node_name: String,
    ping_origin: String,
    login_fails: Arc<Mutex<HashMap<String, FailRecord>>>,
}

#[derive(Deserialize)]
struct HppRequest {
    action: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
struct SecurityRequest {
    strict: bool,
}

#[derive(Deserialize)]
struct LoginRequest {
    username: String,
    password: String,
}

#[derive(Deserialize)]
struct UploadPluginFile {
    name: String,
    content: String,
}

#[derive(Deserialize)]
struct UploadPluginRequest {
    files: Vec<UploadPluginFile>,
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn compute_cred_hash(salt: &str, username: &str, password: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(salt.as_bytes());
    hasher.update(b":");
    hasher.update(username.as_bytes());
    hasher.update(b":");
    hasher.update(password.as_bytes());
    to_hex(&hasher.finalize())
}

fn sign_session(secret: &[u8], exp: u64) -> String {
    let payload = exp.to_string();
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key size");
    mac.update(payload.as_bytes());
    let sig = to_hex(&mac.finalize().into_bytes());
    format!("{payload}.{sig}")
}

fn verify_session_cookie(headers: &HeaderMap, secret: &[u8]) -> bool {
    let Some(raw) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    for part in raw.split(';') {
        let trimmed = part.trim();
        if let Some(val) = trimmed.strip_prefix(&format!("{SESSION_COOKIE}=")) {
            let Some((exp_str, sig)) = val.split_once('.') else {
                continue;
            };
            let Ok(exp) = exp_str.parse::<u64>() else {
                continue;
            };
            if exp <= now_unix() {
                continue;
            }
            let expected = sign_session(secret, exp);
            if ct_eq(val.as_bytes(), expected.as_bytes()) {
                return true;
            }
            let _ = sig;
        }
    }
    false
}

fn client_ip_key(headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if let Some(first) = xff.split(',').next().map(str::trim).filter(|s| !s.is_empty()) {
            return first.to_string();
        }
    }
    if let Some(xri) = headers.get("x-real-ip").and_then(|v| v.to_str().ok()) {
        let s = xri.trim();
        if !s.is_empty() {
            return s.to_string();
        }
    }
    peer.map(|a| a.ip().to_string()).unwrap_or_else(|| "unknown".into())
}

fn login_page_response() -> Response<Body> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header("content-security-policy", LOGIN_CSP)
        .header("x-content-type-options", "nosniff")
        .header("x-frame-options", "DENY")
        .header("referrer-policy", "no-referrer")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(LOGIN_HTML))
        .unwrap()
}

async fn auth_guard(State(state): State<AppState>, req: Request, next: Next) -> Response<Body> {
    let path = req.uri().path();
    // Lightweight public endpoints required for login flow and RTT node selection
    if path == "/api/ping" || path == "/api/login" || path == "/login" {
        return next.run(req).await;
    }

    let mut authed = state.auth_hash.is_none() && state.expected_basic_auth.is_none();
    if !authed && state.auth_hash.is_some() && verify_session_cookie(req.headers(), &state.session_secret) {
        authed = true;
    }
    if !authed {
        if let Some(expected) = &state.expected_basic_auth {
            let provided = req
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if ct_eq(provided.as_bytes(), expected.as_bytes()) {
                authed = true;
            }
        }
    }

    if authed {
        return next.run(req).await;
    }

    if state.auth_hash.is_some() {
        let wants_html = req.method() == Method::GET
            && (path == "/" || !path.starts_with("/api/") && !path.starts_with("/hpp/") && !path.starts_with("/assets/"));
        if wants_html {
            return login_page_response();
        }
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header("x-content-type-options", "nosniff")
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .body(Body::from(r#"{"ok":false,"error":"Unauthorized"}"#))
            .unwrap();
    }

    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header(header::WWW_AUTHENTICATE, "Basic realm=\"HGhub\", charset=\"UTF-8\"")
        .header("x-content-type-options", "nosniff")
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from("Unauthorized"))
        .unwrap()
}

async fn page_login() -> Response<Body> {
    login_page_response()
}

async fn api_ping(State(state): State<AppState>, method: Method) -> Response<Body> {
    let builder = Response::builder()
        .header("access-control-allow-origin", state.ping_origin.as_str())
        .header("access-control-allow-methods", "GET, HEAD, OPTIONS")
        .header("x-content-type-options", "nosniff")
        .header(header::CACHE_CONTROL, "no-store");
    if method == Method::OPTIONS {
        return builder.status(StatusCode::NO_CONTENT).body(Body::empty()).unwrap();
    }
    let body = json!({ "ok": true, "node": state.node_name }).to_string();
    builder
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .body(if method == Method::HEAD {
            Body::empty()
        } else {
            Body::from(body)
        })
        .unwrap()
}

async fn api_login(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<LoginRequest>,
) -> Response<Body> {
    let Some(auth) = &state.auth_hash else {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"ok":true}"#))
            .unwrap();
    };

    let ip = client_ip_key(&headers, Some(peer));
    let now = Instant::now();
    {
        let mut fails = state.login_fails.lock().unwrap();
        if let Some(rec) = fails.get(&ip) {
            if let Some(until) = rec.blocked_until {
                if until > now {
                    let wait = until.duration_since(now).as_secs();
                    return Response::builder()
                        .status(StatusCode::TOO_MANY_REQUESTS)
                        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                        .body(Body::from(
                            json!({"ok": false, "error": format!("错误次数过多，请 {wait} 秒后再试")}).to_string(),
                        ))
                        .unwrap();
                }
            }
        }
        if fails.len() > 2048 {
            fails.retain(|_, v| v.blocked_until.is_some_and(|u| u > now));
        }
    }

    let computed = compute_cred_hash(&auth.salt, req.username.trim(), &req.password);
    if !ct_eq(computed.as_bytes(), auth.digest_hex.as_bytes()) {
        let mut fails = state.login_fails.lock().unwrap();
        let entry = fails.entry(ip).or_default();
        if entry.blocked_until.is_some_and(|u| u <= now) {
            entry.count = 0;
            entry.blocked_until = None;
        }
        entry.count += 1;
        if entry.count >= MAX_LOGIN_FAILS {
            entry.blocked_until = Some(now + Duration::from_secs(LOCKOUT_SECS));
        }
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .body(Body::from(r#"{"ok":false,"error":"账号或密码错误"}"#))
            .unwrap();
    }

    {
        let mut fails = state.login_fails.lock().unwrap();
        fails.remove(&ip);
    }

    let exp = now_unix() + SESSION_TTL_SECS;
    let token = sign_session(&state.session_secret, exp);
    let mut cookie = format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_TTL_SECS}"
    );
    if state.cookie_secure {
        cookie.push_str("; Secure");
    }
    if let Some(domain) = &state.cookie_domain {
        cookie.push_str(&format!("; Domain={domain}"));
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::SET_COOKIE, cookie)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(r#"{"ok":true}"#))
        .unwrap()
}

async fn api_logout(State(state): State<AppState>) -> Response<Body> {
    let mut cookie = format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0");
    if state.cookie_secure {
        cookie.push_str("; Secure");
    }
    if let Some(domain) = &state.cookie_domain {
        cookie.push_str(&format!("; Domain={domain}"));
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::SET_COOKIE, cookie)
        .body(Body::from(r#"{"ok":true}"#))
        .unwrap()
}

fn is_dangerous_media_mime(content_type: &str) -> bool {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        mime.as_str(),
        "text/html"
            | "application/xhtml+xml"
            | "image/svg+xml"
            | "text/javascript"
            | "application/javascript"
            | "application/ecmascript"
            | "text/ecmascript"
            | "text/xml"
            | "application/xml"
    )
}

fn rewrite_media_urls(value: &mut Value, media_base: &str) {
    let prefix = format!("{media_base}/hpp/");
    match value {
        Value::String(s) => {
            if let Some(rest) = s.strip_prefix(&prefix) {
                *s = format!("/hpp/{rest}");
            }
        }
        Value::Array(arr) => {
            for item in arr {
                rewrite_media_urls(item, media_base);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                rewrite_media_urls(item, media_base);
            }
        }
        _ => {}
    }
}

async fn api_hpp(State(state): State<AppState>, Json(req): Json<HppRequest>) -> Json<Value> {
    let params = if req.params.is_null() {
        json!({})
    } else {
        req.params
    };
    match ipc::dispatch(&state.manager, req.action, params).await {
        Ok(mut value) => {
            rewrite_media_urls(&mut value, &state.media_base);
            Json(json!({ "ok": true, "value": value }))
        }
        Err(error) => Json(json!({ "ok": false, "error": error })),
    }
}

async fn api_boot(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "strict_security": network_policy::strict_security(),
        "strict_locked": state.lock_strict,
        "node": state.node_name,
        "mode": "web"
    }))
}

async fn api_security(
    State(state): State<AppState>,
    Json(req): Json<SecurityRequest>,
) -> (StatusCode, Json<Value>) {
    if state.lock_strict && !req.strict {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "ok": false,
                "error": "服务端已锁定严格安全模式（HGHUB_LOCK_STRICT=1），禁止从浏览器关闭 SSRF 防护"
            })),
        );
    }
    match network_policy::set_strict_security(req.strict) {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "strict_security": network_policy::strict_security() })),
        ),
        Err(msg) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": msg })),
        ),
    }
}

async fn api_upload_plugin(
    State(state): State<AppState>,
    Json(req): Json<UploadPluginRequest>,
) -> (StatusCode, Json<Value>) {
    if req.files.is_empty() || req.files.len() > 20 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "每次最多上传 20 个插件文件" })),
        );
    }
    let batch_dir = state.upload_dir.join(Uuid::new_v4().to_string());
    if let Err(e) = tokio::fs::create_dir_all(&batch_dir).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": format!("创建上传目录失败: {e}") })),
        );
    }
    let mut paths = Vec::new();
    for file in req.files {
        if file.content.len() > 4 * 1024 * 1024 {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "ok": false, "error": "单个插件文件超过 4 MB 限制" })),
            );
        }
        let safe_name = std::path::Path::new(&file.name)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty() && !n.contains('/') && !n.contains('\\'))
            .unwrap_or("plugin.js");
        let lower = safe_name.to_ascii_lowercase();
        if !lower.ends_with(".js") && !lower.ends_with(".json") {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": "仅允许上传 .js 或 .json 插件文件" })),
            );
        }
        let dst = batch_dir.join(safe_name);
        if let Err(e) = tokio::fs::write(&dst, file.content.as_bytes()).await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": format!("保存插件文件失败: {e}") })),
            );
        }
        paths.push(dst.to_string_lossy().to_string());
    }
    (StatusCode::OK, Json(json!({ "ok": true, "paths": paths })))
}

async fn proxy_hpp_media(
    State(state): State<AppState>,
    Path((session, resource)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    method: Method,
    incoming: HeaderMap,
) -> Response<Body> {
    if method == Method::OPTIONS {
        return Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header("x-content-type-options", "nosniff")
            .header("content-security-policy", MEDIA_CSP)
            .header("referrer-policy", "no-referrer")
            .body(Body::empty())
            .unwrap();
    }
    if method != Method::GET && method != Method::HEAD {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header("x-content-type-options", "nosniff")
            .body(Body::empty())
            .unwrap();
    }
    let mut target = format!("{}/hpp/{session}/{resource}", state.media_base);
    if !query.is_empty() {
        let qs = query
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        target.push('?');
        target.push_str(&qs);
    }
    let req_method = if method == Method::HEAD {
        reqwest::Method::HEAD
    } else {
        reqwest::Method::GET
    };
    let mut req = state.http.request(req_method, &target);
    for key in ["range", "if-range"] {
        if let Some(val) = incoming.get(key) {
            if let Ok(s) = val.to_str() {
                req = req.header(key, s);
            }
        }
    }
    let upstream = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                .header("x-content-type-options", "nosniff")
                .header("content-security-policy", MEDIA_CSP)
                .body(Body::from(format!("media proxy error: {e}")))
                .unwrap();
        }
    };
    let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let headers = upstream.headers().clone();
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream");
    let is_hls = content_type.to_ascii_lowercase().contains("mpegurl");

    if is_hls && status.is_success() {
        let bytes = match upstream.bytes().await {
            Ok(b) => b,
            Err(e) => {
                return Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .header("x-content-type-options", "nosniff")
                    .header("content-security-policy", MEDIA_CSP)
                    .body(Body::from(format!("playlist read error: {e}")))
                    .unwrap();
            }
        };
        let prefix = format!("{}/hpp/", state.media_base);
        let rewritten = String::from_utf8_lossy(&bytes).replace(&prefix, "/hpp/");
        let out = rewritten.into_bytes();
        let resp = Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
            .header(header::CONTENT_LENGTH, out.len())
            .header("x-content-type-options", "nosniff")
            .header("content-security-policy", MEDIA_CSP)
            .header("referrer-policy", "no-referrer");
        if method == Method::HEAD {
            return resp.body(Body::empty()).unwrap();
        }
        return resp.body(Body::from(out)).unwrap();
    }

    let dangerous = is_dangerous_media_mime(content_type);
    let mut resp = Response::builder()
        .status(status)
        .header("x-content-type-options", "nosniff")
        .header("content-security-policy", MEDIA_CSP)
        .header("referrer-policy", "no-referrer");
    if dangerous {
        resp = resp
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_DISPOSITION, "attachment");
    } else if let Some(val) = headers.get("content-type") {
        if let Ok(v) = HeaderValue::from_bytes(val.as_bytes()) {
            resp = resp.header(header::CONTENT_TYPE, v);
        }
    }
    for key in [
        "content-length",
        "content-range",
        "accept-ranges",
        "etag",
        "last-modified",
        "cache-control",
        "retry-after",
    ] {
        if let Some(val) = headers.get(key) {
            if let Ok(v) = HeaderValue::from_bytes(val.as_bytes()) {
                resp = resp.header(key, v);
            }
        }
    }
    if method == Method::HEAD {
        return resp.body(Body::empty()).unwrap();
    }
    let stream = upstream
        .bytes_stream()
        .map_err(|e| std::io::Error::other(e.to_string()));
    resp.body(Body::from_stream(stream)).unwrap()
}

fn content_type_for(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("json") => "application/json; charset=utf-8",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        _ => "application/octet-stream",
    }
}

async fn serve_static(State(state): State<AppState>, uri: Uri) -> Response<Body> {
    let raw_path = uri.path().trim_start_matches('/');
    let mut rel = PathBuf::new();
    for comp in std::path::Path::new(raw_path).components() {
        match comp {
            Component::Normal(seg) => rel.push(seg),
            Component::CurDir => {}
            _ => {
                return Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .header("x-content-type-options", "nosniff")
                    .body(Body::from("Invalid path"))
                    .unwrap();
            }
        }
    }
    let mut candidate = if rel.as_os_str().is_empty() {
        state.dist_dir.join("index.html")
    } else {
        state.dist_dir.join(&rel)
    };
    if !candidate.is_file() {
        candidate = state.dist_dir.join("index.html");
    }
    let ctype = content_type_for(&candidate);
    match tokio::fs::read(&candidate).await {
        Ok(bytes) => {
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, ctype)
                .header(header::CONTENT_LENGTH, bytes.len())
                .header("x-content-type-options", "nosniff")
                .header("referrer-policy", "no-referrer")
                .header("x-frame-options", "DENY");
            if ctype.starts_with("text/html") {
                builder = builder.header("content-security-policy", APP_CSP);
            }
            builder.body(Body::from(bytes)).unwrap()
        }
        Err(_) => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .header("x-content-type-options", "nosniff")
            .body(Body::from("HGhub frontend dist/ not found. Run `pnpm build` first."))
            .unwrap(),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let bind_addr: SocketAddr = std::env::var("HGHUB_BIND")
        .unwrap_or_else(|_| "127.0.0.1:3000".into())
        .parse()?;
    let data_dir = PathBuf::from(
        std::env::var("HGHUB_DATA_DIR").unwrap_or_else(|_| "./data/hpp".into()),
    );
    let dist_dir = PathBuf::from(
        std::env::var("HGHUB_DIST_DIR").unwrap_or_else(|_| "./dist".into()),
    );
    let lock_strict = matches!(
        std::env::var("HGHUB_LOCK_STRICT")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    );
    let auth_hash = std::env::var("HGHUB_AUTH_HASH")
        .ok()
        .and_then(|raw| {
            let trimmed = raw.trim();
            let (salt, digest) = trimmed.split_once('$')?;
            if salt.len() >= 8 && digest.len() == 64 {
                Some(AuthHash {
                    salt: salt.to_string(),
                    digest_hex: digest.to_ascii_lowercase(),
                })
            } else {
                None
            }
        });
    let expected_basic_auth = std::env::var("HGHUB_BASIC_AUTH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|creds| {
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(creds.as_bytes())
            )
        });
    let session_secret = std::env::var("HGHUB_SESSION_SECRET")
        .ok()
        .map(|s| s.trim().as_bytes().to_vec())
        .filter(|b| b.len() >= 16)
        .unwrap_or_else(|| Uuid::new_v4().to_string().into_bytes());
    let cookie_domain = std::env::var("HGHUB_COOKIE_DOMAIN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let cookie_secure = matches!(
        std::env::var("HGHUB_COOKIE_SECURE")
            .unwrap_or_else(|_| "1".into())
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    );
    let node_name = std::env::var("HGHUB_NODE_NAME").unwrap_or_else(|_| "local".into());
    let ping_origin = std::env::var("HGHUB_PING_ORIGIN").unwrap_or_else(|_| "https://hg.qqneko.com".into());

    let upload_dir = data_dir.join("web_uploads");
    std::fs::create_dir_all(&data_dir)?;
    std::fs::create_dir_all(&upload_dir)?;

    network_policy::bind_security(&data_dir);
    if lock_strict {
        let _ = network_policy::set_strict_security(true);
    }
    proxy::bind(&data_dir);

    let manager = Arc::new(PluginManager::open(data_dir.clone())?);
    manager.initialize_enabled().await;
    let media_base = MediaSessions::start(&manager).await?;
    let http = reqwest::Client::builder().no_proxy().build()?;

    let auth_mode = if auth_hash.is_some() {
        "HashCookie"
    } else if expected_basic_auth.is_some() {
        "BasicAuth"
    } else {
        "OFF"
    };
    let state = AppState {
        manager,
        media_base: media_base.clone(),
        http,
        dist_dir: dist_dir.clone(),
        upload_dir,
        expected_basic_auth,
        auth_hash,
        session_secret,
        cookie_domain,
        cookie_secure,
        lock_strict,
        node_name: node_name.clone(),
        ping_origin,
        login_fails: Arc::new(Mutex::new(HashMap::new())),
    };

    let app = Router::new()
        .route("/login", get(page_login))
        .route("/api/ping", any(api_ping))
        .route("/api/login", post(api_login))
        .route("/api/logout", post(api_logout))
        .route("/api/hpp", post(api_hpp))
        .route("/api/boot", get(api_boot))
        .route("/api/security", post(api_security))
        .route("/api/upload-plugin", post(api_upload_plugin))
        .route("/hpp/:session/:resource", any(proxy_hpp_media))
        .fallback(get(serve_static))
        .layer(middleware::from_fn_with_state(state.clone(), auth_guard))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    let actual = listener.local_addr()?;
    println!(
        "[HGhub Web] Listening on http://{} | node={} | dist={} | data={} | strict={} (locked={}) | auth={}",
        actual,
        node_name,
        dist_dir.display(),
        data_dir.display(),
        network_policy::strict_security(),
        lock_strict,
        auth_mode
    );
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}
