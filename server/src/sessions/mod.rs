//! Session HTTP surface — the tmux-free CRUD subset.
//!
//! **Router-registry pattern.** [`router_for`] returns this module's
//! sub-router; `http::router` merges it (plus board/files/scheduler/agents in
//! later milestones) and applies the bearer-auth layer once. Adding a backend
//! milestone is one new module + one `.merge(...)` line — no shared edits here.
//!
//! **Scope.** Only the parts that need no live tmux: list/create/get/delete/
//! duplicate/config_patch, plus the DB-backed tracked-files and steering-queue
//! endpoints. `start/stop/send/keys/paste/clone/archive/wake/peek` are wired in
//! the lifecycle handlers below.
//!
//! **HTTP envelope.** Successful responses are `{ ok: true, data: T }`;
//! errors are `{ ok: false, error: "..." }` via [`crate::error::AppError`].
//!
//! **tmux lifecycle.** [`lifecycle`] wires the live operations
//! (start/stop/send/keys/paste/peek/archive/wake/clone) onto [`tmux`]; their
//! handlers are merged into [`router_for`] alongside the CRUD routes.

pub mod account_switch;
pub mod activity;
pub mod auto_actions;
pub mod chat;
pub mod claude_account;
pub mod company_inbox;
pub mod connect_ask;
pub mod connector_config;
pub mod elicitation;
pub mod host_pool;
pub mod lifecycle;
pub mod login;
pub mod memory;
pub mod model_name;
pub mod opencode;
pub mod move_company;
pub mod pty;
pub mod pty_state;
pub mod recall;
pub mod resumable;
pub mod send_dedup;
pub mod status;
/// The Shared Browser connector's `request_human_takeover(reason)` detector —
/// the `PreToolUse` payload that raises the in-chat "take the wheel" card.
pub mod takeover_ask;
pub mod steering;
pub mod swarm;
pub mod teams;
pub mod tmux;
pub mod transport;
pub mod native;
pub mod runtime;

pub use host_pool::{spawn_reaper, HostPool};
pub use transport::{HostId, Transport, LOCAL as LOCAL_TRANSPORT};

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
// Routing constructors are fully-qualified (`axum::routing::get`) to avoid a name
// clash with this module's public `get`/`delete` API functions.
use axum::{Json, Router};
use base64::Engine;
use once_cell::sync::Lazy;
use rand::RngCore;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::db;
use crate::db::sessions::{NewSession, Session, SessionRuntime};
use crate::error::AppError;
use crate::state::{AppState, SessionActivity};

/// P3b — the per-company REST funnel for EVERY `/api/sessions/{name}/…` route.
///
/// Applied as ONE layer on the whole sessions sub-router (below), so a new
/// name-addressed handler is scoped the moment it is registered — there is no
/// per-handler call to forget, which is the "single choke point so none is
/// missed" the security review asks for (design §3 row 3). It reads the `{name}`
/// path param the router already captured and the `AuthContext` the auth layer
/// already stamped, and calls [`crate::scope::authorize_session_for_human`]:
/// a scoped human hitting another company's session gets the uniform 404,
/// byte-identical to a nonexistent slug; owner/admin bypass; a route with no
/// `{name}` param (`/api/sessions`, `/api/sessions/archived`, the statusline
/// routes) is passed straight through.
async fn scope_session_middleware(
    State(state): State<AppState>,
    params: axum::extract::RawPathParams,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, AppError> {
    let name = params
        .iter()
        .find(|(k, _)| *k == "name")
        .map(|(_, v)| v.to_string());
    if let Some(name) = name {
        let ctx = req
            .extensions()
            .get::<crate::auth_human::AuthContext>()
            .cloned();
        // Load-and-gate. Owner/admin (or no ctx) → Ok and continue; a scoped
        // human off their company → the uniform NotFound returned here, before
        // the handler runs (no bytes, no existence tell).
        crate::scope::authorize_session_for_human(&state, ctx.as_ref(), &name).await?;
    }
    Ok(next.run(req).await)
}

/// Build the sessions sub-router (no auth layer — applied by `http::router`).
pub fn router_for(state: AppState) -> Router {
    use axum::routing::{get, patch, post};
    Router::new()
        .route("/api/sessions", get(list_handler).post(create_handler))
        // Archived (soft-deleted) sessions — the Archived sheet's data source.
        // Registered BEFORE `/api/sessions/{name}` so `archived` is matched as a
        // literal segment, never captured as a `{name}` path param.
        .route("/api/sessions/archived", get(list_archived_handler))
        .route(
            "/api/sessions/{name}",
            get(get_handler).delete(delete_handler),
        )
        // Hard delete (the "Delete forever" path) — archived-only, audited.
        .route("/api/sessions/{name}/purge", axum::routing::delete(purge_handler))
        .route("/api/sessions/{name}/duplicate", post(duplicate_handler))
        .route("/api/sessions/{name}/config", patch(config_handler))
        // Move a bot between companies (HQ ↔ company ↔ company). Owner/admin only
        // — the guard is INSIDE the handler (403 for a scoped member), on top of
        // the P3b funnel below. Sits next to `config` because it, too, returns
        // `restart_required`.
        .route("/api/sessions/{name}/company", post(move_company::handler))
        // Let ONE HQ bot accept `/supermux-message` from company bots (opt-in;
        // closed by default). Owner/admin-all only — the guard is inside.
        .route(
            "/api/sessions/{name}/company-inbox",
            get(company_inbox::get_handler)
                .put(company_inbox::put_handler)
                .delete(company_inbox::delete_handler),
        )
        // ── tmux lifecycle ──
        .route("/api/sessions/{name}/start", post(start_handler))
        .route("/api/sessions/{name}/stop", post(stop_handler))
        .route("/api/sessions/{name}/send", post(send_handler))
        .route("/api/sessions/{name}/keys", post(keys_handler))
        .route("/api/sessions/{name}/paste", post(paste_handler))
        .route("/api/sessions/{name}/peek", get(peek_handler))
        // ── the OAuth login flow (AREA 3) ──
        // ONE read and ONE write, because every step of this flow is the same
        // three facts (what is on the screen, is supervision frozen, what key
        // goes next) and a route per step would be five ways to get the freeze
        // ordering wrong.
        .route(
            "/api/sessions/{name}/login",
            get(login_state_handler).post(login_action_handler),
        )
        .route("/api/sessions/{name}/recall", get(recall::handler))
        // ── the bot's ARCHIVAL memory (read-only browse + search) ──
        // The CORE notes ride on the session row (`config` PATCH above); these
        // three read the on-disk store the bot writes itself, unioning its
        // private tier with its role's shared one exactly as the recall hook
        // does — and searching with that same scorer, so the Memory panel shows
        // what the bot would actually recall. Registered `/memory/search` and
        // `/memory/notes` BEFORE `/memory/notes/{slug}` so the literal segments
        // are never captured as a slug.
        .route("/api/sessions/{name}/memory/notes", get(memory::list_handler))
        .route("/api/sessions/{name}/memory/search", get(memory::search_handler))
        .route(
            "/api/sessions/{name}/memory/notes/{slug}",
            get(memory::note_handler),
        )
        // ── the per-session harness-event feed ──
        // Replayable provenance for everything the harness did TO or FROM this
        // session (delegations, renames, schedule fires). SSE only says "look
        // again"; this is what survives a reload.
        .route("/api/sessions/{name}/events", get(events_handler))
        // ── chat data plane backlog (fase A2) ──
        // The live path is the WS (`/ws/sessions/{name}/chat`, registered in
        // `ws::router_for`); these two are the bearer-protected reads it cannot
        // serve from the in-memory ring: older pages, and the untruncated body
        // behind an entry the wire had to clip.
        .route(
            "/api/sessions/{name}/chat/history",
            get(chat::ws::history_handler),
        )
        .route(
            "/api/sessions/{name}/chat/entry/{uuid}",
            get(chat::ws::entry_handler),
        )
        // ── the OPT-IN Claude statusline tap (fase A2) ──
        // Host-wide, not per-session: Claude Code has ONE global `statusLine`
        // slot. Install is gated on `config.statusline_tap` AND is the only
        // path that can write that key — no create/start path reaches it
        // (pinned by `tests/statusline_optin.rs`). Uninstall is never gated:
        // taking our wrapper back out must always be possible.
        .route(
            "/api/claude/statusline/install",
            post(chat::statusline::install_handler),
        )
        .route(
            "/api/claude/statusline",
            axum::routing::delete(chat::statusline::uninstall_handler),
        )
        // B5/T4 — the cross-device seen cursor. PATCH, not POST: it advances a
        // value on the session rather than performing an action on it.
        .route("/api/sessions/{name}/seen", axum::routing::patch(seen_handler))
        // ── the manual recovery ladder (B5/T8) ──
        // Labelled by what they PRESERVE, not by how drastic they sound; see
        // `lifecycle`'s ladder table and BRAND.md §6h.
        .route("/api/sessions/{name}/restart", post(restart_handler))
        .route("/api/sessions/{name}/recover", post(recover_handler))
        .route("/api/sessions/{name}/reset", post(reset_handler))
        .route("/api/sessions/{name}/archive", post(archive_handler))
        .route("/api/sessions/{name}/unarchive", post(unarchive_handler))
        // ── switch the Claude permission mode from the ⋯ menu ──
        .route("/api/sessions/{name}/mode", post(mode_handler))
        // ── store→chat CONNECT handoff ──
        // Push the SAME per-session live-state a bot's own `connect()` tool sets,
        // so the existing `ConnectCard` renders it untouched. No secret on this
        // route — only the connector id + the `{name}` target.
        .route(
            "/api/sessions/{name}/connect_request",
            post(connect_request_handler),
        )
        // "Not now" on the chat Connect card: clear the pending ask.
        .route(
            "/api/sessions/{name}/connect_request/dismiss",
            post(connect_request_dismiss_handler),
        )
        // ── reopen a past Claude conversation for the dir ──
        .route(
            "/api/sessions/{name}/resumable",
            get(resumable_handler),
        )
        .route("/api/sessions/{name}/resume", post(resume_handler))
        // The dashboard "Done"/"Cancel" of the native editor sheet resolves the
        // session's in-flight edit. Bearer-gated (a dashboard→server call); the
        // bridge-side open/result are hook-token-authed on the `external_edit`
        // router merged at the top level.
        .route(
            "/api/sessions/{name}/external-edit/submit",
            post(external_edit_submit_handler),
        )
        // Live git status for the session's working dir (real branch / dirty /
        // ahead-behind) — read lazily when the info panel opens.
        .route("/api/sessions/{name}/git", get(git_handler))
        .route(
            "/api/sessions/{name}/tracked-files",
            get(tracked_list_handler)
                .post(tracked_add_handler)
                .delete(tracked_remove_handler),
        )
        .route(
            "/api/sessions/{name}/steer",
            get(steer_list_handler)
                .post(steer_add_handler)
                .delete(steer_clear_handler),
        )
        // P3b — scope EVERY `{name}` route through the company funnel in one
        // place. `.layer` here is INNER to the `auth_context_middleware` applied
        // by `http::protected_router`, so `AuthContext` is already stamped when
        // this runs; a route with no `{name}` param is a no-op pass-through.
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            scope_session_middleware,
        ))
        .with_state(state)
}

// ── HTTP envelope ────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct Envelope<T> {
    ok: bool,
    data: T,
}

/// Wrap a success payload in the `{ ok: true, data }` envelope (defaults to 200).
fn ok<T: Serialize>(data: T) -> Json<Envelope<T>> {
    Json(Envelope { ok: true, data })
}

// ── view model ───────────────────────────────────────────────────────────────

/// The session shape returned to clients (superset of the frontend
/// `SessionSummary`/`Session` types). `status`/`preview_lines` are populated by
/// the status detector; until then a session reads as `stopped` with no
/// preview lines.
#[derive(Debug, Serialize)]
pub struct SessionView {
    pub name: String,
    /// Mutable human label (migration 0019). Always non-empty: the slug `name`
    /// when the user hasn't set one. The frontend shows this; `name` stays the
    /// key for routes/API/SSE.
    pub display_name: String,
    pub status: String,
    pub dir: String,
    pub provider: String,
    pub desc: String,
    pub pinned: bool,
    pub archived: bool,
    pub auto_continue: bool,
    pub tags: Vec<String>,
    /// The user's identity-mark override (migration 0027), `"<silhouette>:<hue>"`
    /// or `None`. Assignment is derived client-side; this is written only by the
    /// reroll affordance.
    pub mark_pin: Option<String>,
    /// This bot's own notification policy (migration 0028) — the per-BOT half of
    /// the mute decision, ANDed with the global per-category toggles. Always
    /// present on the wire (never omitted), because the control has to render a
    /// definite state and `inherit` is a real choice, not an absence.
    pub notif: String,
    /// The cross-device seen cursor (migration 0029), or `None` for never seen.
    /// Same triple the client's `SeenCursor` carries, so the merge is
    /// field-for-field.
    pub seen_ts: Option<i64>,
    pub seen_count: Option<i64>,
    pub seen_epoch: Option<i64>,
    pub flags: String,
    pub branch: String,
    pub mcp: String,
    pub worktree: bool,
    pub creator: String,
    /// The company this session belongs to (migration 0032), or `null` for a
    /// main/PA bot. This is the read-path addition `host_id` never got — the
    /// company switcher reads it to scope the roster client-side. Always present
    /// on the wire (serialised as `null` for a main bot).
    pub company_id: Option<i64>,
    /// The host this session runs on, or `null` on this machine. The client's chat eligibility
    /// reads it: without it a remote session looked local and got a chat surface it cannot have.
    pub host_id: Option<i64>,
    /// Which terminal backend drives this session (migration 0024): `"tmux"` or
    /// `"native"`. ADDITIVE field — always present, `"tmux"` for the entire
    /// existing fleet, so no client that ignores it sees any change. Exposed so
    /// the UI can badge a native session (and so a native-vs-tmux bug report
    /// carries the answer without a DB dump).
    pub runtime: String,
    /// The launch-line model selection (migration 0030 / bot identity), e.g.
    /// `"opus"`. Empty = provider default. Injected as `--model <id>` at launch;
    /// changing it is a launch-line change (see [`restart_required`]).
    pub model: String,
    /// The bot's "Notes it keeps" (migration 0030) — free text injected READ-ONLY
    /// into the agent's system prompt at launch, after the role (`desc`). v1 is
    /// read-only; a write-back path is a later phase.
    pub memory: String,
    /// Reserved per-bot skills selection (migration 0030): a JSON array. Nothing
    /// consumes it yet; surfaced so the editor can round-trip it.
    pub skills: Vec<String>,
    /// TRUE only on a config PATCH response whose change is a LAUNCH-LINE property
    /// (model, or the role/notes now injected at launch): the UI shows "Applies on
    /// next start" instead of relaunching the agent under the user. Always `false`
    /// on `get`/`list`/SSE rows (a session does not "need a restart" as a standing
    /// property), and OMITTED from the wire when false so those shapes are
    /// unchanged — it is purely the PATCH result's advisory bit.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub restart_required: bool,
    /// The disposable marker (migration 0025): archive this session the moment
    /// it stops. Surfaced so the workflows editor's "archive on stop" toggle can
    /// read the marker it writes (the workflows create/patch plumbing stamps
    /// this very column on the target session).
    pub archive_on_stop: bool,
    /// The Claude config dir this session boots on (migration 0041); the empty
    /// string means the daemon default. ADDITIVE field, always present. The web
    /// tile renders its last path segment as a small tag so the account a
    /// session runs on is visible without opening the info panel.
    pub config_dir: String,
    /// The session's own agent binary (migration 0054); empty = the provider's
    /// command on PATH. ADDITIVE field, always present.
    pub agent_bin: String,
    /// This session keeps no history (migration 0055): there is no transcript
    /// to read, so its chat view and recall stay empty by design.
    pub no_history: bool,
    /// Last 6 lines of `last_capture`, ANSI-stripped.
    pub preview_lines: Vec<String>,
    /// Same last 6 lines, with SGR escape sequences preserved — the colour-true
    /// tile preview source (overview tile preview feature). Empty until the
    /// first capture; the client falls back to `preview_lines` when so.
    pub preview_ansi: Vec<String>,
    /// Live "current activity" line derived from the latest `PreToolUse` hook:
    /// a short, emoji-prefixed label like `✎ tile.tsx` / `⚡ npm test`.
    /// In-memory only (never persisted); `None` when the agent isn't
    /// mid-tool (cleared on `Stop`/`SessionEnd`). The UI shows it under the
    /// status dot while the session is working, falling back to the spinner.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    /// The machine-readable activity class for [`activity`](Self::activity)
    /// (`bash`/`edit`/`read`/`search`/`web`/`task`/`mcp`/`tool`) so the UI can
    /// style without re-parsing the emoji. `None` whenever `activity` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity_kind: Option<String>,
    /// The latest unrecovered agent error from a `StopFailure` hook:
    /// `{type, message}` (e.g. `rate_limit` / `billing_error`). In-memory only;
    /// cleared on the next `UserPromptSubmit`/`SessionStart`. Drives the amber
    /// error badge on the card.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
    /// Live count of outstanding Task sub-agents for the current turn (fed by the
    /// `SubagentStart`/`SubagentStop` hooks). DISPLAY-ONLY parallelism signal:
    /// the overview shows a calm `· N subagents` clause when the session is
    /// `active` and this is ≥ 2. Never a status/turn-boundary signal. Omitted
    /// when 0 (the common case) so a resting session's wire shape is unchanged.
    #[serde(skip_serializing_if = "is_zero", default)]
    pub subagents: u32,
    /// TRUE when a BACKGROUND workflow is provably running RIGHT NOW — a
    /// `subagents/agent-*.jsonl` append (the tailer ground truth) OR an open
    /// subagent hook within `SUBAGENT_LIVE_WINDOW`
    /// ([`crate::state::AppState::subagents_live`]). Unlike `subagents` (the raw
    /// count, torn down historically on the main `Stop`) this SURVIVES the main
    /// agent returning to its prompt, so the roster + notifications can read a
    /// left-open workflow as WORKING rather than done/idle. Omitted when false (the
    /// common case) so a resting session's wire shape is unchanged.
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub subagents_live: bool,
    /// **Which subagents are actually running, and what each is doing** — the
    /// per-agent rows ([`crate::state::AgentRun`]), keyed by Claude's own
    /// `agent_id`. Unlike `subagents` (a number that a lost `SubagentStop` can
    /// pin, and that says nothing about WHICH children exist) a row exists only
    /// because a hook carrying that exact id arrived, so it cannot be a ghost.
    /// This is what every surface renders; the count stays on the wire for the
    /// status/notification paths that already read it.
    ///
    /// DISPLAY-ONLY: derived here at serialization time and consumed only by
    /// presentational components. Omitted when empty (the common case) so a
    /// resting session's wire shape is unchanged.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub agents: Vec<crate::state::AgentRow>,
    /// `agents.len()`, pre-derived: every surface that only draws the calm
    /// `· N agents` clause (tile, roster, focus header, quick-peek) reads this
    /// integer, and only the chat's working row — which LISTS the children —
    /// takes the rows. Same display-only posture, omitted when 0.
    #[serde(skip_serializing_if = "is_zero", default)]
    pub agents_live: u32,
    /// The LIVE permission dialog, from the `PermissionRequest` hook: Claude is
    /// displaying a permission prompt for this tool call and is blocked on a
    /// human. In-memory only; cleared as soon as anything proves the dialog
    /// resolved (`PostToolUse*`/`Stop`/`SessionEnd`/`UserPromptSubmit`/
    /// `SessionStart`) — no hook reports the user's choice. Omitted when there is
    /// no pending dialog, so a resting session's wire shape is unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_request: Option<PermissionRequestInfo>,
    /// **The live MCP elicitation form**, from the `Elicitation` hook: a
    /// third-party MCP server has stopped mid-tool-call and is demanding typed
    /// input. Carried whole (server name, the server's own sentence, the typed
    /// fields) because the card IS the form — capped in
    /// [`elicitation`](crate::sessions::elicitation), in-memory only, and every
    /// string in it is authored by a third party. Omitted when nothing is
    /// asking, so a resting session's wire shape is unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elicitation: Option<elicitation::ElicitationAsk>,
    /// **The live connect ask**, from the `PreToolUse` hook: a bot's
    /// `connect(service)` tool (the store's credential affordance, spec §8)
    /// stopped for a human. Names WHICH connector stalled; the web `ConnectCard`
    /// resolves the display name / tool count / OAuth capability from the
    /// secret-free card schema. In-memory only, and the credential NEVER touches
    /// this plane (the card POSTs it straight to the vault). Omitted when nothing
    /// is asking, so a resting session's wire shape is unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_request: Option<connect_ask::ConnectAsk>,
    /// **The live browser takeover ask**: a granted bot called the Shared
    /// Browser's `request_human_takeover(reason)` and is waiting for a human to
    /// finish a login / 2FA / CAPTCHA on its page. Carries the agent's own
    /// sentence and the session whose browser context the takeover panel must
    /// attach to. Raised by the `PreToolUse` detector
    /// ([`takeover_ask::parse`]) AND by the tool endpoint when the call really
    /// runs; cleared by the same "something after it happened" events as
    /// [`connect_request`](Self::connect_request). Omitted when nothing is
    /// asking, so a resting session's wire shape is unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_takeover: Option<takeover_ask::TakeoverAsk>,
    /// **The live question ask**, from the `AskUserQuestion` `PreToolUse` hook: the
    /// agent asked a multiple-choice question and is blocked on a human. Carries
    /// the question, its option LABELS (in dialog order) and `multiSelect`, built
    /// from the STRUCTURED payload so chat can draw the real choices as clickable
    /// buttons rather than the generic tool-permission prompt. In-memory only;
    /// cleared by the same events as [`permission_request`](Self::permission_request).
    /// The generic permission dialog for AskUserQuestion is suppressed while this
    /// is live. Omitted when nothing is asking, so a resting session's wire shape
    /// is unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question_request: Option<activity::QuestionAsk>,
    /// The Notification `message` for the needs-you family (permission_prompt /
    /// idle_prompt / agent_needs_input) while the session sits Waiting. In-memory,
    /// display-only; rendered read-only in the attention region on Waiting.
    /// Omitted when absent, so a resting session's wire shape is unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_message: Option<String>,
    /// The Claude Code permission MODE parsed from the persistent status bar in
    /// `last_capture`: `normal` / `accept_edits` / `plan` / `bypass`.
    /// `None` until the first capture (the menu then defaults to `normal`). Drives
    /// the ⋯ mode menu's live-checked radio — the menu reflects the TRUE mode, not
    /// an optimistic guess. Cheap (a pure string scan over the held capture).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    /// **The session cannot do the next turn** — a usage-limit banner or a
    /// startup gate on the held capture ([`pty_state`]).
    ///
    /// A CONDITION, not a status, and that distinction is the whole point: a
    /// limit-hit turn ends with a `Stop` hook, so `status` is `idle` and every
    /// surface drew the session green while the account was cut off for five
    /// hours (verify matrix finding 1). Derived from the capture on every read,
    /// like [`mode`](Self::mode) — so it clears by itself the moment the banner
    /// scrolls out of the live window, and no state has to be invalidated.
    /// Omitted when the session is fine, so a healthy row's wire shape is
    /// unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<pty_state::Blocked>,
    /// The dim footer line Claude Code prints at ≥70 % utilisation, verbatim
    /// (`You've used 77% of your … limit · resets …`). A quiet chip — the
    /// session still works — and the ONLY warning plane there is: this line
    /// never appears in the transcript JSONL at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_warning: Option<String>,
    /// Usage headroom from the opt-in Claude **statusline tap**
    /// ([`chat::statusline`]), when one is installed on this host.
    ///
    /// The only poll-free, machine-readable source of "how much is left" — as
    /// opposed to [`blocked`](Self::blocked), which is the after-the-fact banner.
    /// Absent for every session on a host without the tap, which is every host
    /// by default (`config.statusline_tap` is `false`, and this change does not
    /// touch that default). Also absent on a fresh boot: Claude Code omits
    /// `rate_limits` from the payload until a response has carried the headers
    /// behind it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limits: Option<RateLimits>,
    /// The model the session's MAIN agent is on right now: the statusline when
    /// the tap is on, else the transcript's last main-agent signal (its last
    /// reply's `message.model`, or a later `/model` answer) written since the
    /// current start. Not [`model`](Self::model), which is only the launch-line
    /// `--model` and goes stale the moment someone runs `/model`.
    ///
    /// Main agent only by construction: the statusline is session-keyed (a
    /// teammate's lands on a member key, `statusline_store_key`) and the
    /// transcript plane skips sidechain and subagent-file lines. Absent until
    /// one of the two has said something — and the transcript plane is only
    /// read while a chat view holds the tailer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_model: Option<LiveModel>,
    /// The user's last sent prompt to this session (≤200 chars, control chars
    /// stripped), as captured by `db::sessions::set_last_send`. `None` when the
    /// session has never received a submission. Drives the last-prompt recall
    /// affordance on the focus screen (glass bar + popover + mobile sheet).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_send_text: Option<String>,
    /// Epoch seconds when `last_send_text` was written. `None` when there is no
    /// last send. Pairs with `last_send_text` for the recall affordance's
    /// "<relative time> ago" label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_send_at: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

/// The `SessionView.error` shape: a `StopFailure`-derived error class
/// plus a human message. Both are size-capped and secret-conscious upstream (see
/// [`activity::error_info`]); in-memory only, never persisted.
#[derive(Debug, Clone, Serialize)]
pub struct ErrorInfo {
    /// The error class (`rate_limit`, `billing_error`, `authentication_failed`,
    /// …), defaulting to `"error"` when Claude omitted `error_type`.
    #[serde(rename = "type")]
    pub error_type: String,
    /// The human-readable error message (may be empty).
    pub message: String,
}

/// The `SessionView.live_model` shape: Claude Code's own `model` object from
/// the statusline payload, verbatim (`{"id":"claude-fable-5-2","display_name":
/// "Fable 5.2"}`, live-captured on 2.1.326). The client shortens the display
/// name for the header chip; the id is what it matches picker rows against.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct LiveModel {
    pub id: String,
    /// `display_name`; derived from the id (`model_name::display_for_id`) when
    /// a payload carries none, so it is always a display name.
    pub display_name: String,
}

