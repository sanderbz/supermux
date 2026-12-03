//! "All my agents": one connection per Chrome (the hub).
//!
//! An all-agents binding (scope `all`, agents `all`, owner-only, no expiry)
//! lets every agent on this server use the owner's Chrome. The extension keeps
//! one WebSocket per such binding open (`/api/browser/control/hub`) and reports
//! the tabs it has. An agent can then pick up an existing tab (by tab id, host
//! or URL) or have a new one opened, without a click from the owner. The tab
//! itself is controlled exactly like any other: its own control WebSocket, the
//! blocklist, the audit trail and Chrome's "is being debugged" bar.
//!
//! A tab of an all-agents binding has a stable target (derived from the
//! binding and the Chrome tab id), so a target an agent holds stays valid when
//! control drops (Chrome detached the debugger, the lease ran out): the next
//! batch on it picks the tab up again by itself.
//!
//! When the owner's Chrome is not connected, an agent gets a clear error and
//! the owner one push per outage.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{header, HeaderMap};
use axum::response::Response;
use futures_util::SinkExt;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use super::sites::{self, SelfHost};
use crate::{db::browser_feedback as store, error::AppError, state::AppState};

/// Tabs one hub may report.
const MAX_HUB_TABS: usize = 500;
/// How long an attach or open request may take in the extension.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(25);
/// After the extension reports success, the tab's own control connection
/// registers within this time.
const REGISTER_WAIT: Duration = Duration::from_secs(10);

/// The key a hub-started tab uses for its control connection.
pub(super) fn tab_key(tab: i64) -> String {
    format!("ct-{tab}")
}
fn tab_of_key(key: &str) -> Option<i64> {
    key.strip_prefix("ct-")?.parse().ok()
}

#[derive(Clone, Debug)]
pub(super) struct HubTab {
    id: i64,
    /// The control key of this tab: `ct-<id>`, or the key it kept when Chrome
    /// replaced the tab (a discarded tab reloads under a new id).
    key: String,
    url: String,
    title: String,
    active: bool,
}

/// One connected Chrome for one all-agents binding.
pub struct Hub {
    binding: store::Binding,
    tx: mpsc::Sender<Value>,
    tabs: Mutex<Vec<HubTab>>,
    waiting: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    self_hosts: Vec<SelfHost>,
}

impl Hub {
    fn snapshot(&self) -> Vec<HubTab> {
        self.tabs.lock().unwrap().clone()
    }
    fn allowed(&self, url: &str) -> bool {
        sites::allowed_url(url, &self.self_hosts).is_ok()
    }
    fn stop(&self, reason: &str) {
        let _ = self.tx.try_send(json!({"type":"stop","reason":reason}));
        for (_, waiter) in self.waiting.lock().unwrap().drain() {
            let _ = waiter.send(json!({"ok":false,"error":{"code":"disconnected",
                "message":"The owner's Chrome disconnected during the request."}}));
        }
    }
}

#[derive(Default)]
pub struct Hubs {
    live: Mutex<HashMap<String, Arc<Hub>>>,
    /// Binding id → Unix seconds since its Chrome is offline.
    offline_since: Mutex<HashMap<String, i64>>,
    /// Bindings whose owner already got the push for the current outage.
    notified: Mutex<std::collections::HashSet<String>>,
}

