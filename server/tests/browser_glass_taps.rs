//! **A tap lands on what is drawn under it, on a zoomed page.**
//!
//! The native app opened a desktop page in a 402×700 phone box. Without a
//! viewport meta chrome draws its 980 px at `pageScaleFactor` 0.41, and taps
//! did nothing useful, for two reasons measured against Chrome for Testing 159
//! (2026-11-29):
//!
//! 1. `Input.dispatch*` takes the page's own CSS px, not frame-box ("glass")
//!    px: a click sent at glass (287,103), where button B is drawn, arrived as
//!    `clientX/Y` (287,103) — on nothing. B sits at layout (700,250). And the
//!    server clamped to the 402 px frame box, so nothing right of 402 page px —
//!    578 of the page's 980 — was reachable at all.
//! 2. A still (the seed and the viewport still; a static page sends nothing
//!    else after attach) claimed `pageScaleFactor: 1`, so neither the client
//!    nor the server could know the real zoom.
//!
//! Real chrome, end to end through the real router: open the tab, attach a
//! takeover socket the way the phone does, tap.
//!
//! `#[ignore]`d like every test that needs the pinned chrome. Run with
//! `SUPERMUX_CHROME_BIN` pointing at a Chrome for Testing binary if it is not
//! at the pinned path:
//!
//! ```bash
//! cargo test --test browser_glass_taps -- --ignored --test-threads=1
//! ```

use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

use supermux_server::config::{Config, ProviderDefaults, TlsConfig};
use supermux_server::connectors::browser::BrowserConfig;
use supermux_server::state::AppState;
use supermux_server::{db, http};

const TOKEN: &str = "browser-glass-taps-test-token";

/// 980 px wide, no viewport meta: in a 402 px mobile box chrome draws it at
/// 402/980. Every `mousedown`/`touchstart` is recorded with its target and
/// its `clientX/Y`.
const WIDE_PAGE: &str = r#"<!doctype html><html><head><title>wide</title><style>
body{margin:0;width:980px;height:1400px;position:relative;font:16px sans-serif}
button{position:absolute;width:120px;height:60px}
</style></head><body>
<button id=a style="left:20px;top:20px">A</button>
<button id=b style="left:640px;top:220px">B</button>
<button id=c style="left:840px;top:1200px">C</button>
<script>
window.__hits = [];
for (const k of ['mousedown', 'touchstart']) addEventListener(k, e => {
  const t = e.touches ? e.touches[0] : e;
  __hits.push(k + ':' + (e.target.id || e.target.tagName) + ':' + Math.round(t.clientX) + ',' + Math.round(t.clientY));
}, true);
</script></body></html>"#;

/// The zoom chrome draws [`WIDE_PAGE`] at in a 402 px box.
const DRAWN_AT: f64 = 402.0 / 980.0;

fn chrome_present() -> bool {
    let exe = BrowserConfig::from_env().executable;
    if exe.exists() {
        return true;
    }
    eprintln!("SKIP: no chrome at {}", exe.display());
    false
}

async fn test_state() -> (AppState, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("supermux-glass-{}", uuid::Uuid::new_v4()));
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

/// Serve `html` for any path on a loopback port.
async fn serve_page(html: &'static str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                     Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = sock.write_all(response.as_bytes()).await;
                let _ = sock.flush().await;
            });
        }
    });
    format!("http://127.0.0.1:{}/wide", addr.port())
}

async fn post(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::Text(v.to_string().into()))
        .await
        .expect("ws send");
}

/// The next JSON frame off the socket.
async fn next(ws: &mut Ws) -> Value {
    loop {
        match tokio::time::timeout(Duration::from_secs(20), ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => return serde_json::from_str(t.as_str()).unwrap(),
            Ok(Some(Ok(_))) => continue,
            other => panic!("socket ended: {other:?}"),
        }
    }
}

/// What the page recorded so far.
async fn hits(state: &AppState, id: &str) -> Vec<String> {
    let tab = state.browser.tab(id).await.expect("the tab is live");
    let v = tab
        .page()
        .evaluate("JSON.stringify(window.__hits || [])")
        .await
        .expect("evaluate");
    let raw = v
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| v.to_string());
    serde_json::from_str(&raw).unwrap_or_default()
}

/// A wide page opened like the app opens one, with a phone attached: its box,
/// and (when `drive`) the wheel. Returns the metadata of the still the
/// viewport sent.
struct Phone {
    state: AppState,
    dir: std::path::PathBuf,
    id: String,
    ws: Ws,
    still: Value,
}