impl LiveModel {
    /// `None` when the snapshot names no model id — an alien or clipped
    /// payload says nothing, and a chip that guessed would be worse than none.
    pub fn from_statusline(s: &chat::statusline::Statusline) -> Option<Self> {
        let id = s.model_id.as_deref().map(str::trim).filter(|v| !v.is_empty())?;
        let display_name = s
            .model_display
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| model_name::display_for_id(id));
        Some(Self { id: id.to_string(), display_name })
    }

    /// From a transcript model signal (`chat::parser::model_signal`): an id
    /// off an assistant record, or the display name off a `/model` answer.
    /// The other half is derived in `model_name`, the one naming place.
    pub fn from_transcript(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        Some(if raw.starts_with("claude-") {
            Self { id: raw.to_string(), display_name: model_name::display_for_id(raw) }
        } else {
            Self { id: model_name::id_for_display(raw), display_name: raw.to_string() }
        })
    }
}

/// The `SessionView.rate_limits` shape — the two buckets Claude Code's
/// statusline payload carries, typed at last.
///
/// `statusline::Statusline` holds `rate_limits` as an opaque `Value` because its
/// internals drift across versions, and that opacity is why nothing ever read
/// it: `AppState::statusline()` had ZERO call sites, so a 900-line tap that
/// works correctly was built and left dark (verify matrix finding 7). This is
/// the narrowest possible typing of it — the two fields the documented recipe
/// names, both optional at every level, with anything unrecognised dropped
/// rather than guessed.
///
/// KNOWN LIMITS, stated because a gauge that overclaims is worse than none:
/// there is no `blocked` flag here, no Opus/Sonnet split and no overage bucket,
/// and the whole key is absent on a fresh boot. It says how full the window is;
/// it cannot say the session is cut off. That is [`SessionView::blocked`]'s job.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct RateLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub five_hour: Option<RateWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seven_day: Option<RateWindow>,
    /// Server-clock ms at which the tap last reported. The payload has no
    /// timestamp of its own and the tap is per-turn, so a stale gauge has to be
    /// recognisable as one.
    pub at_ms: i64,
}

/// One usage window.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct RateWindow {
    /// `used_percentage`, 0–100.
    pub used_pct: f64,
    /// `resets_at`, UNIX epoch SECONDS (Claude Code's unit, passed through
    /// rather than converted — a silent unit change here is a countdown that is
    /// wrong by a factor of 1000).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
}

impl RateLimits {
    /// Read the two buckets out of a statusline snapshot, or `None` when the
    /// payload carried neither. Lenient by construction: a bucket without a
    /// `used_percentage` is not a bucket, and an unknown sibling key is ignored.
    pub fn from_statusline(s: &chat::statusline::Statusline) -> Option<Self> {
        let raw = s.rate_limits.as_ref()?;
        let window = |key: &str| -> Option<RateWindow> {
            let b = raw.get(key)?;
            Some(RateWindow {
                used_pct: b.get("used_percentage")?.as_f64()?,
                resets_at: b.get("resets_at").and_then(serde_json::Value::as_i64),
            })
        };
        let five_hour = window("five_hour");
        let seven_day = window("seven_day");
        if five_hour.is_none() && seven_day.is_none() {
            return None;
        }
        Some(Self {
            five_hour,
            seven_day,
            at_ms: s.at_ms,
        })
    }
}

/// The `SessionView.permission_request` shape — the wire form of
/// [`activity::PermissionAsk`]. Display-only and size-capped upstream; in-memory
/// only, never persisted.
#[derive(Debug, Clone, Serialize)]
pub struct PermissionRequestInfo {
    /// The tool being asked about (`Bash`, `Edit`, `mcp__a__b`, …).
    pub tool: String,
    /// The short, secret-conscious summary (same derivation as `activity`).
    pub summary: String,
    /// The activity class of `summary` (`bash`/`edit`/`read`/…).
    pub kind: String,
    /// The permission mode the dialog was raised under (`default`/`acceptEdits`/
    /// `plan`/`bypassPermissions`), when the payload carried one. Hooks are the
    /// only live source of this — the statusline JSON does not carry it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

fn view(
    s: &Session,
    rt: Option<&SessionRuntime>,
    act: Option<SessionActivity>,
    // Is a background workflow provably running right now
    // ([`crate::state::AppState::subagents_live`])? Threaded in like `act` /
    // `statusline` so `view` stays a pure function of its arguments (its ground
    // truth — the tailer's `subagent_active_at` map — lives on the state the
    // caller holds, not on `act`).
    subagents_live: bool,
    // The per-agent rows as of the caller's `now`
    // ([`crate::state::AppState::agent_rows`]). Threaded in for the same reason
    // as `subagents_live`: its ground truth is a map on the state, and `view`
    // stays a pure function of its arguments.
    agents: Vec<crate::state::AgentRow>,
    // The statusline snapshot, when the opt-in tap is installed AND has fired
    // for this session. Threaded in rather than fetched here so `view` stays a
    // pure function of its arguments (every caller already holds the state).
    statusline: Option<chat::statusline::Statusline>,
    // The main agent's model as its transcript last named it — the
    // `live_model` fallback when there is no statusline. Threaded in for the
    // same reason as `statusline`.
    transcript_model: Option<LiveModel>,
) -> SessionView {
    let last_status = rt.map(|r| r.last_status.as_str()).unwrap_or("unknown");
    let last_capture = rt.map(|r| r.last_capture.as_str()).unwrap_or("");
    let last_capture_ansi = rt.map(|r| r.last_capture_ansi.as_str()).unwrap_or("");
    let updated_ts = s.last_send.max(s.last_started).max(s.created_at);
    // One read of the capture for both the block and the warning — they are two
    // answers to one question and the reader decides between them by precedence.
    let pty = pty_state::read(last_capture);
    SessionView {
        name: s.name.clone(),
        display_name: if s.display_name.is_empty() {
            s.name.clone()
        } else {
            s.display_name.clone()
        },
        status: normalize_status(last_status),
        dir: s.dir.clone(),
        provider: s.provider.clone(),
        desc: s.desc.clone(),
        pinned: s.pinned != 0,
        archived: s.archived != 0,
        auto_continue: s.auto_continue != 0,
        tags: parse_tags(&s.tags),
        // Empty string and NULL both mean "no override" — the client falls back
        // to the derived face either way, and normalising here keeps the wire
        // from carrying two spellings of the same absence.
        mark_pin: s.mark_pin.as_deref().filter(|v| !v.is_empty()).map(str::to_string),
        // Normalised through `parse`, so a hand-edited junk value in the column
        // reaches the client as `inherit` rather than as something its four-way
        // control cannot render.
        notif: crate::notify::NotifPolicy::parse(&s.notif).as_str().to_string(),
        // B5/T4.3 — the stored cursor rides the row, so a device that has never
        // seen this session starts correct instead of showing everything as
        // unread until its first local read.
        seen_ts: s.seen_ts,
        seen_count: s.seen_count,
        seen_epoch: s.seen_epoch,
        flags: s.flags.clone(),
        branch: s.branch.clone(),
        mcp: s.mcp.clone(),
        worktree: s.worktree != 0,
        creator: s.creator.clone(),
        // The read-path addition host_id never got: the switcher reads this to
        // scope the roster. NULL for a main bot; the whole existing fleet.
        company_id: s.company_id,
        host_id: s.host_id,
        // Rows written before migration 0024 (and the test-only
        // `insert_minimal`) can read back empty; present them as the tmux
        // default so the field is never blank on the wire.
        runtime: if s.runtime.is_empty() {
            runtime::RUNTIME_TMUX.to_string()
        } else {
            s.runtime.clone()
        },
        // Bot identity (migration 0030). `skills` is a JSON-array string in the
        // column; parse it with the same tolerant helper as `tags` so a junk
        // value degrades to `[]` rather than failing the read.
        model: s.model.clone(),
        memory: s.memory.clone(),
        skills: parse_tags(&s.skills),
        // Only ever flipped true by `config_patch` on a launch-line change; every
        // other construction path (get/list/SSE) leaves it false → omitted.
        restart_required: false,
        archive_on_stop: s.archive_on_stop != 0,
        config_dir: s.config_dir.clone(),
        agent_bin: s.agent_bin.clone(),
        no_history: s.no_history != 0,
        preview_lines: preview_lines(last_capture),
        preview_ansi: last_n_lines(last_capture_ansi, 20),
        activity: act.as_ref().and_then(|a| a.activity.clone()),
        activity_kind: act.as_ref().and_then(|a| a.activity_kind.clone()),
        subagents: act.as_ref().map(|a| a.subagents).unwrap_or(0),
        subagents_live,
        agents_live: agents.len() as u32,
        agents,
        permission_request: act.as_ref().and_then(|a| {
            a.permission.as_ref().map(|ask| PermissionRequestInfo {
                tool: ask.tool.clone(),
                summary: ask.summary.clone(),
                kind: ask.kind.clone(),
                mode: ask.mode.clone(),
            })
        }),
        elicitation: act.as_ref().and_then(|a| a.elicitation.clone()),
        connect_request: act.as_ref().and_then(|a| a.connect_request.clone()),
        browser_takeover: act.as_ref().and_then(|a| a.browser_takeover.clone()),
        question_request: act.as_ref().and_then(|a| a.question_request.clone()),
        waiting_message: act.as_ref().and_then(|a| a.waiting_message.clone()),
        error: act.and_then(|a| a.error.map(|(error_type, message)| ErrorInfo {
            error_type,
            message,
        })),
        // Parse the permission mode from the held capture. `None` before the
        // first capture (the UI defaults the menu to Normal then).
        mode: if last_capture.is_empty() {
            None
        } else {
            Some(status::parse_mode(last_capture).as_str().to_string())
        },
        // Same shape as `mode`: a pure scan over the held capture, so it is
        // always as fresh as the capture and never needs invalidating.
        blocked: pty.blocked,
        limit_warning: pty.warning,
        rate_limits: statusline.as_ref().and_then(RateLimits::from_statusline),
        // The statusline when the tap is on (it re-fires the instant a pick
        // lands, and it is the main pane's by construction), else the
        // transcript's last word.
        live_model: statusline
            .as_ref()
            .and_then(LiveModel::from_statusline)
            .or(transcript_model),
        // Last user prompt + its epoch. Pair them: either both Some, or both
        // None (no submission yet). The DB stores empty string + 0 as the
        // "never sent" sentinel.
        last_send_text: if s.last_send_text.is_empty() {
            None
        } else {
            Some(s.last_send_text.clone())
        },
        last_send_at: if s.last_send_text.is_empty() {
            None
        } else {
            Some(s.last_send)
        },
        created_at: to_rfc3339(s.created_at),
        updated_at: to_rfc3339(updated_ts),
    }
}

/// `serde` skip predicate: omit the `subagents` count when it's 0 (the common
/// case), keeping a resting session's wire shape byte-identical to before.
fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// Map the DB `last_status` onto the API status union. A session with no live
/// detection (`unknown`) reads as `stopped` for the client.
fn normalize_status(s: &str) -> String {
    match s {
        "active" | "waiting" | "idle" | "stopped" | "starting" => s.to_string(),
        _ => "stopped".to_string(),
    }
}

fn parse_tags(json_str: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(json_str).unwrap_or_default()
}

fn to_rfc3339(ts: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0)
        .unwrap_or_else(|| chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).unwrap())
        .to_rfc3339()
}

/// Strip CSI escape sequences (covers SGR colour codes and cursor moves).
static ANSI_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").unwrap());

/// Last N lines of `capture`, ANSI-stripped (drives `SessionSummary.preview_lines`).
/// Sized to 20 so the Settings → Expanded-text hover mode has the full tail to
/// reveal; the static tile still only renders the bottom ~6 (CSS-clipped by the
/// idle container height + the top fade mask), so no compactness regression.
fn preview_lines(capture: &str) -> Vec<String> {
    if capture.is_empty() {
        return Vec::new();
    }
    let stripped = ANSI_RE.replace_all(capture, "");
    let lines: Vec<String> = stripped.lines().map(str::to_string).collect();
    let start = lines.len().saturating_sub(20);
    lines[start..].to_vec()
}

/// Last `n` lines of `capture` VERBATIM (escapes kept) — drives `preview_ansi`,
/// the colour-true tile preview. `capture` is already trimmed of trailing blanks
/// upstream (`prepare_capture_ansi`).
fn last_n_lines(capture: &str, n: usize) -> Vec<String> {
    if capture.is_empty() {
        return Vec::new();
    }
    let lines: Vec<String> = capture.lines().map(str::to_string).collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].to_vec()
}

// ── validation helpers ───────────────────────────────────────────────────────

static NAME_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[A-Za-z0-9_.-]+$").unwrap());
const PROVIDERS: [&str; 4] = ["claude", "codex", "opencode", "shell"];

/// Providers supermux once shipped and has since RETIRED. Their rows still exist
/// in deployed databases (the `provider` column is free-form TEXT, and the
/// sessions CHECK was relaxed to accept them), so every read path — list, get,
/// status, the tile render — must keep tolerating the string exactly as it is
/// stored. What must NOT happen is a retired row being started: the launch
/// builder's fallback arm would boot CLAUDE under a Kimi row's name, which is a
/// silent lie. [`lifecycle::start`] refuses them with a 400 instead.
///
/// Deliberately NOT in [`PROVIDERS`]: creating a new session with a retired
/// provider is a 400 at the HTTP boundary, so the set can only shrink over time.
const RETIRED_PROVIDERS: [&str; 1] = ["kimi"];

/// True when `provider` names a retired provider — a row that may be listed and
/// rendered but can never be launched again. See [`RETIRED_PROVIDERS`].
pub(crate) fn is_retired_provider(provider: &str) -> bool {
    RETIRED_PROVIDERS.contains(&provider)
}

/// Session-name slug rule: `[a-zA-Z0-9_.-]+`, bounded. The FIRST char must NOT
/// be `-` — the session name flows through to argv for the provider CLI
/// (`claude --session-id <name>` etc.), and a leading dash would be parsed as
/// an option flag (CLI-flag injection).
/// Is `prefix` usable as a spawn-guard key (`CreateInput.unless_live_prefix`)?
///
/// Same length cap and charset as [`valid_name`], because that is what the
/// prefix is matched against: `live_with_prefix` runs a `LIKE 'prefix%'` over
/// session NAMES, so a string that could never prefix a valid name can never
/// match anything.
///
/// Enforced for MEMORY, not only for hygiene. `AppState::spawn_guards` is keyed
/// by this string, is never swept, and `spawn_guard_for` inserts before the
/// create's own `exists` / 409 checks — so an unvalidated prefix let an authed
/// client grow the map without bound with creates that all failed. Deliberately
/// looser than `valid_name` in one way: a leading `-` and the bare `.` / `..` are
/// fine here, because a prefix is never used as a path segment or a CLI argument.
pub(crate) fn valid_guard_prefix(prefix: &str) -> bool {
    !prefix.is_empty() && prefix.len() <= 100 && NAME_RE.is_match(prefix)
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && NAME_RE.is_match(name)
        && !name.starts_with('-')
        // `.` and `..` slip past the regex (it allows `[A-Za-z0-9_.-]`) and are
        // path-traversal escapes when the name is used as a path segment — the
        // teams config path build is one such caller. Forbid them explicitly.
        && name != "."
        && name != ".."
}

// Claude conversation/session ids land in a shell-interpolated launch line
// (see `lifecycle::build_launch_command`). Validate at the boundary: real
// Claude ids are UUIDs / alphanumeric+dash; a conservative `[A-Za-z0-9._-]`
// rule excludes whitespace, quotes, `$`, backtick, `;`, `|`, `&`, etc., which
// is the entire shell-meta surface we care about. Anything that doesn't match
// is a 400 BadRequest before the DB write.
static CC_ID_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[A-Za-z0-9._-]{1,128}$").unwrap());

/// Claude conversation/session id charset — `[A-Za-z0-9._-]`, 1..=128 chars,
/// and never an all-dots string.
///
/// The all-dots exclusion is the same rule [`valid_name`] carries, for the same
/// reason: since the A2 chat data plane the id is also a PATH SEGMENT
/// (`<project>/<id>.jsonl`, `<project>/<id>/subagents/`), and `..` is the one
/// string the charset admits that walks out of the project directory.
pub(crate) fn valid_cc_id(id: &str) -> bool {
    CC_ID_RE.is_match(id) && !id.bytes().all(|b| b == b'.')
}

// The session's Claude config dir is interpolated into a shell launch line
// (`export CLAUDE_CONFIG_DIR='<dir>'`, see `lifecycle::build_launch_command`),
// so the charset is pinned at the boundary: letters, digits, `.`, `_`, `/`,
// `-`. That excludes whitespace, quotes, `$`, backtick, `;`, `|`, `&` - the
// whole shell-meta surface. The launch line quotes the value anyway; both
// defences stay.
static CONFIG_DIR_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^[A-Za-z0-9._/-]{1,512}$").unwrap());

/// Validate a session's Claude config dir: an ABSOLUTE path over
/// `[A-Za-z0-9._/-]`, at most 512 chars, that exists on this host and is a
/// directory. Returns the cleaned value (trimmed, no trailing `/`, so the web
/// tag reads `.claude-second` rather than an empty segment) or the reason to
/// put in the 400.
pub(crate) fn valid_config_dir(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') {
        return Err(format!("config_dir '{trimmed}' must be an absolute path"));
    }
    if !CONFIG_DIR_RE.is_match(trimmed) {
        return Err(
            "invalid config_dir (allowed: letters, digits, '.', '_', '/', '-'; max 512 chars)"
                .to_string(),
        );
    }
    let cleaned = trimmed.trim_end_matches('/');
    // A path of only slashes trims to nothing; that is the root dir.
    let cleaned = if cleaned.is_empty() { "/" } else { cleaned };
    // `is_dir` follows symlinks and answers false for a missing path, so this
    // one call covers both "must exist" and "must be a directory".
    if !std::path::Path::new(cleaned).is_dir() {
        return Err(format!("config_dir '{cleaned}' is not an existing directory"));
    }
    Ok(cleaned.to_string())
}

/// Validate a session's own agent binary (migration 0054): an absolute path over
/// `[A-Za-z0-9._/-]` (so nothing shell-meta reaches the launch line), at most 512
/// chars, that is an existing executable file on this host (symlinks followed).
pub(crate) fn valid_agent_bin(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') {
        return Err(format!("agent_bin '{trimmed}' must be an absolute path"));
    }
    if !CONFIG_DIR_RE.is_match(trimmed) {
        return Err(
            "invalid agent_bin (allowed: letters, digits, '.', '_', '/', '-'; max 512 chars)"
                .to_string(),
        );
    }
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(trimmed) {
        Ok(m) if m.is_file() && m.permissions().mode() & 0o111 != 0 => Ok(trimmed.to_string()),
        Ok(_) => Err(format!("agent_bin '{trimmed}' is not an executable file")),
        Err(_) => Err(format!("agent_bin '{trimmed}' does not exist")),
    }
}

/// Which providers honour `agent_bin`. Codex only for now: its launch line is
/// one command, so a pinned binary swaps in cleanly.
pub(crate) fn takes_agent_bin(provider: &str) -> bool {
    provider == "codex"
}

fn valid_provider(provider: &str) -> bool {
    PROVIDERS.contains(&provider)
}

/// Characters a launch-flags string may contain, beyond ASCII letters and
/// digits. Everything else — quotes, `;`, `&`, `|`, backtick, `$`, `(`, `)`,
/// `<`, `>`, `\`, `*`, `?`, newline, and every non-ASCII byte — is refused.
///
/// The allowed set is what real launch flags are made of: the switch itself
/// (`--permission-mode`), its value (`bypassPermissions`, `opus`), a path
/// (`--add-dir /srv/app`, `--mcp-config ./mcp.json`), a `key=value`
/// (`--setting model=opus`), a list (`a,b`), a version (`gpt-5-codex`), and the
/// spaces between them.
const FLAG_EXTRA_CHARS: &[char] = &[' ', '-', '_', '.', '/', '=', ':', ',', '+', '@', '%'];

/// The first character of `flags` that is not launch-flag material, if any.
fn offending_flag_char(flags: &str) -> Option<char> {
    flags
        .chars()
        .find(|c| !c.is_ascii_alphanumeric() && !FLAG_EXTRA_CHARS.contains(c))
}