impl Hubs {
    fn register(&self, hub: Arc<Hub>) {
        let id = hub.binding.id.clone();
        self.offline_since.lock().unwrap().remove(&id);
        self.notified.lock().unwrap().remove(&id);
        if let Some(old) = self.live.lock().unwrap().insert(id, hub) {
            old.stop("replaced");
        }
    }
    fn end(&self, hub: &Hub) {
        let mut live = self.live.lock().unwrap();
        if live
            .get(&hub.binding.id)
            .is_some_and(|h| std::ptr::eq(Arc::as_ptr(h), hub))
        {
            live.remove(&hub.binding.id);
            self.offline_since
                .lock()
                .unwrap()
                .insert(hub.binding.id.clone(), super::now());
        }
        drop(live);
        hub.stop("disconnected");
    }
    /// Ends the hub of a revoked binding.
    pub fn revoke(&self, binding: &str) {
        let hub = self.live.lock().unwrap().remove(binding);
        if let Some(hub) = hub {
            hub.stop("revoked");
        }
    }
    /// Is a Chrome connected for this binding right now? And since when is it
    /// offline (Unix seconds), if it was connected before.
    pub fn live(&self, binding: &str) -> (bool, Option<i64>) {
        (
            self.live.lock().unwrap().contains_key(binding),
            self.offline_since.lock().unwrap().get(binding).copied(),
        )
    }
    fn all(&self) -> Vec<Arc<Hub>> {
        self.live.lock().unwrap().values().cloned().collect()
    }
}

/// Hubs whose binding still authorizes (re-read from the database).
async fn connected(state: &AppState) -> Vec<Arc<Hub>> {
    let mut out = Vec::new();
    for hub in state.browser_control.hubs.all() {
        let fresh = store::binding(&state.pool, &hub.binding.id).await.ok().flatten();
        if let Some(b) = fresh {
            if b.token_hash == hub.binding.token_hash
                && b.all_agents()
                && super::binding_is_current(state, &b).await.unwrap_or(false)
            {
                out.push(hub);
                continue;
            }
        }
        state.browser_control.hubs.revoke(&hub.binding.id);
    }
    out.sort_by(|a, b| a.binding.id.cmp(&b.binding.id));
    out
}

/// Current all-agents bindings, connected or not.
async fn bindings(state: &AppState) -> Vec<store::Binding> {
    let mut out = Vec::new();
    for b in store::all_agent_bindings(&state.pool).await.unwrap_or_default() {
        if super::binding_is_current(state, &b).await.unwrap_or(false) {
            out.push(b);
        }
    }
    out
}

/// Does any agent on this server have the owner's browser ("All my agents")?
pub async fn enabled(state: &AppState) -> bool {
    !bindings(state).await.is_empty()
}

/// The error for "no connected Chrome", and the owner's one push per outage.
async fn offline(state: &AppState, session: &str) -> AppError {
    let all = bindings(state).await;
    if all.is_empty() {
        return AppError::Conflict(
            "browser control for all agents is not turned on; ask the owner to connect Chrome once (Supermux: Chrome shows an address and a code to enter in the extension)".into(),
        );
    }
    let since = {
        let offline = state.browser_control.hubs.offline_since.lock().unwrap();
        all.iter().filter_map(|b| offline.get(&b.id).copied()).max()
    };
    let when = since
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        .map(|t| format!(" (offline since {} UTC)", t.format("%Y-%m-%d %H:%M")))
        .unwrap_or_default();
    let fresh = {
        let mut notified = state.browser_control.hubs.notified.lock().unwrap();
        all.iter().any(|b| notified.insert(b.id.clone()))
    };
    if fresh {
        let st = state.clone();
        let body = format!(
            "{session} needs your Chrome, but the Supermux extension is not connected. Open Chrome; it reconnects by itself."
        );
        tokio::spawn(async move {
            let _ = crate::push::send_push_for(
                &st,
                crate::db::push::NotifCategory::AgentError,
                &crate::notify::PushPayload::simple(
                    "Browser control is offline".to_string(),
                    body,
                    "/",
                    crate::notify::Tier::Error,
                ),
                None,
            )
            .await;
        });
    }
    AppError::Conflict(format!(
        "the owner's Chrome is not connected to Supermux{when}; it reconnects by itself as soon as Chrome runs with the extension. The owner was notified. Try again later instead of retrying in a loop"
    ))
}

