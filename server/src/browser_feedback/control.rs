//! Session-scoped relay to an explicitly enabled Chrome extension tab.
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{header, HeaderMap};
use axum::response::Response;
use axum::{routing::get, Router};
use futures_util::SinkExt;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use super::sites::{self, SelfHost};
use crate::{db::browser_feedback as store, error::AppError, state::AppState};

const MAX_FRAME: usize = 8 * 1024 * 1024;
const MAX_STEPS: usize = 32;
const MAX_TIMEOUT: u64 = 30_000;
/// The one place that sets the control lease. Control starts with this lease
/// and every agent batch slides it forward again; an idle tab's control ends
/// with `lease_expired` once it runs out.
pub const CONTROL_LEASE: Duration = Duration::from_secs(60 * 60);
/// A failing authorization check (e.g. a transient database error) is retried
/// instead of ending control. Nothing is granted while it fails: batches still
/// need a successful check. Control ends only if it keeps failing this long.
const CHECK_RETRY_WINDOW: Duration = Duration::from_secs(60);
/// A tab whose WebSocket dropped may re-authenticate with the same binding,
/// tab key and lease id within this window and keep its target id, lease and
/// current origin, so the agent's target stays valid across the reconnect.
const RESUME_WINDOW: Duration = Duration::from_secs(120);
/// Live control tabs per binding (a controlled tab plus its popups).
pub const MAX_TABS_PER_BINDING: usize = 8;
/// Live control tabs of an "All my agents" binding (every agent's tabs).
pub const MAX_TABS_ALL_AGENTS: usize = 32;

/// The target of a tab of an all-agents binding: the same for as long as the
/// Chrome tab exists, so an agent's target survives control dropping and
/// being picked up again.
pub(super) fn stable_target(binding: &str, tab_key: &str) -> String {
    format!("bct_{}", &super::hash(&format!("{binding}:{tab_key}"))[..32])
}

/// One control activation per (binding id, tab key). An extension that sends
/// no `tab` in its auth frame (0.5.0 and older) uses `None`, so a second tab
/// of the same binding replaces the first exactly as before.
type PeerKey = (String, Option<String>);
/// What survives a dropped connection for [`RESUME_WINDOW`].
struct Resumable {
    lease_id: String,
    target: String,
    lease_until: tokio::time::Instant,
    current_origin: String,
    opener: Option<String>,
    at: tokio::time::Instant,
}

#[derive(Default)]
pub struct ControlBridge {
    peers: Mutex<HashMap<PeerKey, Arc<Peer>>>,
    resumable: Mutex<HashMap<PeerKey, Resumable>>,
    cancelled: Mutex<HashMap<(String, String, String), tokio::time::Instant>>,
    /// Test-only shorter lease in milliseconds; 0 means [`CONTROL_LEASE`].
    lease_override_ms: AtomicU64,
    /// "All my agents": one connected Chrome per all-agents binding.
    pub(super) hubs: super::hub::Hubs,
    /// Test-only "All websites" lifetime in seconds; 0 means
    /// [`sites::ALL_SITES_TTL_SECS`] (a negative value creates an already
    /// expired binding).
    all_sites_ttl_override_secs: AtomicI64,
}
struct Peer {
    binding: store::Binding,
    target: String,
    lease_id: String,
    /// The extension's tab key (several tabs per binding); `None` for old
    /// extensions.
    tab: Option<String>,
    /// Target of the controlled tab that opened this one (a popup).
    opener: Option<String>,
    url: Mutex<String>,
    title: String,
    tx: mpsc::Sender<Value>,
    pending: Mutex<Option<Pending>>,
    lease_until: Mutex<tokio::time::Instant>,
    /// Why this activation ended (code, detail), first reason wins.
    ended: Mutex<Option<(String, Option<String>)>>,
    /// The Supermux server's own hosts; blocked under an `all` binding.
    self_hosts: Vec<SelfHost>,
    /// Origin the controlled tab is on now (audit trail for `all` bindings).
    current_origin: Mutex<String>,
}
struct Pending {
    id: String,
    total: usize,
    completed: usize,
    reply: oneshot::Sender<Value>,
}

fn interrupted(id: &str, completed: usize, code: &str, reason: Option<&str>) -> Value {
    let message = if matches!(code, "timeout" | "cancelled") {
        "The batch ended before its outcome was confirmed. Inspect the page before trying again."
    } else if matches!(code, "disconnected" | "reconnected") {
        "The browser connection dropped during this batch. The tab reconnects by itself and keeps its target (list connected tabs if it does not); inspect the page before trying again."
    } else {
        "Control ended before the batch outcome was confirmed. Inspect the page before trying again."
    };
    let mut error = json!({"code":code,"message":message});
    if let Some(reason) = reason {
        error["reason"] = json!(reason);
    }
    json!({"id":id,"ok":false,"completed":completed,"results":[],"outcome_unknown":true,"error":error})
}
fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
/// Bounded, single-line text from the extension for logs and agent errors.
fn clean_reason(reason: &str) -> String {
    reason
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect()
}
impl Peer {
    fn new(
        binding: store::Binding,
        lease_id: String,
        url: String,
        title: String,
        tx: mpsc::Sender<Value>,
        lease: Duration,
        self_hosts: Vec<SelfHost>,
    ) -> Self {
        let current_origin =
            Mutex::new(super::payload::origin(&url).unwrap_or_else(|_| binding.origin.clone()));
        Peer {
            self_hosts,
            current_origin,
            binding,
            target: super::id("bct"),
            lease_id,
            tab: None,
            opener: None,
            url: Mutex::new(url),
            title,
            tx,
            pending: Mutex::new(None),
            lease_until: Mutex::new(tokio::time::Instant::now() + lease),
            ended: Mutex::new(None),
        }
    }
    fn key(&self) -> PeerKey {
        (self.binding.id.clone(), self.tab.clone())
    }
    fn stop(&self, code: &str, reason: Option<&str>) {
        self.ended
            .lock()
            .unwrap()
            .get_or_insert_with(|| (code.to_owned(), reason.map(str::to_owned)));
        let _ = self.tx.try_send(json!({"type":"stop","reason":code}));
        if let Some(p) = self.pending.lock().unwrap().take() {
            let _ = p.reply.send(interrupted(&p.id, p.completed, code, reason));
        }
    }
    fn end_reason(&self) -> Option<(String, Option<String>)> {
        self.ended.lock().unwrap().clone()
    }
    fn extend_lease(&self, lease: Duration) {
        *self.lease_until.lock().unwrap() = tokio::time::Instant::now() + lease;
    }
    fn lease_expired(&self) -> bool {
        tokio::time::Instant::now() >= *self.lease_until.lock().unwrap()
    }
    /// Lease expiry as Unix milliseconds, for the agent and the extension pill.
    fn lease_expires_at(&self) -> u64 {
        let remaining = self
            .lease_until
            .lock()
            .unwrap()
            .saturating_duration_since(tokio::time::Instant::now());
        unix_ms() + remaining.as_millis() as u64
    }
}
impl ControlBridge {
    pub fn connected(&self, binding: &str) -> bool {
        self.peers.lock().unwrap().keys().any(|(b, _)| b == binding)
    }
    pub(crate) fn all_sites_ttl_secs(&self) -> i64 {
        match self.all_sites_ttl_override_secs.load(Ordering::Relaxed) {
            0 => sites::ALL_SITES_TTL_SECS,
            secs => secs,
        }
    }
    #[cfg(test)]
    pub(crate) fn set_all_sites_ttl_for_test(&self, secs: i64) {
        self.all_sites_ttl_override_secs
            .store(secs, Ordering::Relaxed);
    }
    fn lease(&self) -> Duration {
        match self.lease_override_ms.load(Ordering::Relaxed) {
            0 => CONTROL_LEASE,
            ms => Duration::from_millis(ms),
        }
    }
    /// The target of the registered activation for (binding, tab key).
    pub(super) fn registered_target(&self, binding: &str, tab: &str) -> Option<String> {
        self.peers
            .lock()
            .unwrap()
            .get(&(binding.to_owned(), Some(tab.to_owned())))
            .map(|p| p.target.clone())
    }
    /// Ends every tab of this binding (and forgets its resumable tabs).
    pub fn revoke(&self, binding: &str) {
        self.hubs.revoke(binding);
        self.resumable
            .lock()
            .unwrap()
            .retain(|(b, _), _| b != binding);
        let ended: Vec<Arc<Peer>> = {
            let mut peers = self.peers.lock().unwrap();
            let keys: Vec<PeerKey> = peers.keys().filter(|(b, _)| b == binding).cloned().collect();
            keys.iter().filter_map(|k| peers.remove(k)).collect()
        };
        for peer in ended {
            peer.stop("revoked", None);
        }
    }
    /// Registers an activation. The same key replaces its previous activation
    /// (`reconnected` when this one resumes it, else `replaced`). A new key
    /// beyond [`MAX_TABS_PER_BINDING`] live tabs is refused (`false`).
    fn register(&self, peer: Arc<Peer>) -> bool {
        let key = peer.key();
        let mut peers = self.peers.lock().unwrap();
        let limit = if peer.binding.all_agents() {
            MAX_TABS_ALL_AGENTS
        } else {
            MAX_TABS_PER_BINDING
        };
        if !peers.contains_key(&key) && peers.keys().filter(|(b, _)| *b == key.0).count() >= limit
        {
            return false;
        }
        let target = peer.target.clone();
        let old = peers.insert(key, peer);
        drop(peers);
        if let Some(old) = old {
            old.stop(
                if old.target == target {
                    "reconnected"
                } else {
                    "replaced"
                },
                None,
            );
        }
        true
    }
    /// Is `peer` (this exact activation) the registered one for its key?
    fn is_registered(&self, peer: &Peer) -> bool {
        self.peers
            .lock()
            .unwrap()
            .get(&peer.key())
            .is_some_and(|p| std::ptr::eq(Arc::as_ptr(p), peer))
    }
    /// Ends this activation (if it is still the registered one) and answers a
    /// pending batch with the reason. A lost connection stays resumable for
    /// [`RESUME_WINDOW`].
    fn end(&self, peer: &Peer, code: &str, reason: Option<&str>) {
        let key = peer.key();
        let mut peers = self.peers.lock().unwrap();
        if peers
            .get(&key)
            .is_some_and(|p| std::ptr::eq(Arc::as_ptr(p), peer))
        {
            peers.remove(&key);
            if code == "disconnected" && peer.tab.is_some() {
                let mut resumable = self.resumable.lock().unwrap();
                resumable.retain(|_, r| r.at.elapsed() < RESUME_WINDOW);
                if resumable.len() < 256 {
                    resumable.insert(
                        key,
                        Resumable {
                            lease_id: peer.lease_id.clone(),
                            target: peer.target.clone(),
                            lease_until: *peer.lease_until.lock().unwrap(),
                            current_origin: peer.current_origin.lock().unwrap().clone(),
                            opener: peer.opener.clone(),
                            at: tokio::time::Instant::now(),
                        },
                    );
                }
            }
        }
        drop(peers);
        peer.stop(code, reason);
    }
    /// The state a re-authenticating tab takes over: from its still-registered
    /// activation (the server has not noticed the drop yet) or from a recently
    /// lost one, when binding, tab key and lease id all match.
    fn resume(&self, key: &PeerKey, lease_id: &str) -> Option<Resumable> {
        if let Some(live) = self
            .peers
            .lock()
            .unwrap()
            .get(key)
            .filter(|p| p.lease_id == lease_id)
        {
            return Some(Resumable {
                lease_id: live.lease_id.clone(),
                target: live.target.clone(),
                lease_until: *live.lease_until.lock().unwrap(),
                current_origin: live.current_origin.lock().unwrap().clone(),
                opener: live.opener.clone(),
                at: tokio::time::Instant::now(),
            });
        }
        let mut resumable = self.resumable.lock().unwrap();
        resumable.retain(|_, r| r.at.elapsed() < RESUME_WINDOW);
        if resumable.get(key).is_some_and(|r| r.lease_id == lease_id) {
            return resumable.remove(key);
        }
        None
    }
    /// A live target of the same binding (the opener of a popup tab).
    fn live_target(&self, binding: &str, target: &str) -> bool {
        self.peers
            .lock()
            .unwrap()
            .values()
            .any(|p| p.binding.id == binding && p.target == target)
    }
    fn for_session(&self, session: &str) -> Vec<Arc<Peer>> {
        self.peers
            .lock()
            .unwrap()
            .values()
            // An "All my agents" binding is every agent's.
            .filter(|p| p.binding.session == session || p.binding.all_agents())
            .cloned()
            .collect()
    }
}