impl Phone {
    async fn attach(drive: bool) -> Self {
        let (state, dir) = test_state().await;
        let app = http::router(state.clone());
        let page = serve_page(WIDE_PAGE).await;

        let (status, tab) = post(&app, "/api/browser/tabs?open=true", json!({ "url": page })).await;
        assert_eq!(status, StatusCode::OK, "{tab}");
        let tab = tab.get("data").cloned().unwrap_or(tab);
        let id = tab["id"].as_str().expect("a tab id").to_string();
        assert!(tab.get("open_error").is_none(), "{tab}");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let (mut ws, _) =
            tokio_tungstenite::connect_async(format!("ws://{addr}/ws/browser/tab/{id}"))
                .await
                .expect("ws connect");
        send(&mut ws, json!({ "type": "auth", "token": TOKEN })).await;
        assert_eq!(next(&mut ws).await["type"], "auth_ok");

        send(
            &mut ws,
            json!({ "type": "viewport", "width": 402, "height": 700, "dpr": 2, "mobile": true }),
        )
        .await;
        // The viewport's still comes right before the `target` that announces
        // the new box.
        let mut still: Option<Value> = None;
        loop {
            let m = next(&mut ws).await;
            match m["type"].as_str() {
                Some("frame") => still = Some(m["metadata"].clone()),
                Some("target") if m["width"] == json!(402) => break,
                _ => {}
            }
        }
        let still = still.expect("a still after the viewport");
        if drive {
            send(&mut ws, json!({ "type": "take_over" })).await;
            loop {
                let m = next(&mut ws).await;
                if m["type"] == "mode" && m["mode"] == "human_driving" {
                    break;
                }
            }
        }
        Self {
            state,
            dir,
            id,
            ws,
            still,
        }
    }

    async fn done(mut self) {
        let _ = self.ws.close(None).await;
        self.state.browser.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Point 2 of the bug: the still said scale 1, and a static page sends nothing
/// else after attach.
#[tokio::test]
#[ignore = "needs the pinned chrome"]
async fn the_still_after_a_phone_viewport_carries_the_zoom_the_page_is_drawn_at() {
    if !chrome_present() {
        return;
    }
    let phone = Phone::attach(false).await;
    let still = phone.still.clone();
    phone.done().await;
    let scale = still["pageScaleFactor"].as_f64().unwrap_or(f64::NAN);
    assert!(
        (scale - DRAWN_AT).abs() < 0.01,
        "the still must carry the zoom the page is drawn at ({DRAWN_AT}), not 1: {still}"
    );
    assert_eq!(
        (still["deviceWidth"].clone(), still["deviceHeight"].clone()),
        (json!(402), json!(700))
    );
}

/// Point 1: a tap at the glass point where a button is drawn reaches it, by
/// mouse and by finger, right of and below the old 402×700 page-px clamp. The
/// client maps through the frame box only — it never divides by the zoom.
#[tokio::test]
#[ignore = "needs the pinned chrome"]
async fn a_tap_on_a_zoomed_out_desktop_page_hits_the_button_drawn_there() {
    if !chrome_present() {
        return;
    }
    let mut phone = Phone::attach(true).await;

    // B is drawn at glass (287.1,102.6): layout (700,250), right of the 402
    // page px the old clamp allowed.
    let (bx, by) = (700.0 * DRAWN_AT, 250.0 * DRAWN_AT);
    for kind in ["down", "up"] {
        send(
            &mut phone.ws,
            json!({ "type": "mouse", "kind": kind, "x": bx, "y": by, "button": "left",
                    "buttons": u32::from(kind == "down"), "click_count": 1 }),
        )
        .await;
    }
    // C is drawn at glass (369.2,504.6): layout (900,1230), right of AND below
    // the old 402×700 clamp. A finger this time.
    let (cx, cy) = (900.0 * DRAWN_AT, 1230.0 * DRAWN_AT);
    send(
        &mut phone.ws,
        json!({ "type": "touch", "kind": "start", "x": cx, "y": cy }),
    )
    .await;
    send(&mut phone.ws, json!({ "type": "touch", "kind": "end" })).await;

    let mut got = Vec::new();
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        got = hits(&phone.state, &phone.id).await;
        if got.iter().any(|h| h.starts_with("mousedown:"))
            && got.iter().any(|h| h.starts_with("touchstart:"))
        {
            break;
        }
    }
    phone.done().await;

    assert!(
        got.iter().any(|h| h.starts_with("mousedown:b:")),
        "a click at glass ({bx:.1},{by:.1}) must land on B at layout (700,250): {got:?}"
    );
    assert!(
        got.iter().any(|h| h.starts_with("touchstart:c:")),
        "a touch at glass ({cx:.1},{cy:.1}) must land on C at layout (900,1230): {got:?}"
    );
}