/// Ask the extension and wait for its reply (`ok`, `tab`, or `error`).
async fn request(hub: &Hub, mut frame: Value) -> Result<Value, AppError> {
    let id = super::id("bh");
    frame["id"] = json!(id);
    let (reply, rx) = oneshot::channel();
    hub.waiting.lock().unwrap().insert(id.clone(), reply);
    if hub.tx.try_send(frame).is_err() {
        hub.waiting.lock().unwrap().remove(&id);
        return Err(AppError::Conflict(
            "the owner's Chrome connection is busy; try again".into(),
        ));
    }
    let value = match tokio::time::timeout(REQUEST_TIMEOUT, rx).await {
        Ok(Ok(value)) => value,
        _ => {
            hub.waiting.lock().unwrap().remove(&id);
            return Err(AppError::Conflict(
                "the owner's Chrome did not answer in time; try again".into(),
            ));
        }
    };
    if value["ok"] != true {
        let message = value["error"]["message"]
            .as_str()
            .unwrap_or("the extension could not start control on that tab");
        return Err(AppError::Conflict(format!(
            "browser control could not start: {}",
            message.chars().take(300).collect::<String>()
        )));
    }
    Ok(value)
}

fn valid_key(key: &str) -> bool {
    key.len() <= 64 && key.starts_with("ct-") && tab_of_key(key).is_some()
}
/// The control key the extension says the tab uses.
fn reply_key(reply: &Value) -> Option<String> {
    reply["tab_key"].as_str().filter(|k| valid_key(k)).map(str::to_owned)
}