async fn current(state: &AppState, peer: &Peer) -> Result<bool, AppError> {
    let Some(binding) = store::binding(&state.pool, &peer.binding.id).await? else {
        return Ok(false);
    };
    Ok(binding.token_hash == peer.binding.token_hash
        && binding.origin == peer.binding.origin
        && binding.session == peer.binding.session
        && super::binding_is_current(state, &binding).await?
        && state.browser_control.is_registered(peer))
}

pub async fn list(state: &AppState, session: &str) -> Result<Value, AppError> {
    let mut targets = Vec::new();
    for peer in state.browser_control.for_session(session) {
        if current(state, &peer).await? {
            targets.push(
                json!({"target":peer.target,"binding_id":peer.binding.id,"lease_id":peer.lease_id,
                "origin":peer.binding.origin,"url":*peer.url.lock().unwrap(),"title":peer.title,
                "tab":peer.tab,"opener":peer.opener,
                "tab_id":super::hub::tab_id_of(state, &peer.binding.id, peer.tab.as_deref()),
                "all_agents":peer.binding.all_agents(),
                "lease_expires_at":peer.lease_expires_at(),"scope":peer.binding.scope,
                "current_origin":*peer.current_origin.lock().unwrap(),
                "expires_at":peer.binding.expires_at.map(|s| s * 1000)}),
            );
        }
    }
    targets.sort_by(|a, b| a["target"].as_str().cmp(&b["target"].as_str()));
    let mut out = json!({"targets":targets,"command":"supermux-browser --json '{\"target\":\"…\",\"steps\":[{\"action\":\"snapshot\"}]}'"});
    // "All my agents": the owner's other tabs, ready to pick up.
    let (browsers, tabs) = super::hub::listing(state).await;
    if !browsers.is_empty() {
        out["browsers"] = json!(browsers);
        out["tabs"] = json!(tabs);
        out["pick_up"] = json!("browser_tab {\"tab_id\":…} or {\"match\":\"host\"} or {\"url\":\"https://…\"} (CLI: supermux-browser use <tab_id|host> | open <url>)");
    }
    Ok(out)
}