/// Reject a caller-supplied launch-flags string that carries shell
/// metacharacters (SEC-01).
///
/// WHY THIS IS A BOUNDARY CHECK. `flags` is stored verbatim and later spliced
/// into the launch line that is TYPED INTO THE PANE'S SHELL
/// (`lifecycle::build_launch_command`). Before this check,
/// `flags: "--version >/dev/null; touch /tmp/pwned; claude"` ran `touch` in the
/// pane as the service user — an authenticated caller could turn "create a
/// session" into "run this command on the host", which is a privilege the API
/// never meant to hand out (the web client sends a typed `bypass_permissions`
/// boolean and never raw flags).
///
/// The 400 NAMES the offending character, because "invalid flags" on a string
/// the caller composed by hand is unactionable. The second layer —
/// `lifecycle::quoted_flag_words` — quotes whatever is stored anyway, so a row
/// written before this check existed is also inert.
fn validate_flags(flags: &str) -> Result<(), AppError> {
    match offending_flag_char(flags) {
        None => Ok(()),
        Some(c) => Err(AppError::BadRequest(format!(
            "invalid launch flags: {c:?} is not allowed (flags are spliced into the launch \
             command line; allowed: letters, digits, space and {})",
            FLAG_EXTRA_CHARS
                .iter()
                .filter(|c| **c != ' ')
                .collect::<String>()
        ))),
    }
}

/// Fresh per-session hook token: 32 bytes from the OS CSPRNG, base64url.
pub(crate) fn gen_hook_token() -> String {
    let mut buf = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

async fn ensure_session(state: &AppState, name: &str) -> Result<(), AppError> {
    if db::sessions::exists(&state.pool, name).await? {
        Ok(())
    } else {
        Err(AppError::NotFound(format!("session '{name}'")))
    }
}

// ── the harness-event feed ───────────────────────────────────────────────────

/// Hard ceiling on one `GET /api/sessions/{name}/events` page.
const EVENTS_LIMIT_MAX: i64 = 200;
/// What a client gets when it names no `limit`.
const EVENTS_LIMIT_DEFAULT: i64 = 100;

fn events_limit_default() -> i64 {
    EVENTS_LIMIT_DEFAULT
}

#[derive(Debug, Deserialize)]
pub struct EventsQuery {
    /// EXCLUSIVE cursor: return rows with a strictly greater id. `0` (the
    /// default) means "from the beginning".
    #[serde(default)]
    pub since_id: i64,
    #[serde(default = "events_limit_default")]
    pub limit: i64,
}

#[derive(Debug, Serialize)]
pub struct EventsResponse {
    /// Ascending by id — the client appends, it never re-sorts.
    pub events: Vec<crate::db::runtime_state::AuditEntry>,
}

/// `GET /api/sessions/{name}/events?since_id=&limit=` — the session's harness
/// events, oldest first.
///
/// The transcript's system lines are rendered from THIS, not from SSE: SSE has
/// no replay, so anything that only existed as a live frame would vanish on
/// reload. `detail` is passed through as the JSON *string* the ledger stores;
/// the client parses it once.
async fn events_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Query(q): Query<EventsQuery>,
) -> Result<Json<Envelope<EventsResponse>>, AppError> {
    ensure_session(&state, &name).await?;
    let limit = q.limit.clamp(1, EVENTS_LIMIT_MAX);
    let events =
        db::audit::events_for_session(&state.pool, &name, q.since_id.max(0), limit).await?;
    Ok(ok(EventsResponse { events }))
}

/// Fire the `harness` SSE tick for a surfaced audit entry.
///
/// `sessions` lists every session whose feed this entry belongs to — a
/// delegation is news to both ends, a rename only to the renamed one. Clients
/// use it purely to decide whether to refetch; the entry rides along so a
/// listener that is already up to date needs no round-trip.
pub fn emit_harness(state: &AppState, sessions: &[&str], entry: &crate::db::runtime_state::AuditEntry) {
    let _ = state.sse_tx.send(crate::state::SseEvent {
        event: "harness".into(),
        company_id: None,
        payload: json!({ "sessions": sessions, "entry": entry }),
    });
}

/// Write a surfaced audit row and fire its `harness` tick in one step.
///
/// Every action in [`db::audit::SURFACED_ACTIONS`] should go through here:
/// splitting the ledger write from the echo is how a feed silently stops
/// updating live while still being correct after a reload.
pub async fn audit_harness(
    state: &AppState,
    actor: &str,
    action: &str,
    target: &str,
    detail: serde_json::Value,
    sessions: &[&str],
) -> sqlx::Result<()> {
    let entry = db::audit::log_entry(&state.pool, actor, action, target, detail).await?;
    emit_harness(state, sessions, &entry);
    Ok(())
}

// ── public API (reused by the lifecycle module) ──────────────────────────────

pub async fn list(state: &AppState) -> Result<Vec<SessionView>, AppError> {
    let sessions = db::sessions::list(&state.pool).await?;
    let rt_map: HashMap<String, SessionRuntime> = db::sessions::list_runtimes(&state.pool)
        .await?
        .into_iter()
        .map(|r| (r.name.clone(), r))
        .collect();
    Ok(sessions
        .iter()
        .map(|s| {
            view(
                s,
                rt_map.get(&s.name),
                state.session_activity(&s.name),
                state.subagents_live(&s.name),
                state.agent_rows_now(&s.name),
                state.statusline(&s.name),
                state.transcript_model(&s.name),
            )
        })
        .collect())
}

pub async fn get(state: &AppState, name: &str) -> Result<SessionView, AppError> {
    let s = db::sessions::get(&state.pool, name)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("session '{name}'")))?;
    let rt = db::sessions::runtime(&state.pool, name).await?;
    Ok(view(
        &s,
        rt.as_ref(),
        state.session_activity(name),
        state.subagents_live(name),
        state.agent_rows_now(name),
        state.statusline(name),
        state.transcript_model(name),
    ))
}

/// List archived (soft-deleted) sessions — the Archived sheet's data source.
/// Mirrors [`list`] but on `WHERE archived = 1` (most-recently-touched first).
/// Each row carries `archived: true` so the client renders them in the recovery
/// sheet rather than the live overview.
pub async fn list_archived(state: &AppState) -> Result<Vec<SessionView>, AppError> {
    let sessions = db::sessions::list_archived(&state.pool).await?;
    let rt_map: HashMap<String, SessionRuntime> = db::sessions::list_runtimes(&state.pool)
        .await?
        .into_iter()
        .map(|r| (r.name.clone(), r))
        .collect();
    Ok(sessions
        .iter()
        .map(|s| {
            view(
                s,
                rt_map.get(&s.name),
                state.session_activity(&s.name),
                state.subagents_live(&s.name),
                state.agent_rows_now(&s.name),
                state.statusline(&s.name),
                state.transcript_model(&s.name),
            )
        })
        .collect())
}

/// Hard-delete (the "Delete forever" path): permanently DELETE an ARCHIVED
/// session row. Refuses when the row is missing (404) or still live (409,
/// `archived = 0`) so purge can never nuke a running/visible session. Audited
/// as `session.purge` (harder-destructive than `session.delete` — the archived
/// scrollback dump goes too), and the dump file under `<data_dir>/archives/` is
/// best-effort removed. `session_runtime` + child rows cascade via FK.
pub async fn purge(state: &AppState, name: &str) -> Result<(), AppError> {
    // Refuse a live (or absent) session BEFORE the destructive DELETE so the
    // caller gets a clean 404/409 rather than a silent no-op.
    match db::sessions::is_archived(&state.pool, name).await? {
        None => return Err(AppError::NotFound(format!("session '{name}'"))),
        Some(false) => {
            return Err(AppError::Conflict(format!(
                "session '{name}' is not archived — archive it before purging"
            )))
        }
        Some(true) => {}
    }

    crate::asks::close_for_session_removed(state, name).await;
    let removed = db::sessions::purge_archived(&state.pool, name).await?;
    if removed == 0 {
        // Raced with another purge/unarchive between the guard and the DELETE.
        return Err(AppError::NotFound(format!("session '{name}'")));
    }
    // The same grant sweep as `delete`: the row is gone, so its own grants must
    // not wait for a later session with this name.
    if let Err(e) =
        db::connectors::delete_grants_for_sessions(&state.pool, &[name.to_string()]).await
    {
        tracing::warn!(session = %name, error = %e, "purge: could not drop connector grants");
    }

    crate::agents::library::cleanup(&state.config.data_dir, name).await;

    // Audit row — every destructive HTTP call records an entry. `purge` is the
    // hardest-destructive session op (the row AND its archived scrollback are
    // gone), so it MUST leave a forensic trace. `?` (not `let _ =`) so a failed
    // audit-insert fails the request, matching the
    // `session.delete`/`session.archive` patterns.
    db::audit::log(&state.pool, "user", "session.purge", name, json!({})).await?;

    // Best-effort: remove the scrollback dump(s) this session wrote on archive
    // (`<data_dir>/archives/<name>-<ts>.log`). Failure is non-fatal — the row is
    // already gone; a stale dump is harmless and never re-surfaces in the UI.
    let archive_dir = state.config.data_dir.join("archives");
    let prefix = format!("{name}-");
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(entries) = std::fs::read_dir(&archive_dir) {
            for entry in entries.flatten() {
                let fname = entry.file_name();
                let fname = fname.to_string_lossy();
                if fname.starts_with(&prefix) && fname.ends_with(".log") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    })
    .await;

    // Drop any lingering per-session in-memory maps (hook token, locks, watches).
    // The background loops already exited at archive time (they guard on
    // `exists_active`), so this is just final cleanup.
    state.forget_session(name);
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
pub struct CreateInput {
    pub name: String,
    /// Human label for the UI (migration 0019). Free-form; the immutable slug
    /// `name` is derived/validated separately. Defaults to the slug when absent.
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub desc: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub creator: Option<String>,
    /// Extra provider CLI flags for this session's launch line, e.g.
    /// `--model opus`. Charset-restricted by [`validate_flags`]: it ends up on a
    /// command line that a shell parses, so anything shell-meta is a 400 naming
    /// the character (SEC-01).
    #[serde(default)]
    pub flags: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub mcp: Option<String>,
    #[serde(default)]
    pub worktree: Option<bool>,
    /// FK into `hosts(id)` for a remote session (`NULL` = local). The web
    /// `POST /api/sessions {host_id: N}` body lands here; downstream the
    /// value flows into `NewSession` and the INSERT, so the SSH-transport
    /// resolver in `pty.rs` / `lifecycle.rs` actually sees a non-NULL row.
    #[serde(default)]
    pub host_id: Option<i64>,
    /// Boot Claude in bypass-permissions mode (`--permission-mode
    /// bypassPermissions`). A typed boolean — the server builds the trusted flag
    /// string, so the web never puts raw text on the `claude` command line
    /// (`flags` is spliced into the launch line — charset-checked by
    /// [`validate_flags`] and quoted again at render). Composes with the
    /// runtime Shift+Tab mode toggle (same `BYPASS_FLAG`), so a session created
    /// this way reads as `bypass` and the toggle round-trips.
    #[serde(default)]
    pub bypass_permissions: Option<bool>,
    /// Which terminal backend drives this session (migration 0024): `"native"`
    /// (the tmux-less pty holder) or `"tmux"`. Anything else is a 400;
    /// `"native"` combined with a `host_id` is a 400 too (see [`create`]).
    ///
    /// **Absent = NATIVE for a local session**, tmux for a remote-host one —
    /// the resolution [`create`] actually performs, a few lines below. This
    /// docstring said "Absent = `tmux`, the default and the whole existing
    /// fleet" long after native became the default, and it is the reason two
    /// e2e specs asserted against `tmux capture-pane -t supermux-<name>` for a
    /// session that has no tmux pane at all and logged "can't find pane" until
    /// they timed out.
    #[serde(default)]
    pub runtime: Option<String>,
    /// Per-bot MODEL selection (migration 0030), e.g. `"opus"`. NOT free text:
    /// resolved against the provider's hardcoded allowlist
    /// ([`lifecycle::resolve_model_flag`]) and stored as the mapped real id, which
    /// is what lands on the launch line as `--model <id>` (SEC-01 — an unknown
    /// value is a 400 and writes no row). Absent = provider default.
    #[serde(default)]
    pub model: Option<String>,
    /// Which Claude login this session boots on: the directory exported as
    /// `CLAUDE_CONFIG_DIR` in the launch line (migration 0041). Absolute path,
    /// existing directory, charset `[A-Za-z0-9._/-]`; anything else is a 400
    /// (see [`valid_config_dir`]). LOCAL sessions only: combined with a
    /// `host_id` it is a 400, because the directory is probed on this box while
    /// the launch line would run on the remote host. Absent or blank keeps the
    /// daemon default, which is what every existing client body does. Stored for
    /// any provider; only a session that launches claude acts on it (see
    /// [`lifecycle::launches_claude`]).
    #[serde(default)]
    pub config_dir: Option<String>,
    /// The session's own agent binary (migration 0054): an absolute path to an
    /// executable used instead of the provider's command on PATH, e.g. a second
    /// Codex release next to the default one. Codex sessions only, local only;
    /// see [`valid_agent_bin`]. Absent or blank = PATH.
    #[serde(default)]
    pub agent_bin: Option<String>,
    /// The company a new session is created into (migration 0032). Absent /
    /// null => a main bot (`company_id` NULL). When set, the create path keeps
    /// `dir` inside the company's `root_dir`: an explicit client-supplied `dir`
    /// is honored only when it canonicalizes to a directory strictly below
    /// `root_dir`, and every other case (no dir, the root itself, a dir outside
    /// the root, `..` traversal, a symlink out of it) is forced to
    /// `root_dir/<name>/`, overriding and never
    /// rejecting what the client sent.
    /// Membership is fixed at create — `ConfigInput` deliberately has no
    /// `company_id`, so `PATCH …/config` cannot reassign it.
    #[serde(default)]
    pub company_id: Option<i64>,
    /// Auto-archive this session when it stops (migration 0025): the
    /// disposable-spawn marker read by the stop hook. `Some(true)` only for
    /// callers spawning throwaway sessions; `None`/`false` for every other
    /// caller (opt-in, default off).
    #[serde(default)]
    pub archive_on_stop: Option<bool>,
    /// Keep no history of this session on this machine (migration 0055): Claude
    /// Code writes no transcript, prompt history or tool-result files, and
    /// supermux stores no screen preview or archive dump and deletes the terminal
    /// recording when the session stops. The price: an empty chat view, no
    /// preview, no recall and no resume, so a restart starts a new conversation.
    /// Still recorded, as for every session: the start of the last prompt sent to
    /// it (`last_send_text`). Local Claude sessions only; set on create, never
    /// changed. Absent = history as always.
    #[serde(default)]
    pub no_history: Option<bool>,
    /// Deliver this prompt and start the agent right after create (the
    /// create + start sequence every scheduler boot already does), so one
    /// API call replaces the disabled-stub-schedule + run-now pattern.
    /// Consumed by the HTTP handler, not by [`create`] itself.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Server-side singleton guard: refuse (409) when a non-archived
    /// session whose name starts with this prefix is still live. Checked
    /// and inserted under a per-prefix lock, so concurrent spawns with the
    /// same prefix cannot double-boot. An empty string is treated as absent
    /// (it would match every session name).
    #[serde(default)]
    pub unless_live_prefix: Option<String>,
    /// Quiet bound for the guard's idle/waiting classification, seconds.
    /// Default [`GUARD_QUIET_SECS`].
    #[serde(default)]
    pub max_quiet_secs: Option<i64>,
    /// Connector ids to grant to the new session (plain session-level grants,
    /// exactly what `POST /api/connectors/{id}/grant` writes). Every id is
    /// checked BEFORE the row is created: an invalid or unknown id is a 400 and
    /// nothing is created. Consumed by the HTTP handler, not by [`create`].
    #[serde(default)]
    pub connectors: Option<Vec<String>>,
}

/// Default quiet bound for `unless_live_prefix`, seconds: 120 minutes,
/// proven in production dispatcher use. An idle session that has said nothing
/// for longer than this no longer blocks a respawn of its identity.
pub const GUARD_QUIET_SECS: i64 = 7200;

/// The company-session dir decision: the canonical client dir when it is
/// EXPLICIT and lands inside `root_dir`, else `None` so the caller forces
/// `<root_dir>/<name>/`.
///
/// Extracted from [`create`] so it can be tested without a database, a
/// session name or a `$HOME`. Only `client_dir` is ever eligible: the
/// main-bot default that falls back to `$HOME` must never reach this check,
/// or a company create with no dir would land in `$HOME` on any box where
/// `$HOME` sits inside a company root.
///
/// The dir must be ABSOLUTE. A relative dir would canonicalize against the
/// server process's working directory, which would make the outcome depend on
/// how the daemon was started rather than on the request, so it falls back to
/// forced (the same rule [`valid_config_dir`] applies).
///
/// Both sides are canonicalized first, so a symlinked root cannot defeat the
/// check, and they are compared by path COMPONENT (`Path::starts_with`), so a
/// sibling like `/root-evil` is not treated as living in `/root`. The target
/// must also BE a directory: an existing regular file inside the root would
/// otherwise be stored as a session cwd and fail much later, at spawn, with a
/// misleading "directory does not exist". A blank dir, a relative dir, a
/// nonexistent dir, a non-directory, `..` traversal out of the root, a symlink
/// pointing out of the root and an uncanonicalizable root all return `None`.
///
/// A client dir equal to `root_dir` is NOT honored, only a directory strictly
/// below it. A session's dir is what `move_company` renames when the bot moves
/// to another company or to HQ, so a bot whose cwd is the company root would
/// drag the whole company tree, every other bot's folder included, along with
/// it. The owner can still point a bot at the root later via `PATCH …/config`.
///
/// The check is CREATE TIME only. Nothing re-validates the stored path at
/// spawn, so anything that can write inside the company root can later swap a
/// path component for a symlink pointing out of it. The worst case is a failed
/// or crippled boot, not an escape: the sandbox grant is built from `root_dir`
/// and resolved when the child opens a file, so the child still cannot write
/// outside the company tree (see `isolation::SandboxSpec::for_company`).
fn honored_company_dir(
    client_dir: Option<&str>,
    root_dir: &std::path::Path,
) -> Option<std::path::PathBuf> {
    let client_dir = client_dir
        .map(str::trim)
        .filter(|d| !d.is_empty() && std::path::Path::new(d).is_absolute())?;
    let root = std::fs::canonicalize(root_dir).ok()?;
    let p = std::fs::canonicalize(client_dir).ok()?;
    (p != root && p.starts_with(&root) && p.is_dir()).then_some(p)
}

pub async fn create(state: &AppState, input: CreateInput) -> Result<SessionView, AppError> {
    let name = input.name.trim().to_string();
    if !valid_name(&name) {
        return Err(AppError::BadRequest(
            "invalid session name (allowed: letters, digits, '_', '.', '-')".into(),
        ));
    }
    let provider = input.provider.unwrap_or_else(|| "claude".into());
    if !valid_provider(&provider) {
        return Err(AppError::BadRequest(format!("invalid provider '{provider}'")));
    }
    // Runtime selection (migration 0024). Absent → NATIVE for local sessions
    // (the tmux-less runtime is the default: the daemon is the terminal), but
    // tmux for remote-host sessions (a holder is definitionally local — see the
    // native+host_id refusal below). Team lead/teammate creation passes an
    // explicit `tmux` (their panes ARE tmux constructs).
    let runtime_kind = input
        .runtime
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| {
            if input.host_id.is_some() {
                runtime::RUNTIME_TMUX.to_string()
            } else {
                runtime::RUNTIME_NATIVE.to_string()
            }
        });
    if !runtime::valid_runtime(&runtime_kind) {
        return Err(AppError::BadRequest(format!(
            "invalid runtime '{runtime_kind}' (allowed: {}, {})",
            runtime::RUNTIME_TMUX,
            runtime::RUNTIME_NATIVE
        )));
    }
    // The native runtime is a LOCAL pty holder: supermux owns the child process
    // on THIS box. A remote-host session is driven over an SSH ControlMaster,
    // which has no holder to own — the two are definitionally exclusive, so
    // refuse the combination up front rather than create a row no runtime can
    // serve.
    if runtime_kind == runtime::RUNTIME_NATIVE && input.host_id.is_some() {
        return Err(AppError::BadRequest(
            "runtime 'native' cannot be combined with a remote host — the native runtime owns a \
             local pty holder; use runtime 'tmux' for remote-host sessions"
                .into(),
        ));
    }
    // Spawn guard (`unless_live_prefix`). The lock is taken BEFORE the liveness
    // check and released only after the INSERT: check-then-insert has to be one
    // critical section per prefix, or two dispatch cycles racing on the same
    // identity both read "nothing live" and both boot. An empty prefix is
    // treated as absent, because it matches every session name: honoring it
    // would block every create instead of one identity's.
    let guard_prefix = input
        .unless_live_prefix
        .as_deref()
        .filter(|p| !p.is_empty());
    // The prefix is the ONE `CreateInput` string that reached `spawn_guard_for`
    // unvalidated, and that map is keyed by it, never swept, and written BEFORE
    // the `exists` / 409 checks below — so even a rejected create left a
    // permanent entry. An authed client looping creates with a fresh 100 KB
    // prefix each time therefore grew server memory without bound. It is matched
    // against session NAMES (`live_with_prefix` does a `LIKE 'prefix%'`), so a
    // string that could never prefix a valid name is meaningless anyway: hold it
    // to the same length cap and charset as `valid_name`, and reject before the
    // entry is created. Bounded key space, and a typo'd prefix now fails loudly
    // instead of silently matching nothing.
    if let Some(prefix) = guard_prefix {
        if !valid_guard_prefix(prefix) {
            return Err(AppError::BadRequest(
                "invalid unless_live_prefix (max 100 chars, charset [A-Za-z0-9_.-])".into(),
            ));
        }
    }
    let guard_lock = guard_prefix.map(|prefix| state.spawn_guard_for(prefix));
    // `held` is the critical section; it lives until the explicit `drop` below.
    let held = match guard_lock.as_ref() {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    if let Some(prefix) = guard_prefix {
        let quiet = input.max_quiet_secs.unwrap_or(GUARD_QUIET_SECS).max(0);
        if let Some(live) = db::sessions::live_with_prefix(&state.pool, prefix, quiet).await? {
            return Err(AppError::Conflict(format!(
                "live session '{live}' matches prefix '{prefix}'"
            )));
        }
    }
    // Per-session Claude config dir (migration 0041). Absent or blank keeps the
    // daemon default; a present value is validated HERE so a bad path is a 400
    // before any row exists, and so nothing shell-meta can ever reach the
    // launch line.
    let config_dir = match input.config_dir.as_deref().map(str::trim) {
        None | Some("") => String::new(),
        Some(raw) => {
            // Local sessions only. `valid_config_dir` probes THIS box's
            // filesystem, but a remote session's launch line runs over SSH on
            // the host, where that path means nothing: we would refuse a dir
            // that exists there and accept one that does not. Refuse the
            // combination up front, the way native + host_id is refused above,
            // rather than store a value the remote launch cannot honour.
            if input.host_id.is_some() {
                return Err(AppError::BadRequest(
                    "config_dir is only supported for local sessions: a remote host's config \
                     dir cannot be validated from here; drop host_id or drop config_dir"
                        .into(),
                ));
            }
            valid_config_dir(raw).map_err(AppError::BadRequest)?
        }
    };

    let no_history = input.no_history.unwrap_or(false);
    if no_history {
        if input.host_id.is_some() {
            return Err(AppError::BadRequest(
                "no_history is only supported for local sessions".into(),
            ));
        }
        if !lifecycle::launches_claude(&provider) {
            return Err(AppError::BadRequest(format!(
                "no_history only applies to Claude sessions, not '{provider}'"
            )));
        }
    }

    let agent_bin = match input.agent_bin.as_deref().map(str::trim) {
        None | Some("") => String::new(),
        Some(raw) => {
            if input.host_id.is_some() {
                return Err(AppError::BadRequest(
                    "agent_bin is only supported for local sessions".into(),
                ));
            }
            if !takes_agent_bin(&provider) {
                return Err(AppError::BadRequest(format!(
                    "agent_bin only applies to Codex sessions, not '{provider}'"
                )));
            }
            valid_agent_bin(raw).map_err(AppError::BadRequest)?
        }
    };

    if db::sessions::exists(&state.pool, &name).await? {
        return Err(AppError::Conflict(format!(
            "session '{name}' already exists"
        )));
    }

    // Company sessions live under their company's root. The server owns the
    // namespace: an EXPLICIT client-supplied `input.dir` is honored ONLY when
    // it canonicalizes strictly below `root_dir` (see below); anything else, including
    // a create that sends no dir at all, is FORCED to `<root_dir>/<name>/`, so
    // a company bot can never land outside its company root. Main bots
    // (`company_id` NULL) keep the free-form default-to-$HOME dir, bound in the
    // `else` arm below and byte-identical to before.
    let dir = if let Some(cid) = input.company_id {
        let company = db::companies::get(&state.pool, cid)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("no company {cid}")))?;
        if company.archived != 0 {
            return Err(AppError::BadRequest("company is archived".into()));
        }
        // The company root OWNS the namespace, but an EXPLICIT client dir that
        // canonicalizes to a dir strictly BELOW the root is honored: a client may
        // start a session in a repo that already lives in the company tree,
        // and forcing `<root_dir>/<name>/` there would strand that boot in an
        // empty per-session dir. Only
        // `input.dir` is eligible: the main-bot default that falls back to
        // `$HOME` is bound in the `else` arm below, out of scope here, so it
        // cannot be honored into a company root (see [`honored_company_dir`]
        // for the full rule set).
        let honored = honored_company_dir(
            input.dir.as_deref(),
            std::path::Path::new(&company.root_dir),
        );
        if let Some(p) = honored {
            p.display().to_string()
        } else {
            let forced = std::path::Path::new(&company.root_dir).join(&name);
            std::fs::create_dir_all(&forced).map_err(|e| {
                AppError::Internal(anyhow::anyhow!("mkdir {}: {e}", forced.display()))
            })?;
            // A client that ASKED for a dir and did not get it is the one case
            // worth a line: "why is my bot not in the repo I sent" is otherwise
            // undiagnosable from the log. A create that sent no dir is the
            // normal path and stays silent.
            if let Some(sent) = input.dir.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
                tracing::debug!(
                    session = %name,
                    sent = %sent,
                    root = %company.root_dir,
                    forced = %forced.display(),
                    "company create: client dir not honored, forced under the company root"
                );
            }
            forced.display().to_string()
        }
    } else {
        // The main/HQ default dir: the caller-supplied dir, or $HOME. Bound
        // HERE, inside the main-bot arm, and deliberately NOT in scope in the
        // company arm above: feeding this value (and with it the $HOME
        // fallback) to the honored-dir check is exactly the bug this binding's
        // placement prevents. A company bot's dir is derived from its company
        // root, never from this default.
        input
            .dir
            .clone()
            .filter(|d| !d.trim().is_empty())
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| ".".into())
            })
    };
    let tags = input.tags.unwrap_or_default();
    let display_name = input
        .display_name
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| name.clone());
    // Build the per-session launch flags. The web sends a typed `bypass_permissions`
    // boolean (never raw flags); the trusted `BYPASS_FLAG` is appended here so the
    // session boots in bypass mode and the runtime mode toggle round-trips on it.
    //
    // The caller's half is validated FIRST (SEC-01): `flags` is spliced into the
    // launch command line, so a shell metacharacter in it is a command-execution
    // primitive, not a bad string. Checked before the trusted flag is appended so
    // the 400 only ever talks about what the caller actually sent, and before the
    // DB write so a poisoned value never becomes a stored row.
    let mut flags = input.flags.unwrap_or_default();
    validate_flags(&flags)?;
    let bypass_flag = if provider == opencode::PROVIDER { "--auto" } else { lifecycle::BYPASS_FLAG };
    if input.bypass_permissions.unwrap_or(false) && !flags.contains(bypass_flag) {
        flags = format!("{flags} {bypass_flag}")
            .trim()
            .to_string();
    }
    // Per-bot MODEL (migration 0030): resolve the selection against the provider's
    // allowlist and store the mapped real id. NEVER free text on the launch line
    // (SEC-01) — an unknown selection is a 400, checked before the DB write so a
    // rejected value never becomes a stored row. Empty = provider default.
    let model = match lifecycle::resolve_model_flag(&provider, input.model.as_deref().unwrap_or("")) {
        Ok(Some(id)) => id.to_string(),
        Ok(None) => String::new(),
        Err(msg) => return Err(AppError::BadRequest(msg)),
    };
    let new = NewSession {
        name: name.clone(),
        display_name,
        dir,
        desc: input.desc.unwrap_or_default(),
        provider,
        creator: input.creator.unwrap_or_default(),
        flags,
        tags: serde_json::to_string(&tags).unwrap_or_else(|_| "[]".into()),
        branch: input.branch.unwrap_or_default(),
        mcp: input.mcp.unwrap_or_default(),
        worktree: input.worktree.unwrap_or(false),
        worktree_repo: String::new(),
        host_id: input.host_id,
        company_id: input.company_id,
        runtime: runtime_kind,
        model,
        archive_on_stop: input.archive_on_stop.unwrap_or(false),
        // Empty = the daemon default Claude config dir; a non-empty value is
        // the validated absolute path this session's Claude boots on.
        config_dir,
        // Empty = the provider's command on PATH (migration 0054).
        agent_bin,
        no_history,
    };
    db::sessions::create(&state.pool, &new).await?;
    // End of the guarded section: the row exists now, so a concurrent spawn on
    // the same prefix reads it as live and backs off. Everything below is slow
    // (runtime setup, loop spawns) and must not be serialized behind this lock.
    drop(held);
    let hook_token = gen_hook_token();
    db::sessions::ensure_runtime(&state.pool, &name, &hook_token).await?;
    state.hook_tokens.insert(name.clone(), hook_token);
    // Start this session's 2s status detector loop (the loop self-terminates
    // when the session is deleted). Boot-time sessions are wired by
    // `auto_actions::spawn_all`; this covers sessions created in-process.
    auto_actions::spawn_status_loop(state.clone(), name.clone());
    // Start this session's steering delivery loop (mirrors the detector
    // lifecycle — self-terminates on delete; boot-time sessions are wired by
    // `steering::deliver_loop::spawn_all`).
    steering::deliver_loop::spawn(state.clone(), name.clone());

    // Build the authoritative row ONCE and reuse it for both the SSE broadcast
    // and the HTTP response, so the two never diverge.
    let view = get(state, &name).await?;

    // SYNCHRONOUS: broadcast the full serialized SessionView as a `sessions`
    // delta so every OTHER tab adds the tile immediately — carrying the identity
    // columns (`dir` + `provider`) that the client's tombstone discriminator
    // treats as authoritative. This mirrors `unarchive`'s broadcast (lifecycle
    // ~1993). Without it, create emits no full-row SSE at all: the only cross-tab
    // signal is the later `start` broadcast's thin `{name,status}` delta, which
    // carries no identity fields — so a tab that hard-deleted this name moments
    // ago (within its 15s removal-tombstone TTL) rejects the partial and strands
    // the tile until the tombstone expires. A full row clears that tombstone at
    // once (web wave-7 #110). `applyDelta` is idempotent, so the creating tab —
    // which already added the row from this call's HTTP response — just re-applies
    // the same values.
    if let Ok(mut row) = serde_json::to_value(&view) {
        // Belt-and-suspenders: a freshly created row is never archived/removed,
        // so make sure neither removal branch can trip on this delta.
        row["archived"] = json!(false);
        let _ = state.sse_tx.send(crate::state::SseEvent {
            event: "sessions".to_string(),
            // P3b — a create is a session-scoped event; stamp the new session's
            // company so members of that company (and the owner) see it and
            // members of another company never do. `view.company_id` is already
            // in hand, so this costs nothing.
            company_id: view.company_id,
            payload: json!({ "delta": [row] }),
        });
    }

    Ok(view)
}

