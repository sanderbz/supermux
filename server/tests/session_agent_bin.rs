//! `config_dir` on `POST /api/sessions` (the per-account boot path).
//!
//! Pins the wire contract the dispatcher depends on: a valid absolute
//! directory is stored and echoed on the view; anything else is a 400 that
//! leaves NO row behind; an absent field keeps the old behaviour exactly.

use std::io::Write;
use std::path::{Path, PathBuf};

use supermux_server::config::{Config, ProviderDefaults, TlsConfig};
use supermux_server::state::AppState;
use supermux_server::{db, http};

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt; // for `oneshot`

const TOKEN: &str = "session-agent-bin-token";

/// A fresh temp dir, created. Process- and time-unique so parallel tests never
/// share one (same shape as `resumable`'s test helper).
fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "supermux-agentbin-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

async fn setup() -> (AppState, axum::Router, PathBuf) {
    let dir = temp_dir("data");
    let config = Config {
        data_dir: dir.clone(),
        bind: "127.0.0.1:0".parse().unwrap(),
        extra_binds: vec![],
        extra_origins: vec![],
        tls: TlsConfig::default(),
        auth_token: TOKEN.to_string(),
        provider_defaults: ProviderDefaults::default(),
        ws: Default::default(),
        statusline_tap: false,
        remote_callback_url: None,
        push_sub: None,
        github_token: None,
        isolation_mode: Default::default(),
        company_isolation: Vec::new(),
        human_auth: Default::default(),
        swarm_reaper: Default::default(),
    };
    let pool = db::init(&config).await.expect("db init");
    let state = AppState::new(pool, config);
    let app = http::router(state.clone());
    (state, app, dir)
}

/// Send an authenticated request; returns (status, parsed-JSON-body).
async fn send(
    app: &axum::Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    let req = match body {
        Some(b) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            builder.body(Body::from(b.to_string())).unwrap()
        }
        None => builder.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let value: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, value)
}


fn exe(dir: &Path, name: &str, mode: u32) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    std::fs::write(&p, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    p
}

/// A Codex session can pin its own binary: stored on create, echoed in the view,
/// changed and cleared through PATCH .../config (a launch-line change).
#[tokio::test]
async fn a_codex_session_stores_and_changes_its_own_binary() {
    let (_state, app, data) = setup().await;
    let tools = temp_dir("tools");
    let a = exe(&tools, "codex-a", 0o755);
    let b = exe(&tools, "codex-b", 0o755);

    let (status, body) = send(
        &app,
        Method::POST,
        "/api/sessions",
        Some(json!({"name": "pinned", "dir": "/tmp", "provider": "codex", "agent_bin": a.to_string_lossy()})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["agent_bin"], a.to_string_lossy().as_ref());

    let (status, body) = send(
        &app,
        Method::PATCH,
        "/api/sessions/pinned/config",
        Some(json!({"agent_bin": b.to_string_lossy()})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["agent_bin"], b.to_string_lossy().as_ref());
    assert_eq!(body["data"]["restart_required"], true);

    let (status, body) = send(&app, Method::PATCH, "/api/sessions/pinned/config", Some(json!({"agent_bin": ""}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["agent_bin"], "");

    let (status, body) = send(&app, Method::POST, "/api/sessions", Some(json!({"name": "plain", "dir": "/tmp", "provider": "codex"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["agent_bin"], "");

    let _ = std::fs::remove_dir_all(tools);
    let _ = std::fs::remove_dir_all(data);
}

/// Refused with a 400 and no row: another provider, a relative path, shell
/// characters, a file that is not executable, a missing file.
#[tokio::test]
async fn bad_agent_bins_are_refused() {
    let (state, app, data) = setup().await;
    let tools = temp_dir("tools");
    let ok = exe(&tools, "codex", 0o755);
    let plain = exe(&tools, "notes", 0o644);
    let cases = [
        ("claude-pin", "claude", ok.to_string_lossy().to_string()),
        ("rel", "codex", "codex".to_string()),
        ("meta", "codex", "/tmp/codex;id".to_string()),
        ("noexec", "codex", plain.to_string_lossy().to_string()),
        ("missing", "codex", tools.join("nope").to_string_lossy().to_string()),
    ];
    for (name, provider, bin) in cases {
        let (status, body) = send(
            &app,
            Method::POST,
            "/api/sessions",
            Some(json!({"name": name, "dir": "/tmp", "provider": provider, "agent_bin": bin})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
        assert!(db::sessions::get(&state.pool, name).await.unwrap().is_none(), "{name}: no row");
    }
    // PATCH on a Claude session is refused too.
    let (status, _) = send(&app, Method::POST, "/api/sessions", Some(json!({"name": "cl", "dir": "/tmp", "provider": "claude"}))).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = send(&app, Method::PATCH, "/api/sessions/cl/config", Some(json!({"agent_bin": ok.to_string_lossy()}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let _ = std::fs::remove_dir_all(tools);
    let _ = std::fs::remove_dir_all(data);
}
