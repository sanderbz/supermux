//! **A tab opened from a phone loads the phone page the first time.**
//!
//! `POST /api/browser/tabs?open=true` loaded the page at the default 1366×900
//! with the desktop User-Agent before any viewer existed. When the phone then
//! attached (402×700, mobile) the desktop HTML stayed and chrome drew it zoomed
//! out to 0.41. Measured on a test server (2026-11-29): the page's own `load`
//! saw `innerWidth` 1366 and a desktop UA.
//!
//! The open doors now take the viewer's box and apply it — device metrics and
//! the matching User-Agent — before the first navigation. The test page
//! reports what every load of it saw back to the test's own HTTP server, so the
//! assertion covers the FIRST document request and the first `load`, not just
//! the page as it ends up.
//!
//! `#[ignore]`d like every test that needs the pinned chrome:
//!
//! ```bash
//! cargo test --test browser_open_viewport -- --ignored --test-threads=1
//! ```

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use supermux_server::config::{Config, ProviderDefaults, TlsConfig};
use supermux_server::connectors::browser::BrowserConfig;
use supermux_server::state::AppState;
use supermux_server::{db, http};

const TOKEN: &str = "browser-open-viewport-test-token";

/// A responsive page (`width=device-width`, like every phone-ready site). On
/// `load` it tells the server its `innerWidth` and whether its UA is mobile.
const PAGE: &str = r#"<!doctype html><html><head><title>first</title>
<meta name="viewport" content="width=device-width, initial-scale=1"></head><body>
<script>
addEventListener('load', () => {
  fetch('/seen?w=' + innerWidth + '&mobile=' + /Mobile/.test(navigator.userAgent));
});
</script></body></html>"#;

/// What the page server saw, in order: one line per request.
/// `doc mobile=<bool>` for a page request (the User-Agent header chrome sent),
/// `seen w=<n>&mobile=<bool>` for a `load` report.
type Seen = Arc<Mutex<Vec<String>>>;

fn chrome_present() -> bool {
    let exe = BrowserConfig::from_env().executable;
    if exe.exists() {
        return true;
    }
    eprintln!("SKIP: no chrome at {}", exe.display());
    false
}

async fn test_state() -> (AppState, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("supermux-openvp-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = Config {
        data_dir: dir.clone(),
        bind: "127.0.0.1:0".parse().unwrap(),
        extra_binds: vec![],
        extra_origins: vec![],
        tls: TlsConfig::default(),
        auth_token: TOKEN.to_string(),
        provider_defaults: ProviderDefaults::default(),
        ws: Default::default(),
        remote_callback_url: None,
        push_sub: None,
        github_token: None,
        statusline_tap: false,
        swarm_reaper: Default::default(),
        isolation_mode: supermux_server::isolation::IsolationMode::BestEffort,
        company_isolation: Vec::new(),
        human_auth: Default::default(),
    };
    let pool = db::init(&config).await.expect("db init");
    (AppState::new(pool, config), dir)
}

/// Serve [`PAGE`] and record every request into the returned log.
async fn serve_page() -> (String, Seen) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen: Seen = Arc::default();
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                let ua = head
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("user-agent:"))
                    .unwrap_or("")
                    .to_string();
                let body = if let Some(q) = path.strip_prefix("/seen?") {
                    log.lock().unwrap().push(format!("seen {q}"));
                    ""
                } else if path.starts_with("/favicon") {
                    ""
                } else {
                    log.lock()
                        .unwrap()
                        .push(format!("doc mobile={}", ua.contains("Mobile")));
                    PAGE
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                     Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(response.as_bytes()).await;
                let _ = sock.flush().await;
            });
        }
    });
    (format!("http://127.0.0.1:{}/first", addr.port()), seen)
}

async fn post(app: &axum::Router, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    let req = match body {
        Some(b) => {
            req = req.header(header::CONTENT_TYPE, "application/json");
            req.body(Body::from(b.to_string())).unwrap()
        }
        None => req.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, v.get("data").cloned().unwrap_or(v))
}

