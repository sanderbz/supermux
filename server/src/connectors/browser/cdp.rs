//! A minimal async **Chrome DevTools Protocol client over Chrome's debugging pipe**.
//!
//! # Transport: `--remote-debugging-pipe`, never a port
//!
//! Chrome is launched with `--remote-debugging-pipe`: it reads commands from
//! fd 3 and writes answers and events to fd 4, each message a JSON text ended
//! by a NUL byte. Nothing listens on a TCP port. A DevTools port on loopback
//! (what this module used before) is reachable by EVERY local process, and
//! the server's Chrome runs outside any jail, so any co-resident process,
//! including a company session with no browser grant, could drive it to read
//! local files. The pipe ends live only in this server process and the Chrome
//! child. The protocol over it is identical, so everything below is unchanged.
//!
//! # Why not Playwright / chromiumoxide
//!
//! The spike (`SPIKE-RESULT.md` §4b) re-proved the entire feature set —
//! screencast at 60 fps, `Input.*` injection, per-context isolation, clean
//! teardown — over a **raw CDP WebSocket with Playwright entirely absent**.
//! Shipping a Node runtime inside a single-binary Rust server would be a
//! significant regression in the product's core promise, and a full CDP crate
//! would add a large dependency tree for the ~12 commands we actually use. So
//! this is hand-rolled on tokio's own pipe I/O: the connector adds **zero** new
//! crates.
//!
//! # Shape
//!
//! One pipe pair to the *browser*, multiplexed three ways:
//!
//! * **Commands** — `{id, method, params, sessionId?}`. `id` is a process-wide
//!   monotonic counter; a `oneshot` per in-flight id lives in `pending`.
//! * **Responses** — `{id, result}` or `{id, error}` → resolves that oneshot.
//! * **Events** — `{method, params, sessionId?}` → fanned out on a `broadcast`.
//!
//! Per-target sessions use **flat mode** (`Target.attachToTarget
//! {flatten:true}`): every target's traffic rides this one socket, tagged with
//! `sessionId`. That keeps one reader task for the whole browser regardless of
//! how many agents have contexts open.
//!
//! # Failure model
//!
//! If the socket dies, the reader task fails every pending command with
//! [`BrowserError::Transport`] and marks the client closed, so callers get a
//! prompt typed error instead of hanging until their timeout.
//!
//! # A JS dialog parks the page's commands
//!
//! While a page shows `alert()` / `confirm()` / `prompt()` / `beforeunload`,
//! Chrome does not answer any command that needs its renderer (measured against
//! the pinned Chrome 149: `Runtime.evaluate`, `Page.captureScreenshot`,
//! `Emulation.setDeviceMetricsOverride`/`setUserAgentOverride`,
//! `Page.getFrameTree` — and the very `Input.dispatchMouseEvent` whose click
//! opened the dialog). They are parked and answered only once the dialog
//! closes, so an awaited one blocks its caller for the full
//! [`DEFAULT_CALL_TIMEOUT`]. The reader therefore tracks, per flat-mode session,
//! whether a dialog is open ([`CdpClient::dialog`]), and
//! [`CdpClient::call_unless_dialog`] stops waiting the moment one is.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot, watch, Mutex};
use tokio::task::JoinHandle;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tracing::{debug, warn};

use super::error::{BrowserError, Result};

/// Default per-command deadline. Chrome answers locally in single-digit ms;
/// anything past this means the browser is wedged, not slow.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Fan-out capacity of the event channel. Screencast runs at up to 60 fps per
/// context, so this is sized for a couple of seconds of burst before a slow
/// subscriber starts seeing `Lagged` (which is the correct outcome — frames are
/// droppable, see `SPIKE-RESULT.md` gotcha #2).
const EVENT_CHANNEL_CAP: usize = 512;

/// One CDP event, tagged with the flat-mode session it came from.
#[derive(Debug, Clone)]
pub struct CdpEvent {
    /// e.g. `Page.loadEventFired`, `Page.screencastFrame`.
    pub method: String,
    /// The event payload (`{}` when the event carries none).
    pub params: Value,
    /// `Some` for target-scoped events in flat mode, `None` for browser-level.
    pub session_id: Option<String>,
}