pub async fn delete(state: &AppState, name: &str) -> Result<(), AppError> {
    ensure_session(state, name).await?;
    // Capture whether any board card links to this session BEFORE the delete.
    // The `issues.session` FK is `ON DELETE SET NULL`, so after the row is gone
    // the link is already nulled and `issues_for_session` would find nothing — we
    // must check first, then re-publish the board AFTER so open boards drop the
    // now-dangling link (`session_live` → false) without a manual refetch.
    let had_linked_issues = !db::board::issues_for_session(&state.pool, name)
        .await
        .unwrap_or_default()
        .is_empty();
    // Best-effort runtime teardown so a deleted session leaves no orphan
    // pane/holder/FIFO. Resolved through the seam so a native session's holder
    // is torn down by its own runtime; for tmux this is the same
    // `kill-session` as before. Best-effort BOTH ways: an unresolvable runtime
    // (e.g. a native row on a build where the native core isn't wired) must
    // never block deleting the row.
    let is_native = !state.is_tmux_runtime(name).await;
    if let Ok(rt) = state.runtime_for(name).await {
        // capture before the kill; teardown waits for the lead to die
        if crate::sessions::swarm::teardown_enabled(state) {
            if let Some(pid) = crate::sessions::swarm::lead_pid_of(rt.as_ref()).await {
                crate::sessions::swarm::spawn_teardown_for_lead(pid);
            }
        }
        let _ = rt.kill().await;
    }
    // A native session owns a directory under the data dir (spool, `meta.json`,
    // the holder socket, the exit marker). The kill above ends the holder; this
    // reclaims the disk — up to `SPOOL_CAP` (64 MiB) per session — and makes
    // sure a LATER session created with the same name starts from a blank grid
    // instead of adopting this one's history. Ordered after the kill so the
    // holder can not still be writing into a directory we are removing.
    if is_native {
        native::remove_session_data(name, &state.config.data_dir);
    }
    // Close its open asks first (rev + `closed` frame each); the closed rows
    // outlive the session row so `GET /api/asks?since=` replays the close.
    crate::asks::close_for_session_removed(state, name).await;
    crate::agents::library::cleanup(&state.config.data_dir, name).await;
    db::sessions::delete(&state.pool, name).await?;
    // `session_connectors` has no FK on `session_name`, so the session's OWN
    // grants would outlive it and silently re-attach to a later session that
    // reuses the name. Only rows keyed on this slug: the `*` and `@company:`
    // tiers are never a session name. Best-effort, the row is already gone.
    if let Err(e) =
        db::connectors::delete_grants_for_sessions(&state.pool, &[name.to_string()]).await
    {
        tracing::warn!(session = %name, error = %e, "delete: could not drop connector grants");
    }

    // Audit row — every destructive HTTP call records an entry. `delete` is
    // harder-destructive than `archive` (the row is gone, not just
    // soft-archived), so it MUST leave a forensic trace. Uses `?` (not
    // `let _ =`) so a failed audit-insert fails the request, matching
    // board/mod.rs, files/mod.rs, scheduler/runner.rs, agents/delegate.rs, and
    // the archive path in lifecycle.rs.
    db::audit::log(&state.pool, "user", "session.delete", name, json!({})).await?;

    // SYNCHRONOUS: broadcast a `sessions` delta with `removed: true` so every
    // connected client drops the tile the instant the row is gone — the same
    // mechanism `archive` uses (lifecycle.rs), but for a HARD delete. Without
    // it `delete` broadcasts no removal at all (only wake_detector + a status
    // re-send), so the frontend's `applyDelta` — which drops a row only on
    // `archived`/`removed` — leaves the deleted session's tile, focus-header
    // green Idle dot and enabled composer stale until an unrelated resync.
    let _ = state.sse_tx.send(crate::state::SseEvent {
        event: "sessions".to_string(),
        company_id: None,
        payload: json!({
            "delta": [{ "name": name, "removed": true }],
        }),
    });

    // Nudge the per-session background loops to re-check their `exists_active`
    // guard immediately (detector via the wake handle; steering via a no-op
    // status-watch re-send), so they observe the deleted row and exit.
    state.wake_detector(name);
    {
        let tx = state.status_watch_for(name);
        let cur = tx.borrow().clone();
        tx.send_replace(cur);
    }

    // `forget_session` must be the LAST thing — wait for every per-session
    // loop to stop (task-guard count → 0) before dropping the DashMap entries,
    // otherwise a still-running loop's `or_insert_with` re-creates them.
    for _ in 0..100 {
        if state.live_session_tasks(name) == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // Lock-map lifecycle: drop every per-session in-memory map entry so
    // session churn does not leak DashMap entries.
    state.forget_session(name);

    // If any card linked to this (now-deleted) session, re-publish the board
    // so open boards reflect the FK-nulled, now-stale link immediately.
    if had_linked_issues {
        crate::board::emit_board(state).await;
    }
    Ok(())
}

pub async fn duplicate(
    state: &AppState,
    src: &str,
    new_name: &str,
) -> Result<SessionView, AppError> {
    ensure_session(state, src).await?;
    // T6.4 — the caller no longer has to invent a name. §15.1 asks for a
    // `<name> copy` default, and an empty `new_name` is what requests it; a
    // supplied name still wins, so every existing caller is unchanged.
    let new_name = if new_name.trim().is_empty() {
        next_copy_name(state, src).await?
    } else {
        new_name.trim().to_string()
    };
    let new_name = new_name.as_str();
    if !valid_name(new_name) {
        return Err(AppError::BadRequest("invalid new_name".into()));
    }
    if db::sessions::exists(&state.pool, new_name).await? {
        return Err(AppError::Conflict(format!(
            "session '{new_name}' already exists"
        )));
    }
    db::sessions::duplicate(&state.pool, src, new_name).await?;
    // §4.1 — `duplicate()` bypasses `create()`'s dir-forcing and copies `dir`
    // verbatim. For a clone that INHERITED a non-NULL `company_id`, re-derive its
    // own `root_dir/<new_name>/` and mkdir it, so two company agents never share
    // a working folder. A main-bot clone (`company_id` NULL) keeps the
    // verbatim-copied dir, unchanged.
    if let Some(row) = db::sessions::get(&state.pool, new_name).await? {
        if let Some(cid) = row.company_id {
            if let Some(company) = db::companies::get(&state.pool, cid).await? {
                let forced = std::path::Path::new(&company.root_dir).join(new_name);
                std::fs::create_dir_all(&forced).map_err(|e| {
                    AppError::Internal(anyhow::anyhow!("mkdir {}: {e}", forced.display()))
                })?;
                db::sessions::set_dir(&state.pool, new_name, &forced.display().to_string())
                    .await?;
            }
        }
    }
    // T6.2 — the workflows come too, WITH THEIR STEPS, DISABLED. Before B5 no
    // child row was cloned at all, so "duplicate this agent" silently dropped
    // its jobs. They arrive disabled because a copy that immediately starts
    // firing is a surprise, and the framing is "a bot is its own template", not
    // "its own daemon" — the UI says so at the call site.
    match db::workflows::copy_for_session(&state.pool, src, new_name).await {
        Ok(0) => {}
        Ok(n) => tracing::info!(src = %src, new = %new_name, workflows = n, "duplicate: copied workflows (disabled)"),
        // Best-effort: a session without its workflows is still a usable copy,
        // and failing the whole duplicate over them would be worse.
        Err(e) => tracing::warn!(src = %src, error = %e, "duplicate: could not copy workflows"),
    }
    let hook_token = gen_hook_token();
    db::sessions::ensure_runtime(&state.pool, new_name, &hook_token).await?;
    state.hook_tokens.insert(new_name.to_string(), hook_token);
    // A duplicated session is a real session — give it the same detector
    // and steering delivery loops a created one gets.
    auto_actions::spawn_status_loop(state.clone(), new_name.to_string());
    steering::deliver_loop::spawn(state.clone(), new_name.to_string());
    get(state, new_name).await
}

/// The default name for a copy: `<name> copy`, then `<name> copy 2`, `3`, …
///
/// §15.1 asks for `<name> copy` with "the usual collision suffix". Slugs cannot
/// hold spaces, so the separator is `-` — the DISPLAY name is what a user
/// reads, and `duplicate` sets that to the new slug anyway.
async fn next_copy_name(state: &AppState, src: &str) -> Result<String, AppError> {
    let base = format!("{src}-copy");
    if !db::sessions::exists(&state.pool, &base).await? {
        return Ok(base);
    }
    // Bounded: 99 copies of one session is not a workflow, it is a runaway
    // loop, and returning a clean error beats scanning forever.
    for n in 2..100 {
        let candidate = format!("{base}-{n}");
        if !db::sessions::exists(&state.pool, &candidate).await? {
            return Ok(candidate);
        }
    }
    Err(AppError::Conflict(format!(
        "too many copies of '{src}' — name the next one yourself"
    )))
}

/// Config patch — the tmux-free fields of `PATCH .../config`. `model`,
/// `toggle_yolo`, and `new_conversation` involve flags/resume mechanics and live
/// with the lifecycle handlers below.
#[derive(Debug, Deserialize)]
pub struct ConfigInput {
    /// Edit the mutable display label (migration 0019). This is the user-facing
    /// "rename": it changes ONLY the label, never the slug — so the route, the
    /// tmux session, $SUPERMUX_SESSION, and the per-pane hook token all stay put
    /// and a running pane can never go stale. Free-form text.
    pub display_name: Option<String>,
    /// Low-level slug rename. Retained as an internal capability (kept out of the
    /// UI): mutating the slug rewrites the PK + every FK + the tmux name, and a
    /// running pane's frozen env can't follow — which is exactly the staleness
    /// the `display_name` split exists to avoid. Prefer `display_name`.
    pub rename: Option<String>,
    pub desc: Option<String>,
    pub dir: Option<String>,
    pub branch: Option<String>,
    pub mcp: Option<String>,
    pub tags: Option<Vec<String>>,
    pub toggle_pin: Option<bool>,
    pub toggle_auto_continue: Option<bool>,
    /// Freeze this session's identity mark (migration 0027). `Some("")` clears
    /// the override and returns the session to its derived face — the one way
    /// back, and the reason this is not a bare `Option<String>` meaning "unset".
    pub mark_pin: Option<String>,
    /// Set this bot's notification policy (migration 0028): `inherit` | `all` |
    /// `attention` | `off`. An unrecognised value is a 400 rather than a silent
    /// coercion — mis-typing this would quietly change whether the user's phone
    /// rings, which is exactly the class of failure that must be loud.
    pub notif: Option<String>,
    /// Per-bot MODEL selection (migration 0030), e.g. `"opus"`. Resolved against
    /// the provider's allowlist ([`lifecycle::resolve_model_flag`]) — an unknown
    /// value is a 400. `Some("")` clears it back to the provider default. Changing
    /// it is a LAUNCH-LINE change → the PATCH returns `restart_required: true` and
    /// the live agent is NOT relaunched under the user.
    pub model: Option<String>,
    /// The bot's "Notes it keeps" (migration 0030). Injected READ-ONLY into the
    /// system prompt at launch, so — like `model` and `desc` — a change here is a
    /// launch-line change and returns `restart_required: true`.
    pub memory: Option<String>,
    /// Reserved per-bot skills selection (migration 0030), a list of skill names.
    /// Stored as a JSON array. Nothing injects it yet, so unlike model/memory it
    /// does NOT set `restart_required`.
    pub skills: Option<Vec<String>>,
    /// Move this session to another Claude login (migration 0041's column):
    /// the dir exported as `CLAUDE_CONFIG_DIR` at launch. Same validation as on
    /// create (absolute, existing, `[A-Za-z0-9._/-]`). `Some("")` returns it to
    /// the host default. A launch-line change: `restart_required: true`, and the
    /// live agent keeps its login until its next start. Refused for a remote-host
    /// row, and for a session with a conversation when the new dir does not share
    /// the transcript tree (the restart would come up without that conversation).
    pub config_dir: Option<String>,
    /// The session's own agent binary (migration 0054). Same validation as on
    /// create; `Some("")` returns it to PATH. Codex sessions only, local only. A
    /// launch-line change: `restart_required: true`.
    #[serde(default)]
    pub agent_bin: Option<String>,
}

pub async fn config_patch(
    state: &AppState,
    name: &str,
    patch: ConfigInput,
) -> Result<SessionView, AppError> {
    ensure_session(state, name).await?;
    let mut current = name.to_string();
    let mut changed = false;
    // Set when the patch touches a LAUNCH-LINE property (model, or the role/notes
    // now injected at launch). The response carries this as `restart_required` so
    // the UI shows "Applies on next start" — we DELIBERATELY do not relaunch a
    // live agent under the user (see the module doc on the bypass-restart pattern
    // this mirrors: a launch-line change is applied by the next start, not by
    // yanking the agent out from under a running turn).
    let mut restart_required = false;

    if let Some(target) = patch.rename.as_deref() {
        let target = target.trim();
        if !valid_name(target) {
            return Err(AppError::BadRequest("invalid rename target".into()));
        }
        if target != current {
            if db::sessions::exists(&state.pool, target).await? {
                return Err(AppError::Conflict(format!(
                    "session '{target}' already exists"
                )));
            }
            // Complete the rename across all three layers so a RUNNING session
            // survives it. The live tmux session is named `supermux-<name>`, so
            // without renaming it the renamed row would point at a tmux target
            // that no longer exists and the terminal would go dark. Order: rename
            // tmux FIRST (the only fallible external step) so a failure aborts
            // before the DB drifts; the window/pane (and its pipe-pane capture)
            // survive the rename untouched.
            //
            // Runtime seam: the tmux rename is a TMUX-SHAPED step — it renames
            // an EXTERNAL multiplexer session that the DB row points at.
            //
            // The NATIVE runtime is name-keyed too, just on disk instead of in a
            // multiplexer: `<data>/native/<name>/` holds the spool, `meta.json`
            // and the holder's unix socket, and the running holder was told that
            // socket PATH at spawn — it can not be moved underneath it without a
            // protocol change. A DB-only rename therefore ORPHANED the holder
            // (and its agent, and the daemon's pump): the renamed row resolved to
            // a fresh, empty session dir while the old holder kept running
            // forever with nothing attached.
            //
            // So: refuse the rename while it is running (409, the same shape the
            // rest of the API uses for "wrong state"), and MOVE the directory
            // when it is not. Moving first keeps the tmux ordering discipline —
            // the fallible external step happens before the DB write.
            let live = if state.is_tmux_runtime(&current).await {
                let tmux = tmux::Tmux::new(&current);
                let live = tmux.exists().await.unwrap_or(false);
                if live {
                    tmux.rename_session(target).await?;
                }
                live
            } else {
                if state.runtime_for(&current).await?.alive().await {
                    return Err(AppError::Conflict(format!(
                        "session '{current}' is running — stop it before renaming \
                         (a native session's pty holder is keyed by its name and \
                         can not follow the rename while live)"
                    )));
                }
                native::rename_session_data(&current, target, &state.config.data_dir)
                    .map_err(|e| {
                        anyhow::anyhow!("moving native session data for '{current}': {e}")
                    })?;
                false
            };
            db::sessions::rename(&state.pool, &current, target).await?;
            // Carry the per-session in-memory maps (lock/watch/hook token) over.
            state.rename_session(&current, target);
            // The carried pty stream still polls the OLD tmux name for liveness;
            // drop it so the next attach rebuilds fresh against `supermux-<new>`
            // (same pattern as a restart). No-op for a stopped session.
            if live {
                state.pty_invalidate(target);
            }
            current = target.to_string();
        }
        changed = true;
    }
    if let Some(v) = patch.display_name {
        // The user-facing rename: relabel only. An empty/whitespace value resets
        // the label to the slug (so the UI never shows a blank title).
        let label = v.trim();
        let value = if label.is_empty() { current.as_str() } else { label };
        // Read the label we are replacing BEFORE the write, so the audit row can
        // say what it was. An empty stored label means "the slug" (see `view`),
        // so normalise both sides before comparing — otherwise clearing an
        // already-empty label would audit as a rename that changed nothing.
        let previous = db::sessions::get(&state.pool, &current)
            .await?
            .map(|s| s.display_name)
            .unwrap_or_default();
        let previous = if previous.is_empty() { current.clone() } else { previous };
        db::sessions::set_display_name(&state.pool, &current, value).await?;
        if previous != value {
            // Ledger row + `harness` tick: the transcript renders a rename only
            // when an AGENT did it (a line telling the owner what they typed two
            // seconds ago is ceremony), but the row is written either way so the
            // feed stays a complete history.
            let _ = audit_harness(
                state,
                "user",
                "session.rename",
                &current,
                json!({ "from": previous, "to": value }),
                &[current.as_str()],
            )
            .await;
        }
        changed = true;
    }
    if let Some(v) = patch.desc {
        db::sessions::set_desc(&state.pool, &current, &v).await?;
        // The role (`desc`) is now injected into the agent's system prompt at
        // launch (migration 0030 — "sluit rol nu echt aan"), so editing it is a
        // launch-line change that takes effect on the next start.
        restart_required = true;
        changed = true;
    }
    if let Some(v) = patch.dir {
        db::sessions::set_dir(&state.pool, &current, &v).await?;
        changed = true;
    }
    if let Some(v) = patch.branch {
        db::sessions::set_branch(&state.pool, &current, &v).await?;
        changed = true;
    }
    if let Some(v) = patch.mcp {
        db::sessions::set_mcp(&state.pool, &current, &v).await?;
        changed = true;
    }
    if let Some(v) = patch.tags {
        let json = serde_json::to_string(&v).unwrap_or_else(|_| "[]".into());
        db::sessions::set_tags(&state.pool, &current, &json).await?;
        changed = true;
    }
    if let Some(v) = patch.mark_pin {
        // An empty value CLEARS the override (back to the derived face) rather
        // than storing "". Validation is deliberately light — the client owns
        // the `"<silhouette>:<hue>"` vocabulary and decodes unknown values to
        // "no override", so a stale string degrades instead of failing a PATCH.
        let trimmed = v.trim();
        db::sessions::set_mark_pin(
            &state.pool,
            &current,
            if trimmed.is_empty() { None } else { Some(trimmed) },
        )
        .await?;
        changed = true;
    }
    if let Some(v) = patch.notif {
        let parsed = crate::notify::NotifPolicy::from_str(v.trim()).ok_or_else(|| {
            AppError::BadRequest(format!(
                "unknown notification policy '{v}' (expected inherit|all|attention|off)"
            ))
        })?;
        db::sessions::set_notif_policy(&state.pool, &current, parsed).await?;
        changed = true;
    }
    if let Some(v) = patch.model {
        // Resolve against the provider's allowlist (the provider is fixed at
        // create), store the mapped real id. `""` clears back to the default.
        // Never free text on the launch line (SEC-01) — an unknown value is a 400,
        // checked before the write so a rejected value never lands.
        let provider = db::sessions::get(&state.pool, &current)
            .await?
            .map(|s| s.provider)
            .unwrap_or_default();
        let id = match lifecycle::resolve_model_flag(&provider, v.trim()) {
            Ok(Some(id)) => id.to_string(),
            Ok(None) => String::new(),
            Err(msg) => return Err(AppError::BadRequest(msg)),
        };
        db::sessions::set_model(&state.pool, &current, &id).await?;
        restart_required = true;
        changed = true;
    }
    if let Some(v) = patch.memory {
        // The notes are injected READ-ONLY into the system prompt at launch, so a
        // change is a launch-line change (mirrors `desc`/`model`).
        db::sessions::set_memory(&state.pool, &current, &v).await?;
        restart_required = true;
        changed = true;
    }
    if let Some(v) = patch.skills {
        // Reserved: stored but not yet injected anywhere, so NOT a launch-line
        // change (no `restart_required`).
        let json = serde_json::to_string(&v).unwrap_or_else(|_| "[]".into());
        db::sessions::set_skills(&state.pool, &current, &json).await?;
        changed = true;
    }
    if let Some(v) = patch.config_dir {
        let row = db::sessions::get(&state.pool, &current)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("session '{current}' not found")))?;
        let value = if v.trim().is_empty() {
            String::new()
        } else {
            valid_config_dir(&v).map_err(AppError::BadRequest)?
        };
        if !value.is_empty() && row.host_id.is_some() {
            return Err(AppError::BadRequest(
                "config_dir is local-only; a remote-host session cannot take one".into(),
            ));
        }
        if !value.is_empty() && !lifecycle::launches_claude(&row.provider) {
            return Err(AppError::BadRequest(format!(
                "config_dir only applies to Claude sessions, not '{}'",
                row.provider
            )));
        }
        // Keep the conversation: a session that has one must land on a dir that
        // reads the same transcript tree, or its restart would boot fresh.
        if !row.cc_conversation_id.trim().is_empty() {
            let home = crate::claude_tools::atomic::claude_config_dir();
            let from = claude_account::effective_home(&row.config_dir, &home);
            let to = claude_account::effective_home(&value, &home);
            if !claude_account::shares_transcripts(&from, &to) {
                return Err(AppError::BadRequest(format!(
                    "config_dir '{}' does not share this session's transcripts ({}/projects); \
                     link its projects/ to the current one first, or the restart loses the conversation",
                    to.display(),
                    from.display()
                )));
            }
        }
        db::sessions::set_config_dir(&state.pool, &current, &value).await?;
        restart_required = true;
        changed = true;
    }
    if let Some(v) = patch.agent_bin {
        let row = db::sessions::get(&state.pool, &current)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("session '{current}' not found")))?;
        let value = if v.trim().is_empty() {
            String::new()
        } else {
            if row.host_id.is_some() {
                return Err(AppError::BadRequest(
                    "agent_bin is local-only; a remote-host session cannot take one".into(),
                ));
            }
            if !takes_agent_bin(&row.provider) {
                return Err(AppError::BadRequest(format!(
                    "agent_bin only applies to Codex sessions, not '{}'",
                    row.provider
                )));
            }
            valid_agent_bin(&v).map_err(AppError::BadRequest)?
        };
        db::sessions::set_agent_bin(&state.pool, &current, &value).await?;
        restart_required = true;
        changed = true;
    }
    if patch.toggle_pin.is_some() {
        db::sessions::toggle_pin(&state.pool, &current).await?;
        changed = true;
    }
    if patch.toggle_auto_continue.is_some() {
        db::sessions::toggle_auto_continue(&state.pool, &current).await?;
        changed = true;
    }

    if !changed {
        return Err(AppError::BadRequest("no recognized config field".into()));
    }
    let mut view = get(state, &current).await?;
    // The PATCH result's advisory bit: a launch-line change was made, so the UI
    // shows "Applies on next start" rather than relaunching the live agent. Only
    // ever set here — `get`/`list`/SSE rows leave it false (omitted on the wire).
    view.restart_required = restart_required;
    Ok(view)
}