/// Wait (bounded) until the page has reported at least one `load`.
async fn first_load(seen: &Seen) -> Vec<String> {
    for _ in 0..40 {
        let got = seen.lock().unwrap().clone();
        if got.iter().any(|l| l.starts_with("seen ")) {
            return got;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    seen.lock().unwrap().clone()
}

const PHONE: &str = r#"{"width":402,"height":700,"dpr":3,"mobile":true}"#;

fn phone() -> Value {
    serde_json::from_str(PHONE).unwrap()
}

#[tokio::test]
#[ignore = "needs the pinned chrome"]
async fn a_tab_opened_with_a_phone_viewport_first_loads_the_phone_page() {
    if !chrome_present() {
        return;
    }
    let (state, dir) = test_state().await;
    let app = http::router(state.clone());
    let (url, seen) = serve_page().await;

    let (status, tab) = post(
        &app,
        "/api/browser/tabs?open=true",
        Some(json!({ "url": url, "viewport": phone() })),
    )
    .await;
    let got = first_load(&seen).await;
    state.browser.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(status, StatusCode::OK, "{tab}");
    assert!(tab.get("open_error").is_none(), "{tab}");
    assert_eq!(
        got.first().map(String::as_str),
        Some("doc mobile=true"),
        "the FIRST request for the page must carry the phone User-Agent: {got:?}"
    );
    assert!(
        got.iter().all(|l| l != "doc mobile=false"),
        "no desktop load at all: {got:?}"
    );
    let first_seen = got.iter().find(|l| l.starts_with("seen ")).cloned();
    assert_eq!(
        first_seen.as_deref(),
        Some("seen w=402&mobile=true"),
        "the first load must already be laid out at the phone's 402px: {got:?}"
    );
}

#[tokio::test]
#[ignore = "needs the pinned chrome"]
async fn waking_a_sleeping_tab_with_a_phone_viewport_reloads_it_as_the_phone_page() {
    if !chrome_present() {
        return;
    }
    let (state, dir) = test_state().await;
    let app = http::router(state.clone());
    let (url, seen) = serve_page().await;

    // A row, no page — the lazy create.
    let (status, tab) = post(&app, "/api/browser/tabs", Some(json!({ "url": url }))).await;
    assert_eq!(status, StatusCode::OK, "{tab}");
    let id = tab["id"].as_str().expect("an id").to_string();
    assert!(
        seen.lock().unwrap().is_empty(),
        "nothing loads on a lazy create"
    );

    let (status, tab) = post(
        &app,
        &format!("/api/browser/tabs/{id}/open"),
        Some(json!({ "viewport": phone() })),
    )
    .await;
    let got = first_load(&seen).await;
    state.browser.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(status, StatusCode::OK, "{tab}");
    assert_eq!(tab["live"], json!(true), "{tab}");
    assert_eq!(
        got.first().map(String::as_str),
        Some("doc mobile=true"),
        "{got:?}"
    );
    assert_eq!(
        got.iter()
            .find(|l| l.starts_with("seen "))
            .map(String::as_str),
        Some("seen w=402&mobile=true"),
        "{got:?}"
    );
}

/// Without `viewport` the open is what it always was: the default desktop box.
#[tokio::test]
#[ignore = "needs the pinned chrome"]
async fn without_a_viewport_the_first_load_is_unchanged() {
    if !chrome_present() {
        return;
    }
    let (state, dir) = test_state().await;
    let app = http::router(state.clone());
    let (url, seen) = serve_page().await;

    let (status, tab) = post(
        &app,
        "/api/browser/tabs?open=true",
        Some(json!({ "url": url })),
    )
    .await;
    let got = first_load(&seen).await;
    state.browser.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(status, StatusCode::OK, "{tab}");
    assert_eq!(
        got.first().map(String::as_str),
        Some("doc mobile=false"),
        "{got:?}"
    );
    let w = BrowserConfig::from_env().width;
    assert_eq!(
        got.iter().find(|l| l.starts_with("seen ")).cloned(),
        Some(format!("seen w={w}&mobile=false")),
        "{got:?}"
    );
}