/// An open CDP connection to the browser endpoint.
pub struct CdpClient {
    next_id: AtomicI64,
    outbound: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<std::result::Result<Value, String>>>>>,
    events: broadcast::Sender<CdpEvent>,
    /// Per flat-mode session: the open JS dialog's `Page.javascriptDialogOpening`
    /// params, or `None`. Kept by the reader, so it is right from the first
    /// event — no subscriber has to have been listening when the dialog opened.
    dialogs: Dialogs,
    closed: Arc<AtomicBool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

type Dialogs = Arc<std::sync::Mutex<HashMap<String, watch::Sender<Option<Value>>>>>;

/// The dialog channel of one session, created on first use.
fn dialog_tx(dialogs: &Dialogs, session_id: &str) -> watch::Sender<Option<Value>> {
    let mut map = dialogs.lock().unwrap_or_else(|p| p.into_inner());
    map.entry(session_id.to_string())
        .or_insert_with(|| watch::channel(None).0)
        .clone()
}

/// Fold one CDP event into the per-session dialog state. Called by the reader
/// BEFORE the event is fanned out, so anyone who sees the event and then reads
/// [`CdpClient::dialog`] agrees with it.
fn track_dialog(dialogs: &Dialogs, method: &str, params: &Value, session_id: Option<&str>) {
    match (method, session_id) {
        ("Page.javascriptDialogOpening", Some(sid)) => {
            dialog_tx(dialogs, sid).send_replace(Some(params.clone()));
        }
        ("Page.javascriptDialogClosed", Some(sid)) => {
            dialog_tx(dialogs, sid).send_replace(None);
        }
        // The session is gone, and its dialog with it.
        ("Target.detachedFromTarget", _) => {
            if let Some(sid) = params.get("sessionId").and_then(Value::as_str) {
                let mut map = dialogs.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(tx) = map.remove(sid) {
                    tx.send_replace(None);
                }
            }
        }
        _ => {}
    }
}

impl std::fmt::Debug for CdpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdpClient")
            .field("closed", &self.closed.load(Ordering::Relaxed))
            .finish()
    }
}

