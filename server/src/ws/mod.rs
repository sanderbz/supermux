//! WebSocket pty endpoint.
//!
//! Mounted at `/ws/sessions/{name}` and deliberately NOT wrapped by the bearer
//! middleware — auth is **in-band first-frame** (`{"type":"auth","token":...}`),
//! so the token never lands in a URL, access log, or screenshot.
//!
//! Handshake:
//!   1. **Origin allowlist** — bad Origin → close 1008.
//!   2. **First-frame auth** within 2s — missing/invalid → close 1008.
//!   3. `{"type":"auth_ok"}`, then per-session subscriber cap → 33rd closes 1013
//!      (recoverable: the client silently reconnects on next visibility).
//!   4. Replay snapshot (≤512 KB, bounded ring) as binary frames, then live fan-out.
//!   5. Slow subscriber (`broadcast` Lagged) → close 1013 (never blocks fan-out).
//!   6. Server PING every 20s; no inbound traffic for 30s → close.

pub mod protocol;
pub mod streamer;

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{close_code, CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use bytes::Bytes;
use once_cell::sync::Lazy;
use regex::Regex;
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior};

use crate::db;
use crate::sessions;
use crate::sessions::runtime::SessionRuntime;
use crate::sessions::teams;
use crate::sessions::tmux::Tmux;
use crate::state::AppState;

use protocol::ClientMsg;

/// Server PING cadence and the inbound-silence deadline after which we close.
/// `pub(crate)` so the chat socket (`sessions::chat::ws`) keeps the SAME
/// liveness contract rather than inventing a second one.
pub(crate) const PING_EVERY: Duration = Duration::from_secs(20);
pub(crate) const PONG_DEADLINE: Duration = Duration::from_secs(30);
/// First-frame auth window.
pub(crate) const AUTH_TIMEOUT: Duration = Duration::from_secs(2);
/// Pre-seed peek for the client's initial `Resize`. The web client (since the
/// cursor-row-mismatch fix) batches `[auth, resize]` together on `ws.onopen`, so
/// the resize lands within a couple of millis on the happy path. The 150ms
/// budget covers a slow first-paint browser; an older client that never resizes
/// (or that sends input as its second frame) just times out and the seed flows
/// at tmux's current pane size — same shape as pre-fix, no regression. Cost on
/// the never-resize path: ≤150 ms added to first paint, which is rare in
/// practice (every supermux client resizes on `auth_ok`).
const PRESEED_RESIZE_PEEK: Duration = Duration::from_millis(150);

/// Settle delay before the auto-heal resync that follows a client resize. A
/// width change reflows the client's xterm buffer; the inline-TUI (Claude's Ink
/// renderer) then repaints its current frame with cursor-relative moves that can
/// land on the now-reflowed rows, leaving stale/garbled rows ABOVE the frame
/// that no incremental redraw ever clears. After the resize lands we re-push a
/// clean full-screen snapshot (the same alt-screen-aware seed) which begins with
/// a clear, deterministically wiping that garble — the coherent state a reload
/// reaches, with no reload. Debounced: a drag fires many resizes; each pushes
/// the deadline out so only the FINAL geometry triggers a single resync. Sized
/// to comfortably cover the resize landing on tmux plus the app's SIGWINCH
/// repaint, without a perceptible lag before the view settles.
const RESYNC_SETTLE: Duration = Duration::from_millis(300);

/// Application close code for "the session's tmux pty is gone" (e.g. the DB row
/// survived a reboot but the tmux session did not). This is a TERMINAL condition,
/// distinct from `close_code::ERROR` (1011 — a transient server error worth a
/// backoff retry): the client must STOP reconnecting and surface a stopped state
/// rather than hammering the endpoint. 4000-4999 is the WebSocket private range.
pub(crate) const CLOSE_NOT_RUNNING: u16 = 4404;

/// The WS sub-router. Merged at the top level of `http::router` (no bearer layer).
///
/// `/ws/sessions/{name}` is the read/write SESSION terminal (unchanged). The
/// Agent-Teams routes add READ-ONLY teammate PANE streaming: a
/// teammate is a tmux split-window pane, not a `sessions` row, so it gets an
/// ephemeral virtual stream and (for this slice) no client→pane input.
pub fn router_for(state: AppState) -> Router {
    Router::new()
        .route("/ws/sessions/{name}", get(handle_ws))
        // The READ-ONLY chat data plane (fase A2). It belongs here, not in
        // `sessions::router_for`, for the same reason the terminal socket does:
        // a browser `WebSocket` cannot send an `Authorization` header, so the
        // bearer layer applied to the REST surface is unsatisfiable and auth
        // must be in-band first-frame. It reuses `verify_auth_frame` /
        // `origin_allowed` / `close` below so both sockets fail identically.
        .route(
            "/ws/sessions/{name}/chat",
            get(crate::sessions::chat::ws::handle_chat_ws),
        )
        // The per-COMPANY group-chat channel — same in-band first-frame auth,
        // same seed→live boundary, fed by the company's sidecar log instead of
        // a session transcript (there is no tailer: the server is the writer).
        .route(
            "/ws/companies/{id}/groupchat",
            get(crate::companies::groupchat::handle_groupchat_ws),
        )
        // Resolve `%id` from `~/.claude/teams/{team}/config.json` members[] and
        // validate it against the lead's window before streaming. The
        // frontend opens this; an optional `?pane_id=%id` query lets a caller that
        // already has the id (e.g. from the team SSE model) skip config parsing —
        // validation still runs either way.
        .route("/ws/teams/{team}/{member}", get(handle_team_ws))
        .with_state(state)
}

/// Upgrade handler. The Origin decision is made on the pre-upgrade request and
/// carried into the socket task (a real WS close frame can only be sent after the
/// upgrade, so a bad Origin still upgrades and is closed 1008).
async fn handle_ws(
    ws: WebSocketUpgrade,
    Path(name): Path<String>,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let origin_ok = origin_allowed(&state, &headers);
    // P3b — a browser WS CAN carry the `Cookie` header (it cannot carry
    // `Authorization`), so resolve the human identity from the PRE-UPGRADE
    // headers here and hand its company scope to the socket task. `None` ⇒ no
    // human cookie ⇒ the in-band bearer-frame path (the owner) is used, unchanged.
    let human_scope = resolve_ws_scope(&state, &headers).await;
    ws.on_upgrade(move |socket| handle_socket(socket, name, state, origin_ok, human_scope))
}

/// Resolve the WS caller's company scope from the pre-upgrade `Cookie` header.
///
/// Returns `Some(scope)` when a valid human session cookie resolves (CSRF is not
/// applicable to a WS upgrade — the Origin allowlist bounds it), and `None` when
/// there is no human cookie (⇒ the socket must present the owner bearer in-band).
pub(crate) async fn resolve_ws_scope(
    state: &AppState,
    headers: &HeaderMap,
) -> Option<crate::scope::Scope> {
    let cookie = headers.get(header::COOKIE).and_then(|v| v.to_str().ok());
    crate::auth_human::resolve_cookie_identity(state, cookie)
        .await
        .map(|ctx| crate::scope::Scope::of(Some(&ctx)))
}

/// Optional query for the teammate-pane WS: `?pane_id=%17`. When present (and
/// non-empty) the handler skips reading `tmuxPaneId` out of `config.json` and uses
/// this id — but STILL validates it against the lead's window (the lead name comes
/// from config either way). Lets the caller pass an id it already has from the team SSE.
#[derive(Debug, serde::Deserialize, Default)]
struct PaneQuery {
    #[serde(default)]
    pane_id: Option<String>,
}

/// Upgrade handler for a teammate PANE stream. Resolves
/// `(team, member)` → a live `%id` (re-read from config + validated against the
/// lead's window) and opens a READ-ONLY live terminal of that pane. Read-only is
/// acceptable for this slice; write/steer can come later.
async fn handle_team_ws(
    ws: WebSocketUpgrade,
    Path((team, member)): Path<(String, String)>,
    Query(q): Query<PaneQuery>,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let origin_ok = origin_allowed(&state, &headers);
    let human_scope = resolve_ws_scope(&state, &headers).await;
    ws.on_upgrade(move |socket| {
        handle_team_socket(socket, team, member, q.pane_id, state, origin_ok, human_scope)
    })
}