pub async fn has_binding(state: &AppState, session: &str) -> bool {
    if super::hub::enabled(state).await {
        return true;
    }
    for binding in store::bindings(&state.pool, session)
        .await
        .unwrap_or_default()
    {
        if super::binding_is_current(state, &binding)
            .await
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

/// Appended to a prompt while a lent tab is live. It names the MCP tool first:
/// sessions without a shell (no Bash) can only use the tool, and they get it
/// when they launch with a current binding.
pub const HINT: &str = "Browser control: browser_connected_tabs tool, or supermux-browser list.";

pub async fn with_hint(state: &AppState, session: &str, text: &str) -> String {
    if text.trim_start().starts_with('/') {
        return text.to_string();
    }
    // Only this agent's own pairings: an "All my agents" tab in use by some
    // agent must not add the hint to every other agent's prompts.
    for peer in state.browser_control.for_session(session) {
        if peer.binding.session == session && current(state, &peer).await.unwrap_or(false) {
            return format!("{text}\n\n{HINT}");
        }
    }
    text.to_string()
}

/// An `origin` binding may only navigate within its exact origin. An `all`
/// binding may navigate to any http(s) website except blocked sites and the
/// Supermux server itself.
fn check_navigation(
    url: &str,
    binding: &store::Binding,
    self_hosts: &[SelfHost],
) -> Result<(), AppError> {
    if binding.all_sites() {
        return sites::allowed_url(url, self_hosts)
            .map(|_| ())
            .map_err(sites::refusal_error);
    }
    if super::payload::origin(url)? != binding.origin {
        return Err(AppError::Forbidden(
            "navigation must remain on the paired website origin".into(),
        ));
    }
    Ok(())
}

fn validate_steps(
    args: &Value,
    binding: &store::Binding,
    self_hosts: &[SelfHost],
) -> Result<(Vec<Value>, u64), AppError> {
    let bad = || {
        AppError::BadRequest(
            "browser actions require 1–32 bounded steps and a timeout of 1–30000 ms".into(),
        )
    };
    let steps = args["steps"]
        .as_array()
        .filter(|s| !s.is_empty() && s.len() <= MAX_STEPS)
        .ok_or_else(bad)?;
    let timeout = match args.get("timeout_ms") {
        Some(v) => v.as_u64().ok_or_else(bad)?,
        None => MAX_TIMEOUT,
    };
    if timeout == 0
        || timeout > MAX_TIMEOUT
        || serde_json::to_vec(steps).map_err(|_| bad())?.len() > 128 * 1024
    {
        return Err(bad());
    }
    for step in steps {
        let action = step["action"].as_str().ok_or_else(bad)?;
        if !matches!(
            action,
            "snapshot"
                | "click"
                | "type"
                | "fill"
                | "key"
                | "scroll"
                | "navigate"
                | "back"
                | "reload"
                | "wait"
                | "evaluate"
                | "screenshot"
                | "dialog"
        ) {
            return Err(bad());
        }
        if action == "navigate" {
            check_navigation(step["url"].as_str().ok_or_else(bad)?, binding, self_hosts)?;
        }
        for key in ["text", "expression", "prompt_text"] {
            if step
                .get(key)
                .is_some_and(|v| v.as_str().is_none_or(|s| s.len() > 16 * 1024))
            {
                return Err(bad());
            }
        }
    }
    Ok((steps.clone(), timeout))
}

/// Cancellation also runs when the HTTP caller drops its future.
struct Inflight {
    peer: Arc<Peer>,
    id: String,
}
impl Drop for Inflight {
    fn drop(&mut self) {
        let mut pending = self.peer.pending.lock().unwrap();
        if pending.as_ref().is_some_and(|p| p.id == self.id) {
            pending.take();
            let _ = self.peer.tx.try_send(json!({"type":"cancel","id":self.id}));
        }
    }
}
fn request_id(args: &Value) -> Result<String, AppError> {
    match args.get("request_id") {
        None => Ok(super::id("bc")),
        Some(value) => value
            .as_str()
            .filter(|id| {
                !id.is_empty()
                    && id.len() <= 100
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            })
            .map(str::to_owned)
            .ok_or_else(|| AppError::BadRequest("invalid browser request_id".into())),
    }
}

/// The caller's target and request id identify one batch, including a cancelled
/// request whose worker has not reached dispatch yet.
pub async fn cancel_actions(
    state: &AppState,
    session: &str,
    args: &Value,
) -> Result<Value, AppError> {
    let target = args["target"]
        .as_str()
        .ok_or_else(|| AppError::BadRequest("browser target is required".into()))?;
    if args.get("request_id").is_none() {
        return Err(AppError::BadRequest(
            "browser request_id is required".into(),
        ));
    }
    let id = request_id(args)?;
    let peer = state
        .browser_control
        .for_session(session)
        .into_iter()
        .find(|p| p.target == target)
        .ok_or_else(|| {
            AppError::Conflict("browser control target is no longer connected".into())
        })?;
    let lock = state.lock_for(session);
    let _guard = lock.lock().await;
    if !current(state, &peer).await? {
        return Err(AppError::Forbidden(
            "browser pairing is no longer authorized".into(),
        ));
    }
    {
        let mut cancelled = state.browser_control.cancelled.lock().unwrap();
        cancelled.retain(|_, at| at.elapsed() < Duration::from_secs(60));
        let key = (session.to_owned(), target.to_owned(), id.clone());
        if !cancelled.contains_key(&key) && cancelled.len() >= 256 {
            if !peer
                .pending
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|p| p.id == id)
            {
                return Err(AppError::Conflict(
                    "browser cancellation queue is full; stop control in the browser".into(),
                ));
            }
        } else {
            cancelled.insert(key, tokio::time::Instant::now());
        }
    }
    let cancelled = {
        let mut pending = peer.pending.lock().unwrap();
        if pending.as_ref().is_some_and(|p| p.id == id) {
            pending.take()
        } else {
            None
        }
    };
    if let Some(p) = cancelled {
        // Cancelling ends this batch only. The extension keeps the tab busy
        // until the cancelled run has settled (a later batch gets `busy`), and
        // ends control itself if the run does not settle shortly after.
        let _ = peer.tx.try_send(json!({"type":"cancel","id":id}));
        let _ = p
            .reply
            .send(interrupted(&id, p.completed, "cancelled", None));
    }
    Ok(json!({"cancelled":true,"request_id":id}))
}

pub async fn actions(state: &AppState, session: &str, args: &Value) -> Result<Value, AppError> {
    let target = args["target"]
        .as_str()
        .ok_or_else(|| AppError::BadRequest("use a target from browser_connected_tabs".into()))?;
    let find = || {
        state
            .browser_control
            .for_session(session)
            .into_iter()
            .find(|p| p.target == target)
    };
    let gone = || {
        AppError::Conflict(
            "browser control target is no longer connected; list connected tabs again".into(),
        )
    };
    let peer = match find() {
        Some(peer) => peer,
        // A tab of the owner's Chrome ("All my agents") whose control dropped
        // is picked up again; its target stays the same.
        None if super::hub::reattach(state, session, target).await? => find().ok_or_else(gone)?,
        None => return Err(gone()),
    };
    let (steps, timeout) = validate_steps(args, &peer.binding, &peer.self_hosts)?;
    let lock = state.lock_for(session);
    let guard = lock.lock().await;
    if !current(state, &peer).await? {
        if expired_now(state, &peer).await {
            state.browser_control.end(&peer, "all_sites_expired", None);
            return Err(AppError::Conflict(
                "the 24-hour \"All websites\" browser pairing expired; ask the user to pair again".into(),
            ));
        }
        return Err(AppError::Forbidden(
            "browser pairing is no longer authorized".into(),
        ));
    }
    if peer.lease_expired() {
        state.browser_control.end(&peer, "lease_expired", None);
        return Err(AppError::Conflict(
            "browser control lease expired after 1 hour without browser actions; ask the user to allow control again".into(),
        ));
    }
    let id = request_id(args)?;
    {
        let mut cancelled = state.browser_control.cancelled.lock().unwrap();
        cancelled.retain(|_, at| at.elapsed() < Duration::from_secs(60));
        if cancelled.contains_key(&(session.to_owned(), target.to_owned(), id.clone())) {
            let mut result = interrupted(&id, 0, "cancelled", None);
            result["outcome_unknown"] = json!(false);
            return Ok(result);
        }
    }
    let (reply, rx) = oneshot::channel();
    {
        let mut pending = peer.pending.lock().unwrap();
        if pending.is_some() {
            return Err(AppError::Conflict(
                "another browser batch is still running".into(),
            ));
        }
        *pending = Some(Pending {
            id: id.clone(),
            total: steps.len(),
            completed: 0,
            reply,
        });
    }
    let _inflight = Inflight {
        peer: peer.clone(),
        id: id.clone(),
    };
    // Every batch the agent sends slides the lease forward.
    peer.extend_lease(state.browser_control.lease());
    peer.tx
        .try_send(
            json!({"type":"command","id":id,"steps":steps,"timeout_ms":timeout,
            "lease_expires_at":peer.lease_expires_at()}),
        )
        .map_err(|_| AppError::Conflict("browser connection is unavailable".into()))?;
    drop(guard);
    let value = match tokio::time::timeout(Duration::from_millis(timeout + 1000), rx).await {
        Ok(Ok(value)) => value,
        _ => {
            let completed = peer
                .pending
                .lock()
                .unwrap()
                .as_ref()
                .map(|p| p.completed)
                .unwrap_or(0);
            interrupted(&id, completed, "timeout", None)
        }
    };
    if !current(state, &peer).await? {
        let (code, reason) = peer
            .end_reason()
            .unwrap_or_else(|| ("revoked_or_disconnected".into(), None));
        return Ok(interrupted(
            &id,
            value["completed"].as_u64().unwrap_or(0) as usize,
            &code,
            reason.as_deref(),
        ));
    }
    let mut value = value;
    if value.is_object() {
        value["lease_expires_at"] = json!(peer.lease_expires_at());
    }
    Ok(value)
}

#[derive(Deserialize)]
struct AuthFrame {
    #[serde(rename = "type")]
    kind: String,
    version: u32,
    token: String,
    binding_id: String,
    lease_id: String,
    origin: String,
    url: String,
    #[serde(default)]
    title: String,
    /// The extension's key for this tab (0.5.1+): several tabs of one
    /// binding, each its own activation. Absent: one activation per binding.
    #[serde(default)]
    tab: Option<String>,
    /// The target of the controlled tab that opened this one (a popup).
    #[serde(default)]
    opener: Option<String>,
}
fn valid_tab_key(tab: &str) -> bool {
    !tab.is_empty()
        && tab.len() <= 64
        && tab
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
pub fn router_for(state: AppState) -> Router {
    Router::new()
        .route("/api/browser/control/ws", get(upgrade))
        .route("/api/browser/control/hub", get(super::hub::upgrade))
        .with_state(state)
}
async fn upgrade(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let allowed = headers
        .get(header::ORIGIN)
        .is_some_and(super::extension_origin_allowed);
    // The Host the extension used to reach this server is one of the server's
    // own addresses, so the agent can never drive the dashboard through it.
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    ws.max_message_size(MAX_FRAME)
        .max_frame_size(MAX_FRAME)
        .on_upgrade(move |socket| serve(socket, state, allowed, host))
}
async fn serve(mut socket: WebSocket, state: AppState, allowed: bool, host: Option<String>) {
    if !allowed {
        let _ = socket.close().await;
        return;
    }
    let auth = match tokio::time::timeout(Duration::from_secs(5), socket.recv()).await {
        Ok(Some(Ok(Message::Text(t)))) if t.len() <= 16 * 1024 => {
            serde_json::from_str::<AuthFrame>(&t).ok()
        }
        _ => None,
    };
    let Some(auth) = auth else {
        let _ = socket.close().await;
        return;
    };
    if auth.kind != "auth"
        || auth.version != 1
        || auth.token.len() < 32
        || auth.token.len() > 128
        || auth.lease_id.is_empty()
        || auth.lease_id.len() > 128
        || auth.title.len() > 1000
        || auth.url.len() > 8192
        || auth.tab.as_deref().is_some_and(|t| !valid_tab_key(t))
        || auth.opener.as_deref().is_some_and(|o| o.is_empty() || o.len() > 128)
    {
        let _ = socket.close().await;
        return;
    }
    let binding = store::binding_for_token(&state.pool, &super::hash(&auth.token))
        .await
        .ok()
        .flatten();
    let Some(binding) = binding else {
        let _ = socket.close().await;
        return;
    };
    let self_hosts = sites::server_hosts(&state.config, &state.human_auth_cfg(), host.as_deref());
    let start_allowed = if binding.all_sites() {
        sites::allowed_url(&auth.url, &self_hosts).is_ok()
    } else {
        super::payload::origin(&auth.url).ok().as_deref() == Some(&binding.origin)
    };
    if binding.id != auth.binding_id
        || binding.origin != auth.origin
        || !start_allowed
        || !super::binding_is_current(&state, &binding)
            .await
            .unwrap_or(false)
    {
        let _ = socket.close().await;
        return;
    }
    let (tx, mut outgoing) = mpsc::channel(8);
    let key: PeerKey = (binding.id.clone(), auth.tab.clone());
    // Only extensions that send a tab key (0.5.1+) reconnect; older ones keep
    // today's behaviour exactly (a new activation replaces the old one).
    let resumed = key
        .1
        .is_some()
        .then(|| state.browser_control.resume(&key, &auth.lease_id))
        .flatten();
    let opener = auth
        .opener
        .filter(|o| state.browser_control.live_target(&binding.id, o));
    let mut peer = Peer::new(
        binding,
        auth.lease_id,
        auth.url,
        auth.title,
        tx,
        state.browser_control.lease(),
        self_hosts,
    );
    peer.tab = auth.tab;
    peer.opener = opener;
    if peer.binding.all_agents() {
        if let Some(tab) = &peer.tab {
            peer.target = stable_target(&peer.binding.id, tab);
        }
    }
    // The new origin (if the tab moved while disconnected) is audited below.
    let arrived = peer.current_origin.lock().unwrap().clone();
    if let Some(r) = &resumed {
        peer.target = r.target.clone();
        *peer.lease_until.get_mut().unwrap() = r.lease_until;
        *peer.current_origin.get_mut().unwrap() = r.current_origin.clone();
        peer.opener = peer.opener.take().or_else(|| r.opener.clone());
    }
    let peer = Arc::new(peer);
    if !state.browser_control.register(peer.clone()) {
        let _ = socket
            .send(Message::Text(
                json!({"type":"stop","reason":"too_many_tabs"}).to_string().into(),
            ))
            .await;
        let _ = socket.close().await;
        return;
    }
    if resumed.is_some() && peer.binding.all_sites() {
        if let Err((code, detail, _)) = observe_navigation(&state, &peer, Some(&arrived)).await {
            let _ = socket
                .send(Message::Text(
                    json!({"type":"stop","reason":code}).to_string().into(),
                ))
                .await;
            state.browser_control.end(&peer, &code, detail.as_deref());
            let _ = socket.close().await;
            return;
        }
    }
    let mut ready = json!({"type":"ready","lease_id":peer.lease_id,"connection_id":peer.target,
        "lease_expires_at":peer.lease_expires_at(),"scope":peer.binding.scope,
        "resumed":resumed.is_some()});
    if let Some(tab) = &peer.tab {
        ready["tab"] = json!(tab);
    }
    if peer.binding.all_agents() {
        // "All my agents": no expiry; the extension checks for this flag.
        ready["agents"] = json!(true);
    }
    if peer.binding.all_sites() {
        ready["expires_at"] = json!(peer.binding.expires_at.map(|s| s * 1000));
        ready["blocked_sites"] = json!(sites::BLOCKED_SITES);
        ready["blocked_hosts"] =
            json!(peer.self_hosts.iter().map(SelfHost::wire).collect::<Vec<_>>());
    }
    if socket
        .send(Message::Text(ready.to_string().into()))
        .await
        .is_err()
    {
        state
            .browser_control
            .end(&peer, "disconnected", Some("ready frame not delivered"));
        return;
    }
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    let mut last_seen = tokio::time::Instant::now();
    let mut last_ping = last_seen;
    let mut failing_since = None;
    // (code, detail, whether the extension still needs a stop frame)
    let (code, detail, notify): (String, Option<String>, bool) = loop {
        tokio::select! {
            value = outgoing.recv() => {
                let Some(value) = value else { break ("disconnected".into(), None, false) };
                if socket.send(Message::Text(value.to_string().into())).await.is_err() {
                    break ("disconnected".into(), Some("could not send to the browser".into()), false);
                }
                if value["type"] == "stop" {
                    break (value["reason"].as_str().unwrap_or("stopped").into(), None, false);
                }
            }
            message = socket.recv() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        last_seen = tokio::time::Instant::now();
                        let Ok(value) = serde_json::from_str::<Value>(&text) else {
                            break ("invalid_frame".into(), None, true);
                        };
                        if let Err(end) = authorized(&state, &peer, &mut failing_since).await { break end }
                        if value["type"] == "ping" {
                            if socket.send(Message::Text(json!({"type":"pong"}).to_string().into())).await.is_err() {
                                break ("disconnected".into(), Some("could not send to the browser".into()), false);
                            }
                            continue
                        }
                        if value["type"] == "pong" { continue }
                        if value["type"] == "stop" {
                            // The extension says why (Stop button, tab left the site, ...).
                            let reason = value["reason"].as_str().map(clean_reason);
                            let code = match value["code"].as_str() {
                                Some(c @ ("blocked_site" | "all_sites_expired")) => c,
                                _ => "stopped_in_browser",
                            };
                            break (code.into(), reason, false);
                        }
                        if value["type"] == "navigated" {
                            match observe_navigation(&state, &peer, value["origin"].as_str()).await {
                                Ok(()) => {
                                    // The page URL (0.5.1+) for the agent's tab list.
                                    if let Some(url) = value["url"].as_str().filter(|u| u.len() <= 8192) {
                                        if super::payload::origin(url).ok().as_deref() == value["origin"].as_str() {
                                            *peer.url.lock().unwrap() = url.to_owned();
                                        }
                                    }
                                    continue
                                }
                                Err(end) => break end,
                            }
                        }
                        if let Some(origin) = reply_origin(&peer, &value) {
                            if let Err(end) = observe_navigation(&state, &peer, Some(&origin)).await {
                                break end;
                            }
                        }
                        if !accept_reply(&peer,&value) { break ("invalid_frame".into(), Some("malformed batch reply".into()), true) }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if socket.send(Message::Pong(data)).await.is_err() {
                            break ("disconnected".into(), Some("could not send to the browser".into()), false);
                        }
                    }
                    Some(Ok(Message::Pong(_))) => { last_seen = tokio::time::Instant::now(); }
                    Some(Ok(Message::Close(_))) | None => break ("disconnected".into(), Some("browser closed the connection".into()), false),
                    Some(Err(e)) => break ("disconnected".into(), Some(format!("connection error: {e}")), false),
                    Some(Ok(_)) => break ("invalid_frame".into(), Some("unexpected binary frame".into()), true),
                }
            }
            _ = tick.tick() => {
                if last_seen.elapsed() > Duration::from_secs(60) {
                    // No stop frame: the extension reconnects to the same target.
                    break ("disconnected".into(), Some("no heartbeat from the browser for 60 s".into()), false);
                }
                if peer.lease_expired() { break ("lease_expired".into(), None, true) }
                if let Err(end) = authorized(&state, &peer, &mut failing_since).await { break end }
                if last_ping.elapsed() >= Duration::from_secs(20) {
                    if socket.send(Message::Text(json!({"type":"ping"}).to_string().into())).await.is_err() {
                        break ("disconnected".into(), Some("could not send to the browser".into()), false);
                    }
                    last_ping = tokio::time::Instant::now();
                }
            }
        }
    };
    tracing::info!(binding=%peer.binding.id, target=%peer.target, code=%code,
        reason=detail.as_deref().unwrap_or(""), "browser control ended");
    if notify {
        let _ = socket
            .send(Message::Text(
                json!({"type":"stop","reason":code}).to_string().into(),
            ))
            .await;
    }
    state.browser_control.end(&peer, &code, detail.as_deref());
    let _ = socket.close().await;
}