// ── git status ───────────────────────────────────────────────────────────────

/// Live git status for a session's working dir, surfaced by
/// `GET /api/sessions/{name}/git`. The stored `branch` label is set once at
/// create time and goes stale; this reads the REAL state on demand so the info
/// panel never lies. Every field defaults to "not a repo" so a non-git dir (or a
/// missing `git` binary) degrades cleanly — the panel just hides the section.
#[derive(Debug, Default, Serialize)]
pub struct GitInfo {
    /// True when `dir` is inside a git work tree.
    pub repo: bool,
    /// Current branch name; the short commit SHA when HEAD is detached; empty
    /// when not a repo.
    pub branch: String,
    /// True when HEAD is detached (then `branch` holds the short SHA).
    pub detached: bool,
    /// True when the work tree has uncommitted changes (tracked or untracked).
    pub dirty: bool,
    /// Commits ahead of the upstream (0 when there is no upstream / not a repo).
    pub ahead: u32,
    /// Commits behind the upstream (0 when there is no upstream / not a repo).
    pub behind: u32,
}

/// Read the live git status of `dir` in a single `git status --porcelain=v2
/// --branch` (branch head, ahead/behind, and per-file change lines in one shot).
/// Never errors: anything other than a clean exit (not a repo, `git` absent, dir
/// gone) yields the default `GitInfo { repo: false, .. }`.
async fn git_info(dir: &str) -> GitInfo {
    let mut info = GitInfo::default();
    let out = match tokio::process::Command::new("git")
        .args(["-C", dir, "status", "--porcelain=v2", "--branch"])
        .output()
        .await
    {
        Ok(o) if o.status.success() => o,
        _ => return info,
    };
    info.repo = true;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut oid = String::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# branch.") {
            if let Some(v) = rest.strip_prefix("oid ") {
                oid = v.trim().to_string();
            } else if let Some(v) = rest.strip_prefix("head ") {
                let v = v.trim();
                if v == "(detached)" {
                    info.detached = true;
                } else {
                    info.branch = v.to_string();
                }
            } else if let Some(v) = rest.strip_prefix("ab ") {
                // "+<ahead> -<behind>"
                for tok in v.split_whitespace() {
                    if let Some(n) = tok.strip_prefix('+') {
                        info.ahead = n.parse().unwrap_or(0);
                    } else if let Some(n) = tok.strip_prefix('-') {
                        info.behind = n.parse().unwrap_or(0);
                    }
                }
            }
        } else if !line.starts_with('#') && !line.is_empty() {
            // Any 1/2/u/? entry line means the work tree is dirty.
            info.dirty = true;
        }
    }
    if info.detached {
        info.branch = oid.chars().take(12).collect();
    }
    info
}

// ── handlers ─────────────────────────────────────────────────────────────────

async fn list_handler(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
) -> Result<Json<Envelope<Vec<SessionView>>>, AppError> {
    // P3d — the roster is company-scoped for a MEMBER: they see ONLY their own
    // company's sessions (mirrors `GET /api/companies`'s own-filter and the SSE
    // per-subscriber filter). Owner/admin (`Scope::All`) see the whole fleet,
    // unchanged. `Scope::sees(None)` is false for a member, so an unstamped
    // main/PA bot never appears in a member's roster (fail-closed).
    let scope = crate::scope::Scope::of(ctx.0.as_ref());
    let rows: Vec<SessionView> = list(&state)
        .await?
        .into_iter()
        .filter(|s| scope.sees(s.company_id))
        .collect();
    Ok(ok(rows))
}

async fn list_archived_handler(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
) -> Result<Json<Envelope<Vec<SessionView>>>, AppError> {
    // P3d — the archived sheet is company-scoped for a MEMBER exactly like the
    // live roster (`list_handler`): they see ONLY their own company's archived
    // sessions. Owner/admin (`Scope::All`) see every company's, unchanged.
    // `Scope::sees(None)` is false for a member, so an unstamped archived row
    // never leaks into a member's list (fail-closed). This is the `{name}`-less
    // sibling of the sessions scope layer, which cannot fence a listing.
    let scope = crate::scope::Scope::of(ctx.0.as_ref());
    let rows: Vec<SessionView> = list_archived(&state)
        .await?
        .into_iter()
        .filter(|s| scope.sees(s.company_id))
        .collect();
    Ok(ok(rows))
}

async fn get_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<Envelope<SessionView>>, AppError> {
    Ok(ok(get(&state, &name).await?))
}

/// `POST /api/sessions`. With a non-blank `prompt` this also boots the session,
/// so one call does what previously took a disabled stub schedule plus a
/// run-now. The split of duties is deliberate: [`create`] owns the
/// `unless_live_prefix` guard (it has to, the check and the INSERT are one
/// critical section), and this handler owns the boot, which must stay OUTSIDE
/// that lock.
///
/// A blank or whitespace-only prompt counts as absent, so a client that always
/// sends the field gets exactly the old behaviour when it has nothing to say.
///
/// A failed start propagates (5xx) and the session row REMAINS: no rollback.
/// The row is the record that the spawn was requested, and it is what the
/// caller retries against; deleting it would also make the guard forget the
/// identity it just claimed. The returned view is the PRE-start snapshot, so
/// callers watch the status endpoints for the boot, not this response.
async fn create_handler(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
    Json(mut input): Json<CreateInput>,
) -> Result<impl IntoResponse, AppError> {
    // P3d: a scoped MEMBER may create/spawn agents ONLY in their OWN company.
    //   * `company_id` defaults to theirs when omitted;
    //   * an explicit `company_id` for ANOTHER company is a uniform 404 (a member
    //     cannot even learn another company exists by probing create).
    // Owner/admin (Scope::All) are unrestricted — any/no company as before.
    if let crate::scope::Scope::Company(hc) = crate::scope::Scope::of(ctx.0.as_ref()) {
        // Which Claude login a bot boots on is the owner's decision, at create
        // exactly as at PATCH /config: the dir is granted read-write inside the
        // company jail, so a member naming any existing directory here would
        // widen their own bot's sandbox to it. Members get the host default.
        if input.config_dir.as_deref().is_some_and(|d| !d.trim().is_empty()) {
            return Err(AppError::Forbidden(
                "only the owner can choose which Claude login a session uses".into(),
            ));
        }
        // Same for leaving no trace: the owner decides which bots keep no history.
        if input.no_history == Some(true) {
            return Err(AppError::Forbidden(
                "only the owner can create a session that keeps no history".into(),
            ));
        }
        match input.company_id {
            None => input.company_id = Some(hc),
            Some(c) if c == hc => {}
            Some(other) => {
                return Err(AppError::NotFound(format!("company id={other}")));
            }
        }
    }
    let prompt = input.prompt.take().filter(|p| !p.trim().is_empty());
    // Validate every requested connector BEFORE the row exists, so a bad id
    // creates nothing.
    let connector_ids = match input.connectors.take() {
        Some(ids) => crate::connectors::api::check_grantable(&state, &ids).await?,
        None => Vec::new(),
    };
    let v = create(&state, input).await?;
    // Grant before the boot below, so the first launch line already carries
    // them. A grant that still fails (e.g. the catalog card vanished between
    // the check and here) deletes the just-created session: no half state.
    for id in &connector_ids {
        if let Err(e) =
            crate::connectors::api::grant_to_session(&state, ctx.0.as_ref(), id, &v.name).await
        {
            if let Err(de) = delete(&state, &v.name).await {
                tracing::warn!(session = %v.name, error = %de, "create rollback: delete failed");
            }
            return Err(e);
        }
    }
    if let Some(p) = prompt {
        lifecycle::start(&state, &v.name, Some(&p)).await?;
    }
    let mut data = serde_json::to_value(&v).map_err(|e| AppError::Internal(e.into()))?;
    data["connectors"] = json!(connector_ids);
    Ok((StatusCode::CREATED, ok(data)))
}

async fn delete_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    delete(&state, &name).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn purge_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    purge(&state, &name).await?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
struct DuplicateInput {
    /// Optional since B5/T6.4: omit it (or send `""`) and the server picks
    /// `<name>-copy`, with the usual collision suffix. §15.1 asks that the
    /// caller not have to invent a name for what is conceptually "this one,
    /// again".
    #[serde(default)]
    new_name: String,
}

async fn duplicate_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(input): Json<DuplicateInput>,
) -> Result<impl IntoResponse, AppError> {
    let v = duplicate(&state, &name, &input.new_name).await?;
    Ok((StatusCode::CREATED, ok(v)))
}

async fn git_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let s = db::sessions::get(&state.pool, &name)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("session '{name}'")))?;
    // An explicit on-open fetch — `git_info` runs `git` as an async child, so a
    // large work tree's stat cost never blocks the runtime.
    let info = git_info(&s.dir).await;
    Ok(Json(json!({ "ok": true, "data": info })))
}

async fn config_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    ctx: crate::scope::OptCtx,
    Json(mut input): Json<ConfigInput>,
) -> Result<Json<Envelope<SessionView>>, AppError> {
    // Which Claude login a bot boots on is an owner decision: the dir is granted
    // read-write inside the company jail and carries that login's credentials,
    // so a company-scoped member may not point a bot at another one.
    if input.config_dir.is_some()
        && matches!(crate::scope::Scope::of(ctx.0.as_ref()), crate::scope::Scope::Company(_))
    {
        return Err(AppError::Forbidden(
            "only the owner can move a session to another Claude login".into(),
        ));
    }
    if input.dir.is_some() {
        // Workspace changes serialize with feedback capture and final delivery.
        let lock = state.lock_for(&name);
        let _guard = lock.lock().await;
        crate::scope::authorize_session_for_human(&state, ctx.0.as_ref(), &name).await?;
        if let Some(jail) = crate::scope::company_jail(&state, ctx.0.as_ref()).await? {
            let dir =
                crate::files::path_safe::resolve_safe(input.dir.as_deref().unwrap(), Some(&jail))
                    .await?;
            input.dir = Some(dir.to_string_lossy().into_owned());
        }
        return Ok(ok(config_patch(&state, &name, input).await?));
    }
    Ok(ok(config_patch(&state, &name, input).await?))
}

// ── lifecycle handlers ───────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct StartInput {
    #[serde(default)]
    prompt: Option<String>,
}

async fn start_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    // Body optional: `{}` or `{prompt}`.
    let input: StartInput = if body.is_empty() {
        StartInput { prompt: None }
    } else {
        serde_json::from_slice(&body)
            .map_err(|_| AppError::BadRequest("expected JSON body {prompt?}".into()))?
    };
    let result = lifecycle::start(&state, &name, input.prompt.as_deref()).await?;
    Ok(Json(json!({ "ok": true, "data": result })))
}

async fn stop_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    lifecycle::stop(&state, &name).await?;
    // A deliberate Stop: a boot audit a crash cut short must not bring it back.
    auto_actions::forget_pending_audit(&state.config.data_dir, &name);
    // Stop is async-shaped → 202 Accepted.
    Ok((StatusCode::ACCEPTED, Json(json!({ "ok": true }))))
}

#[derive(Debug, Deserialize)]
struct SendInput {
    text: String,
    /// Client-generated idempotency key (chat composer). The server dedups on it
    /// so a Retry of an already-typed message can never duplicate it. Optional:
    /// callers that omit it get the un-deduped path unchanged.
    #[serde(default)]
    send_id: Option<String>,
}

async fn send_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    // Stamped by `auth_human::auth_context_middleware` on every `protected_router`
    // request (`http.rs`), so the extractor never fails here. It is the ONLY
    // authority on who is sending — the author is resolved from it, never from
    // `SendInput` (a body-supplied author is exactly the forgery this closes).
    axum::Extension(ctx): axum::Extension<crate::auth_human::AuthContext>,
    Json(input): Json<SendInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    match ctx {
        // A scoped/known human colleague: server-stamp the `<supermux-human>`
        // provenance wrapper from the resolved identity, and attribute the action
        // to a real person + company in the audit ledger (P3c).
        crate::auth_human::AuthContext::Human {
            user_id,
            company_id,
            ..
        } => {
            // The display name is not on the AuthContext — resolve it from the
            // `human_users` row (the hue seed on the render side is the immutable
            // id, never this mutable name).
            let display_name = db::human_users::get(&state.pool, user_id)
                .await?
                .map(|u| u.display_name)
                .unwrap_or_default();
            lifecycle::send_human_text(
                &state,
                &name,
                &input.text,
                user_id,
                &display_name,
                company_id,
                input.send_id.as_deref(),
            )
            .await?;
            // Forensic attribution — no `emit_harness`: the message already
            // carries its own provenance in the transcript via the wrapper, so
            // this is a ledger row, not a second system line in chat.
            db::audit::log_authored(
                &state.pool,
                "user",
                "session.send",
                &name,
                json!({}),
                user_id,
                company_id,
            )
            .await?;
        }
        // The owner (bearer / ?_token). Byte-identical to the pre-P3c path: no
        // human wrapper, no per-person audit attribution.
        crate::auth_human::AuthContext::Owner => {
            lifecycle::send_chat_text(&state, &name, &input.text, input.send_id.as_deref())
                .await?;
        }
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
struct KeysInput {
    /// Accept either `{keys}` (canonical) or `{key}` for a single key.
    #[serde(default)]
    keys: Option<String>,
    #[serde(default)]
    key: Option<String>,
}

async fn keys_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(input): Json<KeysInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    let key = input
        .keys
        .or(input.key)
        .ok_or_else(|| AppError::BadRequest("expected {keys} or {key}".into()))?;
    lifecycle::send_keys(&state, &name, &key).await?;
    Ok(Json(json!({ "ok": true })))
}

/// `POST /api/sessions/{name}/external-edit/submit` (bearer auth). The dashboard's
/// native-editor sheet posts the edited text (`{requestId, text}`) on "Done"/"Save"
/// or `{requestId, cancelled:true}` on dismiss; we resolve the session's in-flight
/// edit so the `$EDITOR` bridge's `/result` long-poll returns. A stale/missing
/// `requestId` (edit already resolved, timed out, or superseded) → 409 (the
/// dashboard just drops the sheet). See `crate::external_edit`.
async fn external_edit_submit_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(body): Json<crate::external_edit::SubmitBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    crate::external_edit::submit(&state, &name, body).await?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
struct PasteInput {
    text: String,
    #[serde(default)]
    submit: bool,
}

async fn paste_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(input): Json<PasteInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    lifecycle::paste(&state, &name, &input.text, input.submit).await?;
    Ok(Json(json!({ "ok": true })))
}

/// `GET /api/sessions/{name}/login` — what is on the login screen right now.
///
/// Read-only and lock-free (it is a `peek` plus two pure classifiers), so the
/// card can poll it while the user is off in a browser without contending with
/// anything the session is doing.
async fn login_state_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let view = login::view(&state, &name).await?;
    Ok(Json(json!({ "ok": true, "data": view })))
}

/// The one write. `action` names the step; nothing else about the request can
/// change which keys land on the pty.
#[derive(Debug, Deserialize)]
struct LoginActionInput {
    action: String,
    /// `method` — 0-based row in `Select login method:`.
    #[serde(default)]
    index: Option<usize>,
    /// `code` — the full `code#state` string from the callback page.
    ///
    /// THIS FIELD IS A CREDENTIAL. It is validated, written to the pty and
    /// dropped: it is never stored in `last_send_text`, never put on the SSE
    /// stream, never written to a log line, and it is not echoed in the
    /// response. `#[serde(default)]` so a body without it deserialises rather
    /// than erroring with the field name in a 422 the log might carry.
    #[serde(default)]
    code: Option<String>,
    /// `code` — send Ctrl-U first. Set on a RETRY only (see `login::submit_code`).
    #[serde(default)]
    clear: bool,
    /// `start` — drive `/design-login` instead of `/login`.
    #[serde(default)]
    design: bool,
}