/// Read-only teammate-pane socket task. Mirrors [`handle_socket`]'s handshake
/// (origin → first-frame auth → liveness → subscribe → replay → fan-out/ping) but
/// (1) resolves+validates the pane id instead of taking a session name, and
/// (2) DROPS all client input (no `input_drain_loop`) — a teammate stream is
/// view-only for this slice. Inbound frames only refresh the liveness timer.
async fn handle_team_socket(
    mut socket: WebSocket,
    team: String,
    member: String,
    pane_override: Option<String>,
    state: AppState,
    origin_ok: bool,
    human_scope: Option<crate::scope::Scope>,
) {
    if !origin_ok {
        close(&mut socket, close_code::POLICY, "origin not allowed").await;
        return;
    }

    // 1. First-frame auth — identical contract to the session terminal. A human
    //    resolved from the cookie pre-upgrade is already authenticated; the first
    //    frame is consumed (never injected) but not required to be a bearer.
    let first = match tokio::time::timeout(AUTH_TIMEOUT, socket.recv()).await {
        Ok(Some(Ok(Message::Text(t)))) => Some(t),
        _ => None,
    };
    let authed = match human_scope {
        Some(_) => true,
        None => first
            .as_deref()
            .map(|t| verify_auth_frame(&state, t))
            .unwrap_or(false),
    };
    if !authed {
        close(&mut socket, close_code::POLICY, "auth required").await;
        return;
    }
    if socket
        .send(Message::Text(Utf8Bytes::from_static(r#"{"type":"auth_ok"}"#)))
        .await
        .is_err()
    {
        return;
    }

    // 2. Resolve + VALIDATE the pane (re-read config fresh; refuse a stale id).
    //    A resolution failure (no team / no pane / stale id) is the teammate
    //    analogue of "session not running" → terminal 4404 so the client stops
    //    hammering rather than backing off forever.
    let resolved = match teams::resolve_member_pane(&team, &member, pane_override.as_deref()).await {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!(team = %team, member = %member, error = %e, "ws team: pane unresolved");
            close(&mut socket, CLOSE_NOT_RUNNING, "teammate pane not available").await;
            return;
        }
    };

    // P3b — a team pane has no `sessions` row of its own, so scope it by the
    // resolved LEAD's company: a scoped human may open the pane only when the
    // lead session is in their company. Owner/admin (Scope::All) bypass. On a
    // mismatch (or an absent lead row) close with the SAME terminal 4404 an
    // unresolved pane gets — the human cannot tell "wrong company" from "no such
    // pane".
    if let Some(scope @ crate::scope::Scope::Company(_)) = human_scope {
        let lead_company = match crate::db::sessions::get(&state.pool, &resolved.lead_session).await {
            Ok(Some(row)) => row.company_id,
            _ => {
                close(&mut socket, CLOSE_NOT_RUNNING, "teammate pane not available").await;
                return;
            }
        };
        if !scope.sees(lead_company) {
            close(&mut socket, CLOSE_NOT_RUNNING, "teammate pane not available").await;
            return;
        }
    }

    let stream_key = teams::teammate_stream_key(&team, &member);

    // 3. Ensure the per-pane reader is running + enforce the subscriber cap. The
    //    stream is keyed by `{team}/{member}` with its own FIFO/log, so it never
    //    clobbers the lead's session stream.
    let stream = match state.pty_for_pane(&stream_key, &resolved.pane_id).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(team = %team, member = %member, error = %e, "team pty stream unavailable");
            close(&mut socket, close_code::ERROR, "stream unavailable").await;
            return;
        }
    };
    if stream.subscriber_count() >= state.config.ws.subscribers_per_session {
        close(&mut socket, close_code::AGAIN, "subscriber limit").await;
        return;
    }

    // 4. Subscribe FIRST so the broadcast receiver starts queueing live bytes,
    //    THEN read the full authoritative scrollback from tmux and send it as
    //    the seed. The fresh capture-pane covers the same ground as the in-memory
    //    replay buffer PLUS the rest of tmux's history-limit that the bounded
    //    ring would have evicted on a long-running pane — and tmux owns the
    //    persistent state, so a fresh tab after a web-app restart sees the same
    //    history the multiplexer is still holding. The in-memory replay ring is
    //    discarded for the WS path (still maintained by pty.rs for tail/preview).
    let (_replay, mut rx) = stream.subscribe();
    // A teammate pane is a TMUX-ONLY concept (Claude Agent Teams renders
    // teammates as `split-window` panes), so this path is pinned to the tmux
    // runtime by construction — no `runtime_for` lookup, no native branch. The
    // concrete `tmux` handle stays for the pane-scoped `resize_pane`; the
    // seed / history / meta reads go through the same pane-pinned
    // `TmuxRuntime`, which delegates to this exact handle.
    let tmux = Tmux::for_pane(&resolved.lead_session, &resolved.pane_id);
    let rt = crate::sessions::runtime::TmuxRuntime::on(
        None,
        &resolved.lead_session,
        Some(resolved.pane_id.clone()),
    );

    // 4a. Pre-seed Resize peek — mirrors `handle_socket`'s `peek_initial_resize`
    //     so the teammate's xterm geometry is applied to ITS pane BEFORE the
    //     seed capture lands. The teammate WS path is pane-scoped: pass
    //     `pane_scoped = true` so the resize hits `resize-pane -t %paneid`
    //     (not `resize-window`, which would re-flow all sibling panes — incl.
    //     the lead — to the teammate's narrower viewport). Per-session lock is
    //     keyed on the LEAD's session name so this serializes against the
    //     lead's input drain (one lock per tmux session, shared by every pane).
    //     A non-Resize first frame is dropped on the read-only teammate path:
    //     there's no input drain to enqueue it on, and the only inputs we
    //     legitimately accept are Resize anyway.
    //     See `.claude/peek-diff-audit.md` Deferred #2 and
    //     `.claude/team-lead-mobile-width-audit.md` for the full rationale.
    if peek_initial_resize(&mut socket, &state, &resolved.lead_session, &rt, Some(&tmux))
        .await
        .is_err()
    {
        return;
    }

    if !send_seed_then_done(&mut socket, &rt, &mut rx, &resolved.lead_session).await {
        return;
    }

    // 5. Read-only fan-out + ping loop. Inbound Resize frames ARE applied
    //    (pane-scoped, see 4a) so the teammate's xterm geometry stays in sync
    //    with the streamed bytes; every other inbound frame is dropped (the
    //    teammate WS is keystroke-read-only for this slice) and only refreshes
    //    the liveness timer.
    let mut last_inbound = Instant::now();
    // Auto-heal resync — mirrors the session path (see [`handle_socket`] and
    // [`RESYNC_SETTLE`]). A teammate pane is read-only but still reflows on a
    // viewport width change, so the same inline-TUI stale-row garble applies;
    // re-pushing a clean snapshot heals it.
    let mut resync_deadline: Option<Instant> = None;
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.set_missed_tick_behavior(MissedTickBehavior::Skip);
    ping.tick().await;

    loop {
        // Copy-by-value snapshot — no borrow held across the `select!`.
        let resync_tick = async {
            match resync_deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            inbound = socket.recv() => {
                match inbound {
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(Message::Text(t))) => {
                        last_inbound = Instant::now();
                        // Resize + Resync are the ONLY control frames we act on for
                        // the read-only teammate path. Resize keeps tmux's pane
                        // geometry synced with xterm's grid (drag, orientation
                        // flip) and arms a debounced auto-heal; Resync is the
                        // manual refresh. Everything else (Input/Key) is silently
                        // dropped per the read-only contract; malformed JSON is a
                        // no-op (the inbound-silence timer still ticks).
                        match serde_json::from_str::<ClientMsg>(t.as_str()) {
                            Ok(ClientMsg::Resize { cols, rows }) => {
                                let lock = state.lock_for(&resolved.lead_session);
                                let _guard = lock.lock().await;
                                if let Err(e) = tmux.resize_pane(cols, rows).await {
                                    tracing::debug!(
                                        team = %team,
                                        member = %member,
                                        error = %e,
                                        "teammate resize_pane failed"
                                    );
                                }
                                drop(_guard);
                                resync_deadline = Some(Instant::now() + RESYNC_SETTLE);
                            }
                            Ok(ClientMsg::Resync) => {
                                resync_deadline = Some(Instant::now());
                            }
                            // Copy-mode-over-web scrollback: a windowed, READ-ONLY
                            // capture answered inline. Fits the teammate read-only
                            // contract natively (pure read — no lock, no input
                            // drain), so it's the same arm as the session path.
                            Ok(ClientMsg::History {
                                req_id,
                                end_offset,
                                count,
                                ..
                            }) => {
                                send_history_window(
                                    &mut socket, &rt, req_id, end_offset, count,
                                )
                                .await;
                            }
                            _ => {}
                        }
                    }
                    // Any other inbound frame (Binary, Pong, stray Input
                    // shape) just refreshes the liveness timer.
                    Some(Ok(_)) => { last_inbound = Instant::now(); }
                }
            }
            // Debounced auto-heal resync — same clean-snapshot re-push as the
            // session path, scoped to this teammate pane.
            _ = resync_tick => {
                resync_deadline = None;
                if !send_seed_then_done(&mut socket, &rt, &mut rx, &resolved.lead_session).await {
                    break;
                }
            }
            outbound = rx.recv() => {
                match outbound {
                    Ok(chunk) => {
                        if socket.send(Message::Binary(chunk)).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        close(&mut socket, close_code::AGAIN, "too slow").await;
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ping.tick() => {
                if last_inbound.elapsed() > PONG_DEADLINE {
                    close(&mut socket, close_code::AWAY, "ping timeout").await;
                    break;
                }
                if socket.send(Message::Ping(Bytes::new())).await.is_err() {
                    break;
                }
            }
        }
    }
}

async fn handle_socket(
    mut socket: WebSocket,
    name: String,
    state: AppState,
    origin_ok: bool,
    human_scope: Option<crate::scope::Scope>,
) {
    if !origin_ok {
        close(&mut socket, close_code::POLICY, "origin not allowed").await;
        return;
    }

    // 1. First-frame auth: the OWNER's first inbound frame within 2s must be a
    //    valid `{"type":"auth","token":...}`. A human resolved from the cookie
    //    pre-upgrade is already authenticated — its first frame is still consumed
    //    (so a stray `{"type":"auth"}` is never injected as input) but not
    //    required to be a bearer.
    let first = match tokio::time::timeout(AUTH_TIMEOUT, socket.recv()).await {
        Ok(Some(Ok(Message::Text(t)))) => Some(t),
        _ => None,
    };
    let authed = match human_scope {
        Some(_) => true,
        None => first
            .as_deref()
            .map(|t| verify_auth_frame(&state, t))
            .unwrap_or(false),
    };
    if !authed {
        close(&mut socket, close_code::POLICY, "auth required").await;
        return;
    }
    if socket
        .send(Message::Text(Utf8Bytes::from_static(r#"{"type":"auth_ok"}"#)))
        .await
        .is_err()
    {
        return;
    }

    // 1a. Validate the session name BEFORE it reaches tmux / path use. The REST
    //     path (`sessions::*` handlers) gates names through `valid_name`; the
    //     WS path historically skipped this and trusted whatever the router
    //     captured. Mirror the REST gate so a leading `-`, shell meta, or
    //     overlong slug can never flow into `Tmux::new(&name)` or any FIFO
    //     path. Closing with POLICY (1008) matches the auth/origin idiom above.
    if !sessions::valid_name(&name) {
        close(&mut socket, close_code::POLICY, "bad name").await;
        return;
    }

    // 1b. P3b company gate. A scoped human may open only their own company's
    //     session terminal. Load the row and check BEFORE the liveness probe /
    //     subscribe / pty_for below, so no bytes and no existence signal leak; on
    //     a mismatch (or an absent row) close with the SAME terminal 4404 a
    //     stopped/nonexistent session gets — the human cannot distinguish "wrong
    //     company" from "no such session". Owner/admin (Scope::All, or no cookie)
    //     skip this entirely — behaviour-neutral, no extra query.
    if let Some(scope @ crate::scope::Scope::Company(_)) = human_scope {
        let company = match crate::db::sessions::get(&state.pool, &name).await {
            Ok(Some(row)) => row.company_id,
            _ => {
                close_owned(&mut socket, CLOSE_NOT_RUNNING, "session not running".to_string()).await;
                return;
            }
        };
        if !scope.sees(company) {
            close_owned(&mut socket, CLOSE_NOT_RUNNING, "session not running".to_string()).await;
            return;
        }
    }

    // 2. Up-front liveness check: if the session's terminal is gone (a `stopped`
    //    session — DB row survived a reboot but the pty did not), close with the
    //    explicit terminal code 4404 so the client STOPS reconnecting instead of
    //    storming this endpoint. This is logged at debug, not warn: a stopped
    //    session being opened is expected, not a server fault.
    //
    //    Runtime seam: resolved through `runtime_for`, which for the tmux
    //    runtime is the same local `has-session` probe `Tmux::new(&name)` did.
    //    An unresolvable runtime reads as "not running" — the same 4404 the
    //    client already knows how to handle.
    //    The gate asks the runtime TWICE on purpose. `alive()` is the historical
    //    check; `death()` is the backend's PROOF that the terminal is gone, and
    //    it is what closes the hole this endpoint had for the native runtime: a
    //    daemon whose pump could not attach (holder crashed) still held a
    //    perfectly coherent — and perfectly EMPTY — grid, so the attach seeded a
    //    blank screen and told the client everything was fine. A proven death
    //    must close 4404, which is the client's terminal "stopped" signal (it
    //    stops reconnecting and renders the Resume UI). A holder that is merely
    //    mid-reconnect proves nothing, so that path is untouched: the ready gate
    //    plus the attach-generation reseed already make it invisible.
    let verdict = match state.runtime_for(&name).await {
        Ok(rt) => attach_verdict(rt.alive().await, rt.death().await),
        Err(e) => {
            tracing::debug!(session = %name, error = %e, "ws closed: runtime unavailable");
            Err("session not running".to_string())
        }
    };
    if let Err(reason) = verdict {
        tracing::debug!(session = %name, reason = %reason, "ws closed: session not running");
        close_owned(&mut socket, CLOSE_NOT_RUNNING, reason).await;
        return;
    }

    // 2a. Agent Teams routing fix — if THIS session is hosting a team, pin the
    //     whole WS path (live stream + seed + send-keys + resize) to the LEAD's
    //     specific tmux pane id. Without this, every session-target tmux op
    //     resolves to whichever pane tmux thinks is "active", which Claude
    //     `split-window`s a teammate to be by default — so the user typing into
    //     `/focus/<lead>` would see the teammate's screen and their keystrokes
    //     would land in the teammate's pty (see [`teams::resolve_lead_pane`]).
    //     `None` for a non-team session preserves the historical session-target
    //     byte-for-byte (zero regression for single-pane sessions).
    let lead_pane_id: Option<String> = teams::resolve_lead_pane(&state, &name).await;

    // 3. Ensure the per-session reader is running and enforce the subscriber cap.
    //    When `lead_pane_id` is `Some`, build the stream PINNED to that pane id
    //    (replacing any cached stream still on the legacy session-target — see
    //    `for_lead_session`); otherwise the historical per-session stream is
    //    used unchanged.
    let stream = match lead_pane_id.as_deref() {
        Some(lp) => state.pty_for_lead(&name, lp).await,
        None => state.pty_for(&name).await,
    };
    let stream = match stream {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(session = %name, error = %e, "pty stream unavailable");
            close(&mut socket, close_code::ERROR, "stream unavailable").await;
            return;
        }
    };
    if stream.subscriber_count() >= state.config.ws.subscribers_per_session {
        // Recoverable, NOT permanent: the client reconnects silently
        // on its next visibility-visible event.
        close(&mut socket, close_code::AGAIN, "subscriber limit").await;
        return;
    }

    // 4. Subscribe FIRST so the broadcast receiver starts queueing live bytes,
    //    THEN read the full authoritative scrollback from tmux and send it as
    //    the seed. tmux owns the persistent pane state (history-limit = 50000
    //    lines), so a fresh browser tab — or one that comes back after the web
    //    app restarted — sees the same scrollback the multiplexer is holding,
    //    not just the in-memory replay ring's last 512 KB (which evicts on a
    //    busy session). See [`send_seed_then_done`] for the ANSI-coherence
    //    rationale and the replay_done boundary contract.
    //
    //    Build `tmux` against the LEAD pane if one was resolved above (so seed
    //    captures the lead's content, not whichever pane tmux thinks is active)
    //    — same byte-for-byte behaviour as today for non-team sessions.
    let (_replay, mut rx) = stream.subscribe();
    // Resolve the session's transport ONCE (local vs remote-host SSH) through
    // the same resolver `runtime_for` uses, so attach and every other call site
    // agree on where the session lives. A host that cannot be reached closes the
    // socket with that reason: it used to fall back to a LOCAL handle, which
    // seeded the viewer from the wrong machine.
    let transport: Option<Arc<crate::sessions::transport::Transport>> =
        match state.session_transport(&name).await {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(session = %name, error = %e, "ws closed: host unreachable");
                close(&mut socket, close_code::ERROR, "host unreachable").await;
                return;
            }
        };
    // Runtime seam. `runtime_for_attach` reproduces the exact four-way handle
    // the WS built before the seam — `(transport, lead_pane)` → `for_pane_on` /
    // `new_on` / `for_pane` / `new` — for the tmux runtime, and returns the
    // native holder for a native row (which is never remote and never a team
    // host, so both extras are inert there).
    let rt: Arc<dyn SessionRuntime> = match state
        .runtime_for_attach(&name, transport.clone(), lead_pane_id.clone())
        .await
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::warn!(session = %name, error = %e, "ws closed: runtime unavailable");
            close(&mut socket, close_code::ERROR, "runtime unavailable").await;
            return;
        }
    };
    // PANE-SCOPED resize target for an Agent-Teams LEAD. `resize-pane` is a
    // tmux-shaped op with no native analogue and is deliberately NOT on the
    // runtime trait, so the pre-seed peek keeps a concrete handle for it. `None`
    // for every non-team session (and for native, whose `resolve_lead_pane`
    // always answers `None`) — the runtime's window-scoped `resize` is used
    // then, byte-for-byte as before.
    let lead_tmux: Option<Tmux<'_>> = match (transport.as_deref(), lead_pane_id.as_deref()) {
        (Some(t), Some(lp)) => Some(Tmux::for_pane_on(t, &name, lp.to_string())),
        (None, Some(lp)) => Some(Tmux::for_pane(&name, lp.to_string())),
        (_, None) => None,
    };

    // 4a. Cursor-row-mismatch fix (Option A — server-side belt). Before the
    //    seed capture, peek up to one inbound frame within PRESEED_RESIZE_PEEK.
    //    If it's a Resize, apply it FIRST so the capture-pane visible covers
    //    the CLIENT'S geometry; otherwise hold it and re-queue after the input
    //    task exists (strict in-order delivery — never dropped). The companion
    //    client change batches `[auth, resize]` together so this peek almost
    //    always finds the resize within an RTT.
    let peeked = match peek_initial_resize(
        &mut socket,
        &state,
        &name,
        rt.as_ref(),
        lead_tmux.as_ref(),
    )
    .await
    {
        Ok(p) => p,
        Err(_) => return,
    };
    let held_first_frame = peeked.held;
    // The geometry the pty is at as far as THIS socket is concerned. See the
    // `Resize` arm below: a client that repeats it is not resizing anything.
    let mut socket_geom = peeked.applied;

    // Cross-session-leak catcher (instrumentation). Resolve the seed's tmux
    // target to the session tmux ACTUALLY maps it to; if that isn't this
    // session, the attach is about to seed/stream the WRONG pane — log hard
    // proof so a "text from another session got injected" report becomes a
    // grep-able journal line instead of an unverifiable hunch. Read-only.
    //
    // Runtime seam: this is a TMUX-shaped diagnostic (it compares against a
    // `supermux-<name>` tmux session name). `SessionRuntime::resolved_session_name`
    // defaults to `None` for any non-tmux runtime, so a native attach simply
    // has nothing to compare and the catcher stays silent.
    if let Some(actual) = rt.resolved_session_name().await {
        let expected = format!("supermux-{name}");
        if actual != expected {
            tracing::error!(
                session = %name,
                expected = %expected,
                actual = %actual,
                "WS attach target resolves to the WRONG tmux session — cross-session leak"
            );
        }
    }

    // 4b. Attach-generation watch (native runtime; `None` for tmux). It ticks
    //     when the backend LOST and re-acquired its terminal — a holder
    //     reconnect after a deploy or a lag-disconnect. The grid is rebuilt from
    //     the spool then, and the bytes that flowed during the gap are
    //     deliberately NOT replayed to subscribers (that would re-print
    //     history), so this socket's view is stale by exactly that gap. Every
    //     tick therefore schedules the same authoritative re-seed an explicit
    //     `Resync` does.
    let mut attach_gen = rt.attach_generation();

    if !send_seed_then_done(&mut socket, rt.as_ref(), &mut rx, &name).await {
        return;
    }
    // The seed WAITED for any in-flight replay (the runtime's ready gate), so it
    // already reflects the current generation — mark it seen. Without this, the
    // common "first attach after a daemon restart" case (the replay finishes
    // while the seed is being built) would immediately re-seed itself.
    if let Some(rx) = attach_gen.as_mut() {
        rx.borrow_and_update();
    }

    // 5. Per-session input task (typing-latency win #1 + #2). The recv branch
    //    below must NEVER `.await` a `tmux send-keys` fork inline — that
    //    head-of-line-blocks the OUTBOUND echo branch of the same `select!`. So
    //    parsed `ClientMsg`s are handed to a dedicated drain task over an mpsc
    //    queue: the recv branch does a non-blocking `send` and immediately loops
    //    back to service the echo. The drain task applies messages in ARRIVAL
    //    ORDER under the per-session lock (preserving keystroke ordering) and coalesces
    //    runs of `Input` into ONE `send-keys` (N forks → 1 during fast typing /
    //    key-repeat / paste bursts). The channel is unbounded: input frames are
    //    tiny and already rate-limited by the human at the keyboard; an unbounded
    //    queue means we never drop a keystroke under a momentary fork stall.
    //
    //    Pass the resolved `lead_pane_id` through so `apply_one` targets the
    //    lead pane explicitly — without it, send-keys would silently hit the
    //    active pane (typically a teammate post-split). The drain task
    //    inherits the routing for as long as this WS is open; a later WS
    //    attach re-resolves via the same `resolve_lead_pane` (pane ids can
    //    churn across team config writes).
    let (input_tx, input_rx) = mpsc::unbounded_channel::<ClientMsg>();
    let input_task = tokio::spawn(input_drain_loop(
        state.clone(),
        name.clone(),
        lead_pane_id.clone(),
        input_rx,
    ));

    // If `peek_initial_resize` held a non-resize first frame (rare — a stray
    // Input typed before WS open, a client Ping, an auth-after-auth), enqueue
    // it on the input task NOW so strict arrival order is preserved (it came
    // BEFORE any frame the loop below will read). An unbounded mpsc never
    // blocks; a send failure means the task already exited (teardown), in
    // which case the loop below will exit on its own.
    if let Some(held) = held_first_frame {
        let _ = input_tx.send(held);
    }

    // 6. Unified fan-out + client-read + ping loop (single task, no split — uses
    //    WebSocket's inherent recv/send).
    let mut last_inbound = Instant::now();
    // Auto-heal resync: when set, a clean snapshot is re-pushed once this
    // (absolute) deadline passes. Armed (debounced) on a client resize and
    // immediately on an explicit `Resync`. `None` = nothing pending. Recomputed
    // into a fresh timer each loop iteration; `sleep_until` is absolute so the
    // re-creation on every inbound/outbound/ping tick still fires at the same
    // instant. See [`RESYNC_SETTLE`] and [`send_seed_then_done`].
    let mut resync_deadline: Option<Instant> = None;
    let mut ping = tokio::time::interval(PING_EVERY);
    ping.set_missed_tick_behavior(MissedTickBehavior::Skip);
    ping.tick().await; // consume the immediate first tick

    loop {
        // `resync_deadline` is `Copy` (Option<Instant>), so this captures a
        // snapshot by value — no borrow held across the `select!`.
        let resync_tick = async {
            match resync_deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending::<()>().await,
            }
        };
        // The backend re-attached to its terminal (native holder reconnect).
        // Cancel-safe by contract (`watch::Receiver::changed`), so losing this
        // branch to another arm never drops a generation bump.
        let reattached = async {
            match attach_gen.as_mut() {
                Some(rx) => {
                    let _ = rx.changed().await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            inbound = socket.recv() => {
                match inbound {
                    Some(Ok(msg)) => {
                        last_inbound = Instant::now();
                        match msg {
                            Message::Text(t) => {
                                if let Ok(cmd) = serde_json::from_str::<ClientMsg>(t.as_str()) {
                                    match cmd {
                                        // Manual refresh: schedule an IMMEDIATE
                                        // resync. Not forwarded to the input drain
                                        // (no tmux side effect — the snapshot push
                                        // happens on this socket below).
                                        ClientMsg::Resync => {
                                            resync_deadline = Some(Instant::now());
                                        }
                                        // Auto-heal: the resize still flows to the
                                        // drain (it resizes tmux), AND we arm a
                                        // debounced resync so the post-resize view
                                        // self-heals. A drag keeps pushing the
                                        // deadline out → one resync at the final
                                        // geometry, not one per intermediate step.
                                        // A SAME-SIZE RESIZE IS NOT A RESIZE
                                        // (owner report: a doubled, spliced
                                        // footer hint on an interactive
                                        // question). Every attach used to carry
                                        // the SAME cols×rows two or three times
                                        // — batched with `auth`, pushed again on
                                        // `auth_ok`, pushed a third time by the
                                        // observer's first fit — and each one
                                        // re-forked `tmux resize-window`, whose
                                        // `refresh-client` makes tmux schedule a
                                        // redraw, which makes an inline TUI
                                        // re-emit its whole screen. Arming the
                                        // debounced re-seed on top of that lands
                                        // a full snapshot in the MIDDLE of the
                                        // repaint it caused, and a
                                        // cursor-relative repaint applied over a
                                        // re-seeded screen rewrites lines at the
                                        // wrong column with no erase.
                                        //
                                        // The client now sends one resize per
                                        // attach; this is the belt, because this
                                        // server serves older bundles and other
                                        // clients too. A geometry that genuinely
                                        // changed still resizes AND still arms
                                        // the auto-heal, unchanged.
                                        ClientMsg::Resize { cols, rows } => {
                                            if socket_geom != Some((cols, rows)) {
                                                socket_geom = Some((cols, rows));
                                                resync_deadline =
                                                    Some(Instant::now() + RESYNC_SETTLE);
                                                if input_tx.send(cmd).is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                        // Copy-mode-over-web: a windowed, READ-ONLY
                                        // scrollback capture answered inline on this
                                        // socket. NOT routed to the input drain and
                                        // NOT lock-taking — history is pure read, so
                                        // it satisfies the teammate read-only contract
                                        // with no special-casing. A ~2 ms capture-pane
                                        // fork; promote to a dedicated task only if
                                        // profiling shows live-tail stutter.
                                        ClientMsg::History {
                                            req_id,
                                            end_offset,
                                            count,
                                            ..
                                        } => {
                                            send_history_window(
                                                &mut socket, rt.as_ref(), req_id, end_offset,
                                                count,
                                            )
                                            .await;
                                        }
                                        // Everything else: non-blocking hand-off to
                                        // the drain task, which applies it in order.
                                        // A closed channel means the drain exited
                                        // (teardown) — break and tear down too.
                                        _ => {
                                            if input_tx.send(cmd).is_err() {
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            Message::Close(_) => break,
                            // Ping is auto-ponged by the transport; Pong/Binary
                            // just refresh the liveness timer above.
                            _ => {}
                        }
                    }
                    Some(Err(_)) | None => break,
                }
            }
            // Debounced auto-heal resync. Re-push the clean snapshot (same payload
            // as the attach seed: clear + alt-screen-aware capture, with the
            // pre-capture broadcast overlap drained) so the client repaints
            // coherently. `replay_done` is re-sent but the client treats it as an
            // idempotent no-op once already revealed.
            _ = resync_tick => {
                resync_deadline = None;
                if !send_seed_then_done(&mut socket, rt.as_ref(), &mut rx, &name).await {
                    break;
                }
            }
            // Holder reconnect: the grid was rebuilt from the spool, so this
            // socket missed everything printed during the gap. Schedule the
            // resync rather than pushing the seed inline — that reuses the one
            // snapshot path (and coalesces with a resize resync in flight).
            _ = reattached => {
                tracing::debug!(session = %name, "ws: backend re-attached — re-seeding");
                resync_deadline = Some(Instant::now());
            }
            outbound = rx.recv() => {
                match outbound {
                    Ok(chunk) => {
                        if socket.send(Message::Binary(chunk)).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Slow subscriber — drop it rather than stall fan-out.
                        close(&mut socket, close_code::AGAIN, "too slow").await;
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = ping.tick() => {
                if last_inbound.elapsed() > PONG_DEADLINE {
                    close(&mut socket, close_code::AWAY, "ping timeout").await;
                    break;
                }
                if socket.send(Message::Ping(Bytes::new())).await.is_err() {
                    break;
                }
            }
        }
    }

    // Teardown: dropping the sender signals the drain task to finish applying any
    // already-queued input (so a final "type then close" doesn't lose the text)
    // and then exit cleanly. We await it so the per-session lock is released and
    // no orphan task lingers past the socket.
    drop(input_tx);
    let _ = input_task.await;
}

/// One unit of work the drain task applies to tmux, in order. `Text` is a
/// coalesced run of one-or-more `Input` frames joined into a single literal send;
/// `Ctrl` is a single non-`Input` control frame (a named `Key`, a `Resize`, or a
/// no-op) that acts as a coalescing BOUNDARY.
enum Apply {
    /// A coalesced literal-text batch (≥1 `Input` frames joined). Never empty.
    Text(String),
    /// A single non-`Input` control frame that breaks the batch.
    Ctrl(ClientMsg),
}

/// Defense-in-depth "Option A" for the cursor-row-mismatch bug: peek ONE
/// inbound frame within [`PRESEED_RESIZE_PEEK`] BEFORE building the seed. If
/// it's a `Resize`, apply it to tmux so the seed's `capture-pane visible`
/// covers the CLIENT'S geometry (not tmux's default 80×24, which would land
/// fewer rows than xterm's grid and put the CUP at a row that maps to blank
/// space below the captured content). If it's any other frame (a stray Input,
/// a client Ping, etc.) we **hold** it and return it to the caller, which
/// re-queues it onto the input mpsc the moment that channel exists — strict
/// arrival-order delivery is preserved (no dropped keystrokes).
///
/// Paired with the client's `[auth, resize]` batched send (Option B in
/// `web/src/hooks/use-live-term.ts`); together they make the happy path
/// "resize-then-seed" instead of "seed-with-stale-geometry-then-resize".
///
/// What the pre-seed peek found on the wire.
#[derive(Default)]
struct PeekedFirstFrame {
    /// A non-resize first frame, to be re-queued once the input task exists.
    held: Option<ClientMsg>,
    /// The geometry the peek APPLIED to the pty, if it applied one.
    applied: Option<(u16, u16)>,
}

/// `pane` mirrors the same fork that [`apply_one`] makes: when the WS is
/// pinned to a tmux pane (Agent Teams lead OR teammate), the resize must hit
/// `resize-pane -t %id` so ONLY the subscribed pane is sized to the client's
/// geometry. Calling `resize-window` on a multi-pane lead window would reflow
/// every sibling pane to share the lead's xterm cols (`cols/N` per pane) —
/// see `.claude/team-lead-mobile-width-audit.md` for the full mechanism.
/// Non-team sessions pass `None` and take the runtime's window-scoped `resize`
/// (window == single pane, no reflow) — byte-for-byte the pre-seam behaviour.
/// `resize_pane` is deliberately absent from [`SessionRuntime`]: split-window
/// panes are a tmux-only concept, so the pane arm keeps a concrete [`Tmux`].
///
/// Returns `Ok(PeekedFirstFrame)`:
/// - `held: None` — peek timed out OR the peeked frame was a `Resize` we already
///   applied. Caller proceeds to seed at the (possibly resized) geometry.
/// - `held: Some(msg)` — a non-resize frame arrived; hold it so the caller can
///   enqueue it on the input task once that task's channel exists.
/// - `applied` — the geometry this peek put on the pty, so the caller can tell a
///   client REPEATING it (every attach used to send the same cols×rows two or
///   three times) from one that genuinely changed it.
/// - `Err(())` — the socket errored / closed mid-peek; caller should return
///   (the connection is already done).
///
/// Cost on the "no client ever resizes" path: ≤150 ms wall-clock added to
/// first paint. Cost on the typical path (client sends auth+resize together):
/// ≈ one network RTT (microseconds on a LAN).
async fn peek_initial_resize(
    socket: &mut WebSocket,
    state: &AppState,
    name: &str,
    rt: &dyn SessionRuntime,
    pane: Option<&Tmux<'_>>,
) -> Result<PeekedFirstFrame, ()> {
    let inbound = match tokio::time::timeout(PRESEED_RESIZE_PEEK, socket.recv()).await {
        // Peek window expired. Common when the client never sends a resize
        // (legacy/test client) or hasn't finished its first paint yet.
        Err(_) => return Ok(PeekedFirstFrame::default()),
        // Socket closed cleanly or errored: tear down.
        Ok(None) | Ok(Some(Err(_))) | Ok(Some(Ok(Message::Close(_)))) => return Err(()),
        Ok(Some(Ok(msg))) => msg,
    };
    let text = match inbound {
        Message::Text(t) => t,
        // Ping is auto-ponged by the transport; Binary/Pong on the client→server
        // direction aren't part of the wire protocol. Treat as "no resize seen"
        // — don't hold (nothing to apply), don't drop a real input.
        _ => return Ok(PeekedFirstFrame::default()),
    };
    let cmd = match serde_json::from_str::<ClientMsg>(text.as_str()) {
        Ok(c) => c,
        // Malformed JSON: same as "no resize". Don't hold; the client will
        // either keep talking or we'll close on inbound-silence.
        Err(_) => return Ok(PeekedFirstFrame::default()),
    };
    match cmd {
        ClientMsg::Resize { cols, rows } => {
            // Apply the resize INLINE under the per-session lock — matches the
            // contract `apply_one` follows on the live input path. No
            // input drain task exists yet, so taking the lock here cannot
            // deadlock against it. A failure is logged and ignored so the
            // attach still proceeds (the seed degrades to tmux's current size
            // — same as the no-peek world).
            let lock = state.lock_for(name);
            let _guard = lock.lock().await;
            let res = match pane {
                Some(tmux) => tmux.resize_pane(cols, rows).await,
                None => rt.resize(cols, rows).await,
            };
            if let Err(e) = res {
                tracing::debug!(session = %name, error = %e, "pre-seed resize failed");
            }
            Ok(PeekedFirstFrame {
                held: None,
                applied: Some((cols, rows)),
            })
        }
        // Any other first-frame-after-auth (Input typed before WS open, a
        // client Ping, etc.) is held; the caller queues it onto the input
        // task's mpsc the moment that channel exists. Strict in-order
        // delivery: nothing was applied between auth and this frame, and the
        // queue is drained in arrival order under the per-session lock.
        other => Ok(PeekedFirstFrame {
            held: Some(other),
            applied: None,
        }),
    }
}

/// Build the attach seed from tmux's authoritative pane state — full primary
/// scrollback AND the current visible screen, properly framed so xterm.js's
/// two-buffer model lines up with tmux's. Send as one Binary frame, then the
/// `replay_done` Text boundary the client uses to reveal its viewport. Returns
/// false on a socket-send failure (the caller should return).
///
/// **Why this is alt-screen-aware (the bug history)** — an earlier revision
/// dumped `capture-pane -p -e -S - -E -` as one flat stream prefixed with
/// `\x1b[2J\x1b[3J\x1b[H`. That works for shell sessions (no alt buffer in
/// play) but corrupts a TUI session (Claude Code's alt-screen mode): tmux's
/// capture-pane DOES NOT emit the `\x1b[?1049h` enter-alt-screen marker
/// between primary scrollback and the alt-screen visible portion, so xterm
/// landed the captured cells in whichever buffer was currently active and
/// the cursor sat at the end of the captured block rather than at Claude's
/// TUI prompt. Symptoms: splash banner stacked 2–3× (past Claude relaunches
/// in primary scrollback) and typed echo painting on the wrong row.
///
/// [`Tmux::capture_history_with_alt_screen_aware_visible`] models the two
/// buffers explicitly: in primary mode it returns the flat capture (correct
/// without alt-screen escapes); in alt-screen mode it splits the capture
/// into history (PRIMARY scrollback) + `\x1b[?1049h\x1b[2J\x1b[H` (enter
/// ALT, clear, home) + visible (ALT buffer) + `\x1b[<row>;<col>H` (restore
/// cursor where tmux says). Writing that onto a fresh `term.reset()`
/// reproduces tmux's state — both buffers populated, cursor where Claude
/// expects it, and the user can scroll up natively to see history.
///
/// **CALL AFTER `stream.subscribe()`** so the broadcast receiver is already
/// queueing live bytes — that way the snapshot covers tmux up to ~now and the
/// queued bytes drain in order BEHIND it. A byte that lands in both (captured
/// AND broadcast) repaints harmlessly: the snapshot is a complete ANSI state
/// and the live drain appends whole chunks, so no escape sequence is torn
/// across the seed boundary.
///
/// A capture failure (rare — tmux command contention) degrades to no seed:
/// the client still attaches and sees live output from this point. The
/// `replay_done` boundary is ALWAYS sent so the client's "hide viewport until
/// the snapshot lands, then jump to bottom + reveal in one paint" gate is
/// released even when nothing seeded.
/// Discard the pre-capture OVERLAP from a freshly-subscribed broadcast receiver.
///
/// The WS attach `subscribe()`s BEFORE it captures the seed (so the live fan-out
/// can't lose a byte that streams mid-capture). But that means every byte the
/// pane emits between `subscribe()` and the capture finishing is delivered
/// TWICE: once baked into the `capture-pane` seed snapshot, and again as the
/// first queued live bytes. Forwarding both double-renders that window — plain
/// output prints duplicate lines, a TUI's cursor-relative redraw applied on top
/// of the seeded screen blanks/garbles text. (The "double lines / missing text,
/// fixed by reload" bug.)
///
/// Call this immediately AFTER the capture and BEFORE the fan-out loop: it drains
/// EXACTLY the messages queued at call time (`rx.len()` snapshot) so live bytes
/// that arrive *after* the snapshot — i.e. produced after the capture point —
/// are preserved and stream normally. Returns `(chunks, bytes)` discarded for
/// instrumentation. A `Lagged`/`Closed`/`Empty` `try_recv` stops the drain.
fn drain_queued_overlap(rx: &mut tokio::sync::broadcast::Receiver<Bytes>) -> (usize, usize) {
    let queued = rx.len();
    let mut chunks = 0usize;
    let mut bytes = 0usize;
    for _ in 0..queued {
        match rx.try_recv() {
            Ok(chunk) => {
                chunks += 1;
                bytes += chunk.len();
            }
            Err(_) => break,
        }
    }
    (chunks, bytes)
}

async fn send_seed_then_done(
    socket: &mut WebSocket,
    rt: &dyn SessionRuntime,
    rx: &mut tokio::sync::broadcast::Receiver<Bytes>,
    name: &str,
) -> bool {
    let body = rt.seed().await.ok();
    // The capture above is the seed's authoritative snapshot of tmux up to NOW.
    // Every byte the broadcast queued between `subscribe()` and this point is
    // ALSO baked into that snapshot — discard the queued copies so the live
    // fan-out doesn't re-render the overlap (the "double lines / missing text,
    // fixed by reload" bug). `drain_queued_overlap` drains only what's queued at
    // THIS instant; bytes produced after the capture stay queued and stream
    // normally behind the seed.
    let (overlap_chunks, overlap_bytes) = drain_queued_overlap(rx);
    let seed_bytes = body.as_ref().map(|b| b.len()).unwrap_or(0);
    tracing::debug!(
        session = %name,
        seed_bytes,
        overlap_chunks,
        overlap_bytes,
        "WS seed sent; discarded pre-capture broadcast overlap"
    );
    if let Some(body) = body {
        if !body.is_empty()
            && socket
                .send(Message::Binary(Bytes::from(body)))
                .await
                .is_err()
        {
            return false;
        }
    }
    // Copy-mode-over-web boundary init: hand the client tmux's authoritative
    // `history_size` + `pane_width` so it can anchor the seam between the live
    // band (owned by xterm) and the scrollback above it (owned by tmux) before
    // any `history` request. One extra read-only `display-message` fork. Old
    // clients ignore unknown text frames, so this is a safe additive frame that
    // precedes `replay_done`. A probe failure degrades to size 0 / width 0 (the
    // client treats it as "no history yet" and re-inits on the next resync).
    {
        let (history_size, cols) = rt.history_meta().await;
        let meta = serde_json::json!({
            "type": "attach_meta",
            "history_size": history_size,
            "cols": cols,
        });
        if socket
            .send(Message::Text(meta.to_string().into()))
            .await
            .is_err()
        {
            return false;
        }
    }
    socket
        .send(Message::Text(Utf8Bytes::from_static(
            r#"{"type":"replay_done"}"#,
        )))
        .await
        .is_ok()
}

/// Answer a [`ClientMsg::History`] inline on the socket. Read-only: a windowed
/// `capture-pane` over the session's transport, serialized to the `history`
/// response frame. The `req_id` echoes back so the client can discard a fling's
/// stale replies (it keeps only the newest inflight). On a capture error we
/// still send a `history` frame carrying `error:true` so the client can schedule
/// a backoff retry / fall back to the seed rather than hang waiting.
async fn send_history_window(
    socket: &mut WebSocket,
    rt: &dyn SessionRuntime,
    req_id: u32,
    end_offset: i64,
    count: u32,
) {
    let payload = match rt.history_window(end_offset, count).await {
        Ok(w) => serde_json::json!({
            "type": "history",
            "req_id": req_id,
            "history_size": w.history_size,
            "start_offset": w.start_offset,
            "end_offset": w.end_offset,
            "hit_top": w.hit_top,
            "cols": w.cols,
            "at_limit": w.at_limit,
            "rows": w.rows,
        }),
        Err(_) => serde_json::json!({
            "type": "history",
            "req_id": req_id,
            "rows": [],
            "error": true,
            "hit_top": false,
        }),
    };
    let _ = socket.send(Message::Text(payload.to_string().into())).await;
}

/// Pure coalescing planner (typing-latency win #2) — single source of the
/// ordering+batching contract, exercised directly by the unit tests. Folds a
/// drained run of arrival-ordered `ClientMsg`s into the minimal sequence of
/// [`Apply`] ops: CONTIGUOUS `Input` frames join into ONE `Text` (N forks → 1),
/// and every non-`Input` frame is emitted as its own `Ctrl` boundary that flushes
/// any pending `Text` BEFORE it. The output order matches the input order
/// exactly, so strict in-order delivery is preserved (type "abc"→"abc"; an Enter
/// after text submits after the text; a multi-line paste stays contiguous).
///
/// `Resize` coalesce (server-side liveness fix). A contiguous run of `Resize`
/// frames collapses to the LAST one because tmux window geometry is idempotent
/// on last write. Without this, a single drag-resize gesture fires 10+ resize
/// frames in <100ms (via the client-side `ResizeObserver`); each one shells out
/// a fresh `tmux resize-window` subprocess that backs up the per-session lock
/// behind `apply_one`, which then starves typed-character `Input` frames queued
/// behind it — the user sees their letters disappear and (under enough load)
/// the server can be DoS'd into a 1006 reconnect storm. Coalescing is ONLY
/// applied to a CONTIGUOUS run: any `Input` / `Key` between two resizes breaks
/// the run, so the earlier resize survives at its position and the typed bytes
/// hit tmux at the correct geometry boundary.
fn plan_applies(msgs: impl IntoIterator<Item = ClientMsg>) -> Vec<Apply> {
    let mut plan: Vec<Apply> = Vec::new();
    let mut pending = String::new();
    for msg in msgs {
        match msg {
            ClientMsg::Input { data } => pending.push_str(&data),
            other => {
                if !pending.is_empty() {
                    plan.push(Apply::Text(std::mem::take(&mut pending)));
                }
                // Resize-coalesce: if the just-prior op is also a Resize (and
                // nothing — Text/Key/etc. — has flushed in between), drop it.
                // Last-write-wins is semantically correct for tmux geometry.
                if matches!(other, ClientMsg::Resize { .. })
                    && matches!(plan.last(), Some(Apply::Ctrl(ClientMsg::Resize { .. })))
                {
                    plan.pop();
                }
                plan.push(Apply::Ctrl(other));
            }
        }
    }
    if !pending.is_empty() {
        plan.push(Apply::Text(pending));
    }
    plan
}

/// Per-session input drain (typing-latency win #1 + #2). Owns the mpsc receiver;
/// applies messages in arrival order under the per-session lock, COALESCING runs
/// of `Input` into a single `send-keys` so fast typing / key-repeat / paste
/// bursts cost one fork instead of N. Coalescing NEVER crosses a non-`Input`
/// boundary (a named `Key`, a `Resize`, etc.): the buffered `Input` batch is
/// flushed first, THEN that message is applied — strict in-order delivery is
/// preserved (type "abc"→"abc"; an Enter after text submits after the text).
/// Exits when the channel closes (socket teardown), after draining what's left.
///
/// `lead_pane_id` is the Agent Teams routing pin (see [`handle_socket`]):
/// `Some(%id)` when the session is hosting a team — every tmux op in `apply_one`
/// targets that pane explicitly so keystrokes can't be silently misrouted to
/// the active pane (typically a teammate post-split). `None` for a non-team
/// session keeps the historical session-target behaviour byte-for-byte.
async fn input_drain_loop(
    state: AppState,
    name: String,
    lead_pane_id: Option<String>,
    mut rx: mpsc::UnboundedReceiver<ClientMsg>,
) {
    // Reused across wakeups to avoid a per-burst allocation.
    let mut run: Vec<ClientMsg> = Vec::new();
    // Per-session last-prompt buffer: accumulates typed bytes until a CR/LF
    // commits one prompt to the DB (driving the focus-screen recall affordance).
    // See `consume_last_prompt` for the submission/clear rules; capped at
    // LAST_PROMPT_BUF_CAP to bound memory if the user pastes without submitting.
    let mut prompt_buf: String = String::new();
    while let Some(first) = rx.recv().await {
        // Greedily drain every frame already queued so a fast burst is coalesced
        // in one planning pass (non-blocking `try_recv` until the queue empties).
        run.clear();
        run.push(first);
        while let Ok(next) = rx.try_recv() {
            run.push(next);
        }
        for op in plan_applies(run.drain(..)) {
            // Capture the user's last prompt for the recall affordance BEFORE the
            // op goes to tmux: each Text/Input chunk feeds the buffer, named keys
            // (Enter / C-c / C-u) gate commit/clear.
            if let Some(prompt) = inspect_for_prompt(&mut prompt_buf, &op) {
                match db::sessions::set_last_send(&state.pool, &name, &prompt).await {
                    Ok((preview, at)) => {
                        sessions::lifecycle::broadcast_send(&state, &name, &preview, at);
                    }
                    Err(e) => {
                        tracing::debug!(session = %name, error = %e, "set_last_send (WS) failed");
                    }
                }
            }
            apply_one(&state, &name, lead_pane_id.as_deref(), op).await;
        }
    }
}

/// One named key through the real input path, for tests of who may write when.
#[cfg(test)]
pub(crate) async fn press_for_test(state: &AppState, name: &str, key: &str) {
    apply_one(state, name, None, Apply::Ctrl(ClientMsg::Key { data: key.into() })).await;
}

/// Cap for the per-session last-prompt buffer. Sized at 2× the DB cap
/// (`db::sessions::LAST_SEND_TEXT_MAX_CHARS`) so a long paste survives intact up
/// to that cap with a little slack; the cap only exists to bound memory if a
/// client streams Input bytes without ever submitting (paste storm, broken
/// client). When full, new bytes are dropped — we don't try to be clever about
/// which end (the surviving half would be a garbled mix of two prompts anyway).
const LAST_PROMPT_BUF_CAP: usize = 16_384;

/// Per-op tap on the input drain that maintains the rolling last-prompt buffer
/// and returns `Some(prompt)` when the op commits a submission. The op still
/// flows to tmux unchanged; this is read-only side-channel capture.
///
/// Commit rules:
/// - A `\r` or `\n` byte inside a Text/Input chunk commits the buffered prefix.
/// - A named `Key { data: "Enter" | "C-m" | "C-j" }` commits whatever is buffered.
///
/// Clear-without-commit rules:
/// - A `\x03` (Ctrl-C) or `\x15` (Ctrl-U) byte clears the buffer.
/// - A named `Key { data: "C-c" | "C-u" }` clears the buffer.
///
/// Sanitisation: control bytes other than `\n` and `\t` are stripped from the
/// returned prompt; the result is truncated to 200 chars to match the DB cap.
/// Empty (whitespace-only) prompts are NOT committed — pressing Enter on an
/// empty buffer is a no-op for recall purposes.
fn inspect_for_prompt(buf: &mut String, op: &Apply) -> Option<String> {
    match op {
        Apply::Text(text) | Apply::Ctrl(ClientMsg::Input { data: text }) => {
            consume_last_prompt(buf, text)
        }
        Apply::Ctrl(ClientMsg::Key { data }) => {
            let lower = data.to_ascii_lowercase();
            if lower == "enter" || lower == "c-m" || lower == "c-j" {
                let committed = sanitise_prompt(buf);
                buf.clear();
                if committed.is_empty() {
                    None
                } else {
                    Some(committed)
                }
            } else if lower == "c-c" || lower == "c-u" {
                buf.clear();
                None
            } else {
                None
            }
        }
        Apply::Ctrl(_) => None,
    }
}

/// Walks `text` char-by-char, mutating `buf` and tracking the LATEST committed
/// prompt within this single chunk (a paste like `"a\rb\rc"` returns the
/// non-empty `b` if it's the last non-empty submission; `c` survives in `buf`
/// uncommitted). Returns `None` if nothing was committed.
fn consume_last_prompt(buf: &mut String, text: &str) -> Option<String> {
    let mut last_committed: Option<String> = None;
    for ch in text.chars() {
        match ch {
            '\x03' | '\x15' => {
                // Ctrl-C / Ctrl-U inline → discard pending prompt.
                buf.clear();
            }
            '\r' | '\n' => {
                let committed = sanitise_prompt(buf);
                buf.clear();
                if !committed.is_empty() {
                    last_committed = Some(committed);
                }
            }
            _ => {
                if buf.len() + ch.len_utf8() <= LAST_PROMPT_BUF_CAP {
                    buf.push(ch);
                }
                // else: silently drop. The spec calls for head-drop but tail-drop
                // is simpler and the edge case (>4 KB without submit) is so rare
                // that the surviving half would be garbage either way.
            }
        }
    }
    last_committed
}

/// Matches CSI escape sequences (e.g. `\x1b[A` from Up, `\x1b[1;5C` from Ctrl-Right)
/// and SS3 sequences (e.g. `\x1bOA` — xterm.js emits these in application-cursor
/// mode). Stripping these as whole units is necessary because the ESC byte itself
/// is a control char (filtered below) but the trailing `[A` / `OA` are plain
/// printable bytes that would otherwise survive into the recall text.
///
/// `pub(crate)` so other modules (`sessions::recall`) can reuse the same regex
/// for defense-in-depth scrubbing of historical transcript text.
pub(crate) static ANSI_RECALL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\x1b(?:\[[0-9;?]*[ -/]*[@-~]|O[A-Z])").unwrap());

/// Strip ANSI escapes + non-newline/tab control chars and trim. Does NOT
/// truncate — callers apply their own cap (`db::sessions::LAST_SEND_TEXT_MAX_CHARS`
/// at the DB boundary, `PROMPT_MAX_CHARS` at the recall wire). Pulled out of
/// the WS-side `sanitise_prompt` so it can be reused by `sessions::recall`
/// for transcript-derived text without re-implementing the regex.
pub(crate) fn sanitise_text(raw: &str) -> String {
    let stripped = ANSI_RECALL_RE.replace_all(raw, "");
    stripped
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect::<String>()
        .trim()
        .to_string()
}

/// WS-side recall capture: strip noise, then clamp to the DB column's cap.
fn sanitise_prompt(raw: &str) -> String {
    sanitise_text(raw)
        .chars()
        .take(db::sessions::LAST_SEND_TEXT_MAX_CHARS)
        .collect()
}

/// Apply a single planned op to tmux under the per-session lock (acquire session
/// lock). A coalesced `Text` batch routes through the
/// existing [`Tmux::send_text`] (which keeps the ≤[`PASTE_THRESHOLD`] literal
/// `send-keys` path and the paste-buffer fallback for large merges); a `Ctrl`
/// boundary applies the named key / resize / no-op as before.
///
/// When `lead_pane_id` is `Some` (the session is hosting an Agent Team), the
/// tmux handle is built with `Tmux::for_pane` so send-keys/resize hit the
/// LEAD's pane explicitly. Without this pin tmux resolves `-t supermux-<name>`
/// to the active pane (= a teammate after Claude splits) and silently steals
/// the keystrokes — the multi-bug fix this whole code path is paired with.
///
/// `Resize` semantics fork on `lead_pane_id`:
///
/// - **Non-team (`None`):** `tmux.resize` → `resize-window` (window-scoped),
///   unchanged. The session window contains exactly one pane, so window-scoped
///   and pane-scoped collapse to the same op.
/// - **Team lead (`Some(%id)`):** `tmux.resize_lead_pane` → grow the shared
///   window, THEN `resize-pane -t %id`. The lead's xterm shows ONLY the lead pane
///   (teammates render through their own teammate WS), so the client's `cols×rows`
///   is the LEAD PANE's viewport, not the whole window's. A team window is
///   `window-size manual`, so bare `resize-pane` can't widen the lead past the
///   frozen window — it stays narrow while the browser is wide and stale
///   wide-layout cells never clear (garbled/unreadable). `resize_lead_pane` first
///   grows the window to `cols + teammate-column`, then pins the lead to exactly
///   `cols×rows` (a plain `resize-window` instead would split the window across N
///   panes so the lead lands at ≈`cols/N` — the `.claude/team-lead-mobile-width-
///   audit.md` bug). Teammates keep their own per-pane geometry via the teammate
///   WS (see [`handle_team_socket`]'s `Resize` arm) and reclaim their viewport on
///   their next ResizeObserver tick.
///
/// [`PASTE_THRESHOLD`]: crate::sessions::tmux::PASTE_THRESHOLD
async fn apply_one(state: &AppState, name: &str, lead_pane_id: Option<&str>, op: Apply) {
    // Runtime seam. A TEAM LEAD (`lead_pane_id = Some`) stays on the concrete
    // pane-pinned `Tmux`: its ops are pane-scoped tmux concepts
    // (`resize_lead_pane` grows the shared window then pins the pane) that have
    // no native analogue, and a native session can never be a team host. Every
    // other session — i.e. the entire single-pane path, which is where the
    // native runtime lives — dispatches through `runtime_for`.
    //
    // The runtime is resolved BEFORE the lock so a cache-miss DB read is never
    // held across the per-session mutex the input drain serializes on.
    let rt = match lead_pane_id {
        Some(_) => None,
        None => match state.runtime_for(name).await {
            Ok(rt) => Some(rt),
            Err(e) => {
                tracing::debug!(session = %name, error = %e, "ws input: runtime unavailable");
                return;
            }
        },
    };
    let lock = state.lock_for(name);
    let _guard = lock.lock().await;
    // On record before it is written, under the lock the stale-menu close takes.
    match &op {
        Apply::Text(text) => sessions::login::note_input(name, text),
        Apply::Ctrl(ClientMsg::Input { data } | ClientMsg::Key { data }) => {
            sessions::login::note_input(name, data)
        }
        Apply::Ctrl(_) => {}
    }
    let res = match (lead_pane_id, rt) {
        (Some(lp), _) => {
            let tmux = Tmux::for_pane(name, lp.to_string());
            match op {
                Apply::Text(text) => tmux.send_text(&text).await,
                Apply::Ctrl(ClientMsg::Input { data }) => tmux.send_text(&data).await,
                Apply::Ctrl(ClientMsg::Key { data }) => tmux.send_key(&data).await,
                // A team lead must GROW the shared window before pinning the
                // lead pane to the client's geometry — bare resize-pane clamps
                // to the frozen (manual) window width, leaving the browser xterm
                // wider than the pane and the render garbled.
                Apply::Ctrl(ClientMsg::Resize { cols, rows }) => {
                    tmux.resize_lead_pane(cols, rows).await
                }
                Apply::Ctrl(
                    ClientMsg::Auth { .. }
                    | ClientMsg::Ping
                    | ClientMsg::Resync
                    | ClientMsg::History { .. },
                ) => Ok(()),
            }
        }
        (None, Some(rt)) => match op {
            Apply::Text(text) => rt.send_text(&text).await,
            Apply::Ctrl(ClientMsg::Input { data }) => rt.send_text(&data).await,
            Apply::Ctrl(ClientMsg::Key { data }) => rt.send_key(&data).await,
            // Window-scoped resize — byte-for-byte unchanged for a single-pane
            // session (window == pane).
            Apply::Ctrl(ClientMsg::Resize { cols, rows }) => rt.resize(cols, rows).await,
            // Auth-after-auth, client Ping, Resync, and History are no-ops on
            // the input path. Resync and History never reach here in practice —
            // the main loop intercepts both before the input hand-off (History
            // is answered inline by `send_history_window`) — but a stray one is
            // a harmless no-op (no runtime side effect: the snapshot / history
            // push happens on the socket).
            Apply::Ctrl(
                ClientMsg::Auth { .. }
                | ClientMsg::Ping
                | ClientMsg::Resync
                | ClientMsg::History { .. },
            ) => Ok(()),
        },
        // Unreachable: `rt` is `None` only when `lead_pane_id` is `Some`, which
        // the first arm consumes.
        (None, None) => Ok(()),
    };
    if let Err(e) = res {
        tracing::debug!(session = %name, error = %e, "ws input → runtime failed");
    }
}

/// Constant-time validation of the first-frame auth message.
pub(crate) fn verify_auth_frame(state: &AppState, text: &str) -> bool {
    match serde_json::from_str::<ClientMsg>(text) {
        Ok(ClientMsg::Auth { token }) => constant_time_eq::constant_time_eq(
            token.as_bytes(),
            state.config.auth_token.as_bytes(),
        ),
        _ => false,
    }
}

/// Origin allowlist: `localhost`, `127.0.0.1`/`::1`, the bind/extra-bind
/// IPs, private-LAN IPv4, and Tailscale MagicDNS (`*.ts.net`). A *missing* Origin
/// header means a non-browser client (native app / curl) — allowed; browsers
/// always send Origin, so cross-site requests are caught.
pub(crate) fn origin_allowed(state: &AppState, headers: &HeaderMap) -> bool {
    let origin = match headers.get(header::ORIGIN) {
        None => return true,
        Some(v) => match v.to_str() {
            Ok(s) => s,
            Err(_) => return false,
        },
    };
    let host = match url::Url::parse(origin).ok().and_then(|u| u.host_str().map(str::to_string)) {
        Some(h) => h,
        None => return false,
    };

    host == "localhost"
        || host == "127.0.0.1"
        || host == "::1"
        || host.ends_with(".ts.net")
        || is_private_lan(&host)
        || matches_bind_host(state, &host)
        || state.config.extra_origins.iter().any(|o| o == &host)
        // P3d: a configured per-company tunnel host (`<slug>.<base_domain>`, in
        // `company_hosts`) is auto-considered an allowed WS Origin, so an operator
        // never has to duplicate it into `extra_origins` — the same map that binds
        // Host→company for login is the single source of truth for the Origin gate.
        || state.human_auth_cfg().host_entry(&host).is_some()
}

/// Private-range IPv4 (RFC1918) or link-local — i.e. a LAN address. (Loopback is
/// matched by string above; we deliberately avoid `is_loopback`-style bypasses on
/// the auth path.)
fn is_private_lan(host: &str) -> bool {
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_private() || v4.is_link_local(),
        _ => false,
    }
}

/// Allow the server's own bind IP and any configured extra-bind IP as an Origin.
fn matches_bind_host(state: &AppState, host: &str) -> bool {
    state.config.bind.ip().to_string() == host
        || state
            .config
            .extra_binds
            .iter()
            .any(|a| a.ip().to_string() == host)
}

/// Send a close frame, swallowing transport errors (we're tearing down anyway).
/// May this attach proceed? `Err(reason)` means close [`CLOSE_NOT_RUNNING`].
///
/// Pure so the rule is testable without a live socket — and the rule is the one
/// that failed in production: a native session whose holder had crashed still
/// answered every capture (from an EMPTY grid the pump never got to fill), so
/// the attach seeded a blank screen, sent `replay_done`, and left the user
/// looking at a coherent-looking dead terminal with no way back. A backend that
/// can PROVE its terminal is gone must close 4404, which is the client's
/// terminal signal: stop reconnecting, render the stopped/Resume screen.
///
/// A holder that is merely between two connections proves nothing ([`death`]
/// answers `None` there), so an ordinary reconnect still attaches and is healed
/// by the ready gate + the attach-generation reseed.
///
/// [`death`]: crate::sessions::runtime::SessionRuntime::death
fn attach_verdict(
    alive: bool,
    death: Option<crate::sessions::runtime::TerminalDeath>,
) -> Result<(), String> {
    match death {
        Some(d) => Err(d.reason),
        None if !alive => Err("session not running".to_string()),
        None => Ok(()),
    }
}

/// [`close`] with a reason built at runtime. Clients switch on the CODE — the
/// reason is for the human reading devtools or a server log — so it is clamped
/// to the 123 BYTES a close frame allows (a longer one is protocol-invalid and
/// would cost the client the code it actually needs).
async fn close_owned(socket: &mut WebSocket, code: u16, mut reason: String) {
    const MAX_CLOSE_REASON: usize = 123;
    if reason.len() > MAX_CLOSE_REASON {
        let mut end = MAX_CLOSE_REASON;
        while end > 0 && !reason.is_char_boundary(end) {
            end -= 1;
        }
        reason.truncate(end);
    }
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: Utf8Bytes::from(reason),
        })))
        .await;
}

pub(crate) async fn close(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: Utf8Bytes::from_static(reason),
        })))
        .await;
}

#[cfg(test)]
mod coalesce_tests {
    //! Typing-latency win #2: the [`plan_applies`] coalescing contract. Pins that
    //! contiguous `Input` runs join into ONE send (N forks → 1) while strict
    //! arrival order is preserved across every non-`Input` boundary.

    use super::*;

    fn input(s: &str) -> ClientMsg {
        ClientMsg::Input { data: s.to_string() }
    }
    fn key(s: &str) -> ClientMsg {
        ClientMsg::Key { data: s.to_string() }
    }

    /// Render a plan into a compact, assertable trace: a `Text` batch becomes
    /// `"=<joined>"`, a `Ctrl` becomes `"K:<key>"` / `"R:<c>x<r>"` / `"X"`.
    fn trace(plan: &[Apply]) -> Vec<String> {
        plan.iter()
            .map(|op| match op {
                Apply::Text(t) => format!("={t}"),
                Apply::Ctrl(ClientMsg::Key { data }) => format!("K:{data}"),
                Apply::Ctrl(ClientMsg::Resize { cols, rows }) => format!("R:{cols}x{rows}"),
                Apply::Ctrl(_) => "X".to_string(),
            })
            .collect()
    }

    #[test]
    fn contiguous_inputs_coalesce_into_one_send() {
        // Fast typing "a","b","c" arriving together → a single joined send (one
        // fork), bytes in order → "abc".
        let plan = plan_applies([input("a"), input("b"), input("c")]);
        assert_eq!(trace(&plan), vec!["=abc"]);
    }

    #[test]
    fn enter_after_text_submits_after_the_text() {
        // The named Enter must NOT merge into the text batch, and must come AFTER
        // it — typing then submit preserves order.
        let plan = plan_applies([input("ls"), input(" -la"), key("Enter")]);
        assert_eq!(trace(&plan), vec!["=ls -la", "K:Enter"]);
    }

    #[test]
    fn interleaved_named_keys_split_batches_preserving_order() {
        // text → Esc → text → Enter: two separate text batches, the named keys at
        // their exact positions; nothing reordered, nothing merged across a Key.
        let plan = plan_applies([
            input("vi"),
            key("Escape"),
            input(":wq"),
            key("Enter"),
        ]);
        assert_eq!(trace(&plan), vec!["=vi", "K:Escape", "=:wq", "K:Enter"]);
    }

    #[test]
    fn multiline_paste_run_stays_one_contiguous_batch() {
        // A multi-line paste split into several Input frames coalesces into ONE
        // send with the newlines intact and in order (no reordering across lines).
        let plan = plan_applies([
            input("line1\n"),
            input("line2\n"),
            input("line3"),
        ]);
        assert_eq!(trace(&plan), vec!["=line1\nline2\nline3"]);
    }

    #[test]
    fn resize_is_a_boundary_too() {
        // A Resize breaks the batch just like a Key and stays at its position.
        let plan = plan_applies([
            input("ab"),
            ClientMsg::Resize { cols: 80, rows: 24 },
            input("cd"),
        ]);
        assert_eq!(trace(&plan), vec!["=ab", "R:80x24", "=cd"]);
    }

    #[test]
    fn contiguous_resizes_coalesce_to_last() {
        // Drag-resize burst: many Resize frames in flight collapse to the LAST,
        // since tmux geometry is idempotent on last write. One fork, not N —
        // unblocks typed Input frames queued behind on the per-session lock.
        let plan = plan_applies([
            ClientMsg::Resize { cols: 100, rows: 30 },
            ClientMsg::Resize { cols: 90, rows: 28 },
            ClientMsg::Resize { cols: 80, rows: 24 },
        ]);
        assert_eq!(trace(&plan), vec!["R:80x24"]);
    }

    #[test]
    fn resize_input_resize_keeps_both_resizes() {
        // Input between resizes is NOT contiguous → both resizes survive so the
        // typed bytes hit tmux at the correct geometry boundary.
        let plan = plan_applies([
            ClientMsg::Resize { cols: 100, rows: 30 },
            input("a"),
            ClientMsg::Resize { cols: 80, rows: 24 },
        ]);
        assert_eq!(trace(&plan), vec!["R:100x30", "=a", "R:80x24"]);
    }

    #[test]
    fn resize_key_resize_keeps_both_resizes() {
        // A named Key between resizes also forms a non-contiguous boundary;
        // both resizes survive at their positions.
        let plan = plan_applies([
            ClientMsg::Resize { cols: 100, rows: 30 },
            key("Enter"),
            ClientMsg::Resize { cols: 80, rows: 24 },
        ]);
        assert_eq!(trace(&plan), vec!["R:100x30", "K:Enter", "R:80x24"]);
    }

    #[test]
    fn resize_burst_with_typing_at_end_preserves_typing() {
        // The most common real burst shape: drag-resize spam followed by the
        // user immediately typing into the new size. Resizes collapse to the
        // last; typed bytes land AFTER the final geometry is set. Crucially
        // the typed bytes are NOT lost behind a queue of stale resizes.
        let plan = plan_applies([
            ClientMsg::Resize { cols: 100, rows: 30 },
            ClientMsg::Resize { cols: 90, rows: 28 },
            ClientMsg::Resize { cols: 80, rows: 24 },
            input("hi"),
        ]);
        assert_eq!(trace(&plan), vec!["R:80x24", "=hi"]);
    }

    #[test]
    fn empty_run_plans_nothing() {
        assert!(plan_applies([]).is_empty());
    }

    #[test]
    fn key_only_run_has_no_empty_text_batch() {
        // A lone Enter produces just the Ctrl op — no spurious empty Text send.
        let plan = plan_applies([key("Enter")]);
        assert_eq!(trace(&plan), vec!["K:Enter"]);
    }
}

#[cfg(test)]
mod overlap_drain_tests {
    //! The seed/live overlap fix ([`drain_queued_overlap`]). A WS attach
    //! `subscribe()`s before it captures the seed, so bytes that stream during
    //! the capture land in BOTH the seed snapshot AND the broadcast queue.
    //! Forwarding the queued copies double-renders them (the "double lines /
    //! missing text, fixed by reload" bug). The drain discards exactly the
    //! pre-capture backlog while preserving bytes that arrive after it.
    use super::*;
    use tokio::sync::broadcast;

    #[test]
    fn discards_the_prequeued_overlap_and_reports_it() {
        // Three chunks streamed between subscribe() and the capture finishing.
        // They are already in the seed; the drain must discard ALL of them and
        // report the (chunks, bytes) it dropped.
        let (tx, mut rx) = broadcast::channel::<Bytes>(16);
        tx.send(Bytes::from_static(b"alpha")).unwrap(); // 5
        tx.send(Bytes::from_static(b"beta")).unwrap(); //  4
        tx.send(Bytes::from_static(b"gamma")).unwrap(); // 5

        let (chunks, bytes) = drain_queued_overlap(&mut rx);

        assert_eq!(chunks, 3, "all three pre-queued chunks discarded");
        assert_eq!(bytes, 14, "byte total of the discarded overlap (5+4+5)");
        assert_eq!(rx.len(), 0, "receiver is empty after the drain");
    }

    #[test]
    fn preserves_live_bytes_that_arrive_after_the_drain() {
        // The whole point: only the snapshot of bytes queued at drain time is
        // discarded. A byte produced AFTER the capture point (sent after the
        // drain) is genuine live output and MUST still reach the client.
        let (tx, mut rx) = broadcast::channel::<Bytes>(16);
        tx.send(Bytes::from_static(b"overlap")).unwrap();

        let (chunks, _bytes) = drain_queued_overlap(&mut rx);
        assert_eq!(chunks, 1, "the one pre-queued chunk is dropped");

        // A fresh live chunk arrives after the drain — it was NOT in the seed.
        tx.send(Bytes::from_static(b"live")).unwrap();
        assert_eq!(
            rx.try_recv().ok(),
            Some(Bytes::from_static(b"live")),
            "post-drain live byte is preserved, not swallowed",
        );
    }

    #[test]
    fn empty_receiver_drains_to_zero() {
        // An idle session (no output during the capture window) has nothing
        // queued — the drain is a clean no-op.
        let (_tx, mut rx) = broadcast::channel::<Bytes>(16);
        assert_eq!(drain_queued_overlap(&mut rx), (0, 0));
    }
}

#[cfg(test)]
mod recall_tests {
    //! Pins the [`sanitise_prompt`] contract for the focus-screen recall: ANSI
    //! cursor escapes from xterm.js arrow keys (CSI `\x1b[A` and SS3 `\x1bOA`)
    //! must be stripped as whole units, not byte-by-byte — otherwise the ESC is
    //! filtered as a control char but the trailing printable bracket+letter
    //! survives and corrupts the stored text.
    use super::*;

    #[test]
    fn csi_arrow_keys_are_stripped_whole() {
        // Up/Down/Left/Right inline: every CSI byte sequence vanishes, the
        // surrounding typed text survives untouched.
        assert_eq!(sanitise_prompt("\x1b[Aweer\x1b[C go"), "weer go");
        assert_eq!(
            sanitise_prompt("a\x1b[Ab\x1b[Bc\x1b[Dd\x1b[Ce"),
            "abcde"
        );
    }

    #[test]
    fn ss3_arrow_keys_are_stripped() {
        // xterm.js in application-cursor mode sends SS3 (`ESC O <letter>`)
        // instead of CSI; both must die.
        assert_eq!(sanitise_prompt("hi\x1bOAthere"), "hithere");
    }

    #[test]
    fn parameterised_csi_sequences_strip() {
        // Ctrl-Right / Alt-arrows / xterm modifyOtherKeys all emit longer CSI
        // sequences with numeric params; the regex covers the whole grammar.
        assert_eq!(sanitise_prompt("foo\x1b[1;5Cbar"), "foobar");
        assert_eq!(sanitise_prompt("x\x1b[38;5;208my"), "xy");
    }

    #[test]
    fn realworld_arrow_spam_collapses() {
        // The exact shape the user reported: repeated arrow presses while
        // editing, then a real edit, then more arrows. Pure typed text remains.
        let raw =
            "\x1b[A\x1b[D\x1b[Dbbbbbbb\x1b[D\x1b[D weer\x1b[C Nu uitgebreid en gehardend, \
             gebeurt niet meer. Jij kan vol door!\x1b[C\x1b[C\x1b[Cr go\x1b[C";
        assert_eq!(
            sanitise_prompt(raw),
            "bbbbbbb weer Nu uitgebreid en gehardend, gebeurt niet meer. Jij kan vol door!r go"
        );
    }

    #[test]
    fn bare_esc_without_csi_is_dropped() {
        // A lone ESC (no `[` follow-up) was already handled by the control
        // filter; pin that we didn't regress it.
        assert_eq!(sanitise_prompt("hello\x1bworld"), "helloworld");
    }

    #[test]
    fn newlines_and_tabs_are_preserved() {
        // The recall stores soft-wrapped multi-line prompts; these two
        // whitespace control chars must survive the sanitiser.
        assert_eq!(sanitise_prompt("line1\nline2\tcol"), "line1\nline2\tcol");
    }

    #[test]
    fn other_control_chars_still_strip() {
        // Bell, NUL, vertical tab: still filtered by the control-char pass.
        assert_eq!(sanitise_prompt("a\x07b\x00c\x0bd"), "abcd");
    }

    #[test]
    fn empty_after_strip_returns_empty() {
        // A buffer of pure cursor noise commits nothing — pairs with the
        // `if committed.is_empty()` gate in `inspect_for_prompt`.
        assert_eq!(sanitise_prompt("\x1b[A\x1b[B\x1b[C\x1b[D"), "");
    }
}

#[cfg(test)]
mod reattach_reseed_tests {
    //! The holder-reconnect self-heal. A native session that loses and regains
    //! its holder connection rebuilds its grid by replaying the spool, and those
    //! replay bytes are deliberately NOT forwarded to subscribers (they would
    //! re-print history). So an attached browser is stale by exactly the gap and
    //! nothing else tells it: the attach-generation tick is the signal, and this
    //! socket must answer it with the same authoritative snapshot `Resync` does.
    //!
    //! The tick itself is covered end-to-end in
    //! `sessions::native::runtime::tests`; what can only be checked HERE is that
    //! `handle_socket` subscribes to it and turns it into a re-seed. A live-WS
    //! test would need a browser, a holder and a pty, so this pins the wiring
    //! structurally — the failure mode being guarded against is the branch being
    //! dropped in a future edit of this `select!`, which the scan catches.

    const SRC: &str = include_str!("mod.rs");

    fn handle_socket_body() -> &'static str {
        let start = SRC.find("async fn handle_socket(").expect("handle_socket exists");
        let end = SRC[start..]
            .find("\nasync fn input_drain_loop")
            .map(|e| start + e)
            .unwrap_or(SRC.len());
        &SRC[start..end]
    }

    #[test]
    fn the_attach_generation_is_subscribed_and_re_seeds_the_socket() {
        let body = handle_socket_body();
        assert!(
            body.contains("rt.attach_generation()"),
            "handle_socket must subscribe to the runtime's attach generation",
        );
        let arm = body
            .find("_ = reattached =>")
            .expect("the select! must have a re-attach arm");
        let mut end = arm + 400.min(body.len() - arm);
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        let tail = &body[arm..end];
        assert!(
            tail.contains("resync_deadline = Some(Instant::now())"),
            "a re-attach must schedule an IMMEDIATE resync (the same snapshot \
             path `Resync` uses):\n{tail}",
        );
        // …and that scheduled resync is what pushes the seed.
        assert!(
            body.contains("_ = resync_tick =>")
                && body[body.find("_ = resync_tick =>").unwrap()..]
                    .contains("send_seed_then_done"),
            "the resync tick must re-push the authoritative seed",
        );
    }
}

#[cfg(test)]
mod same_size_resize_tests {
    //! A SAME-SIZE RESIZE MUST NOT ARM A RE-SEED (owner report: an interactive
    //! question's footer hint rendered doubled and spliced —
    //! `… Esc totcancelselect · … · Esc to cancel`).
    //!
    //! Every attach used to carry the SAME cols×rows two or three times (the
    //! client batched one with `auth`, pushed another on `auth_ok`, and its
    //! ResizeObserver's first fit pushed a third). Each one re-forked
    //! `tmux resize-window`, whose `refresh-client` makes tmux schedule a redraw
    //! even at an unchanged size; an inline TUI answers a redraw by re-emitting
    //! its whole screen; and this loop armed a full mid-stream re-seed 300ms
    //! after any resize, which then landed in the MIDDLE of that repaint. A
    //! cursor-relative repaint applied over a re-seeded screen rewrites lines at
    //! the wrong column with no erase — a duplicated tail with a mangled join.
    //!
    //! The client fix is one resize per attach; this is the belt, because the
    //! server serves older bundles and other clients too. Structural for the
    //! same reason the re-attach scan is: a live test needs a browser, a pty and
    //! a tmux, and the failure mode is this guard being dropped in a later edit
    //! of the `select!`.

    const SRC: &str = include_str!("mod.rs");

    fn handle_socket_body() -> &'static str {
        let start = SRC.find("async fn handle_socket(").expect("handle_socket exists");
        let end = SRC[start..]
            .find("\nasync fn input_drain_loop")
            .map(|e| start + e)
            .unwrap_or(SRC.len());
        &SRC[start..end]
    }

    #[test]
    fn the_resize_arm_ignores_a_geometry_it_has_already_applied() {
        let body = handle_socket_body();
        assert!(
            body.contains("let mut socket_geom = peeked.applied;"),
            "the loop must start from the geometry the pre-seed peek applied — \
             otherwise the client's second frame reads as a change",
        );
        let arm = body
            .find("ClientMsg::Resize { cols, rows } =>")
            .expect("the select! must have a resize arm that reads the geometry");
        let mut end = (arm + 700).min(body.len());
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        let tail = &body[arm..end];
        assert!(
            tail.contains("if socket_geom != Some((cols, rows))"),
            "a resize to the SAME geometry must be dropped, not forwarded:\n{tail}",
        );
        // …and a genuine change must still do BOTH things it always did.
        assert!(
            tail.contains("resync_deadline") && tail.contains("input_tx.send(cmd)"),
            "a real geometry change still resizes the pty AND arms the auto-heal:\n{tail}",
        );
    }

    #[test]
    fn the_pre_seed_peek_reports_the_geometry_it_applied() {
        // Without this the belt above has no baseline: the peek consumes the
        // client's FIRST resize before the loop starts, so a loop that began at
        // `None` would treat the duplicate as new.
        assert!(SRC.contains("struct PeekedFirstFrame"));
        assert!(SRC.contains("applied: Some((cols, rows)),"));
    }
}

#[cfg(test)]
mod dead_holder_gate_tests {
    //! The attach gate for a session whose terminal is PROVABLY gone.
    //!
    //! Production shape of the bug: the busiest session's holder died, the
    //! daemon's pump could not reattach, and every capture answered from the
    //! empty grid a fresh `NativeSession` starts with. The gate asked
    //! `alive()` — which, detached and with a stale-but-live pid, said yes — so
    //! the socket seeded a blank screen and told the client all was well. The
    //! user got a black terminal and 500s on input for half an hour.
    //!
    //! The decision is factored into [`attach_verdict`] so it can be pinned
    //! without a browser, a holder and a pty; the structural half of the test
    //! pins that `handle_socket` still routes it to a 4404 close.

    use super::*;
    use crate::sessions::runtime::TerminalDeath;

    const SRC: &str = include_str!("mod.rs");

    #[test]
    fn a_proven_death_closes_the_attach_even_when_liveness_says_otherwise() {
        // The exact production shape: the liveness probe still says "alive"
        // (stale pid, no exit marker) but the backend can prove the holder is
        // gone. The proof must win — this is the branch that was missing.
        let death = TerminalDeath {
            reason: "holder is gone (pid 4242 left no exit marker — it crashed or was killed)"
                .to_string(),
            unexpected: true,
        };
        let verdict = attach_verdict(true, Some(death.clone()));
        assert_eq!(
            verdict,
            Err(death.reason),
            "a proven death must refuse the attach, and say why",
        );

        // A clean child exit refuses too (the ordinary stopped session).
        assert!(attach_verdict(false, Some(TerminalDeath::exited(0))).is_err());
        // Not alive with no proof (tmux's `has-session` = false) — unchanged.
        assert_eq!(
            attach_verdict(false, None),
            Err("session not running".to_string()),
        );
        // A live session with no death proof attaches, exactly as before. This
        // is also the mid-reconnect case: a detached pump whose holder is up
        // proves nothing, and the ready gate + attach-generation reseed heal it.
        assert_eq!(attach_verdict(true, None), Ok(()));
    }

    #[test]
    fn the_gate_is_wired_to_a_4404_close() {
        assert_eq!(CLOSE_NOT_RUNNING, 4404, "the client treats 4404 as terminal");
        let start = SRC.find("async fn handle_socket(").expect("handle_socket exists");
        let body = &SRC[start..start + 6000.min(SRC.len() - start)];
        let gate = body.find("attach_verdict(").expect("the gate must use attach_verdict");
        let tail = &body[gate..gate + 800.min(body.len() - gate)];
        assert!(
            tail.contains("rt.death().await"),
            "the gate must consult the runtime's death proof, not liveness alone",
        );
        assert!(
            tail.contains("CLOSE_NOT_RUNNING"),
            "a refused attach must close 4404 so the client renders the stopped UI",
        );
    }
}