/// Re-checks pairing, agent and company access. A failing check (not a
/// negative answer) is logged and retried while it lasts under
/// [`CHECK_RETRY_WINDOW`]; batches keep requiring their own successful check.
async fn authorized(
    state: &AppState,
    peer: &Peer,
    failing_since: &mut Option<tokio::time::Instant>,
) -> Result<(), (String, Option<String>, bool)> {
    match current(state, peer).await {
        Ok(true) => {
            *failing_since = None;
            Ok(())
        }
        Ok(false) if expired_now(state, peer).await => {
            Err(("all_sites_expired".into(), None, true))
        }
        Ok(false) => Err(("revoked".into(), None, true)),
        Err(e) => {
            let since = *failing_since.get_or_insert_with(tokio::time::Instant::now);
            tracing::warn!(binding=%peer.binding.id, target=%peer.target, error=%e,
                "browser control authorization check failed; retrying");
            if since.elapsed() > CHECK_RETRY_WINDOW {
                Err((
                    "authorization_unverifiable".into(),
                    Some(clean_reason(&e.to_string())),
                    true,
                ))
            } else {
                Ok(())
            }
        }
    }
}

fn all_sites_expired(binding: &store::Binding) -> bool {
    binding.all_sites() && binding.expires_at.is_none_or(|at| at <= super::now())
}
/// Did this activation's binding end by its hard 24 h expiry (read fresh)?
async fn expired_now(state: &AppState, peer: &Peer) -> bool {
    peer.binding.all_sites()
        && store::binding(&state.pool, &peer.binding.id)
            .await
            .ok()
            .flatten()
            .is_some_and(|b| b.revoked_at.is_none() && all_sites_expired(&b))
}

/// The origin a batch result for the pending batch claims, for an `all`
/// binding (an `origin` binding's result must equal its origin exactly).
fn reply_origin(peer: &Peer, value: &Value) -> Option<String> {
    if !peer.binding.all_sites() || value["type"] != "result" {
        return None;
    }
    let pending = peer.pending.lock().unwrap();
    if pending.as_ref().map(|p| p.id.as_str()) != value["id"].as_str() {
        return None;
    }
    Some(value["origin"].as_str().unwrap_or_default().to_owned())
}

/// Under an `all` binding the extension reports every top-level origin
/// change. A blocked (or unparseable) origin ends control with
/// `blocked_site`; any other change is written to the audit log.
async fn observe_navigation(
    state: &AppState,
    peer: &Peer,
    origin: Option<&str>,
) -> Result<(), (String, Option<String>, bool)> {
    if !peer.binding.all_sites() {
        return Err((
            "invalid_frame".into(),
            Some("navigation report for a single-website pairing".into()),
            true,
        ));
    }
    let to = match origin.map(|o| sites::allowed_url(o, &peer.self_hosts)) {
        Some(Ok(to)) => to,
        Some(Err(sites::Refusal::Blocked)) => {
            return Err((
                "blocked_site".into(),
                Some("the tab reached a blocked website".into()),
                true,
            ))
        }
        _ => return Err(("invalid_frame".into(), Some("invalid navigation origin".into()), true)),
    };
    let from = std::mem::replace(&mut *peer.current_origin.lock().unwrap(), to.clone());
    if from != to {
        if let Err(e) = crate::db::audit::log(
            &state.pool,
            "browser_control",
            "browser_control.navigate",
            &peer.binding.session,
            json!({"binding":peer.binding.id,"target":peer.target,"from":from,"to":to,
                "at":super::now()}),
        )
        .await
        {
            // An unaudited cross-origin navigation must not continue.
            return Err((
                "audit_unavailable".into(),
                Some(clean_reason(&e.to_string())),
                true,
            ));
        }
    }
    Ok(())
}

fn accept_reply(peer: &Peer, value: &Value) -> bool {
    let mut slot = peer.pending.lock().unwrap();
    let Some(pending) = slot.as_mut() else {
        return true;
    };
    if value["id"].as_str() != Some(&pending.id) {
        return true;
    }
    let Some(completed) = value["completed"]
        .as_u64()
        .filter(|n| *n <= pending.total as u64 && *n >= pending.completed as u64)
    else {
        return false;
    };
    if value["type"] == "progress" {
        pending.completed = completed as usize;
        return true;
    }
    let origin_ok = if peer.binding.all_sites() {
        // Checked (blocklist + audit) by observe_navigation before this.
        value["origin"].as_str() == Some(peer.current_origin.lock().unwrap().as_str())
    } else {
        value["origin"].as_str() == Some(&peer.binding.origin)
    };
    if value["type"] != "result"
        || !origin_ok
        || !value["ok"].is_boolean()
        || !value["results"].is_array()
        || value["results"]
            .as_array()
            .is_some_and(|r| r.len() > pending.total)
        || (value["ok"] == true && completed != pending.total as u64)
        || !valid_results(&value["results"], &peer.binding.origin)
    {
        return false;
    }
    let pending = slot.take().unwrap();
    let _ = pending.reply.send(value.clone());
    true
}

fn valid_results(value: &Value, _origin: &str) -> bool {
    // The authenticated result envelope supplies the controlled tab's origin.
    // Evaluated data and child frames can legitimately name other origins.
    value.is_array() && valid_images(value)
}
fn valid_images(value: &Value) -> bool {
    use base64::Engine;
    match value {
        Value::Array(items) => items.iter().all(valid_images),
        Value::Object(object) => {
            if let Some(data) = object.get("data_base64") {
                let Some(data) = data.as_str().filter(|s| s.len() <= 6 * 1024 * 1024) else {
                    return false;
                };
                if object.get("mime").and_then(Value::as_str) != Some("image/png") {
                    return false;
                }
                let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
                    return false;
                };
                if bytes.len() > 4 * 1024 * 1024 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                    return false;
                }
            }
            object.values().all(valid_images)
        }
        _ => true,
    }
}