/// `POST /api/sessions/{name}/login`
async fn login_action_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(input): Json<LoginActionInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    match input.action.as_str() {
        "start" => {
            login::start(&state, &name, input.design).await?;
        }
        "method" => {
            login::choose_method(&state, &name, input.index.unwrap_or(0)).await?;
        }
        "code" => {
            let code = input
                .code
                .as_deref()
                .ok_or_else(|| AppError::BadRequest("no login code in the request".into()))?;
            login::submit_code(&state, &name, code, input.clear).await?;
        }
        // The mandatory Enter on `Login successful` — it is what writes
        // `hasCompletedOnboarding`. See `login::confirm`.
        "confirm" => login::confirm(&state, &name).await?,
        "cancel" => login::cancel(&state, &name).await?,
        other => {
            return Err(AppError::BadRequest(format!(
                "unknown login action '{other}' (start|method|code|confirm|cancel)"
            )))
        }
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Debug, Deserialize)]
struct PeekQuery {
    #[serde(default = "default_peek_lines")]
    lines: usize,
    /// `?ansi=1` → return the capture with its SGR escapes intact instead of the
    /// default ANSI-stripped text. Taken as a raw string rather than a `bool` so
    /// `1`/`true`/`yes`/`on`/a bare `?ansi` all work and an unparseable value
    /// can never 400 a read-only endpoint (it just reads as off).
    #[serde(default)]
    ansi: Option<String>,
}

fn default_peek_lines() -> usize {
    40
}

/// Read a query-string flag the forgiving way: present-and-not-falsey is on. A
/// bare `?ansi` (empty value) counts as on, `0`/`false`/`no`/`off`/whitespace as
/// off.
fn is_truthy_flag(v: &str) -> bool {
    // A bare `?ansi` (no `=value`) is the flag being SET.
    if v.is_empty() {
        return true;
    }
    match v.trim().to_ascii_lowercase().as_str() {
        // A blank value is not an intent; the rest are the usual falsey words.
        "" | "0" | "false" | "no" | "off" => false,
        _ => true,
    }
}

async fn peek_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    axum::extract::Query(q): axum::extract::Query<PeekQuery>,
) -> Result<Json<serde_json::Value>, AppError> {
    // Same envelope for both modes — only the capture channel differs.
    let text = match q.ansi.as_deref() {
        Some(v) if is_truthy_flag(v) => lifecycle::peek_ansi(&state, &name, q.lines).await?,
        _ => lifecycle::peek(&state, &name, q.lines).await?,
    };
    Ok(Json(json!({ "ok": true, "data": text })))
}

/// `PATCH /api/sessions/{name}/seen` — record where the user last read this
/// session, so the cursor follows them across devices (B5/T4).
///
/// The body is exactly B2's `SeenCursor` shape (`attention-tiers.ts`), because
/// this endpoint persists a client model that already exists rather than
/// inventing a second one: `{ ts, count?, epoch? }`, `ts` in server-clock **ms**.
///
/// **Monotonic.** A cursor older than the stored one is a no-op with a 200, not
/// a write and not an error. The scenario that forces this: a laptop tab that
/// has been asleep for an hour wakes, replays its last known cursor, and would
/// otherwise un-read on the phone every session the user has since caught up on.
/// A 200 is right because nothing is wrong — the client's view was simply
/// older, and `advanced: false` tells it so without asking it to handle a
/// failure it cannot act on.
///
/// Authorised by the dashboard bearer like every other session route. The
/// per-session hook token deliberately grants nothing here: hooks report what
/// the AGENT did, and where a HUMAN last looked is not something an agent may
/// assert (`tests/seen_cursor.rs` pins that).
#[derive(serde::Deserialize)]
pub struct SeenInput {
    /// Server-clock milliseconds. Required — a cursor with no position is not
    /// a cursor.
    pub ts: i64,
    /// `chat_tail.entry_count` at that moment, in the seq domain.
    #[serde(default)]
    pub count: Option<i64>,
    /// The chat-store epoch `count` was recorded under.
    #[serde(default)]
    pub epoch: Option<i64>,
}

async fn seen_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(input): Json<SeenInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    // 404 before the UPDATE, so a typo'd name is distinguishable from a
    // regressive cursor — both would otherwise be "0 rows affected".
    if !db::sessions::exists(&state.pool, &name).await? {
        return Err(AppError::NotFound(format!("session '{name}'")));
    }
    let advanced =
        db::sessions::set_seen(&state.pool, &name, input.ts, input.count, input.epoch).await?;
    Ok(Json(json!({ "ok": true, "data": { "advanced": advanced } })))
}

/// `POST /api/sessions/{name}/restart` — atomic stop→start (rung 2).
///
/// Preserves the conversation, worktree and workflows; destroys the live pty.
/// Exists because two clients composed this differently, and because a composed
/// stop+start leaves a window in which the auto-healer can race the user.
async fn restart_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let res = lifecycle::restart(&state, &name).await?;
    Ok(Json(json!({ "ok": true, "data": res })))
}

/// `POST /api/sessions/{name}/recover` — the manual holder heal (rung 1).
///
/// Returns the `Heal` outcome as a string so the UI can say WHY nothing
/// happened. Every non-`healed` outcome is a 200, not an error: "auto-heal is
/// off" and "this session type cannot be healed" are ANSWERS, not failures, and
/// modelling them as errors would push them into a generic red toast that says
/// less than the word itself does.
async fn recover_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let outcome = lifecycle::recover_holder(&state, &name).await?;
    Ok(Json(json!({
        "ok": true,
        "data": { "outcome": outcome.as_str(), "healed": outcome.healed() },
    })))
}

/// `POST /api/sessions/{name}/reset` — a fresh runtime (rung 3).
///
/// Preserves the worktree, workflows and config; destroys the conversation and
/// scrollback. Refuses a RUNNING session with a 409 rather than resetting under
/// a live pty — see `lifecycle::reset` for why that split-brain is worse than
/// the refusal.
async fn reset_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    lifecycle::reset(&state, &name).await?;
    Ok(Json(json!({ "ok": true })))
}

async fn archive_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let job_id = lifecycle::archive(&state, &name).await?;
    // Archive returns 202 + job_id immediately.
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "ok": true, "job_id": job_id })),
    ))
}

async fn unarchive_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    // Reverse of archive (the overview's Undo). Flips `archived = 0` + emits the
    // `sessions` SSE delta SYNCHRONOUSLY, so it returns 200 once the row is back.
    lifecycle::unarchive(&state, &name).await?;
    Ok(Json(json!({ "ok": true })))
}

// ── permission mode ──────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct ModeInput {
    /// The target permission mode: `normal` | `accept_edits` | `plan` | `bypass`.
    mode: String,
}

/// `POST /api/sessions/{name}/mode {mode}` — switch the Claude permission mode.
/// `normal`/`accept_edits`/`plan` cycle in place via targeted Shift+Tab
/// (re-reading the capture, capped retries); `bypass` does a clean relaunch
/// (stop → add the flag → resume). Returns the mode ACTUALLY in effect after
/// the op (the UI reflects truth) + whether it converged / relaunched.
async fn mode_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(input): Json<ModeInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    let target = status::Mode::from_token(&input.mode).ok_or_else(|| {
        AppError::BadRequest(format!(
            "invalid mode '{}' (expected normal|accept_edits|plan|bypass)",
            input.mode
        ))
    })?;
    let result = lifecycle::set_mode(&state, &name, target).await?;
    Ok(Json(json!({ "ok": true, "data": result })))
}

// ── store→chat CONNECT handoff ────────────────────────────────────────────────

/// Body of `POST /api/sessions/{name}/connect_request`: just the connector id to
/// raise the inline Connect card for. No secret ever rides this route — the
/// credential still flows ONLY through the vault write
/// (`POST /api/connectors/{id}/credential`) the card performs later.
#[derive(Debug, Deserialize)]
struct ConnectRequestBody {
    connector_id: String,
}

/// `POST /api/sessions/{name}/connect_request {connector_id}` — the store→chat
/// handoff. A human tap in the store PUSHES the same per-session live-state a
/// bot's own `connect(service)` tool sets ([`connect_ask::ConnectAsk`]), so the
/// existing web `ConnectCard` renders the pushed card with ZERO new render code.
///
/// **Two fences, both reused, no new scoping logic.**
///   1. The sessions sub-router's [`scope_session_middleware`] already ran
///      [`crate::scope::authorize_session_for_human`] for this `{name}` route
///      BEFORE the handler — a member targeting a foreign-company bot got the
///      uniform `NotFound("session '{name}'")` and never reaches here.
///   2. In-handler [`crate::scope::authorize_connector_target`] (mirrors `grant`)
///      re-confirms the target session is a member's own-company connector target
///      (`*`/foreign → uniform 404); owner/admin → no-op.
///
/// The OWNER path skips BOTH scope loads, so the explicit `db::sessions::get`
/// existence check is what stops a typo'd/nonexistent name from leaking a phantom
/// `session_activity` entry via [`AppState::set_connect_request`].
async fn connect_request_handler(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
    Path(name): Path<String>,
    Json(body): Json<ConnectRequestBody>,
) -> Result<Json<Envelope<serde_json::Value>>, AppError> {
    let id = body.connector_id.trim().to_string();
    // Same caps/charset guard `grant` uses — the id becomes the card's key.
    if !crate::connectors::manifest::valid_connector_id(&id) {
        return Err(AppError::BadRequest("invalid connector id".into()));
    }
    // Fence 2: a member's connect target must be an own-company session (a real
    // session slug here — never `*`/`@company:` given the name charset), so this
    // reduces to `authorize_session_for_human`. Owner/admin: no-op.
    crate::scope::authorize_connector_target(&state, ctx.0.as_ref(), &name).await?;
    // Unknown session → 404. Needed because the OWNER path skipped fence 1, and
    // `set_connect_request` would otherwise create a phantom activity entry for a
    // name that has no row.
    db::sessions::get(&state.pool, &name)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("session '{name}'")))?;
    // Unknown connector → 404. Resolve like `connectors::api::get_one`: an
    // installed DB row, else the catalog mirror (a bot can `connect()` an
    // un-installed catalog id, and the card renders from the mirror), else 404.
    let known = crate::db::connectors::get(&state.pool, &id)
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!(e)))?
        .is_some()
        || crate::connectors::catalog::mirror()
            .cached_cards()
            .await
            .iter()
            .any(|c| c.get("id").and_then(serde_json::Value::as_str) == Some(id.as_str()));
    if !known {
        return Err(AppError::NotFound(format!("connector '{id}'")));
    }
    // The ONLY write — the same live-state the hook producer sets, built the same
    // way (`id: None` → the web keys the card on `connector_id`).
    let changed = state.set_connect_request(
        &name,
        connect_ask::ConnectAsk { id: None, connector_id: id.clone() },
    );
    if changed {
        // The exact `sessions` SSE delta the hook producer fires (carries
        // `connect_request`), so the roster/chat update live with no refetch.
        crate::hooks::broadcast_activity_delta(&state, &name);
    }
    Ok(ok(json!({ "connector_id": id })))
}

/// `POST /api/sessions/{name}/connect_request/dismiss` — the human tapped "Not
/// now": clear the session's pending connect ask (the SAME live-state the hook
/// producer / the store handoff set). Same two fences as the push handler.
async fn connect_request_dismiss_handler(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
    Path(name): Path<String>,
) -> Result<Json<Envelope<serde_json::Value>>, AppError> {
    crate::scope::authorize_connector_target(&state, ctx.0.as_ref(), &name).await?;
    db::sessions::get(&state.pool, &name)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("session '{name}'")))?;
    let changed = state.clear_connect_request(&name);
    if changed {
        crate::hooks::broadcast_activity_delta(&state, &name);
    }
    Ok(ok(json!({ "dismissed": changed })))
}

// ── resume picker ────────────────────────────────────────────────────────────

/// `GET /api/sessions/{name}/resumable` — past Claude conversations for the
/// session's working dir, newest-first. Empty list when the dir has no project
/// folder / no conversations (the picker hides Resume).
async fn resumable_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    let s = db::sessions::get(&state.pool, &name)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("session '{name}'")))?;
    let dir = s.dir.clone();
    // Same rule as the launch line (migration 0041): the session's own config
    // dir only applies when the session actually boots claude. A codex/kimi/
    // shell row that carries one (via `duplicate`) reads the daemon's
    // transcripts, exactly as it did before the column existed.
    let config_dir = if lifecycle::launches_claude(&s.provider) {
        s.config_dir.clone()
    } else {
        String::new()
    };
    // Filesystem scan can touch large transcripts → off the async runtime.
    let list = tokio::task::spawn_blocking(move || resumable::list_for_dir(&config_dir, &dir))
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("resumable scan join failed: {e}")))?;
    Ok(Json(json!({ "ok": true, "data": list })))
}

#[derive(Debug, Deserialize)]
struct ResumeInput {
    id: String,
}

/// `POST /api/sessions/{name}/resume {id}` — set the session's Claude
/// conversation id, then run the existing start path. The launch builder turns
/// `cc_conversation_id` into `claude --resume <id>`, so the session resumes that
/// conversation instead of booting fresh.
async fn resume_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(input): Json<ResumeInput>,
) -> Result<Json<serde_json::Value>, AppError> {
    let id = input.id.trim();
    if id.is_empty() {
        return Err(AppError::BadRequest("expected {id}".into()));
    }
    // Boundary charset check: the id is interpolated into a shell launch line
    // downstream, so reject anything outside `[A-Za-z0-9._-]{1,128}` BEFORE
    // the DB write to keep shell-meta characters out of `cc_conversation_id`.
    if !valid_cc_id(id) {
        return Err(AppError::BadRequest("invalid conversation id".into()));
    }
    // Validate the session exists before touching the row.
    ensure_session(&state, &name).await?;
    db::sessions::set_cc_conversation_id(&state.pool, &name, id).await?;
    let result = lifecycle::start(&state, &name, None).await?;
    Ok(Json(json!({ "ok": true, "data": result })))
}

// ── tracked files ────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct FilesBody {
    files: Vec<String>,
}

async fn tracked_list_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    ensure_session(&state, &name).await?;
    let files = db::tracked_files::list(&state.pool, &name).await?;
    Ok(Json(json!({ "ok": true, "data": { "files": files } })))
}

async fn tracked_add_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(body): Json<FilesBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    ensure_session(&state, &name).await?;
    db::tracked_files::add(&state.pool, &name, &body.files).await?;
    let files = db::tracked_files::list(&state.pool, &name).await?;
    Ok(Json(json!({ "ok": true, "data": { "files": files } })))
}

async fn tracked_remove_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    ensure_session(&state, &name).await?;
    let req: FilesBody = serde_json::from_slice(&body)
        .map_err(|_| AppError::BadRequest("expected JSON body {files:[...]}".into()))?;
    db::tracked_files::remove(&state.pool, &name, &req.files).await?;
    let files = db::tracked_files::list(&state.pool, &name).await?;
    Ok(Json(json!({ "ok": true, "data": { "files": files } })))
}

// ── steering queue ───────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct SteerBody {
    text: String,
}

#[derive(Debug, Deserialize)]
struct SteerClear {
    id: Option<i64>,
}

async fn steer_list_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, AppError> {
    ensure_session(&state, &name).await?;
    let items = db::steering::list(&state.pool, &name).await?;
    Ok(Json(json!({ "ok": true, "data": items })))
}

async fn steer_add_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(body): Json<SteerBody>,
) -> Result<Json<serde_json::Value>, AppError> {
    ensure_session(&state, &name).await?;
    if body.text.trim().is_empty() {
        return Err(AppError::BadRequest("text required".into()));
    }
    let id = db::steering::enqueue(&state.pool, &name, &body.text).await?;
    Ok(Json(json!({ "ok": true, "id": id, "message": "queued" })))
}

