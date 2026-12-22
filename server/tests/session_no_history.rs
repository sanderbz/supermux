//! `no_history` on `POST /api/sessions` (migration 0055).
//! Stored and echoed; Claude-only and local-only; no terminal copy survives an archive.

use std::path::PathBuf;

use supermux_server::config::{Config, ProviderDefaults, TlsConfig};
use supermux_server::state::AppState;
use supermux_server::{db, http};

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt; // for `oneshot`

const TOKEN: &str = "session-no-history-token";

/// A fresh temp dir, created. Process- and time-unique so parallel tests never
/// share one (same shape as `resumable`'s test helper).
fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "supermux-nohist-{tag}-{}-{}",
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

#[tokio::test]
async fn no_history_is_stored_and_only_for_local_claude_sessions() {
    let (state, app, data) = setup().await;
    let (status, body) = send(
        &app,
        Method::POST,
        "/api/sessions",
        Some(json!({"name": "quiet", "dir": "/tmp", "provider": "claude", "no_history": true})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["no_history"], true);
    assert!(db::sessions::no_history(&state.pool, "quiet").await.unwrap());

    let (status, body) =
        send(&app, Method::POST, "/api/sessions", Some(json!({"name": "plain", "dir": "/tmp"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["no_history"], false, "absent = history as always");

    for (name, extra) in [("cx", json!({"provider": "codex"})), ("sh", json!({"provider": "shell"})), ("far", json!({"host_id": 1}))] {
        let mut req = json!({"name": name, "dir": "/tmp", "no_history": true});
        for (k, v) in extra.as_object().unwrap() {
            req[k] = v.clone();
        }
        let (status, body) = send(&app, Method::POST, "/api/sessions", Some(req)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
        assert!(db::sessions::get(&state.pool, name).await.unwrap().is_none(), "{name}: no row");
    }
    state.pool.close().await;
    let _ = std::fs::remove_dir_all(data);
}

/// Archiving keeps a terminal dump and the recording of a normal session, and
/// neither of a `no_history` one.
#[tokio::test]
async fn archiving_a_no_history_session_leaves_no_terminal_copy() {
    let (state, app, data) = setup().await;
    for (name, quiet) in [("quiet", true), ("plain", false)] {
        let req = json!({"name": name, "dir": "/tmp", "no_history": quiet});
        let (status, body) = send(&app, Method::POST, "/api/sessions", Some(req)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let dir = data.join("native").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["out.raw", "out.raw.1", "out.raw.crashed"] {
            std::fs::write(dir.join(f), b"screen").unwrap();
        }
        let mut alerts = state.sse_tx.subscribe();
        supermux_server::sessions::lifecycle::archive(&state, name).await.unwrap();
        // The background job ends with an alert that names the archive result.
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                let ev = alerts.recv().await.unwrap();
                if ev.event == "alerts" && ev.payload.to_string().contains("archived") {
                    break;
                }
            }
        })
        .await
        .expect("the archive job finishes");
    }
    let left = |name: &str| ["out.raw", "out.raw.1", "out.raw.crashed"].iter().filter(|f| data.join("native").join(name).join(f).exists()).count();
    assert_eq!(left("quiet"), 0);
    assert_eq!(left("plain"), 3);
    let dumps: Vec<String> = std::fs::read_dir(data.join("archives")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    assert_eq!(dumps.len(), 1, "{dumps:?}");
    assert!(dumps[0].starts_with("plain-"));
    state.pool.close().await;
    let _ = std::fs::remove_dir_all(data);
}