#[cfg(test)]
pub(crate) async fn connect_test(state: &AppState, binding_id: &str) -> String {
    let binding = store::binding(&state.pool, binding_id)
        .await
        .unwrap()
        .unwrap();
    let (tx, _) = mpsc::channel(8);
    let url = binding.origin.clone();
    let peer = Arc::new(Peer::new(
        binding,
        "fixture-lease".into(),
        url,
        "Fixture".into(),
        tx,
        state.browser_control.lease(),
        Vec::new(),
    ));
    let target = peer.target.clone();
    assert!(state.browser_control.register(peer));
    target
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as ClientMessage};
    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    const EXTENSION: &str = "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    struct Harness {
        state: AppState,
        address: std::net::SocketAddr,
        task: tokio::task::JoinHandle<()>,
        dir: std::path::PathBuf,
    }
    impl Drop for Harness {
        fn drop(&mut self) {
            self.task.abort();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    async fn harness() -> Harness {
        let (state, app, dir) = super::super::tests::setup().await;
        crate::db::sessions::ensure_runtime(&state.pool, "agent", "hook-agent")
            .await
            .unwrap();
        crate::db::sessions::insert_minimal(&state.pool, "other", "/tmp", "codex")
            .await
            .unwrap();
        crate::db::sessions::ensure_runtime(&state.pool, "other", "hook-other")
            .await
            .unwrap();
        sqlx::query("INSERT INTO browser_feedback_bindings(id,origin,session,token_hash,created_at) VALUES('bb_control','https://example.test','agent',?,1)")
            .bind(super::super::hash(TOKEN)).execute(&state.pool).await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Harness {
            state,
            address,
            task,
            dir,
        }
    }
    async fn socket(h: &Harness, origin: &str) -> Client {
        let mut request = format!("ws://{}/api/browser/control/ws", h.address)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("origin", origin.parse().unwrap());
        tokio_tungstenite::connect_async(request).await.unwrap().0
    }
    async fn send(socket: &mut Client, value: Value) {
        socket
            .send(ClientMessage::Text(value.to_string().into()))
            .await
            .unwrap();
    }
    async fn next(socket: &mut Client) -> Value {
        loop {
            match tokio::time::timeout(Duration::from_secs(3), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
            {
                ClientMessage::Text(text) => {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    if value["type"] == "ping" {
                        send(socket, json!({"type":"pong"})).await;
                        continue;
                    }
                    return value;
                }
                ClientMessage::Ping(data) => socket.send(ClientMessage::Pong(data)).await.unwrap(),
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    }
    fn auth(token: &str) -> Value {
        json!({"type":"auth","version":1,"token":token,"binding_id":"bb_control","lease_id":"lease-a",
            "origin":"https://example.test","url":"https://example.test/page","title":"Fixture"})
    }
    async fn connected(h: &Harness) -> (Client, String) {
        let mut socket = socket(h, EXTENSION).await;
        send(&mut socket, auth(TOKEN)).await;
        let ready = next(&mut socket).await;
        assert_eq!(ready["type"], "ready");
        (socket, ready["connection_id"].as_str().unwrap().into())
    }
    async fn hook(
        h: &Harness,
        session: &str,
        token: &str,
        tool: &str,
        args: Value,
    ) -> (u16, Value) {
        let response = reqwest::Client::new()
            .post(format!("http://{}/api/hook/browser/tool", h.address))
            .header("X-Supermux-Hook-Token", token)
            .json(&json!({"session":session,"tool":tool,"args":args}))
            .send()
            .await
            .unwrap();
        (response.status().as_u16(), response.json().await.unwrap())
    }

    const AGENTS_TOKEN: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    async fn hub_socket(h: &Harness) -> Client {
        let mut request = format!("ws://{}/api/browser/control/hub", h.address)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("origin", EXTENSION.parse().unwrap());
        tokio_tungstenite::connect_async(request).await.unwrap().0
    }
    /// The extension side of a hub-started tab: its own control connection.
    async fn agents_tab(h: &Harness, tab: i64) -> Client {
        let mut socket = socket(h, EXTENSION).await;
        send(&mut socket, json!({"type":"auth","version":1,"token":AGENTS_TOKEN,"binding_id":"bb_agents",
            "lease_id":format!("lease-{tab}"),"origin":"https://server.test","url":"https://example.test/page",
            "title":"Page","tab":super::super::hub::tab_key(tab)})).await;
        let ready = next(&mut socket).await;
        assert_eq!(ready["type"], "ready", "{ready}");
        assert_eq!(ready["agents"], true);
        socket
    }

    #[tokio::test]
    async fn all_my_agents_lets_any_agent_pick_up_a_tab_and_heals_a_dropped_one() {
        let h = harness().await;
        // Off: a clear error, no hub needed.
        let (status, body) = hook(&h, "other", "hook-other", "tab", json!({"match":"example.test"})).await;
        assert_eq!(status, 409, "{body}");
        assert!(body["error"].as_str().unwrap().contains("not turned on"), "{body}");

        // The owner (bearer) pairs "All my agents" once, from the chat of `agent`.
        sqlx::query("INSERT INTO browser_feedback_bindings(id,origin,session,token_hash,created_at,scope,agents) VALUES('bb_agents','https://server.test','agent',?,?,'all','all')")
            .bind(super::super::hash(AGENTS_TOKEN)).bind(super::super::now()).execute(&h.state.pool).await.unwrap();

        // Chrome is not connected yet: the agent is told, and the owner notified once.
        let (status, body) = hook(&h, "other", "hook-other", "tab", json!({"match":"example.test"})).await;
        assert_eq!(status, 409, "{body}");
        assert!(body["error"].as_str().unwrap().contains("not connected"), "{body}");

        // The extension connects its hub and reports two tabs, one of them blocked.
        let mut hub = hub_socket(&h).await;
        send(&mut hub, json!({"type":"hub","version":1,"token":AGENTS_TOKEN,"binding_id":"bb_agents"})).await;
        let ready = next(&mut hub).await;
        assert_eq!(ready["type"], "ready", "{ready}");
        assert!(ready["blocked_sites"].as_array().is_some_and(|b| !b.is_empty()));
        send(&mut hub, json!({"type":"tabs","tabs":[
            {"tab":5,"url":"https://example.test/page","title":"Page","active":true},
            {"tab":6,"url":"https://accounts.google.com/","title":"Sign in"}]})).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Another agent (not the one that paired) sees the tab, not the blocked one.
        let (status, list) = hook(&h, "other", "hook-other", "extension_list", json!({})).await;
        assert_eq!(status, 200, "{list}");
        let tabs = list["result"]["tabs"].as_array().unwrap();
        assert_eq!(tabs.len(), 1, "{list}");
        assert_eq!(tabs[0]["tab_id"], 5);
        assert_eq!(list["result"]["browsers"][0]["connected"], true);

        // It asks for the tab by host; the hub is asked to attach; the tab's own
        // control connection registers; the agent gets the stable target.
        let state = h.state.clone();
        let asked = tokio::spawn(async move {
            super::super::hub::tab(&state, "other", &json!({"match":"example.test"})).await
        });
        let attach = next(&mut hub).await;
        assert_eq!(attach["type"], "attach");
        assert_eq!(attach["tab"], 5);
        let mut tab = agents_tab(&h, 5).await;
        send(&mut hub, json!({"type":"reply","id":attach["id"],"ok":true,"tab":5,"tab_key":"ct-5"})).await;
        let picked = asked.await.unwrap().unwrap();
        let target = picked["target"].as_str().unwrap().to_owned();
        assert_eq!(target, stable_target("bb_agents", "ct-5"));

        // A blocked tab is refused by id.
        let (status, body) = hook(&h, "other", "hook-other", "tab", json!({"tab_id":6})).await;
        assert_ne!(status, 200, "{body}");

        // Any agent can act on it; the batch reaches the tab.
        let address = h.address;
        let batch = tokio::spawn(async move {
            reqwest::Client::new()
                .post(format!("http://{address}/api/hook/browser/tool"))
                .header("X-Supermux-Hook-Token", "hook-other")
                .json(&json!({"session":"other","tool":"actions","args":{"target":target,"steps":[{"action":"snapshot"}]}}))
                .send().await.unwrap().json::<Value>().await.unwrap()
        });
        let command = next(&mut tab).await;
        assert_eq!(command["type"], "command");
        send(&mut tab, json!({"type":"result","id":command["id"],"origin":"https://example.test","ok":true,"completed":1,"results":[{"url":"https://example.test/page"}]})).await;
        let done = batch.await.unwrap();
        assert_eq!(done["result"]["ok"], true, "{done}");

        // Chrome drops control of the tab (e.g. a discarded tab): the next batch
        // on the same target picks the tab up again by itself.
        send(&mut tab, json!({"type":"stop","reason":"Chrome stopped browser control (target_closed)"})).await;
        drop(tab);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let target = stable_target("bb_agents", "ct-5");
        let batch = tokio::spawn(async move {
            reqwest::Client::new()
                .post(format!("http://{address}/api/hook/browser/tool"))
                .header("X-Supermux-Hook-Token", "hook-agent")
                .json(&json!({"session":"agent","tool":"actions","args":{"target":target,"steps":[{"action":"snapshot"}]}}))
                .send().await.unwrap().json::<Value>().await.unwrap()
        });
        let attach = next(&mut hub).await;
        assert_eq!(attach["type"], "attach", "{attach}");
        let mut tab = agents_tab(&h, 5).await;
        send(&mut hub, json!({"type":"reply","id":attach["id"],"ok":true,"tab":5,"tab_key":"ct-5"})).await;
        let command = next(&mut tab).await;
        assert_eq!(command["type"], "command");
        send(&mut tab, json!({"type":"result","id":command["id"],"origin":"https://example.test","ok":true,"completed":1,"results":[{}]})).await;
        assert_eq!(batch.await.unwrap()["result"]["ok"], true);

        // Opening a new tab goes through the hub too.
        let state = h.state.clone();
        let opened = tokio::spawn(async move {
            super::super::hub::tab(&state, "other", &json!({"url":"https://example.test/new"})).await
        });
        let open = next(&mut hub).await;
        assert_eq!(open["type"], "open");
        assert_eq!(open["url"], "https://example.test/new");
        let _tab9 = agents_tab(&h, 9).await;
        send(&mut hub, json!({"type":"reply","id":open["id"],"ok":true,"tab":9,"tab_key":"ct-9"})).await;
        assert_eq!(opened.await.unwrap().unwrap()["target"], stable_target("bb_agents", "ct-9"));

        // Chrome goes away: a clear error naming the outage.
        drop(hub);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let (status, body) = hook(&h, "other", "hook-other", "tab", json!({"match":"example.test"})).await;
        assert_eq!(status, 409, "{body}");
        assert!(body["error"].as_str().unwrap().contains("offline since"), "{body}");

        // Revoked: no more hub.
        sqlx::query("UPDATE browser_feedback_bindings SET revoked_at=1 WHERE id='bb_agents'").execute(&h.state.pool).await.unwrap();
        let mut hub = hub_socket(&h).await;
        send(&mut hub, json!({"type":"hub","version":1,"token":AGENTS_TOKEN,"binding_id":"bb_agents"})).await;
        assert_eq!(next(&mut hub).await["reason"], "revoked");
    }

    #[tokio::test]
    async fn control_socket_requires_extension_origin_and_first_frame_binding_auth() {
        let h = harness().await;
        for (origin, frame) in [
            ("https://example.test", auth(TOKEN)),
            (EXTENSION, auth("wrong")),
            (
                EXTENSION,
                json!({"type":"command","steps":[{"action":"snapshot"}]}),
            ),
        ] {
            let mut socket = socket(&h, origin).await;
            // A rejected Origin can close before the client sends anything.
            let _ = socket
                .send(ClientMessage::Text(frame.to_string().into()))
                .await;
            let reply = tokio::time::timeout(Duration::from_secs(3), socket.next())
                .await
                .unwrap();
            assert!(!matches!(reply, Some(Ok(ClientMessage::Text(_)))));
            assert!(!h.state.browser_control.connected("bb_control"));
        }
        let (_socket, target) = connected(&h).await;
        assert!(target.starts_with("bct_"));
        let (mut socket, _) = connected(&h).await;
        send(&mut socket, json!({"type":"ping"})).await;
        assert_eq!(next(&mut socket).await["type"], "pong");
    }

    #[tokio::test]
    async fn connected_tabs_and_batches_use_hook_scope_without_headless_grants() {
        let h = harness().await;
        let (mut socket, target) = connected(&h).await;
        assert_eq!(
            hook(&h, "other", "hook-agent", "extension_list", json!({}))
                .await
                .0,
            401
        );
        let (status, list) = hook(&h, "other", "hook-other", "extension_list", json!({})).await;
        assert_eq!(status, 200);
        assert_eq!(list["result"]["targets"].as_array().unwrap().len(), 0);
        assert_eq!(
            hook(
                &h,
                "other",
                "hook-other",
                "actions",
                json!({"target":target,"steps":[{"action":"snapshot"}]})
            )
            .await
            .0,
            409
        );
        let (status, list) = hook(&h, "agent", "hook-agent", "extension_list", json!({})).await;
        assert_eq!(status, 200);
        assert_eq!(list["result"]["targets"][0]["target"], target);
        let state = h.state.clone();
        let target2 = target.clone();
        let task = tokio::spawn(async move {
            actions(&state,"agent",&json!({"target":target2,"steps":[{"action":"click","ref":"p1-f0-e1"},{"action":"snapshot"}]})).await.unwrap()
        });
        let command = next(&mut socket).await;
        assert_eq!(command["type"], "command");
        assert_eq!(command["steps"].as_array().unwrap().len(), 2);
        assert!(matches!(
            actions(
                &h.state,
                "agent",
                &json!({"target":target,"steps":[{"action":"snapshot"}]})
            )
            .await,
            Err(AppError::Conflict(_))
        ));
        send(
            &mut socket,
            json!({"type":"progress","id":command["id"],"completed":1}),
        )
        .await;
        send(&mut socket,json!({"type":"result","id":command["id"],"origin":"https://example.test","ok":true,"completed":2,"results":[{}, {"url":"https://example.test/page","nodes":[{"ref":"p2-f0-e1","role":"button","name":"Save"}],"frames":[{"id":"f1","url":"https://embedded.test/widget","frames":[{"id":"f2","url":"https://nested.test/"}]}]}]})).await;
        let result = task.await.unwrap();
        assert_eq!(result["completed"], 2);
        assert_eq!(result["ok"], true);
    }

    #[tokio::test]
    async fn disconnect_preserves_partial_count_and_old_activation_cannot_control_replacement() {
        let h = harness().await;
        let (mut socket, target) = connected(&h).await;
        let state = h.state.clone();
        let old = target.clone();
        let task = tokio::spawn(async move {
            actions(
                &state,
                "agent",
                &json!({"target":old,"steps":[{"action":"click"},{"action":"snapshot"}]}),
            )
            .await
            .unwrap()
        });
        let command = next(&mut socket).await;
        send(
            &mut socket,
            json!({"type":"progress","id":command["id"],"completed":1}),
        )
        .await;
        socket.close(None).await.unwrap();
        let result = task.await.unwrap();
        assert_eq!(result["outcome_unknown"], true);
        assert_eq!(result["completed"], 1);
        let (_replacement, new_target) = connected(&h).await;
        assert_ne!(target, new_target);
        assert!(matches!(
            actions(
                &h.state,
                "agent",
                &json!({"target":target,"steps":[{"action":"snapshot"}]})
            )
            .await,
            Err(AppError::Conflict(_))
        ));
        assert_eq!(
            list(&h.state, "agent").await.unwrap()["targets"][0]["target"],
            new_target
        );
    }

    #[tokio::test]
    async fn revoked_pairing_cancels_pending_command_and_leaks_no_response_content() {
        let h = harness().await;
        let (mut socket, target) = connected(&h).await;
        let state = h.state.clone();
        let task = tokio::spawn(async move {
            actions(
                &state,
                "agent",
                &json!({"target":target,"steps":[{"action":"snapshot"}]}),
            )
            .await
            .unwrap()
        });
        let _command = next(&mut socket).await;
        sqlx::query("UPDATE browser_feedback_bindings SET revoked_at=1 WHERE id='bb_control'")
            .execute(&h.state.pool)
            .await
            .unwrap();
        h.state.browser_control.revoke("bb_control");
        let result = task.await.unwrap();
        assert_eq!(result["outcome_unknown"], true);
        assert_eq!(result["results"], json!([]));
        assert_eq!(list(&h.state, "agent").await.unwrap()["targets"], json!([]));
    }

    #[tokio::test]
    async fn timeout_cancels_once_without_replaying_batch() {
        let h = harness().await;
        let (mut socket, target) = connected(&h).await;
        let state = h.state.clone();
        let task = tokio::spawn(async move {
            actions(
                &state,
                "agent",
                &json!({"target":target,"timeout_ms":1,"steps":[{"action":"snapshot"}]}),
            )
            .await
            .unwrap()
        });
        let command = next(&mut socket).await;
        let result = task.await.unwrap();
        assert_eq!(result["outcome_unknown"], true);
        let cancel = next(&mut socket).await;
        assert_eq!(cancel["type"], "cancel");
        assert_eq!(cancel["id"], command["id"]);
    }

    #[tokio::test]
    async fn dropping_caller_cancels_batch_and_replacement_cleanup_keeps_new_target() {
        let h = harness().await;
        let (mut old_socket, old_target) = connected(&h).await;
        let state = h.state.clone();
        let task = tokio::spawn(async move {
            actions(
                &state,
                "agent",
                &json!({"target":old_target,"steps":[{"action":"snapshot"}]}),
            )
            .await
        });
        let command = next(&mut old_socket).await;
        task.abort();
        let _ = task.await;
        assert_eq!(
            next(&mut old_socket).await,
            json!({"type":"cancel","id":command["id"]})
        );
        let (_new_socket, new_target) = connected(&h).await;
        assert_eq!(next(&mut old_socket).await["reason"], "replaced");
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            list(&h.state, "agent").await.unwrap()["targets"][0]["target"],
            new_target
        );
    }

    #[tokio::test]
    async fn reassignment_blocks_inflight_result_and_hides_connected_target() {
        let h = harness().await;
        let (mut socket, target) = connected(&h).await;
        let state = h.state.clone();
        let task = tokio::spawn(async move {
            actions(
                &state,
                "agent",
                &json!({"target":target,"steps":[{"action":"snapshot"}]}),
            )
            .await
            .unwrap()
        });
        let command = next(&mut socket).await;
        let company =
            crate::db::companies::create(&h.state.pool, "other-company", "Other company", "/tmp")
                .await
                .unwrap();
        sqlx::query("UPDATE sessions SET company_id=? WHERE name='agent'")
            .bind(company.id)
            .execute(&h.state.pool)
            .await
            .unwrap();
        send(&mut socket,json!({"type":"result","id":command["id"],"origin":"https://example.test","ok":true,"completed":1,"results":[{"text":"must not escape"}]})).await;
        let result = task.await.unwrap();
        assert_eq!(result["outcome_unknown"], true);
        assert_eq!(result["results"], json!([]));
        assert_eq!(list(&h.state, "agent").await.unwrap()["targets"], json!([]));
    }

    #[tokio::test]
    async fn actual_control_mcp_relays_batch_and_emits_image_without_base64_text() {
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let h = harness().await;
        let (mut socket, target) = connected(&h).await;
        let script = h.dir.join("control-mcp.py");
        tokio::fs::write(&script, crate::connectors::browser::mcp::SERVER_PY)
            .await
            .unwrap();
        let mut child = tokio::process::Command::new("python3")
            .arg(script)
            .arg("--control-only")
            .env("SUPERMUX_URL", format!("http://{}", h.address))
            .env("SUPERMUX_SESSION", "agent")
            .env("SUPERMUX_HOOK_TOKEN", "hook-agent")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        stdin
            .write_all(
                (json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}).to_string() + "\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let line = tokio::time::timeout(Duration::from_secs(3), stdout.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let list: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 4);
        assert_eq!(list["result"]["tools"][1]["name"], "browser_tab");
        assert_eq!(list["result"]["tools"][2]["name"], "browser_field_to_file");
        assert_eq!(list["result"]["tools"][3]["name"], "browser_actions");
        stdin.write_all((json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"browser_actions","arguments":{"target":target,"steps":[{"action":"snapshot"},{"action":"screenshot"}]}}}).to_string()+"\n").as_bytes()).await.unwrap();
        let command = next(&mut socket).await;
        let image = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScLbtAAAAABJRU5ErkJggg==";
        send(&mut socket,json!({"type":"result","id":command["id"],"origin":"https://example.test","ok":true,"completed":2,"results":[{"url":"https://example.test/page","nodes":[{"ref":"p1-f0-e1","name":"Save"}]},{"mime":"image/png","data_base64":image,"width":1,"height":1}]})).await;
        let line = tokio::time::timeout(Duration::from_secs(3), stdout.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_ne!(reply["result"]["isError"].as_bool(), Some(true));
        let body: Value =
            serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["completed"], 2);
        assert!(reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("p1-f0-e1"));
        assert!(!reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(image));
        assert_eq!(reply["result"]["content"][1]["type"], "image");
        assert_eq!(reply["result"]["content"][1]["data"], image);
        child.kill().await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_before_dispatch_sends_nothing_and_other_ids_remain_independent() {
        let h = harness().await;
        let (mut socket, target) = connected(&h).await;
        assert_eq!(
            hook(
                &h,
                "other",
                "hook-other",
                "cancel_actions",
                json!({"target":target,"request_id":"call_a"})
            )
            .await
            .0,
            409
        );
        assert_eq!(
            hook(
                &h,
                "agent",
                "hook-agent",
                "cancel_actions",
                json!({"target":target,"request_id":"call_a"})
            )
            .await
            .0,
            200
        );
        let result = actions(
            &h.state,
            "agent",
            &json!({"target":target,"request_id":"call_a","steps":[{"action":"click"}]}),
        )
        .await
        .unwrap();
        assert_eq!(result["completed"], 0);
        assert_eq!(result["outcome_unknown"], false);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), socket.next())
                .await
                .is_err()
        );
        let state = h.state.clone();
        let target2 = target.clone();
        let task = tokio::spawn(async move {
            actions(&state,"agent",&json!({"target":target2,"request_id":"call_b","steps":[{"action":"evaluate","expression":"({url:'https://linked.test/'})"}]})).await.unwrap()
        });
        let command = next(&mut socket).await;
        assert_eq!(command["id"], "call_b");
        cancel_actions(
            &h.state,
            "agent",
            &json!({"target":target,"request_id":"call_a"}),
        )
        .await
        .unwrap();
        send(&mut socket,json!({"type":"result","id":command["id"],"origin":"https://example.test","ok":true,"completed":1,"results":[{"url":"https://linked.test/"}]})).await;
        assert_eq!(task.await.unwrap()["ok"], true);
        let state = h.state.clone();
        let target2 = target.clone();
        let task = tokio::spawn(async move {
            actions(
                &state,
                "agent",
                &json!({"target":target2,"steps":[{"action":"snapshot"}]}),
            )
            .await
            .unwrap()
        });
        let command = next(&mut socket).await;
        send(&mut socket,json!({"type":"result","id":command["id"],"origin":"https://wrong.test","ok":true,"completed":1,"results":[{"text":"do not return"}]})).await;
        let result = task.await.unwrap();
        assert_eq!(result["outcome_unknown"], true);
        assert_eq!(result["results"], json!([]));
    }

    #[tokio::test]
    async fn actual_mcp_cancellation_keeps_reader_live_and_handles_pre_registration_race() {
        use std::process::Stdio;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        for before_registration in [false, true] {
            let h = harness().await;
            let (mut socket, target) = connected(&h).await;
            let script = h.dir.join("cancel-mcp.py");
            let source = crate::connectors::browser::mcp::SERVER_PY;
            let wrapper = if before_registration {
                format!(
                    r#"import threading
namespace={{'__name__':'test'}}
exec({source:?},namespace)
original=namespace['_post_tool']
gate=threading.Event()
def post(tool,args,timeout):
    if tool=='actions':
        assert gate.wait(5)
    result=original(tool,args,timeout)
    if tool=='cancel_actions':
        gate.set()
    return result
namespace['_post_tool']=post
namespace['main']()
"#
                )
            } else {
                format!(
                    r#"import threading
namespace={{'__name__':'test'}}
exec({source:?},namespace)
original=namespace['_post_tool']
parked=threading.Event()
released=threading.Event()
def post(tool,args,timeout):
    if tool=='request_human_takeover':
        parked.set()
        assert released.wait(5)
        return ({{'ok':True,'result':{{'resumed':True}}}},200)
    if tool=='read':
        assert released.is_set()
        return ({{'ok':True,'result':{{'ordered':True}}}},200)
    if tool=='actions':
        assert parked.wait(5)
    result=original(tool,args,timeout)
    if tool=='cancel_actions':
        released.set()
    return result
namespace['_post_tool']=post
namespace['main']()
"#
                )
            };
            tokio::fs::write(&script, wrapper).await.unwrap();
            let mut child = tokio::process::Command::new("python3")
                .arg(script)
                .env("SUPERMUX_URL", format!("http://{}", h.address))
                .env("SUPERMUX_SESSION", "agent")
                .env("SUPERMUX_HOOK_TOKEN", "hook-agent")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
            if !before_registration {
                stdin.write_all((json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"request_human_takeover","arguments":{"reason":"fixture parked"}}}).to_string()+"\n"+
                    &json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"browser_read","arguments":{}}}).to_string()+"\n").as_bytes()).await.unwrap();
            }
            stdin.write_all((json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"browser_actions","arguments":{"target":target,"steps":[{"action":"click"},{"action":"type","text":"never"}]}}}).to_string()+"\n").as_bytes()).await.unwrap();
            let command = if before_registration {
                None
            } else {
                let command = next(&mut socket).await;
                send(
                    &mut socket,
                    json!({"type":"progress","id":command["id"],"completed":1}),
                )
                .await;
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let peer = h.state.browser_control.for_session("agent").pop().unwrap();
                        if peer
                            .pending
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|p| p.completed == 1)
                        {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                // A full pre-registration queue must not prevent cancellation
                // of known current work.
                for i in 0..256 {
                    h.state.browser_control.cancelled.lock().unwrap().insert(
                        ("agent".into(), target.clone(), format!("other_{i}")),
                        tokio::time::Instant::now(),
                    );
                }
                Some(command)
            };
            stdin.write_all((json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":999}}).to_string()+"\n"+
                &json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}}).to_string()+"\n"+
                &json!({"jsonrpc":"2.0","id":8,"method":"ping"}).to_string()+"\n").as_bytes()).await.unwrap();
            let mut saw_ping = false;
            let mut saw_cancel = false;
            for _ in 0..if before_registration { 2 } else { 4 } {
                let line = tokio::time::timeout(Duration::from_secs(5), stdout.next_line())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                let reply: Value = serde_json::from_str(&line).unwrap();
                if reply["id"] == 8 {
                    saw_ping = true;
                } else if reply["id"] == 6 || reply["id"] == 9 {
                    let body: Value = serde_json::from_str(
                        reply["result"]["content"][0]["text"].as_str().unwrap(),
                    )
                    .unwrap();
                    assert_eq!(
                        body[if reply["id"] == 6 {
                            "resumed"
                        } else {
                            "ordered"
                        }],
                        true
                    );
                } else {
                    assert_eq!(reply["id"], 7);
                    assert_eq!(reply["result"]["isError"], true);
                    let body: Value = serde_json::from_str(
                        reply["result"]["content"][0]["text"].as_str().unwrap(),
                    )
                    .unwrap();
                    assert_eq!(body["completed"], if before_registration { 0 } else { 1 });
                    assert_eq!(body["results"], json!([]));
                    saw_cancel = true;
                }
            }
            assert!(saw_ping && saw_cancel);
            if let Some(command) = command {
                let cancel = next(&mut socket).await;
                assert_eq!(cancel["type"], "cancel");
                assert_eq!(cancel["id"], command["id"]);
                // Cancelling ends the batch, not the control activation.
                assert_eq!(
                    list(&h.state, "agent").await.unwrap()["targets"][0]["target"],
                    target
                );
            } else {
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), socket.next())
                        .await
                        .is_err()
                );
            }
            child.kill().await.unwrap();
        }
    }

    async fn reply_ok(socket: &mut Client) -> Value {
        let command = next(socket).await;
        assert_eq!(command["type"], "command");
        send(socket,json!({"type":"result","id":command["id"],"origin":"https://example.test","ok":true,"completed":1,"results":[{}]})).await;
        command
    }

    #[tokio::test]
    async fn lease_expires_without_batches_and_ends_control_with_lease_expired() {
        let h = harness().await;
        h.state
            .browser_control
            .lease_override_ms
            .store(300, Ordering::Relaxed);
        let mut socket = socket(&h, EXTENSION).await;
        send(&mut socket, auth(TOKEN)).await;
        let ready = next(&mut socket).await;
        assert_eq!(ready["type"], "ready");
        assert!(ready["lease_expires_at"].as_u64().unwrap() > unix_ms());
        assert_eq!(
            next(&mut socket).await,
            json!({"type":"stop","reason":"lease_expired"})
        );
        assert!(!h.state.browser_control.connected("bb_control"));
        assert_eq!(list(&h.state, "agent").await.unwrap()["targets"], json!([]));
    }

    #[tokio::test]
    async fn every_batch_slides_the_lease_forward() {
        let h = harness().await;
        h.state
            .browser_control
            .lease_override_ms
            .store(1500, Ordering::Relaxed);
        let started = tokio::time::Instant::now();
        let (mut socket, target) = connected(&h).await;
        tokio::time::sleep(Duration::from_millis(1000)).await;
        let state = h.state.clone();
        let task = tokio::spawn(async move {
            actions(
                &state,
                "agent",
                &json!({"target":target,"steps":[{"action":"snapshot"}]}),
            )
            .await
            .unwrap()
        });
        let command = reply_ok(&mut socket).await;
        assert!(command["lease_expires_at"].as_u64().unwrap() > unix_ms() + 1000);
        let result = task.await.unwrap();
        assert_eq!(result["ok"], true);
        assert!(result["lease_expires_at"].as_u64().unwrap() > unix_ms() + 1000);
        // Past the original lease (1.5 s after start) the extended one holds.
        tokio::time::sleep_until(started + Duration::from_millis(2300)).await;
        assert!(h.state.browser_control.connected("bb_control"));
        assert_eq!(
            next(&mut socket).await,
            json!({"type":"stop","reason":"lease_expired"})
        );
    }

    #[tokio::test]
    async fn transient_database_error_keeps_control_connected() {
        let h = harness().await;
        let (mut socket, target) = connected(&h).await;
        sqlx::query(
            "ALTER TABLE browser_feedback_bindings RENAME TO browser_feedback_bindings_away",
        )
        .execute(&h.state.pool)
        .await
        .unwrap();
        // A frame and a tick both hit the failing check without ending control.
        send(&mut socket, json!({"type":"ping"})).await;
        assert_eq!(next(&mut socket).await["type"], "pong");
        tokio::time::sleep(Duration::from_millis(2300)).await;
        send(&mut socket, json!({"type":"ping"})).await;
        assert_eq!(next(&mut socket).await["type"], "pong");
        assert!(h.state.browser_control.connected("bb_control"));
        sqlx::query(
            "ALTER TABLE browser_feedback_bindings_away RENAME TO browser_feedback_bindings",
        )
        .execute(&h.state.pool)
        .await
        .unwrap();
        let state = h.state.clone();
        let task = tokio::spawn(async move {
            actions(
                &state,
                "agent",
                &json!({"target":target,"steps":[{"action":"snapshot"}]}),
            )
            .await
            .unwrap()
        });
        reply_ok(&mut socket).await;
        assert_eq!(task.await.unwrap()["ok"], true);
    }

    #[tokio::test]
    async fn extension_stop_reason_reaches_the_agent_result() {
        let h = harness().await;
        let (mut socket, target) = connected(&h).await;
        let state = h.state.clone();
        let task = tokio::spawn(async move {
            actions(
                &state,
                "agent",
                &json!({"target":target,"steps":[{"action":"click"}]}),
            )
            .await
            .unwrap()
        });
        let _command = next(&mut socket).await;
        send(
            &mut socket,
            json!({"type":"stop","reason":"The tab left the paired website\n"}),
        )
        .await;
        let result = task.await.unwrap();
        assert_eq!(result["outcome_unknown"], true);
        assert_eq!(result["error"]["code"], "stopped_in_browser");
        assert_eq!(result["error"]["reason"], "The tab left the paired website");
        assert!(!h.state.browser_control.connected("bb_control"));
    }

    fn fixture_binding(scope: &str, expires_at: Option<i64>) -> store::Binding {
        store::Binding {
            id: "bb_fixture".into(),
            origin: "https://example.test".into(),
            session: "agent".into(),
            token_hash: String::new(),
            revoked_at: None,
            company_id: None,
            paired_by_user_id: None,
            paired_by_company_id: None,
            scope: scope.into(),
            expires_at,
            agents: "one".into(),
        }
    }
    fn origin_binding() -> store::Binding {
        fixture_binding("origin", None)
    }

    #[test]
    fn control_protocol_bounds_steps_urls_and_screenshot_responses() {
        assert!(validate_steps(&json!({"steps":[]}), &origin_binding(), &[]).is_err());
        assert!(validate_steps(
            &json!({"steps":vec![json!({"action":"click"});33]}),
            &origin_binding(),
            &[]
        )
        .is_err());
        assert!(validate_steps(
            &json!({"steps":[{"action":"navigate","url":"https://other.test"}]}),
            &origin_binding(),
            &[]
        )
        .is_err());
        assert!(validate_steps(
            &json!({"timeout_ms":30001,"steps":[{"action":"snapshot"}]}),
            &origin_binding(),
            &[]
        )
        .is_err());
        assert!(valid_results(
            &json!([{"url":"https://other.test/private"}]),
            "https://example.test"
        ));
        assert!(valid_results(
            &json!([{"url":"https://example.test/page","frames":[{"url":"https://embedded.test/"}],"value":{"url":"https://data.test/link"}}]),
            "https://example.test"
        ));
        assert!(!valid_results(
            &json!([{"mime":"image/png","data_base64":"bad"}]),
            "https://example.test"
        ));
        assert!(validate_steps(&json!({"steps":[{"action":"fill","ref":"p1-f1-e1","text":"new"},{"action":"wait","state":"ready"},{"action":"reload"},{"action":"back"}]}),&origin_binding(),&[]).is_ok());
    }

    const TOKEN_ALL: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    async fn all_sites_binding(h: &Harness, expires_at: i64) {
        sqlx::query("INSERT INTO browser_feedback_bindings(id,origin,session,token_hash,created_at,scope,expires_at) VALUES('bb_all','https://example.test','agent',?,1,'all',?)")
            .bind(super::super::hash(TOKEN_ALL)).bind(expires_at).execute(&h.state.pool).await.unwrap();
    }
    fn auth_all() -> Value {
        json!({"type":"auth","version":1,"token":TOKEN_ALL,"binding_id":"bb_all","lease_id":"lease-all",
            "origin":"https://example.test","url":"https://example.test/page","title":"Fixture"})
    }
    async fn connected_all(h: &Harness) -> (Client, String, Value) {
        let mut socket = socket(h, EXTENSION).await;
        send(&mut socket, auth_all()).await;
        let ready = next(&mut socket).await;
        assert_eq!(ready["type"], "ready", "{ready}");
        let target = ready["connection_id"].as_str().unwrap().to_owned();
        (socket, target, ready)
    }
    async fn closed_without_ready(socket: &mut Client) -> bool {
        match tokio::time::timeout(Duration::from_secs(3), socket.next()).await {
            Ok(None) | Ok(Some(Err(_))) | Ok(Some(Ok(ClientMessage::Close(_)))) => true,
            other => panic!("expected the socket to close, got {other:?}"),
        }
    }
    async fn navigations(h: &Harness) -> Vec<Value> {
        let rows: Vec<String> = sqlx::query_scalar("SELECT detail FROM audit_log WHERE action='browser_control.navigate' AND target='agent' ORDER BY id")
            .fetch_all(&h.state.pool).await.unwrap();
        rows.iter().map(|r| serde_json::from_str(r).unwrap()).collect()
    }

    #[tokio::test]
    async fn origin_scope_still_refuses_off_origin_navigation_and_navigation_reports() {
        let h = harness().await;
        let (mut socket, target) = connected(&h).await;
        let err = actions(&h.state, "agent",
            &json!({"target":target,"steps":[{"action":"navigate","url":"https://other.test/"}]})).await.unwrap_err();
        assert!(matches!(err, AppError::Forbidden(_)), "{err:?}");
        // The all-sites navigation report is not part of the exact-origin protocol.
        send(&mut socket, json!({"type":"navigated","origin":"https://other.test"})).await;
        assert_eq!(next(&mut socket).await, json!({"type":"stop","reason":"invalid_frame"}));
    }

    #[tokio::test]
    async fn all_sites_allows_other_websites_audits_them_and_refuses_blocked_ones() {
        let h = harness().await;
        all_sites_binding(&h, super::super::now() + 3600).await;
        let (mut socket, target, ready) = connected_all(&h).await;
        assert_eq!(ready["scope"], "all");
        assert!(ready["expires_at"].as_i64().unwrap() > unix_ms() as i64);
        assert!(ready["blocked_sites"].as_array().unwrap().contains(&json!("paypal.com")));
        let own = format!("127.0.0.1:{}", h.address.port());
        assert!(ready["blocked_hosts"].as_array().unwrap().contains(&json!(own)), "{ready}");
        let listed = list(&h.state, "agent").await.unwrap();
        assert_eq!(listed["targets"][0]["scope"], "all");

        let state = h.state.clone();
        let t = target.clone();
        let task = tokio::spawn(async move {
            actions(&state, "agent",
                &json!({"target":t,"steps":[{"action":"navigate","url":"https://other.test/next"}]})).await.unwrap()
        });
        let command = next(&mut socket).await;
        assert_eq!(command["type"], "command");
        send(&mut socket, json!({"type":"result","id":command["id"],"origin":"https://other.test","ok":true,"completed":1,"results":[{"url":"https://other.test/next"}]})).await;
        let result = task.await.unwrap();
        assert_eq!(result["ok"], true, "{result}");
        let audit = navigations(&h).await;
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0]["from"], "https://example.test");
        assert_eq!(audit[0]["to"], "https://other.test");
        assert_eq!(audit[0]["binding"], "bb_all");

        for url in ["https://paypal.com/", "https://www.paypal.com/signin", "https://accounts.google.com/x",
            &format!("http://{own}/"), "file:///etc/passwd", "https://u:p@other.test/"] {
            let err = actions(&h.state, "agent",
                &json!({"target":target,"steps":[{"action":"navigate","url":url}]})).await.unwrap_err();
            assert!(matches!(err, AppError::Forbidden(_) | AppError::BadRequest(_)), "{url}: {err:?}");
        }
        for url in ["https://notpaypal.com/", "https://paypal.com.evil.test/"] {
            assert!(validate_steps(&json!({"steps":[{"action":"navigate","url":url}]}),
                &fixture_binding("all", Some(i64::MAX)), &[]).is_ok(), "{url}");
        }
        // A link, redirect or script that lands on a blocked site ends control.
        send(&mut socket, json!({"type":"navigated","origin":"https://www.paypal.com"})).await;
        assert_eq!(next(&mut socket).await, json!({"type":"stop","reason":"blocked_site"}));
        assert!(!h.state.browser_control.connected("bb_all"));
    }

    #[tokio::test]
    async fn a_result_from_a_blocked_site_is_refused_and_ends_control() {
        let h = harness().await;
        all_sites_binding(&h, super::super::now() + 3600).await;
        let (mut socket, target, _) = connected_all(&h).await;
        let state = h.state.clone();
        let task = tokio::spawn(async move {
            actions(&state, "agent", &json!({"target":target,"steps":[{"action":"snapshot"}]})).await.unwrap()
        });
        let command = next(&mut socket).await;
        send(&mut socket, json!({"type":"result","id":command["id"],"origin":"https://bunq.com","ok":true,"completed":1,"results":[{"secret":"balance"}]})).await;
        let result = task.await.unwrap();
        assert_eq!(result["ok"], false);
        assert_eq!(result["results"], json!([]));
        assert_eq!(result["error"]["code"], "blocked_site", "{result}");
        assert!(!result.to_string().contains("balance"));
    }

    #[tokio::test]
    async fn an_expired_all_sites_binding_ends_and_refuses_control() {
        let h = harness().await;
        all_sites_binding(&h, super::super::now() + 3600).await;
        let (mut socket, target, _) = connected_all(&h).await;
        sqlx::query("UPDATE browser_feedback_bindings SET expires_at=? WHERE id='bb_all'")
            .bind(super::super::now() - 1).execute(&h.state.pool).await.unwrap();
        let err = actions(&h.state, "agent", &json!({"target":target,"steps":[{"action":"snapshot"}]})).await.unwrap_err();
        assert!(matches!(err, AppError::Conflict(ref m) if m.contains("24-hour")), "{err:?}");
        assert_eq!(next(&mut socket).await, json!({"type":"stop","reason":"all_sites_expired"}));
        let mut again = socket_for(&h).await;
        send(&mut again, auth_all()).await;
        assert!(closed_without_ready(&mut again).await);
    }

    #[tokio::test]
    async fn the_extension_reports_blocked_site_as_the_stop_code() {
        let h = harness().await;
        all_sites_binding(&h, super::super::now() + 3600).await;
        let (mut socket, target, _) = connected_all(&h).await;
        let state = h.state.clone();
        let task = tokio::spawn(async move {
            actions(&state, "agent", &json!({"target":target,"steps":[{"action":"click"}]})).await.unwrap()
        });
        let _command = next(&mut socket).await;
        send(&mut socket, json!({"type":"stop","code":"blocked_site","reason":"Browser control ended on a blocked website"})).await;
        let result = task.await.unwrap();
        assert_eq!(result["error"]["code"], "blocked_site");
    }
    #[tokio::test]
    async fn dashboard_revoke_ends_an_all_sites_binding() {
        let h = harness().await;
        all_sites_binding(&h, super::super::now() + 3600).await;
        let (mut socket, _, _) = connected_all(&h).await;
        let response = reqwest::Client::new()
            .delete(format!("http://{}/api/sessions/agent/browser-bindings/bb_all", h.address))
            .bearer_auth("feedback-test-owner")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(next(&mut socket).await, json!({"type":"stop","reason":"revoked"}));
        assert!(!h.state.browser_control.connected("bb_all"));
    }
    async fn socket_for(h: &Harness) -> Client {
        socket(h, EXTENSION).await
    }

    fn auth_tab(tab: &str, lease: &str, opener: Option<&str>) -> Value {
        let mut frame = auth(TOKEN);
        frame["tab"] = json!(tab);
        frame["lease_id"] = json!(lease);
        if let Some(opener) = opener {
            frame["opener"] = json!(opener);
        }
        frame
    }
    async fn connected_tab(h: &Harness, frame: Value) -> (Client, Value) {
        let mut socket = socket(h, EXTENSION).await;
        send(&mut socket, frame).await;
        let ready = next(&mut socket).await;
        (socket, ready)
    }
    async fn wait_disconnected(h: &Harness, target: &str) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while list(&h.state, "agent").await.unwrap()["targets"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["target"] == target)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn several_tabs_of_one_binding_stay_connected_with_their_opener() {
        let h = harness().await;
        let (mut main, ready) = connected_tab(&h, auth_tab("tab-1", "lease-1", None)).await;
        assert_eq!(ready["type"], "ready");
        assert_eq!(ready["tab"], "tab-1");
        assert_eq!(ready["resumed"], false);
        let opener = ready["connection_id"].as_str().unwrap().to_owned();
        let (mut popup, ready) =
            connected_tab(&h, auth_tab("tab-2", "lease-2", Some(&opener))).await;
        let popup_target = ready["connection_id"].as_str().unwrap().to_owned();
        assert_ne!(opener, popup_target);
        // An opener that is not a live target of this binding is dropped.
        let (_other, ready) = connected_tab(&h, auth_tab("tab-3", "lease-3", Some("bct_unknown"))).await;
        let third = ready["connection_id"].as_str().unwrap().to_owned();
        let listed = list(&h.state, "agent").await.unwrap();
        let targets = listed["targets"].as_array().unwrap();
        assert_eq!(targets.len(), 3, "{listed}");
        let find = |t: &str| targets.iter().find(|v| v["target"] == t).unwrap().clone();
        assert_eq!(find(&popup_target)["opener"], opener);
        assert_eq!(find(&popup_target)["tab"], "tab-2");
        assert_eq!(find(&opener)["opener"], Value::Null);
        assert_eq!(find(&third)["opener"], Value::Null);
        // Each target routes its own batches.
        for (socket, target) in [(&mut main, opener.clone()), (&mut popup, popup_target.clone())] {
            let state = h.state.clone();
            let task = tokio::spawn(async move {
                actions(&state, "agent", &json!({"target":target,"steps":[{"action":"snapshot"}]})).await.unwrap()
            });
            reply_ok(socket).await;
            assert_eq!(task.await.unwrap()["ok"], true);
        }
        // Closing the popup ends only that tab.
        send(&mut popup, json!({"type":"stop","reason":"The tab closed"})).await;
        wait_disconnected(&h, &popup_target).await;
        assert_eq!(list(&h.state, "agent").await.unwrap()["targets"].as_array().unwrap().len(), 2);
        // An old extension (no tab key) still has one activation per binding,
        // separate from the keyed tabs.
        let (_old, legacy) = connected(&h).await;
        assert_eq!(list(&h.state, "agent").await.unwrap()["targets"].as_array().unwrap().len(), 3);
        let (_old2, legacy2) = connected(&h).await;
        assert_ne!(legacy, legacy2);
        // Revoking the binding ends every tab.
        h.state.browser_control.revoke("bb_control");
        assert_eq!(next(&mut main).await, json!({"type":"stop","reason":"revoked"}));
        assert!(!h.state.browser_control.connected("bb_control"));
    }

    #[tokio::test]
    async fn live_tabs_per_binding_are_capped() {
        let h = harness().await;
        let mut sockets = Vec::new();
        for i in 0..MAX_TABS_PER_BINDING {
            let (socket, ready) = connected_tab(&h, auth_tab(&format!("tab-{i}"), &format!("lease-{i}"), None)).await;
            assert_eq!(ready["type"], "ready");
            sockets.push(socket);
        }
        let (mut over, refused) = connected_tab(&h, auth_tab("tab-over", "lease-over", None)).await;
        assert_eq!(refused, json!({"type":"stop","reason":"too_many_tabs"}));
        assert!(closed_without_ready(&mut over).await);
        // The same key may still replace its own activation.
        let (_again, ready) = connected_tab(&h, auth_tab("tab-0", "lease-new", None)).await;
        assert_eq!(ready["type"], "ready");
        assert_eq!(next(&mut sockets[0]).await, json!({"type":"stop","reason":"replaced"}));
    }

    #[tokio::test]
    async fn a_dropped_tab_reconnects_to_the_same_target_with_its_lease_only() {
        let h = harness().await;
        let (socket, ready) = connected_tab(&h, auth_tab("tab-1", "lease-1", None)).await;
        let target = ready["connection_id"].as_str().unwrap().to_owned();
        let lease = ready["lease_expires_at"].as_u64().unwrap();
        // A batch in flight when the connection drops answers with a
        // retryable error, never a replay.
        let state = h.state.clone();
        let t = target.clone();
        let task = tokio::spawn(async move {
            actions(&state, "agent", &json!({"target":t,"steps":[{"action":"click"}]})).await.unwrap()
        });
        let mut socket = socket;
        let _command = next(&mut socket).await;
        drop(socket);
        let result = task.await.unwrap();
        assert_eq!(result["error"]["code"], "disconnected", "{result}");
        assert!(result["error"]["message"].as_str().unwrap().contains("reconnects"));
        wait_disconnected(&h, &target).await;
        // Same binding, tab and lease: same target, lease not renewed by it.
        let (mut back, ready) = connected_tab(&h, auth_tab("tab-1", "lease-1", None)).await;
        assert_eq!(ready["connection_id"], target);
        assert_eq!(ready["resumed"], true);
        assert!(ready["lease_expires_at"].as_u64().unwrap() <= lease + 1000);
        let state = h.state.clone();
        let t = target.clone();
        let task = tokio::spawn(async move {
            actions(&state, "agent", &json!({"target":t,"steps":[{"action":"snapshot"}]})).await.unwrap()
        });
        reply_ok(&mut back).await;
        assert_eq!(task.await.unwrap()["ok"], true);
        // The server has not noticed a drop yet: the same lease takes over
        // the live activation and keeps the target; the old one is told.
        let (_second, ready) = connected_tab(&h, auth_tab("tab-1", "lease-1", None)).await;
        assert_eq!(ready["connection_id"], target);
        assert_eq!(next(&mut back).await, json!({"type":"stop","reason":"reconnected"}));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(list(&h.state, "agent").await.unwrap()["targets"][0]["target"], target);
        // Another lease id on the same tab key is a new activation.
        let (_third, ready) = connected_tab(&h, auth_tab("tab-1", "lease-other", None)).await;
        assert_ne!(ready["connection_id"], target);
        assert_eq!(ready["resumed"], false);
        // A revoked binding is not resumable.
        let (fourth, ready) = connected_tab(&h, auth_tab("tab-9", "lease-9", None)).await;
        let gone = ready["connection_id"].as_str().unwrap().to_owned();
        drop(fourth);
        wait_disconnected(&h, &gone).await;
        h.state.browser_control.revoke("bb_control");
        assert!(h.state.browser_control.resumable.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_all_sites_tab_that_moved_while_disconnected_is_audited_on_resume() {
        let h = harness().await;
        all_sites_binding(&h, super::super::now() + 3600).await;
        let mut frame = auth_all();
        frame["tab"] = json!("tab-1");
        let (socket, ready) = connected_tab(&h, frame.clone()).await;
        let target = ready["connection_id"].as_str().unwrap().to_owned();
        drop(socket);
        tokio::time::timeout(Duration::from_secs(3), async {
            while h.state.browser_control.connected("bb_all") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        frame["url"] = json!("https://other.test/after");
        let (_back, ready) = connected_tab(&h, frame.clone()).await;
        assert_eq!(ready["connection_id"], target);
        let audit = navigations(&h).await;
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0]["to"], "https://other.test");
        let listed = list(&h.state, "agent").await.unwrap();
        assert_eq!(listed["targets"][0]["current_origin"], "https://other.test");
    }

    #[tokio::test]
    async fn invalid_tab_keys_are_refused() {
        let h = harness().await;
        for tab in [json!(""), json!("a b"), json!("x".repeat(65)), json!(5)] {
            let mut frame = auth(TOKEN);
            frame["tab"] = tab;
            let mut socket = socket(&h, EXTENSION).await;
            send(&mut socket, frame).await;
            assert!(closed_without_ready(&mut socket).await);
        }
    }
}