impl CdpClient {
    /// Connect to a CDP endpoint over a WebSocket. **Test stubs only**: the
    /// integration tests' fake Chrome speaks WebSocket. The server's own Chrome
    /// never listens on a port and is always reached with
    /// [`over_pipe`](Self::over_pipe). This bridges the socket onto the same
    /// NUL-framed core, so the stubs exercise the production reader/writer.
    #[doc(hidden)]
    pub async fn connect(ws_url: &str) -> Result<Arc<Self>> {
        use futures_util::{SinkExt, StreamExt};
        use tokio::io::AsyncReadExt;
        use tokio_tungstenite::tungstenite::Message;
        let (ws, _resp) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|e| BrowserError::Transport(format!("connect {ws_url}: {e}")))?;
        let (mut ws_sink, mut ws_source) = ws.split();
        let (ours, bridge) = tokio::io::duplex(1 << 20);
        let (mut bridge_read, mut bridge_write) = tokio::io::split(bridge);
        // socket -> pipe: each text frame becomes JSON + NUL.
        tokio::spawn(async move {
            while let Some(Ok(msg)) = ws_source.next().await {
                if let Message::Text(t) = msg {
                    let mut frame = t.as_bytes().to_vec();
                    frame.push(0);
                    if bridge_write.write_all(&frame).await.is_err() {
                        break;
                    }
                } else if let Message::Close(_) = msg {
                    break;
                }
            }
        });
        // pipe -> socket: split on NUL, send each as a text frame.
        tokio::spawn(async move {
            let mut acc = Vec::new();
            let mut chunk = [0u8; 8192];
            while let Ok(n) = bridge_read.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                acc.extend_from_slice(&chunk[..n]);
                while let Some(pos) = acc.iter().position(|b| *b == 0) {
                    let frame: Vec<u8> = acc.drain(..=pos).collect();
                    let text = String::from_utf8_lossy(&frame[..frame.len() - 1]).into_owned();
                    if ws_sink.send(Message::Text(text.into())).await.is_err() {
                        return;
                    }
                }
            }
            let _ = ws_sink.close().await;
        });
        let (r, w) = tokio::io::split(ours);
        Ok(Self::over_pipe(r, w))
    }

    /// Speak CDP over Chrome's debugging pipe: `read` is Chrome's fd 4 (its
    /// output), `write` is Chrome's fd 3 (its input). Messages are JSON texts
    /// each terminated by a NUL byte, in both directions.
    pub fn over_pipe<R, W>(read: R, write: W) -> Arc<Self>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let mut sink = write;
        let mut source = BufReader::new(read);
        let (outbound, mut outbox) = mpsc::unbounded_channel::<String>();
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAP);
        let pending: Arc<Mutex<HashMap<i64, oneshot::Sender<_>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let dialogs: Dialogs = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));

        // Writer: serialises every outbound frame through one task so `call`
        // needs no lock on the sink.
        let writer = tokio::spawn(async move {
            while let Some(msg) = outbox.recv().await {
                let mut frame = msg.into_bytes();
                frame.push(0);
                if sink.write_all(&frame).await.is_err() || sink.flush().await.is_err() {
                    break;
                }
            }
            let _ = sink.shutdown().await;
        });

        // Reader: correlates responses, fans out events, and — critically —
        // fails every in-flight command if the socket dies.
        let reader = {
            let pending = pending.clone();
            let events = events.clone();
            let dialogs = dialogs.clone();
            let closed = closed.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    match source.read_until(0, &mut buf).await {
                        // EOF: Chrome exited or closed its end.
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(e) => {
                            debug!(error = %e, "browser: CDP pipe read error");
                            break;
                        }
                    }
                    if buf.last() == Some(&0) {
                        buf.pop();
                    }
                    if buf.is_empty() {
                        continue;
                    }
                    let Ok(value) = serde_json::from_slice::<Value>(&buf) else {
                        warn!("browser: undecodable CDP frame");
                        continue;
                    };
                    if let Some(id) = value.get("id").and_then(Value::as_i64) {
                        let slot = pending.lock().await.remove(&id);
                        if let Some(tx) = slot {
                            let outcome = match value.get("error") {
                                Some(err) => Err(err
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown CDP error")
                                    .to_string()),
                                None => Ok(value.get("result").cloned().unwrap_or(Value::Null)),
                            };
                            let _ = tx.send(outcome);
                        }
                    } else if let Some(method) = value.get("method").and_then(Value::as_str) {
                        let params = value.get("params").cloned().unwrap_or(json!({}));
                        let session_id = value
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        track_dialog(&dialogs, method, &params, session_id.as_deref());
                        // A send error only means "nobody is subscribed".
                        let _ = events.send(CdpEvent {
                            method: method.to_string(),
                            params,
                            session_id,
                        });
                    }
                }
                // Socket is gone: unblock everyone waiting on it.
                closed.store(true, Ordering::SeqCst);
                let mut map = pending.lock().await;
                for (_, tx) in map.drain() {
                    let _ = tx.send(Err("CDP socket closed".to_string()));
                }
            })
        };

        Arc::new(Self {
            next_id: AtomicI64::new(1),
            outbound,
            pending,
            events,
            dialogs,
            closed,
            tasks: Mutex::new(vec![reader, writer]),
        })
    }

    /// Subscribe to the raw event stream (all targets, all methods).
    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.subscribe()
    }

    /// The JS dialog open on this flat-mode session right now — its
    /// `Page.javascriptDialogOpening` params — or `None`.
    pub fn dialog(&self, session_id: &str) -> Option<Value> {
        let map = self.dialogs.lock().unwrap_or_else(|p| p.into_inner());
        map.get(session_id).and_then(|tx| tx.borrow().clone())
    }

    /// Forget a session's dialog state (its target is being closed).
    pub fn forget_dialog(&self, session_id: &str) {
        let mut map = self.dialogs.lock().unwrap_or_else(|p| p.into_inner());
        map.remove(session_id);
    }

    /// Has the socket gone away?
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Send a browser-level command and await its result.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        self.call_on(None, method, params).await
    }

    /// Send a command scoped to a flat-mode target session (or browser-level
    /// when `session_id` is `None`) and await its result.
    pub async fn call_on(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        self.call_with_timeout(session_id, method, params, DEFAULT_CALL_TIMEOUT)
            .await
    }

    /// As [`call_on`](Self::call_on) with an explicit deadline.
    pub async fn call_with_timeout(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let (id, rx) = self.send_command(session_id, method, params).await?;
        self.await_answer(id, method, rx, timeout).await
    }

    /// As [`call_with_timeout`](Self::call_with_timeout) on a page session,
    /// except that it **stops waiting when a JS dialog is (or becomes) open on
    /// that page**: `Ok(None)`.
    ///
    /// The command has still been sent. Chrome parks it behind the dialog and
    /// runs it once the dialog is answered (measured: a parked
    /// `Runtime.evaluate` / `Page.captureScreenshot` is answered right after
    /// `Page.handleJavaScriptDialog`), so for a WRITE — an input event, a
    /// viewport override — `None` means "queued", not "lost". Its late answer is
    /// dropped: the pending slot is released here, not left to time out.
    pub async fn call_unless_dialog(
        &self,
        session_id: &str,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Option<Value>> {
        // Subscribed BEFORE the send: a dialog the command itself opens (a click
        // on a button that calls `alert()`) must not slip between the two.
        let mut dialog = dialog_tx(&self.dialogs, session_id).subscribe();
        let (id, rx) = self.send_command(Some(session_id), method, params).await?;
        let opened = async {
            if dialog.wait_for(Option::is_some).await.is_err() {
                // The session was forgotten (its target is going away): the
                // answer, or the deadline, decides.
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            biased;
            answer = self.await_answer(id, method, rx, timeout) => answer.map(Some),
            () = opened => {
                self.pending.lock().await.remove(&id);
                Ok(None)
            }
        }
    }

    /// Put one command on the wire and register its answer slot.
    async fn send_command(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<(i64, oneshot::Receiver<std::result::Result<Value, String>>)> {
        if self.is_closed() {
            return Err(BrowserError::Transport("CDP socket closed".to_string()));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut frame = json!({ "id": id, "method": method, "params": params });
        if let Some(sid) = session_id {
            frame["sessionId"] = json!(sid);
        }
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        // tungstenite >=0.26 takes Utf8Bytes, not String — the conversion is free
        // (the String is moved into the shared buffer, not re-validated).
        let payload = frame.to_string();
        if self.outbound.send(payload).is_err() {
            self.pending.lock().await.remove(&id);
            return Err(BrowserError::Transport("CDP writer is gone".to_string()));
        }
        Ok((id, rx))
    }

    /// Await one command's answer, bounded by `timeout`.
    async fn await_answer(
        &self,
        id: i64,
        method: &str,
        rx: oneshot::Receiver<std::result::Result<Value, String>>,
        timeout: Duration,
    ) -> Result<Value> {
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(message))) => Err(BrowserError::Protocol {
                method: method.to_string(),
                message,
            }),
            Ok(Err(_recv)) => Err(BrowserError::Transport(format!(
                "CDP response channel dropped for {method}"
            ))),
            Err(_elapsed) => {
                self.pending.lock().await.remove(&id);
                Err(BrowserError::Timeout(method.to_string()))
            }
        }
    }

    /// Fire-and-forget: send a command without awaiting its response.
    ///
    /// Used for the two commands where the answer is worthless and the latency
    /// is not: `Page.screencastFrameAck` (60/s per viewer) and the final
    /// `Browser.close` (the socket dies as a *consequence* of it landing).
    pub fn notify(&self, session_id: Option<&str>, method: &str, params: Value) -> Result<()> {
        if self.is_closed() {
            return Err(BrowserError::Transport("CDP socket closed".to_string()));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut frame = json!({ "id": id, "method": method, "params": params });
        if let Some(sid) = session_id {
            frame["sessionId"] = json!(sid);
        }
        self.outbound
            .send(frame.to_string())
            .map_err(|_| BrowserError::Transport("CDP writer is gone".to_string()))
    }

    /// Drop the socket and stop both pump tasks. Idempotent.
    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        // Dropping every sender ends the writer task, which closes the sink,
        // which ends the reader task.
        let mut tasks = self.tasks.lock().await;
        for t in tasks.iter() {
            t.abort();
        }
        tasks.clear();
        let mut map = self.pending.lock().await;
        for (_, tx) in map.drain() {
            let _ = tx.send(Err("CDP client closed".to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pipe framing, both ways, against a fake Chrome on an in-memory
    /// duplex: a command goes out as JSON + NUL, an answer and an event come
    /// back the same way and are routed to the caller and the event stream.
    #[tokio::test]
    async fn speaks_nul_delimited_json_over_the_pipe() {
        use tokio::io::AsyncReadExt;
        let (ours, theirs) = tokio::io::duplex(64 * 1024);
        let (our_read, our_write) = tokio::io::split(ours);
        let (mut chrome_read, mut chrome_write) = tokio::io::split(theirs);
        let client = CdpClient::over_pipe(our_read, our_write);
        let mut events = client.subscribe();

        let call = tokio::spawn({
            let client = client.clone();
            async move { client.call("Browser.getVersion", json!({})).await }
        });
        // Read one NUL-terminated command as Chrome would.
        let mut got = Vec::new();
        loop {
            let mut b = [0u8; 1];
            chrome_read.read_exact(&mut b).await.unwrap();
            if b[0] == 0 {
                break;
            }
            got.push(b[0]);
        }
        let cmd: Value = serde_json::from_slice(&got).unwrap();
        assert_eq!(cmd["method"], json!("Browser.getVersion"));
        let id = cmd["id"].as_i64().unwrap();
        // An event and the answer, each NUL-terminated, in one write.
        let mut out = serde_json::to_vec(&json!({"method":"Target.targetCreated","params":{"x":1}})).unwrap();
        out.push(0);
        out.extend(serde_json::to_vec(&json!({"id": id, "result": {"product": "Chrome/1"}})).unwrap());
        out.push(0);
        chrome_write.write_all(&out).await.unwrap();

        let answer = call.await.unwrap().unwrap();
        assert_eq!(answer["product"], json!("Chrome/1"));
        let ev = events.recv().await.unwrap();
        assert_eq!(ev.method, "Target.targetCreated");
    }

    /// Chrome going away (its end of the pipe closes) fails in-flight commands
    /// promptly instead of hanging, and marks the client closed.
    #[tokio::test]
    async fn a_closed_pipe_fails_pending_commands_as_transport_errors() {
        let (ours, theirs) = tokio::io::duplex(1024);
        let (our_read, our_write) = tokio::io::split(ours);
        let client = CdpClient::over_pipe(our_read, our_write);
        let call = tokio::spawn({
            let client = client.clone();
            async move { client.call("Browser.getVersion", json!({})).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(theirs);
        let err = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("must not hang")
            .unwrap()
            .expect_err("closed pipe");
        // The reader drains in-flight slots with "CDP socket closed", the same
        // answer a dead WebSocket used to give.
        assert!(err.to_string().contains("closed"), "got {err:?}");
        assert!(client.is_closed());
    }

    #[test]
    fn event_carries_the_flat_mode_session_id() {
        let raw = json!({
            "method": "Page.screencastFrame",
            "sessionId": "S1",
            "params": { "data": "AAA", "sessionId": 7 }
        });
        // Mirrors the reader task's decode path.
        let ev = CdpEvent {
            method: raw["method"].as_str().unwrap().to_string(),
            params: raw["params"].clone(),
            session_id: raw["sessionId"].as_str().map(str::to_string),
        };
        assert_eq!(ev.session_id.as_deref(), Some("S1"));
        assert_eq!(ev.params["sessionId"], json!(7));
    }
}