/// The control target of a hub tab once its control connection registered.
async fn registered(state: &AppState, hub: &Hub, key: &str) -> Option<String> {
    let deadline = tokio::time::Instant::now() + REGISTER_WAIT;
    loop {
        if let Some(target) = state
            .browser_control
            .registered_target(&hub.binding.id, key)
        {
            return Some(target);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn attach(state: &AppState, hub: &Hub, tab: &HubTab, active: bool) -> Result<Value, AppError> {
    if !hub.allowed(&tab.url) {
        return Err(sites::refusal_error(sites::Refusal::Blocked));
    }
    if let Some(target) = state
        .browser_control
        .registered_target(&hub.binding.id, &tab.key)
    {
        if active {
            request(hub, json!({"type":"front","tab":tab.id})).await?;
        }
        return Ok(json!({"target":target,"tab_id":tab.id,"url":tab.url,"title":tab.title,"opened":false}));
    }
    let reply = request(hub, json!({"type":"attach","tab":tab.id,"active":active})).await?;
    let key = reply_key(&reply).unwrap_or_else(|| tab.key.clone());
    let target = registered(state, hub, &key).await.ok_or_else(|| {
        AppError::Conflict("browser control started but did not connect; try again".into())
    })?;
    Ok(json!({"target":target,"tab_id":tab.id,"url":tab.url,"title":tab.title,"opened":false}))
}

async fn open(state: &AppState, hub: &Hub, url: &str, active: bool) -> Result<Value, AppError> {
    sites::allowed_url(url, &hub.self_hosts).map_err(sites::refusal_error)?;
    let reply = request(hub, json!({"type":"open","url":url,"active":active})).await?;
    let tab = reply["tab"]
        .as_i64()
        .ok_or_else(|| AppError::Conflict("the extension opened no tab".into()))?;
    let key = reply_key(&reply).unwrap_or_else(|| tab_key(tab));
    let target = registered(state, hub, &key).await.ok_or_else(|| {
        AppError::Conflict("the tab opened but control did not connect; list tabs and try again".into())
    })?;
    Ok(json!({"target":target,"tab_id":tab,"url":url,"opened":true}))
}

/// Hook tool `tab`: pick up a tab of the owner's Chrome, or open a new one.
///
/// `tab_id` (from the tab list), or `match` (a host or part of a URL; the
/// active tab wins among several), and/or `url` (opened in a new background
/// tab when nothing matches, or when it is the only argument). `active: true`
/// brings an opened tab to the front. `browser` picks one Chrome when the
/// owner connected several. `close: true` with `tab_id` closes that tab.
pub async fn tab(state: &AppState, session: &str, args: &Value) -> Result<Value, AppError> {
    let hubs = connected(state).await;
    let hub = match args["browser"].as_str() {
        Some(id) => hubs.into_iter().find(|h| h.binding.id == id),
        None => hubs.into_iter().next(),
    };
    let Some(hub) = hub else {
        return Err(offline(state, session).await);
    };
    let tabs = hub.snapshot();
    let active = args["active"].as_bool().unwrap_or(false);
    if let Some(id) = args["tab_id"].as_i64() {
        let tab = tabs.iter().find(|t| t.id == id).ok_or_else(|| {
            AppError::NotFound("no such tab in the owner's Chrome; list tabs again".into())
        })?;
        if args["close"].as_bool() == Some(true) {
            if !hub.allowed(&tab.url) {
                return Err(sites::refusal_error(sites::Refusal::Blocked));
            }
            request(&hub, json!({"type":"close","tab":tab.id})).await?;
            return Ok(json!({"tab_id":tab.id,"closed":true}));
        }
        return attach(state, &hub, tab, active).await;
    }
    if args["close"].as_bool() == Some(true) {
        return Err(AppError::BadRequest("`close` needs the `tab_id` of the tab to close".into()));
    }
    if let Some(needle) = args["match"].as_str().map(str::trim).filter(|m| !m.is_empty()) {
        let needle = needle.to_ascii_lowercase();
        let host_of = |u: &str| {
            url::Url::parse(u)
                .ok()
                .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        };
        let mut found: Vec<&HubTab> = tabs
            .iter()
            .filter(|t| hub.allowed(&t.url))
            .filter(|t| {
                host_of(&t.url).is_some_and(|h| h == needle || h.ends_with(&format!(".{needle}")))
                    || t.url.to_ascii_lowercase().contains(&needle)
            })
            .collect();
        found.sort_by_key(|t| !t.active);
        if let Some(tab) = found.first() {
            return attach(state, &hub, tab, active).await;
        }
        if args["url"].as_str().is_none() {
            return Err(AppError::NotFound(format!(
                "no open tab matches '{needle}'; pass `url` to open one"
            )));
        }
    }
    if let Some(url) = args["url"].as_str() {
        return open(state, &hub, url, active).await;
    }
    Err(AppError::BadRequest(
        "pass `tab_id`, `match` (host or part of a URL) or `url` (opens a new tab)".into(),
    ))
}

/// A batch on a target of a hub tab whose control dropped: pick the tab up
/// again. `Ok(false)` when the target is not one of a connected Chrome's tabs.
pub async fn reattach(state: &AppState, session: &str, target: &str) -> Result<bool, AppError> {
    let hubs = connected(state).await;
    for hub in &hubs {
        let tabs = hub.snapshot();
        if let Some(tab) = tabs
            .iter()
            .find(|t| super::control::stable_target(&hub.binding.id, &t.key) == target)
        {
            attach(state, hub, tab, false).await?;
            return Ok(true);
        }
    }
    if hubs.is_empty() && target.starts_with("bct_") && enabled(state).await {
        return Err(offline(state, session).await);
    }
    Ok(false)
}

/// The tab list for agents: every connected Chrome and its tabs that are not
/// controlled yet (blocked sites left out).
pub async fn listing(state: &AppState) -> (Vec<Value>, Vec<Value>) {
    let mut browsers = Vec::new();
    let mut tabs = Vec::new();
    for hub in connected(state).await {
        let snapshot = hub.snapshot();
        browsers.push(json!({"browser":hub.binding.id,"connected":true,"tabs":snapshot.len()}));
        for t in snapshot {
            if !hub.allowed(&t.url)
                || state
                    .browser_control
                    .registered_target(&hub.binding.id, &t.key)
                    .is_some()
            {
                continue;
            }
            tabs.push(json!({"tab_id":t.id,"url":t.url,"title":t.title,"active":t.active,
                "browser":hub.binding.id}));
        }
    }
    let offline = state.browser_control.hubs.offline_since.lock().unwrap().clone();
    for b in bindings(state).await {
        if !browsers.iter().any(|x| x["browser"] == b.id.as_str()) {
            browsers.push(json!({"browser":b.id,"connected":false,
                "offline_since":offline.get(&b.id)}));
        }
    }
    (browsers, tabs)
}

/// The Chrome tab id of a hub tab's control key, for the agent's tab list
/// (the current id, when Chrome replaced the tab since control started).
pub(super) fn tab_id_of(state: &AppState, binding: &str, key: Option<&str>) -> Option<i64> {
    let key = key?;
    let hub = state.browser_control.hubs.live.lock().unwrap().get(binding).cloned();
    hub.and_then(|h| h.snapshot().into_iter().find(|t| t.key == key).map(|t| t.id))
        .or_else(|| tab_of_key(key))
}

// ── the hub WebSocket ─────────────────────────────────────────────────────

#[derive(Deserialize)]
struct HubAuth {
    #[serde(rename = "type")]
    kind: String,
    version: u32,
    token: String,
    binding_id: String,
}

#[derive(Deserialize)]
struct WireTab {
    tab: i64,
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    key: Option<String>,
}

pub(super) async fn upgrade(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let allowed = headers
        .get(header::ORIGIN)
        .is_some_and(super::extension_origin_allowed);
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    ws.max_message_size(1024 * 1024)
        .max_frame_size(1024 * 1024)
        .on_upgrade(move |socket| serve(socket, state, allowed, host))
}

async fn serve(mut socket: WebSocket, state: AppState, allowed: bool, host: Option<String>) {
    if !allowed {
        let _ = socket.close().await;
        return;
    }
    let auth = match tokio::time::timeout(Duration::from_secs(5), socket.recv()).await {
        Ok(Some(Ok(Message::Text(t)))) if t.len() <= 4096 => {
            serde_json::from_str::<HubAuth>(&t).ok()
        }
        _ => None,
    };
    let Some(auth) = auth.filter(|a| {
        a.kind == "hub" && a.version == 1 && (32..=128).contains(&a.token.len())
    }) else {
        let _ = socket.close().await;
        return;
    };
    let binding = store::binding_for_token(&state.pool, &super::hash(&auth.token))
        .await
        .ok()
        .flatten()
        .filter(|b| b.id == auth.binding_id && b.all_agents());
    let Some(binding) = binding else {
        let _ = socket
            .send(Message::Text(json!({"type":"stop","reason":"revoked"}).to_string().into()))
            .await;
        let _ = socket.close().await;
        return;
    };
    if !super::binding_is_current(&state, &binding).await.unwrap_or(false) {
        let _ = socket
            .send(Message::Text(json!({"type":"stop","reason":"revoked"}).to_string().into()))
            .await;
        let _ = socket.close().await;
        return;
    }
    let self_hosts = sites::server_hosts(&state.config, &state.human_auth_cfg(), host.as_deref());
    let (tx, mut outgoing) = mpsc::channel(32);
    let hub = Arc::new(Hub {
        binding,
        tx,
        tabs: Mutex::new(Vec::new()),
        waiting: Mutex::new(HashMap::new()),
        self_hosts,
    });
    let ready = json!({"type":"ready","binding_id":hub.binding.id,
        "blocked_sites":sites::BLOCKED_SITES,
        "blocked_hosts":hub.self_hosts.iter().map(SelfHost::wire).collect::<Vec<_>>()});
    if socket.send(Message::Text(ready.to_string().into())).await.is_err() {
        return;
    }
    state.browser_control.hubs.register(hub.clone());
    tracing::info!(binding=%hub.binding.id, "browser hub connected");
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    let mut last_seen = tokio::time::Instant::now();
    let mut last_ping = last_seen;
    let mut last_check = last_seen;
    let reason: String = loop {
        tokio::select! {
            value = outgoing.recv() => {
                let Some(value) = value else { break "closed".into() };
                if socket.send(Message::Text(value.to_string().into())).await.is_err() {
                    break "send failed".into();
                }
                if value["type"] == "stop" {
                    break value["reason"].as_str().unwrap_or("stopped").into();
                }
            }
            message = socket.recv() => {
                let text = match message {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Ping(data))) => {
                        if socket.send(Message::Pong(data)).await.is_err() { break "send failed".into() }
                        continue
                    }
                    Some(Ok(Message::Pong(_))) => { last_seen = tokio::time::Instant::now(); continue }
                    Some(Ok(Message::Close(_))) | None => break "browser closed the connection".into(),
                    Some(Err(e)) => break format!("connection error: {e}"),
                    Some(Ok(_)) => break "unexpected binary frame".into(),
                };
                last_seen = tokio::time::Instant::now();
                let Ok(value) = serde_json::from_str::<Value>(&text) else { break "invalid frame".into() };
                match value["type"].as_str() {
                    Some("ping") => {
                        if socket.send(Message::Text(json!({"type":"pong"}).to_string().into())).await.is_err() {
                            break "send failed".into();
                        }
                    }
                    Some("pong") => {}
                    Some("tabs") => {
                        let Ok(list) = serde_json::from_value::<Vec<WireTab>>(value["tabs"].clone()) else {
                            break "invalid tab list".into();
                        };
                        let tabs: Vec<HubTab> = list
                            .into_iter()
                            .filter(|t| t.url.len() <= 8192 && (t.url.starts_with("https://") || t.url.starts_with("http://")))
                            .take(MAX_HUB_TABS)
                            .map(|t| HubTab {
                                key: t.key.filter(|k| valid_key(k)).unwrap_or_else(|| tab_key(t.tab)),
                                id: t.tab,
                                url: t.url,
                                title: t.title.chars().take(300).collect(),
                                active: t.active,
                            })
                            .collect();
                        *hub.tabs.lock().unwrap() = tabs;
                    }
                    Some("reply") => {
                        let waiter = value["id"].as_str().and_then(|id| hub.waiting.lock().unwrap().remove(id));
                        if let Some(waiter) = waiter {
                            let _ = waiter.send(value);
                        }
                    }
                    _ => break "unknown frame".into(),
                }
            }
            _ = tick.tick() => {
                if last_seen.elapsed() > Duration::from_secs(60) {
                    break "no heartbeat from the browser for 60 s".into();
                }
                if last_ping.elapsed() >= Duration::from_secs(20) {
                    if socket.send(Message::Text(json!({"type":"ping"}).to_string().into())).await.is_err() {
                        break "send failed".into();
                    }
                    last_ping = tokio::time::Instant::now();
                }
                if last_check.elapsed() >= Duration::from_secs(10) {
                    last_check = tokio::time::Instant::now();
                    let fresh = store::binding(&state.pool, &hub.binding.id).await.ok().flatten();
                    let current = match &fresh {
                        Some(b) => b.token_hash == hub.binding.token_hash
                            && super::binding_is_current(&state, b).await.unwrap_or(true),
                        None => false,
                    };
                    if !current {
                        let _ = socket.send(Message::Text(json!({"type":"stop","reason":"revoked"}).to_string().into())).await;
                        break "revoked".into();
                    }
                }
            }
        }
    };
    tracing::info!(binding=%hub.binding.id, reason=%reason, "browser hub ended");
    state.browser_control.hubs.end(&hub);
    let _ = socket.close().await;
}