async fn steer_clear_handler(
    State(state): State<AppState>,
    Path(name): Path<String>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, AppError> {
    ensure_session(&state, &name).await?;
    // Body is optional: empty (or unparsable) means "clear all".
    let id = if body.is_empty() {
        None
    } else {
        serde_json::from_slice::<SteerClear>(&body)
            .ok()
            .and_then(|r| r.id)
    };
    let cleared = match id {
        Some(i) => db::steering::clear_one(&state.pool, &name, i).await?,
        None => db::steering::clear(&state.pool, &name).await?,
    };
    Ok(Json(json!({ "ok": true, "cleared": cleared })))
}

// ── unit tests for the pure validators ───────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A statusline snapshot carrying `rate_limits`, as Claude Code sends it.
    fn statusline_with(raw: serde_json::Value) -> chat::statusline::Statusline {
        chat::statusline::Statusline::from_payload(&raw).expect("payload is an object")
    }

    #[test]
    fn live_model_carries_the_statuslines_model_object() {
        // Live-captured on Claude Code 2.1.326 right after a session-only
        // `/model` pick: the statusline re-fires at once with the new object.
        let s = statusline_with(json!({
            "model": { "id": "claude-fable-5-2", "display_name": "Fable 5.2" }
        }));
        assert_eq!(
            LiveModel::from_statusline(&s),
            Some(LiveModel { id: "claude-fable-5-2".into(), display_name: "Fable 5.2".into() })
        );
    }

    #[test]
    fn live_model_is_absent_without_an_id_and_derives_a_name_from_the_id() {
        assert_eq!(LiveModel::from_statusline(&statusline_with(json!({}))), None);
        assert_eq!(
            LiveModel::from_statusline(&statusline_with(json!({ "model": { "id": "  " } }))),
            None
        );
        assert_eq!(
            LiveModel::from_statusline(&statusline_with(json!({ "model": { "id": "claude-x" } }))),
            Some(LiveModel { id: "claude-x".into(), display_name: "X".into() })
        );
    }

    #[test]
    fn rate_limits_reads_both_buckets_and_keeps_claude_codes_units() {
        let s = statusline_with(json!({
            "rate_limits": {
                "five_hour": { "used_percentage": 41.5, "resets_at": 1_755_400_000_i64 },
                "seven_day": { "used_percentage": 77.0, "resets_at": 1_755_900_000_i64 }
            }
        }));
        let r = RateLimits::from_statusline(&s).expect("both buckets");
        assert_eq!(r.five_hour.as_ref().unwrap().used_pct, 41.5);
        // SECONDS, passed through unconverted. A silent unit change here is a
        // countdown wrong by a factor of 1000.
        assert_eq!(r.five_hour.as_ref().unwrap().resets_at, Some(1_755_400_000));
        assert_eq!(r.seven_day.as_ref().unwrap().used_pct, 77.0);
    }

    #[test]
    fn rate_limits_is_absent_rather_than_zero_when_the_payload_has_none() {
        // The documented shape: `rate_limits` is OPTIONAL and absent on a fresh
        // boot. Reporting 0 % for "not reported" would draw a full-headroom
        // gauge for a session nobody has measured.
        let fresh = statusline_with(json!({ "model": { "id": "claude-opus-5" } }));
        assert_eq!(RateLimits::from_statusline(&fresh), None);
        // Present but empty, and present with a bucket that has no percentage:
        // both are "nothing to show", never a bucket with a NaN in it.
        assert_eq!(
            RateLimits::from_statusline(&statusline_with(json!({ "rate_limits": {} }))),
            None
        );
        assert_eq!(
            RateLimits::from_statusline(&statusline_with(
                json!({ "rate_limits": { "five_hour": { "resets_at": 1 } } })
            )),
            None
        );
    }

    #[test]
    fn rate_limits_takes_one_bucket_when_only_one_is_reported() {
        let s = statusline_with(json!({
            "rate_limits": { "seven_day": { "used_percentage": 12 } }
        }));
        let r = RateLimits::from_statusline(&s).expect("one bucket is enough");
        assert!(r.five_hour.is_none());
        assert_eq!(r.seven_day.unwrap().used_pct, 12.0);
    }

    #[test]
    fn peek_ansi_flag_accepts_the_usual_truthy_spellings() {
        // `?ansi=1` is the documented spelling, but a hand-typed `true`/`yes`/a
        // bare `?ansi` must not silently fall back to the plain mode (a silently
        // colourless capture is invisible until a mini-view renders flat grey).
        for yes in ["1", "true", "TRUE", "yes", "on", ""] {
            assert!(is_truthy_flag(yes), "{yes:?} should read as on");
        }
        for no in ["0", "false", "no", "off", "  "] {
            assert!(!is_truthy_flag(no), "{no:?} should read as off");
        }
    }

    #[test]
    fn guard_prefix_is_bounded_and_charset_checked() {
        // Real prefixes an operator dispatches with.
        for ok in &["router-", "acme.bot", "team_01", "a", "-lead", "..", "A1.b2-c3"] {
            assert!(valid_guard_prefix(ok), "{ok:?} should validate");
        }
        assert!(valid_guard_prefix(&"n".repeat(100)), "exactly at the cap is fine");
        // The unbounded-key-space bug: a long or exotic prefix must never reach
        // `spawn_guard_for`, which inserts a permanent map entry keyed by it.
        assert!(!valid_guard_prefix(&"n".repeat(101)));
        assert!(!valid_guard_prefix(&"x".repeat(100_000)));
        assert!(!valid_guard_prefix(""));
        for bad in &["has space", "semi;colon", "back`tick", "dollar$", "sl/ash", "quo\"te"] {
            assert!(!valid_guard_prefix(bad), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn valid_name_basics_and_leading_dash() {
        // Accept: ordinary slugs plus internal `-`, `.`, `_`.
        for ok in &["a", "alpha", "team_01", "host.local", "abc-def", "A1.b2-c3"] {
            assert!(valid_name(ok), "{ok:?} should validate");
        }
        // Reject: empty, shell-meta, length cap, AND leading `-` (CLI-flag
        // injection guard — `--session-id -evil` would parse as a flag).
        for bad in &[
            "",
            " ",
            "with space",
            "back`tick",
            "slash/x",
            "semi;rm",
            "-leadingdash",
            "-",
            "--double",
        ] {
            assert!(!valid_name(bad), "{bad:?} should reject");
        }
        // Length cap (>100 rejected).
        let too_long: String = std::iter::repeat('a').take(101).collect();
        assert!(!valid_name(&too_long));
    }

    /// `valid_cc_id` accepts the real Claude id shapes (UUIDv4, alphanumeric
    /// + dashes/dots/underscores) and rejects every shell metacharacter that
    /// could otherwise break out of the launch line in `build_launch_command`.
    #[test]
    fn valid_cc_id_charset() {
        // Accept: UUIDv4, plain alphanumeric, dashes/dots/underscores.
        assert!(valid_cc_id("550e8400-e29b-41d4-a716-446655440000"));
        assert!(valid_cc_id("abcDEF123"));
        assert!(valid_cc_id("a.b_c-d"));
        // Reject: every shell-meta char that matters for `--resume <id>`.
        for bad in &[
            "",                 // empty
            "id with space",    // word-split
            "id;rm -rf /",      // command chain
            "id`whoami`",       // backtick subshell
            "id$USER",          // var expansion
            "id'quoted'",       // single quote (our launch-line wrapper)
            "id\"dq\"",         // double quote
            "id|cat",           // pipe
            "id&bg",            // background
            "id\nnewline",      // newline
            // Path-traversal escapes. Harmless as a `--resume` argument, but the
            // A2 chat data plane resolves this id into `<project>/<id>.jsonl`
            // and `<project>/<id>/subagents/`, and `..` walks out of the project
            // dir. Same exclusion `valid_name` already carries.
            ".",
            "..",
            "...",
        ] {
            assert!(!valid_cc_id(bad), "{bad:?} should reject");
        }
        assert!(valid_cc_id("..a"), "dots are still legal INSIDE an id");
        // Length cap (>128 rejected).
        let too_long: String = std::iter::repeat('a').take(129).collect();
        assert!(!valid_cc_id(&too_long));
    }

    /// `valid_config_dir` cleans what it accepts. The 400 cases that need a
    /// live filesystem (missing dir, a file, shell-meta) are pinned end to end
    /// in `tests/session_config_dir.rs`; this covers the pure-string edges that
    /// an HTTP test cannot reach: surrounding whitespace, a trailing `/`, the
    /// root dir, and the length cap.
    #[test]
    fn valid_config_dir_cleans_the_value() {
        // `/tmp` exists on every host that runs this suite.
        assert_eq!(valid_config_dir("/tmp").unwrap(), "/tmp");
        assert_eq!(valid_config_dir("  /tmp  ").unwrap(), "/tmp");
        // Trailing slashes go, so the web tag reads the last real segment.
        assert_eq!(valid_config_dir("/tmp//").unwrap(), "/tmp");
        // A path of only slashes IS the root dir, not an empty string.
        assert_eq!(valid_config_dir("///").unwrap(), "/");
        // Relative paths never reach the charset check.
        assert!(valid_config_dir(".claude-second")
            .unwrap_err()
            .contains("absolute"));
        // Length cap (>512 rejected) before the filesystem is touched.
        let too_long: String = std::iter::once('/')
            .chain(std::iter::repeat('a').take(512))
            .collect();
        assert!(valid_config_dir(&too_long).unwrap_err().contains("512"));
    }

    // ── runtime seam: the `runtime` column, end to end ───────────────────────

    async fn test_state() -> (AppState, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("supermux-runtime-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = crate::config::Config {
            data_dir: dir.clone(),
            bind: "127.0.0.1:0".parse().unwrap(),
            extra_binds: vec![],
            tls: Default::default(),
            auth_token: "test-token".to_string(),
            provider_defaults: Default::default(),
            ws: Default::default(),
            swarm_reaper: Default::default(),
            remote_callback_url: None,
            push_sub: None,
            github_token: None,
            statusline_tap: false,
            isolation_mode: crate::isolation::IsolationMode::BestEffort,
            company_isolation: Vec::new(),
            human_auth: Default::default(),
            extra_origins: Vec::new(),
        };
        let pool = crate::db::init(&config).await.expect("init pool");
        (AppState::new(pool, config), dir)
    }

    fn input(name: &str) -> CreateInput {
        CreateInput {
            name: name.into(),
            display_name: None,
            dir: Some("/tmp".into()),
            desc: None,
            provider: Some("shell".into()),
            creator: None,
            flags: None,
            bypass_permissions: None,
            tags: None,
            branch: None,
            mcp: None,
            worktree: None,
            host_id: None,
            runtime: None,
            model: None,
            company_id: None,
            archive_on_stop: None,
            config_dir: None,
            agent_bin: Default::default(),
            no_history: Default::default(),
            ..Default::default()
        }
    }

    /// Seed a company row directly in the DB and return `(id, root_dir)`. The
    /// `root_dir` is a real temp dir so the create-path `mkdir` + canonicalize
    /// checks operate on an existing tree.
    async fn seed_company(state: &AppState, slug: &str) -> (i64, String) {
        let root = std::env::temp_dir()
            .join(format!("supermux-co-root-{}", uuid::Uuid::new_v4()))
            .join(slug);
        std::fs::create_dir_all(&root).unwrap();
        let root = root.display().to_string();
        let c = db::companies::create(&state.pool, slug, slug, &root)
            .await
            .unwrap();
        (c.id, root)
    }

    /// §4.1: a company session's `dir` is FORCED under `<root_dir>/<name>/`
    /// whenever the client dir is not honored. The server OWNS the company
    /// session namespace: a client-supplied `dir` OUTSIDE the root is
    /// overridden, never a 400, so hiring a bot in a company just works. (A
    /// client dir INSIDE the root is honored instead, see
    /// `company_session_dir_honors_client_dir_inside_root`.) A main bot (no
    /// company) keeps its free-form dir.
    #[tokio::test]
    async fn company_session_dir_is_forced_under_root_ignoring_client_dir() {
        let (state, dir) = test_state().await;
        let (acme, root) = seed_company(&state, "acme").await;

        // No supplied dir → forced to <root>/bot-a.
        let mut a = input("bot-a");
        a.dir = None;
        a.company_id = Some(acme);
        let view = create(&state, a).await.expect("create bot-a");
        let want = std::path::Path::new(&root).join("bot-a").display().to_string();
        assert_eq!(view.dir, want, "dir forced under root_dir/<name>");
        assert_eq!(view.company_id, Some(acme));
        assert!(std::path::Path::new(&want).is_dir(), "forced folder mkdir'd");

        // A bogus client dir outside the root is IGNORED, not rejected: the bot
        // is created (200) and its dir is overridden to <root>/bot-b.
        let mut b = input("bot-b");
        b.dir = Some("/tmp/whatever-not-under-root".into());
        b.company_id = Some(acme);
        let bview = create(&state, b).await.expect("create bot-b (client dir ignored)");
        let want_b = std::path::Path::new(&root).join("bot-b").display().to_string();
        assert_eq!(bview.dir, want_b, "client dir ignored, forced under root_dir/<name>");
        assert_eq!(bview.company_id, Some(acme));
        assert!(std::path::Path::new(&want_b).is_dir(), "forced folder mkdir'd");

        // A main bot (no company) keeps its supplied dir, unchanged.
        let mut m = input("main-x");
        m.dir = Some("/tmp".into());
        let mview = create(&state, m).await.expect("create main-x");
        assert_eq!(mview.dir, "/tmp");
        assert_eq!(mview.company_id, None);

        // An unknown company id is a 404, not a silent create.
        let mut g = input("ghost");
        g.company_id = Some(999_999);
        match create(&state, g).await {
            Err(AppError::NotFound(_)) => {}
            other => panic!("expected NotFound for unknown company, got {other:?}"),
        }

        crate::sessions::native::forget("bot-a");
        crate::sessions::native::forget("bot-b");
        crate::sessions::native::forget("main-x");
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A throwaway company root for the [`honored_company_dir`] unit tests.
    /// Returns `(root, cleanup_base)`: the root is one level below the base so
    /// a `..` from the root still lands in a dir the test owns.
    fn helper_root(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let base =
            std::env::temp_dir().join(format!("supermux-honored-{tag}-{}", uuid::Uuid::new_v4()));
        let root = base.join("co-root");
        std::fs::create_dir_all(&root).unwrap();
        (root, base)
    }

    /// §4.1: no client dir and a blank client dir are NEVER honored, whatever
    /// happens to live inside the root. This is the `$HOME` regression guard:
    /// `create()` must pass `input.dir`, not the main-bot default that falls
    /// back to `$HOME`, so even a root that CONTAINS a plausible default
    /// cannot turn an absent dir into an honored one.
    #[test]
    fn honored_company_dir_ignores_absent_and_blank_client_dir() {
        let (root, base) = helper_root("blank");
        // A real, canonicalizable dir inside the root, standing in for the
        // `$HOME` (or cwd) that the old code fed into this check.
        std::fs::create_dir_all(root.join("home")).unwrap();

        assert_eq!(honored_company_dir(None, &root), None, "no client dir");
        assert_eq!(honored_company_dir(Some(""), &root), None, "empty client dir");
        assert_eq!(honored_company_dir(Some("   "), &root), None, "blank client dir");
        assert_eq!(
            honored_company_dir(Some("\t\n"), &root),
            None,
            "whitespace-only client dir"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// §4.1: a real subdir of the root is honored, canonicalized, and so is a
    /// dir written with surrounding whitespace or an interior `.` segment.
    #[test]
    fn honored_company_dir_honors_a_dir_inside_the_root() {
        let (root, base) = helper_root("inside");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let want = std::fs::canonicalize(&repo).unwrap();

        assert_eq!(honored_company_dir(Some(repo.to_str().unwrap()), &root), Some(want.clone()));
        assert_eq!(
            honored_company_dir(Some(&format!("  {}  ", repo.display())), &root),
            Some(want.clone()),
            "surrounding whitespace is trimmed"
        );
        let dotted = root.join(".").join("repo").display().to_string();
        assert_eq!(
            honored_company_dir(Some(&dotted), &root),
            Some(want),
            "canonicalization resolves `.` segments"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// §4.1: the root ITSELF is not honored, spelled plainly or with a trailing
    /// `.`: a bot whose cwd is the company root would drag the whole company
    /// tree along on a later `move_company`.
    #[test]
    fn honored_company_dir_refuses_the_root_itself() {
        let (root, base) = helper_root("self");
        assert_eq!(honored_company_dir(Some(root.to_str().unwrap()), &root), None);
        let dotted = root.join(".").display().to_string();
        assert_eq!(honored_company_dir(Some(&dotted), &root), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// §4.1: a symlink that LIVES inside the root but POINTS outside it is not
    /// a way out. Canonicalization resolves the link before the prefix check.
    #[test]
    fn honored_company_dir_rejects_a_symlink_escaping_the_root() {
        let (root, base) = helper_root("symlink");
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let link = root.join("escape");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        assert_eq!(honored_company_dir(Some(link.to_str().unwrap()), &root), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// §4.1: `..` out of the root is refused even though the target is a REAL
    /// dir, so the refusal comes from the prefix check and not from a failed
    /// canonicalize.
    #[test]
    fn honored_company_dir_rejects_traversal_out_of_the_root() {
        let (root, base) = helper_root("traversal");
        std::fs::create_dir_all(base.join("elsewhere")).unwrap();
        let traversal = root.join("..").join("elsewhere").display().to_string();

        assert_eq!(honored_company_dir(Some(&traversal), &root), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// §4.1: the check is by path COMPONENT, so a sibling whose name merely
    /// starts with the root's name is outside the jail. A string prefix check
    /// would wrongly accept `co-root-evil` for root `co-root`.
    #[test]
    fn honored_company_dir_rejects_a_sibling_with_the_root_as_a_string_prefix() {
        let (root, base) = helper_root("sibling");
        let evil = base.join("co-root-evil");
        std::fs::create_dir_all(&evil).unwrap();

        assert!(
            evil.display().to_string().starts_with(&root.display().to_string()),
            "fixture must be a string prefix of the root, or this test proves nothing"
        );
        assert_eq!(honored_company_dir(Some(evil.to_str().unwrap()), &root), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// §4.1: a dir that does not exist, and a root that does not exist, both
    /// fall back to forced instead of being honored on a path that cannot be
    /// resolved.
    #[test]
    fn honored_company_dir_rejects_unresolvable_paths() {
        let (root, base) = helper_root("missing");
        let ghost = root.join("no-such-dir");
        assert_eq!(honored_company_dir(Some(ghost.to_str().unwrap()), &root), None);

        let missing_root = base.join("no-such-root");
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        assert_eq!(
            honored_company_dir(Some(real.to_str().unwrap()), &missing_root),
            None,
            "an uncanonicalizable root falls back to forced"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// §4.1: an existing REGULAR FILE inside the root is not a session cwd.
    /// It canonicalizes and it passes the prefix check, so only the is-a-dir
    /// filter keeps it out; without that the 200 would be followed much later
    /// by a start that fails with a misleading "directory does not exist".
    #[test]
    fn honored_company_dir_rejects_a_regular_file_inside_the_root() {
        let (root, base) = helper_root("file");
        let f = root.join("README.md");
        std::fs::write(&f, b"not a directory").unwrap();

        assert_eq!(honored_company_dir(Some(f.to_str().unwrap()), &root), None);
        // Same name, now a dir: honored, so the refusal above is the file-ness
        // and not the path.
        std::fs::remove_file(&f).unwrap();
        std::fs::create_dir_all(&f).unwrap();
        assert_eq!(
            honored_company_dir(Some(f.to_str().unwrap()), &root),
            std::fs::canonicalize(&f).ok()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// §4.1: a RELATIVE client dir is refused even when it really does resolve
    /// inside the root, because it resolves against the daemon's working
    /// directory: the outcome of a request must not depend on how the server
    /// was started. The fixture is rooted under the process cwd (the crate's
    /// `target/`, gitignored and disposable) so the relative path genuinely
    /// lands in the root and the refusal cannot be an accident.
    #[test]
    fn honored_company_dir_rejects_a_relative_client_dir() {
        let cwd = std::env::current_dir().expect("cwd");
        let rel_base = std::path::PathBuf::from("target")
            .join(format!("supermux-honored-rel-{}", uuid::Uuid::new_v4()));
        let repo_rel = rel_base.join("co-root").join("repo");
        std::fs::create_dir_all(&repo_rel).unwrap();
        let root_abs = cwd.join(&rel_base).join("co-root");
        let repo_abs = cwd.join(&repo_rel);

        // The fixture is real: the relative spelling DOES resolve inside root.
        assert!(std::fs::canonicalize(&repo_rel)
            .unwrap()
            .starts_with(std::fs::canonicalize(&root_abs).unwrap()));

        assert_eq!(
            honored_company_dir(Some(repo_rel.to_str().unwrap()), &root_abs),
            None,
            "a relative client dir is refused"
        );
        assert_eq!(
            honored_company_dir(Some(repo_abs.to_str().unwrap()), &root_abs),
            std::fs::canonicalize(&repo_abs).ok(),
            "the same dir spelled absolutely is honored"
        );

        let _ = std::fs::remove_dir_all(cwd.join(&rel_base));
    }

    /// §4.1: an EXPLICIT client dir that canonicalizes INSIDE the company root
    /// is HONORED. A client may start a session in a repo that already lives
    /// in the company tree; forcing `<root>/<name>/` there would strand that
    /// boot in an empty per-session dir.
    #[tokio::test]
    async fn company_session_dir_honors_client_dir_inside_root() {
        let (state, dir) = test_state().await;
        let (acme, root) = seed_company(&state, "acme").await;

        // A real repo inside the company root, exactly what the dispatcher sends.
        let repo = std::path::Path::new(&root).join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let mut a = input("bot-in-root");
        a.dir = Some(repo.display().to_string());
        a.company_id = Some(acme);
        let view = create(&state, a).await.expect("create bot-in-root");

        let want = std::fs::canonicalize(&repo).unwrap().display().to_string();
        assert_eq!(view.dir, want, "an in-root client dir is honored as sent");
        assert_eq!(view.company_id, Some(acme));
        let forced = std::path::Path::new(&root).join("bot-in-root");
        assert!(
            !forced.exists(),
            "the forced per-session dir must not be created when the client dir wins"
        );

        crate::sessions::native::forget("bot-in-root");
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// §4.1: a symlink that LIVES inside the root but POINTS outside it is not
    /// a way out of the jail. Canonicalization resolves the link first, so the
    /// prefix check fails and the forced `<root>/<name>/` dir is used.
    #[tokio::test]
    async fn company_session_dir_rejects_symlink_escaping_root() {
        let (state, dir) = test_state().await;
        let (acme, root) = seed_company(&state, "acme").await;

        let outside =
            std::env::temp_dir().join(format!("supermux-co-outside-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&outside).unwrap();
        let link = std::path::Path::new(&root).join("escape");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let mut a = input("bot-escape");
        a.dir = Some(link.display().to_string());
        a.company_id = Some(acme);
        let view = create(&state, a).await.expect("create bot-escape");

        let want = std::path::Path::new(&root)
            .join("bot-escape")
            .display()
            .to_string();
        assert_eq!(view.dir, want, "a symlink out of the root falls back to forced");
        assert!(std::path::Path::new(&want).is_dir(), "forced folder mkdir'd");

        crate::sessions::native::forget("bot-escape");
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// §4.1: `..` traversal out of the root falls back to forced. The target is
    /// a REAL dir, so the fallback is the prefix check itself and not a failed
    /// canonicalize, and a plain string prefix check would wrongly accept it.
    #[tokio::test]
    async fn company_session_dir_rejects_traversal() {
        let (state, dir) = test_state().await;
        let (acme, root) = seed_company(&state, "acme").await;

        let parent = std::path::Path::new(&root)
            .parent()
            .expect("root has a parent")
            .to_path_buf();
        let elsewhere = parent.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let traversal = std::path::Path::new(&root)
            .join("..")
            .join("elsewhere")
            .display()
            .to_string();

        let mut a = input("bot-dotdot");
        a.dir = Some(traversal);
        a.company_id = Some(acme);
        let view = create(&state, a).await.expect("create bot-dotdot");

        let want = std::path::Path::new(&root)
            .join("bot-dotdot")
            .display()
            .to_string();
        assert_eq!(view.dir, want, "`..` out of the root falls back to forced");
        assert!(std::path::Path::new(&want).is_dir(), "forced folder mkdir'd");

        crate::sessions::native::forget("bot-dotdot");
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(&parent);
    }

    /// §4.1: with NO client dir (and with a blank one), the forced default is
    /// used, end to end through `create()`. The `$HOME` regression itself is
    /// pinned without touching the real home by
    /// [`honored_company_dir_ignores_absent_and_blank_client_dir`] above: the
    /// main-bot fallback dir must never reach the honored-dir check.
    #[tokio::test]
    async fn company_session_dir_with_no_client_dir_is_forced() {
        let (state, dir) = test_state().await;
        let (acme, root) = seed_company(&state, "acme").await;

        for (name, client_dir) in [("bot-nodir", None), ("bot-blankdir", Some("   ".to_string()))] {
            let mut a = input(name);
            a.dir = client_dir;
            a.company_id = Some(acme);
            let view = create(&state, a).await.expect("create company bot");

            let want = std::path::Path::new(&root).join(name).display().to_string();
            assert_eq!(view.dir, want, "no client dir keeps the forced default");
            assert!(std::path::Path::new(&want).is_dir(), "forced folder mkdir'd");
            if let Some(home) = dirs::home_dir() {
                assert_ne!(
                    view.dir,
                    home.display().to_string(),
                    "the $HOME fallback must never become a company session dir"
                );
            }
            crate::sessions::native::forget(name);
        }

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// §4.1 — `duplicate()` bypasses `create()`'s dir-forcing; a duplicated
    /// COMPANY session gets its own re-derived `<root_dir>/<new>/` (never the
    /// source's folder), while a main-bot duplicate copies `dir` verbatim.
    #[tokio::test]
    async fn duplicate_of_company_session_gets_its_own_forced_dir() {
        let (state, dir) = test_state().await;
        let (acme, root) = seed_company(&state, "acme").await;

        let mut a = input("bot-a");
        a.dir = None;
        a.company_id = Some(acme);
        let src_dir = create(&state, a).await.expect("create bot-a").dir;

        let copy = duplicate(&state, "bot-a", "bot-a-copy")
            .await
            .expect("duplicate");
        let want = std::path::Path::new(&root)
            .join("bot-a-copy")
            .display()
            .to_string();
        assert_eq!(copy.dir, want, "clone dir re-derived under root_dir/<new>");
        assert_ne!(copy.dir, src_dir, "clone does NOT share the source dir");
        assert_eq!(copy.company_id, Some(acme));
        assert!(std::path::Path::new(&want).is_dir(), "clone folder mkdir'd");

        // A main-bot duplicate copies `dir` verbatim.
        let mut m = input("main-x");
        m.dir = Some("/tmp".into());
        create(&state, m).await.expect("create main-x");
        let mcopy = duplicate(&state, "main-x", "main-x-copy")
            .await
            .expect("duplicate main");
        assert_eq!(mcopy.dir, "/tmp", "main-bot clone copies dir verbatim");
        assert_eq!(mcopy.company_id, None);

        crate::sessions::native::forget("bot-a");
        crate::sessions::native::forget("bot-a-copy");
        crate::sessions::native::forget("main-x");
        crate::sessions::native::forget("main-x-copy");
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The column threads CreateInput → NewSession → INSERT → `Session` row →
    /// `SessionView`, and OMITTING it yields `tmux` at every layer (the
    /// zero-behaviour-change default the whole existing fleet lands on).
    #[tokio::test]
    async fn runtime_defaults_to_native_through_the_whole_create_path() {
        // Native is the product default for LOCAL sessions (the tmux-less
        // runtime); remote-host creation defaults to tmux inside `create` (a
        // pty holder is local by definition — branch covered by the explicit
        // native+host rejection test).
        let (state, dir) = test_state().await;
        let view = create(&state, input("plain")).await.expect("create");
        assert_eq!(view.runtime, "native");
        let row = db::sessions::get(&state.pool, "plain").await.unwrap().unwrap();
        assert_eq!(row.runtime, "native");
        assert_eq!(
            db::sessions::runtime_kind(&state.pool, "plain").await.unwrap(),
            Some("native".to_string())
        );
        // …and the resolver hands back the native backend for it.
        let rt = state.runtime_for("plain").await.expect("resolves");
        assert_eq!(rt.target(), "plain");
        assert!(!state.is_tmux_runtime("plain").await);
        crate::sessions::native::forget("plain");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An EXPLICIT `runtime: "native"` persists and is visible on the API view.
    #[tokio::test]
    async fn explicit_native_runtime_persists_and_surfaces_on_the_view() {
        let (state, dir) = test_state().await;
        let mut inp = input("nat");
        inp.runtime = Some("native".into());
        let view = create(&state, inp).await.expect("create");
        assert_eq!(view.runtime, "native");
        let row = db::sessions::get(&state.pool, "nat").await.unwrap().unwrap();
        assert_eq!(row.runtime, "native");
        assert!(!state.is_tmux_runtime("nat").await);
        // A native session is never a team host — the lead-pane resolver
        // short-circuits without ever forking `tmux list-panes`.
        assert!(teams::resolve_lead_pane(&state, "nat").await.is_none());
        crate::sessions::native::forget("nat");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `native` + a remote `host_id` is a definitional contradiction (the native
    /// runtime owns a LOCAL pty holder) → 400, and NO row is written.
    #[tokio::test]
    async fn native_plus_host_id_is_rejected_with_400() {
        let (state, dir) = test_state().await;
        let mut inp = input("remote-nat");
        inp.runtime = Some("native".into());
        inp.host_id = Some(7);
        let err = create(&state, inp).await.expect_err("must refuse");
        assert!(matches!(err, AppError::BadRequest(_)), "{err:?}");
        // The message must name the combination, not just "bad request" — this
        // is the refusal the API surfaces verbatim.
        assert!(err.to_string().contains("native"), "{err}");
        assert!(err.to_string().contains("remote host"), "{err}");
        assert!(!db::sessions::exists(&state.pool, "remote-nat").await.unwrap());
        // The refusal is about the COMBINATION: the identical body minus the
        // host_id creates cleanly.
        let mut ok = input("remote-nat");
        ok.runtime = Some("native".into());
        create(&state, ok).await.expect("native without a host is fine");
        crate::sessions::native::forget("remote-nat");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// SEC-01 — the charset rule itself. Pure, so it is pinned without a DB.
    #[test]
    fn flag_validation_names_the_offending_character() {
        // Every flags value this repo stores, plus the ordinary user-typed
        // shapes, must pass — the check may not break a single existing row.
        for ok in [
            "",
            "--yolo",
            "--ask-for-approval never",
            lifecycle::BYPASS_FLAG,
            "--model opus",
            "--model claude-opus-5",
            "--add-dir /opt/projects/supermux",
            "--mcp-config ./mcp.json",
            "--setting model=opus",
            "--permission-mode bypassPermissions --model opus",
        ] {
            assert!(validate_flags(ok).is_ok(), "{ok:?} must stay creatable");
        }
        // The shell-meta surface, refused one character at a time.
        for (bad, ch) in [
            ("--version; touch /tmp/pwned", ';'),
            ("--version && curl evil.sh", '&'),
            ("--version | sh", '|'),
            ("--model $(id)", '$'),
            ("--model `id`", '`'),
            ("--version >/dev/null", '>'),
            ("--model <x", '<'),
            ("--model 'opus'", '\''),
            ("--model \"opus\"", '"'),
            ("--model o\\ pus", '\\'),
            ("--dir *", '*'),
            ("--version\ntouch /tmp/pwned", '\n'),
        ] {
            let err = validate_flags(bad)
                .expect_err(&format!("{bad:?} carries a shell metacharacter — must be refused"));
            assert!(matches!(err, AppError::BadRequest(_)), "{err:?}");
            // The message NAMES the character — the caller composed this string
            // by hand and "invalid flags" would not tell them which byte to drop.
            assert!(
                err.to_string().contains(&format!("{ch:?}")),
                "the 400 for {bad:?} must name {ch:?}: {err}",
            );
        }
    }

    /// SEC-01 end to end at the HTTP boundary: the documented exploit body is a
    /// 400 and writes NO row, so the payload never reaches a launch line at all.
    #[tokio::test]
    async fn create_refuses_flags_that_carry_shell_metacharacters() {
        let (state, dir) = test_state().await;
        let mut inp = input("pwn");
        inp.flags = Some("--version >/dev/null; touch /tmp/pwned; claude".into());
        let err = create(&state, inp).await.expect_err("must refuse");
        assert!(matches!(err, AppError::BadRequest(_)), "{err:?}");
        assert!(err.to_string().contains("launch flags"), "{err}");
        assert!(!db::sessions::exists(&state.pool, "pwn").await.unwrap());

        // The refusal is about the METACHARACTERS, not about sending flags: the
        // same request with a real flags value creates and stores them verbatim.
        let mut ok = input("fine");
        ok.flags = Some("--model opus".into());
        create(&state, ok).await.expect("a plain flags value is fine");
        let row = db::sessions::get(&state.pool, "fine").await.unwrap().unwrap();
        assert_eq!(row.flags, "--model opus");

        // And the typed bypass boolean still appends the trusted flag on top of
        // a caller-supplied one (the composition `create` has always done).
        let mut both = input("both");
        both.flags = Some("--model opus".into());
        both.bypass_permissions = Some(true);
        create(&state, both).await.expect("create");
        let row = db::sessions::get(&state.pool, "both").await.unwrap().unwrap();
        assert_eq!(row.flags, format!("--model opus {}", lifecycle::BYPASS_FLAG));

        for n in ["fine", "both"] {
            crate::sessions::native::forget(n);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Bot identity (migration 0030): a MODEL selection is allowlist-validated on
    /// create — a known value is stored as its mapped id and surfaces on the view;
    /// an unknown one is a 400 that writes NO row.
    #[tokio::test]
    async fn model_selection_is_allowlisted_on_create() {
        let (state, dir) = test_state().await;

        let mut good = input("with-model");
        good.provider = Some("claude".into());
        good.model = Some("opus".into());
        let view = create(&state, good).await.expect("a valid model creates");
        assert_eq!(view.model, "opus");
        let row = db::sessions::get(&state.pool, "with-model").await.unwrap().unwrap();
        assert_eq!(row.model, "opus");

        let mut bad = input("bad-model");
        bad.provider = Some("claude".into());
        bad.model = Some("gpt-4-turbo".into());
        let err = create(&state, bad).await.expect_err("an unknown model is refused");
        assert!(matches!(err, AppError::BadRequest(_)), "{err:?}");
        assert!(!db::sessions::exists(&state.pool, "bad-model").await.unwrap());

        for n in ["with-model"] {
            crate::sessions::native::forget(n);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The restart-required contract: changing a LAUNCH-LINE property (model, role
    /// `desc`, or notes `memory`) returns `restart_required: true` — the UI shows
    /// "Applies on next start" and the live agent is NOT relaunched under the user.
    /// A pure-metadata change (tags, skills) does not.
    #[tokio::test]
    async fn launch_line_config_changes_are_restart_required() {
        let (state, dir) = test_state().await;
        let mut inp = input("bot");
        inp.provider = Some("claude".into());
        create(&state, inp).await.expect("create");

        // Role (desc) is now launch-injected → restart_required.
        let mut p = blank_config();
        p.desc = Some("You are a triage bot.".into());
        let v = config_patch(&state, "bot", p).await.expect("patch desc");
        assert!(v.restart_required, "a role change must require a restart");

        // Notes (memory) likewise.
        let mut p = blank_config();
        p.memory = Some("Keep replies terse.".into());
        let v = config_patch(&state, "bot", p).await.expect("patch memory");
        assert!(v.restart_required, "a notes change must require a restart");
        assert_eq!(v.memory, "Keep replies terse.");

        // Model likewise, and it validates + surfaces.
        let mut p = blank_config();
        p.model = Some("sonnet".into());
        let v = config_patch(&state, "bot", p).await.expect("patch model");
        assert!(v.restart_required, "a model change must require a restart");
        assert_eq!(v.model, "sonnet");

        // An unknown model is a 400.
        let mut p = blank_config();
        p.model = Some("nope".into());
        let err = config_patch(&state, "bot", p).await.expect_err("bad model");
        assert!(matches!(err, AppError::BadRequest(_)), "{err:?}");

        // Skills (reserved) round-trips WITHOUT requiring a restart.
        let mut p = blank_config();
        p.skills = Some(vec!["reviewer".into(), "planner".into()]);
        let v = config_patch(&state, "bot", p).await.expect("patch skills");
        assert!(!v.restart_required, "a skills change is not a launch-line change");
        assert_eq!(v.skills, vec!["reviewer".to_string(), "planner".to_string()]);

        // Tags (pure metadata) likewise.
        let mut p = blank_config();
        p.tags = Some(vec!["x".into()]);
        let v = config_patch(&state, "bot", p).await.expect("patch tags");
        assert!(!v.restart_required, "a tags change is not a launch-line change");

        crate::sessions::native::forget("bot");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An all-`None` ConfigInput — each test overrides just the field it exercises.
    #[test]
    fn agent_bin_must_be_an_absolute_executable_without_shell_characters() {
        let dir = std::env::temp_dir().join(format!("supermux-agentbin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("codex");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        let plain = dir.join("notes.txt");
        std::fs::write(&plain, "x").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();

        assert_eq!(valid_agent_bin(exe.to_str().unwrap()).unwrap(), exe.to_str().unwrap());
        assert!(valid_agent_bin("codex").is_err(), "relative");
        assert!(valid_agent_bin("/tmp/x;rm -rf /").is_err(), "shell characters");
        assert!(valid_agent_bin(plain.to_str().unwrap()).is_err(), "not executable");
        assert!(valid_agent_bin(dir.to_str().unwrap()).is_err(), "a directory");
        assert!(valid_agent_bin(dir.join("missing").to_str().unwrap()).is_err(), "missing");
        assert!(takes_agent_bin("codex"));
        assert!(!takes_agent_bin("claude"));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn blank_config() -> ConfigInput {
        ConfigInput {
            rename: None,
            display_name: None,
            desc: None,
            dir: None,
            branch: None,
            mcp: None,
            tags: None,
            toggle_pin: None,
            mark_pin: None,
            notif: None,
            toggle_auto_continue: None,
            model: None,
            memory: None,
            skills: None,
            config_dir: None,
            agent_bin: Default::default(),
        }
    }

    /// Fake a native session's on-disk state: `<data>/native/<name>/meta.json`
    /// with `pid` (our own pid = "running"; `0` = gone) and, optionally, the
    /// exit marker a holder writes when its child dies.
    fn fake_native_state(dir: &std::path::Path, name: &str, running: bool) -> std::path::PathBuf {
        let sdir = native::spool::session_dir(dir, name);
        std::fs::create_dir_all(&sdir).unwrap();
        std::fs::write(native::spool::spool_path(&sdir), b"scrollback").unwrap();
        let pid = std::process::id();
        native::spool::write_meta(
            &sdir,
            &native::spool::Meta {
                session: name.into(),
                pid: if running { pid } else { 0 },
                cols: 80,
                rows: 24,
                // When that pid REALLY started. The liveness probe checks this:
                // a live pid alone stopped being proof of identity once pid
                // reuse could keep a dead session looking alive.
                started_at: native::runtime::proc_start_unix(pid).unwrap_or(0),
                command: "claude".into(),
            },
        )
        .unwrap();
        if running {
            native::spool::clear_exit(&sdir);
        } else {
            native::spool::mark_exit(&sdir, 0);
        }
        sdir
    }

    /// A native session's spool dir AND its holder's unix socket are keyed by
    /// the session name, and a running holder was told that socket path at spawn
    /// — it can not be moved underneath it. Renaming a RUNNING one used to be a
    /// DB-only write, which orphaned the holder (and the agent inside it) with
    /// nothing attached, forever. It is now a 409.
    #[tokio::test]
    async fn renaming_a_running_native_session_is_refused_with_409() {
        let (state, dir) = test_state().await;
        let mut inp = input("live-nat");
        inp.runtime = Some("native".into());
        create(&state, inp).await.expect("create");
        let sdir = fake_native_state(&dir, "live-nat", true);

        let err = config_patch(
            &state,
            "live-nat",
            ConfigInput {
                rename: Some("renamed-nat".into()),
                display_name: None,
                desc: None,
                dir: None,
                branch: None,
                mcp: None,
                tags: None,
                toggle_pin: None,
                mark_pin: None,
                notif: None,
                toggle_auto_continue: None,
                model: None,
                memory: None,
                skills: None,
                config_dir: None,
                agent_bin: Default::default(),
            },
        )
        .await
        .expect_err("a running native session must not be renamable");
        assert!(matches!(err, AppError::Conflict(_)), "{err:?}");
        assert!(err.to_string().contains("stop it before renaming"), "{err}");
        // Nothing moved, nothing was renamed: the row and the dir are intact.
        assert!(db::sessions::exists(&state.pool, "live-nat").await.unwrap());
        assert!(!db::sessions::exists(&state.pool, "renamed-nat").await.unwrap());
        assert!(sdir.exists());

        crate::sessions::native::forget("live-nat");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Stopped, it renames — and the spool dir MOVES with it. Leaving it behind
    /// would strand the scrollback under the old name and let a future session
    /// with that name adopt it.
    #[tokio::test]
    async fn renaming_a_stopped_native_session_moves_its_spool_dir() {
        let (state, dir) = test_state().await;
        let mut inp = input("dead-nat");
        inp.runtime = Some("native".into());
        create(&state, inp).await.expect("create");
        let old_dir = fake_native_state(&dir, "dead-nat", false);

        let view = config_patch(
            &state,
            "dead-nat",
            ConfigInput {
                rename: Some("moved-nat".into()),
                display_name: None,
                desc: None,
                dir: None,
                branch: None,
                mcp: None,
                tags: None,
                toggle_pin: None,
                mark_pin: None,
                notif: None,
                toggle_auto_continue: None,
                model: None,
                memory: None,
                skills: None,
                config_dir: None,
                agent_bin: Default::default(),
            },
        )
        .await
        .expect("a stopped native session renames");
        assert_eq!(view.name, "moved-nat");
        assert_eq!(view.runtime, "native");

        assert!(!old_dir.exists(), "the old spool dir must not be left behind");
        let new_dir = native::spool::session_dir(&dir, "moved-nat");
        assert_eq!(
            std::fs::read(native::spool::spool_path(&new_dir)).unwrap(),
            b"scrollback",
            "the scrollback must follow the rename",
        );

        crate::sessions::native::forget("moved-nat");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Deleting a native session reclaims its on-disk state — otherwise every
    /// deleted session leaves up to `SPOOL_CAP` (64 MiB) behind, and a later
    /// session created with the same name would adopt the dead one's grid.
    #[tokio::test]
    async fn deleting_a_native_session_removes_its_spool_dir() {
        let (state, dir) = test_state().await;
        let mut inp = input("gone-nat");
        inp.runtime = Some("native".into());
        create(&state, inp).await.expect("create");
        let sdir = fake_native_state(&dir, "gone-nat", false);
        assert!(sdir.exists());

        delete(&state, "gone-nat").await.expect("delete");
        assert!(!sdir.exists(), "the spool dir must be removed with the row");
        assert!(!db::sessions::exists(&state.pool, "gone-nat").await.unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An unknown runtime kind is a 400 — never silently coerced to tmux, which
    /// would hand the caller a session that is not what they asked for.
    #[tokio::test]
    async fn unknown_runtime_kind_is_rejected_with_400() {
        let (state, dir) = test_state().await;
        let mut inp = input("weird");
        inp.runtime = Some("screen".into());
        let err = create(&state, inp).await.expect_err("must refuse");
        assert!(matches!(err, AppError::BadRequest(_)), "{err:?}");
        assert!(!db::sessions::exists(&state.pool, "weird").await.unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `duplicate` carries the runtime kind to the clone — a native session's
    /// copy must not silently become a tmux one.
    #[tokio::test]
    async fn duplicate_carries_the_runtime_kind() {
        let (state, dir) = test_state().await;
        let mut inp = input("src-nat");
        inp.runtime = Some("native".into());
        create(&state, inp).await.expect("create");
        db::sessions::duplicate(&state.pool, "src-nat", "copy-nat")
            .await
            .expect("duplicate");
        let row = db::sessions::get(&state.pool, "copy-nat").await.unwrap().unwrap();
        assert_eq!(row.runtime, "native");
        crate::sessions::native::forget("src-nat");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The resolver CACHES per session name, and both cleanup paths evict:
    /// `forget_session` (delete) and `rename_session`. A stale handle would keep
    /// addressing the old `supermux-<name>` after a rename.
    #[tokio::test]
    async fn runtime_cache_is_populated_and_evicted() {
        let (state, dir) = test_state().await;
        create(&state, input("cached")).await.expect("create");
        assert!(state.session_runtimes.get("cached").is_none());
        let _ = state.runtime_for("cached").await.expect("resolves");
        assert!(state.session_runtimes.get("cached").is_some());

        state.rename_session("cached", "renamed");
        assert!(state.session_runtimes.get("cached").is_none());

        let _ = state.runtime_for("renamed").await.expect("resolves");
        assert!(state.session_runtimes.get("renamed").is_some());
        state.forget_session("renamed");
        assert!(state.session_runtimes.get("renamed").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The identity-mark override round-trips through `PATCH /config`, and a
    /// NULL column changes nothing (fase B2 T8, migration 0027).
    ///
    /// Assignment is DERIVED client-side; this column exists only so an explicit
    /// reroll outlives a reload. So the three things worth pinning are: a fresh
    /// session has no override, a set value comes back verbatim, and an empty
    /// value CLEARS it — the way back to the derived face.
    #[tokio::test]
    async fn mark_pin_round_trips_through_config_and_null_changes_nothing() {
        let (state, dir) = test_state().await;
        create(&state, input("web-ui")).await.expect("create");

        let fresh = get(&state, "web-ui").await.expect("get");
        assert_eq!(fresh.mark_pin, None, "a new session wears its derived face");

        let set = config_patch(&state, "web-ui", mark_pin("wedge:350"))
            .await
            .expect("patch");
        assert_eq!(set.mark_pin.as_deref(), Some("wedge:350"));
        assert_eq!(
            get(&state, "web-ui").await.expect("get").mark_pin.as_deref(),
            Some("wedge:350"),
            "the override is persisted, not just echoed"
        );

        // An unrelated patch must not disturb it.
        config_patch(&state, "web-ui", relabel("Web UI")).await.expect("patch");
        assert_eq!(
            get(&state, "web-ui").await.expect("get").mark_pin.as_deref(),
            Some("wedge:350"),
        );

        // Empty clears — back to the derived face.
        let cleared = config_patch(&state, "web-ui", mark_pin("")).await.expect("patch");
        assert_eq!(cleared.mark_pin, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn mark_pin(value: &str) -> ConfigInput {
        ConfigInput {
            rename: None,
            display_name: None,
            desc: None,
            dir: None,
            branch: None,
            mcp: None,
            tags: None,
            toggle_pin: None,
            mark_pin: Some(value.into()),
            notif: None,
            toggle_auto_continue: None,
            model: None,
            memory: None,
            skills: None,
            config_dir: None,
            agent_bin: Default::default(),
        }
    }

    /// A row with no `runtime` value on record (a pre-0024 row, or the
    /// test-only `insert_minimal`) reads as tmux everywhere — the backfill
    /// contract the DEFAULT encodes.
    #[tokio::test]
    async fn minimal_insert_backfills_to_tmux() {
        let (state, dir) = test_state().await;
        db::sessions::insert_minimal(&state.pool, "legacy", "/tmp", "shell")
            .await
            .expect("insert");
        let row = db::sessions::get(&state.pool, "legacy").await.unwrap().unwrap();
        assert_eq!(row.runtime, "tmux");
        let rt = state.runtime_for("legacy").await.expect("resolves");
        assert_eq!(rt.target(), "supermux-legacy");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn relabel(display_name: &str) -> ConfigInput {
        ConfigInput {
            rename: None,
            display_name: Some(display_name.into()),
            desc: None,
            dir: None,
            branch: None,
            mcp: None,
            tags: None,
            toggle_pin: None,
            mark_pin: None,
            notif: None,
            toggle_auto_continue: None,
            model: None,
            memory: None,
            skills: None,
            config_dir: None,
            agent_bin: Default::default(),
        }
    }

    /// The rename line is an attribution claim, so the ledger row behind it has
    /// to be exact: the label it replaced, the label it set, and NO row at all
    /// when nothing moved (a "renamed from X to X" line in a transcript is a
    /// lie about an event that never happened).
    #[tokio::test]
    async fn a_label_change_audits_its_real_from_and_to_and_a_no_op_audits_nothing() {
        let (state, dir) = test_state().await;
        create(&state, input("web-ui")).await.expect("create");
        let feed = |state: AppState| async move {
            db::audit::events_for_session(&state.pool, "web-ui", 0, 50).await.unwrap()
        };

        // Clearing an already-empty label resets it to the slug — the value the
        // UI was already showing. Nothing changed, so nothing is claimed.
        config_patch(&state, "web-ui", relabel("   ")).await.expect("no-op relabel");
        assert!(feed(state.clone()).await.is_empty(), "a no-op clear must not audit a rename");

        config_patch(&state, "web-ui", relabel("Web UI")).await.expect("relabel");
        let events = feed(state.clone()).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].action, "session.rename");
        assert_eq!(events[0].actor, "user");
        assert_eq!(events[0].target, "web-ui");
        let detail: serde_json::Value = serde_json::from_str(&events[0].detail).unwrap();
        // An empty stored label reads as the slug everywhere else in the UI, so
        // that — not "" — is what it was renamed FROM.
        assert_eq!(detail["from"], "web-ui");
        assert_eq!(detail["to"], "Web UI");

        // Setting the same label again is not a second rename.
        config_patch(&state, "web-ui", relabel("Web UI")).await.expect("idempotent relabel");
        assert_eq!(feed(state.clone()).await.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The feed is a per-session read: an unknown name is a 404, not an empty
    /// page that reads as "this session had no harness events".
    #[tokio::test]
    async fn the_events_feed_404s_on_an_unknown_session_and_clamps_its_limit() {
        let (state, dir) = test_state().await;
        create(&state, input("web-ui")).await.expect("create");

        let err = events_handler(
            State(state.clone()),
            Path("nope".into()),
            Query(EventsQuery { since_id: 0, limit: EVENTS_LIMIT_DEFAULT }),
        )
        .await
        .err()
        .expect("an unknown session must not return a page");
        assert!(matches!(err, AppError::NotFound(_)), "{err:?}");

        // A negative cursor and an absurd limit are clamped, never passed to SQL.
        let out = events_handler(
            State(state.clone()),
            Path("web-ui".into()),
            Query(EventsQuery { since_id: -5, limit: 100_000 }),
        )
        .await
        .expect("known session");
        assert!(out.0.data.events.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    // ── POST /api/sessions {connectors} ──────────────────────────────────────

    async fn seed_connector(state: &AppState, id: &str) {
        db::connectors::upsert(&state.pool, id, "mcp_catalog", id, "", "", "[]", "[]", "{}", "{}")
            .await
            .unwrap();
    }

    async fn own_grants(state: &AppState, session: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT connector_id FROM session_connectors WHERE session_name = ? ORDER BY connector_id",
        )
        .bind(session)
        .fetch_all(&state.pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn create_with_connectors_grants_them_and_lists_them() {
        let (state, dir) = test_state().await;
        seed_connector(&state, "conn-a").await;
        seed_connector(&state, "conn-b").await;
        let mut inp = input("granted-bot");
        inp.runtime = Some("native".into());
        inp.connectors = Some(vec!["conn-b".into(), "conn-a".into(), "conn-b".into()]);

        let resp = create_handler(State(state.clone()), crate::scope::OptCtx(None), Json(inp))
            .await
            .expect("create")
            .into_response();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["data"]["name"], "granted-bot");
        assert_eq!(body["data"]["connectors"], json!(["conn-b", "conn-a"]));

        assert_eq!(own_grants(&state, "granted-bot").await, vec!["conn-a", "conn-b"]);
        let audited: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_log WHERE action = 'connector.grant'",
        )
        .fetch_one(&state.pool)
        .await
        .unwrap();
        assert_eq!(audited, 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn create_without_connectors_reports_an_empty_list() {
        let (state, dir) = test_state().await;
        let mut inp = input("plain-bot");
        inp.runtime = Some("native".into());
        let resp = create_handler(State(state.clone()), crate::scope::OptCtx(None), Json(inp))
            .await
            .expect("create")
            .into_response();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["data"]["connectors"], json!([]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn create_with_an_unknown_or_invalid_connector_is_400_and_creates_nothing() {
        let (state, dir) = test_state().await;
        seed_connector(&state, "conn-a").await;
        for bad in ["no-such-connector", "bad id/../x"] {
            let mut inp = input("never-bot");
            inp.runtime = Some("native".into());
            inp.connectors = Some(vec!["conn-a".into(), bad.into()]);
            let err = create_handler(State(state.clone()), crate::scope::OptCtx(None), Json(inp))
                .await
                .err()
                .expect("must refuse");
            assert!(matches!(err, AppError::BadRequest(_)), "{bad}: {err:?}");
            assert!(!db::sessions::exists(&state.pool, "never-bot").await.unwrap());
            assert!(own_grants(&state, "never-bot").await.is_empty());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `session_connectors` has no FK, so a hard delete must drop the session's
    /// own grants itself, and only those: the all-agents tier stays.
    #[tokio::test]
    async fn delete_drops_own_connector_grants_but_not_the_all_agents_tier() {
        let (state, dir) = test_state().await;
        seed_connector(&state, "conn-a").await;
        let mut inp = input("doomed-bot");
        inp.runtime = Some("native".into());
        create(&state, inp).await.expect("create");
        db::connectors::grant(&state.pool, "doomed-bot", "conn-a", None, true).await.unwrap();
        db::connectors::grant(&state.pool, db::connectors::ALL_AGENTS, "conn-a", None, true)
            .await
            .unwrap();
        db::connectors::grant(&state.pool, "other-bot", "conn-a", None, true).await.unwrap();

        delete(&state, "doomed-bot").await.expect("delete");
        assert!(own_grants(&state, "doomed-bot").await.is_empty());
        assert_eq!(own_grants(&state, db::connectors::ALL_AGENTS).await, vec!["conn-a"]);
        assert_eq!(own_grants(&state, "other-bot").await, vec!["conn-a"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
