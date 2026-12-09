//! Shared application state.
//!
//! Cloned into every axum handler via `State<AppState>`. All fields are cheap to
//! clone (an `Arc`, a connection pool handle, or a broadcast sender).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use serde::Serialize;
use sqlx::SqlitePool;
use tokio::sync::{broadcast, oneshot, watch, Mutex, Notify};

use crate::config::Config;
use crate::sessions::activity::{PermissionAsk, QuestionAsk};
use crate::sessions::connect_ask::ConnectAsk;
use crate::sessions::elicitation::ElicitationAsk;
use crate::sessions::host_pool::HostPool;
use crate::sessions::pty::PtyStream;
use crate::sessions::runtime::{self, SessionRuntime, TmuxRuntime};
use crate::sessions::status::{HookEvent, Status, TurnState};
use crate::sessions::transport::Transport;
use crate::ws::streamer::PtyStreamer;

/// Cold-start PTY sentinel: until the live reader records a real byte for a
/// session, [`AppState::last_pty`] reports the last byte as 5 minutes ago, so a
/// freshly-booted server never reads `Active` off a stale heartbeat.
const COLD_START_PTY_IDLE: Duration = Duration::from_secs(300);

/// How recently a background subagent must have shown activity — a
/// `subagents/agent-*.jsonl` APPEND (the tailer's ground truth) OR an OPEN
/// subagent hook (`SubagentStart`/a parent tool hook while the count is >0) — for
/// the session to still read as WORKING. Ten seconds, matching
/// [`crate::sessions::status`]'s `SPINNER_SETTLE` and the tailer's
/// `HOOK_ACTIVITY_WINDOW_MS`: it is also the STALENESS REAPER for the subagent
/// count. Because a lost `SubagentStop` pins the count but stops producing any
/// fresh subagent signal, the count alone can never keep a session `subagents_live`
/// past this window — so it can no longer permanently pin the status `Active`
/// (nor suppress a finish notification), the property the old force-0-on-`Stop`
/// used to guarantee.
const SUBAGENT_LIVE_WINDOW: Duration = Duration::from_secs(10);

/// How recently a per-agent row ([`AgentRun`]) must have carried a hook to read
/// as LIVE rather than QUIET. Deliberately NOT [`SUBAGENT_LIVE_WINDOW`]'s 10s:
/// an agent sitting inside one `Bash` is legitimately silent, and Claude Code's
/// `Bash` timeout ceiling is 600s — a 10s window would blink every row in and
/// out, which is worse jank than the stale count these rows replace.
const AGENT_LIVE_WINDOW: Duration = Duration::from_secs(60);

/// How long a row survives with no fresh evidence before it is DROPPED entirely.
/// Past this we no longer claim to know anything about that agent, so it stops
/// being rendered rather than aging into a ghost. The failure direction is
/// deliberately FALSE-QUIET, never false-busy: a genuinely working agent inside
/// one very long command can dim and then vanish, and reappears on its next
/// hook. Nothing but a hook carrying that exact `agent_id` can make a row exist.
const AGENT_GONE_AFTER: Duration = Duration::from_secs(600);

/// Hard cap on rows per session, evicting the oldest evidence first. One
/// conversation on this host has 899 subagent transcripts; without a cap a
/// fan-out session's map would grow with every child it ever spawned. Rows are
/// ~120 B, so the worst case is ~4 KB per session.
const AGENT_ROWS_MAX: usize = 32;

/// A per-session status snapshot pushed through [`AppState::status_watch`]:
/// `(status, version)`. The channel + version counter form the
/// multi-signal-status groundwork; the status payload is the
/// golden-fixture-tested `Status` enum, updated from the 2s detector loop.
/// The `String` status is one of the `last_status` CHECK values.
pub type StatusUpdate = (String, u64);

/// A per-session live "current activity" + last-error snapshot derived from
/// Claude hook PAYLOADS. Held ONLY in memory — payloads are
/// NEVER written to disk/DB (spec §SECURITY) — and surfaced on `SessionView`.
///
/// * `activity` / `activity_kind` — the latest `PreToolUse`-derived label
///   (`✎ tile.tsx`) + its class (`edit`); cleared on `Stop`/`SessionEnd`. A
///   `PostToolUseFailure` sets a transient `✗ {tool} failed` (kind `failed`).
/// * `error` — the latest `StopFailure` `(type, message)`; cleared on the next
///   `UserPromptSubmit`/`SessionStart`.
/// * `permission` — the live `PermissionRequest` ask (the dialog is UP); cleared
///   the moment anything proves it resolved.
#[derive(Debug, Clone, Default)]
pub struct SessionActivity {
    /// The display label, e.g. `⚡ npm test` / `✎ tile.tsx`. `None` = no activity.
    pub activity: Option<String>,
    /// The activity class (`bash`/`edit`/`read`/`search`/`web`/`task`/`mcp`/
    /// `tool`/`failed`) paired with `activity`; `None` whenever `activity` is.
    pub activity_kind: Option<String>,
    /// The latest unrecovered error `(type, message)` from a `StopFailure` hook.
    pub error: Option<(String, String)>,
    /// Live count of outstanding Task sub-agents for the current turn (fed by
    /// `SubagentStart`/`SubagentStop`). DISPLAY-ONLY: it surfaces parallelism on
    /// the tile and gates the "finished" notification, but is NEVER read by the
    /// status classifier's turn boundary ([`super::sessions::status::TurnState`]
    /// `turn_end` = main `Stop` only), so it cannot regress the false-finished
    /// fix. Best-effort (subagents share the parent token, no per-subagent id):
    /// saturating, reset on a new prompt. NO LONGER force-0'd on the main `Stop`
    /// (so a session left with a live background workflow keeps a truthful count);
    /// a lost `SubagentStop` can no longer pin it forever because
    /// [`AppState::subagents_live`] gates it on [`SUBAGENT_LIVE_WINDOW`] freshness
    /// (the staleness reaper).
    pub subagents: u32,
    /// The instant of the last OPEN-subagent hook signal — a `SubagentStart`, a
    /// `SubagentStop`, or a parent tool hook (`PreToolUse`/`PostToolUse`) that
    /// arrived while [`subagents`](Self::subagents) was > 0. Paired with the count
    /// in [`AppState::has_open_subagents`] / [`AppState::subagents_live`]: an
    /// outstanding count is only "live" while this stays fresh, so a lost
    /// `SubagentStop` decays out of live within [`SUBAGENT_LIVE_WINDOW`]. `None`
    /// until the first subagent hook. In-memory only.
    pub subagent_hook_at: Option<Instant>,
    /// The LIVE permission request: Claude is displaying a permission dialog for
    /// this tool call and is blocked on a human. Set by the `PermissionRequest`
    /// hook (which fires when the dialog DISPLAYS, before any decision) and
    /// cleared by the next event that can only occur after it resolved
    /// (`PostToolUse`/`PostToolUseFailure`/`Stop`/`SessionEnd`/`UserPromptSubmit`/
    /// `SessionStart`) — no hook ever reports the user's choice. In-memory only,
    /// like everything else here.
    pub permission: Option<PermissionAsk>,
    /// **The live MCP elicitation form** (`mcp.elicitation_form`): a third-party
    /// MCP server has stopped mid-tool-call and is demanding typed input, and
    /// Claude Code is parked on the dialog. Set by the `Elicitation` hook (which
    /// fires when the ask is RAISED, before any answer) and cleared by
    /// `ElicitationResult` — the one dialog family whose outcome a hook actually
    /// reports — with the same "something else happened" clears as `permission`
    /// as the backstop. In-memory only, and every string in it is third-party
    /// text (see `sessions::elicitation`).
    pub elicitation: Option<ElicitationAsk>,
    /// **The live connect ask** (`connectors.connect`): a bot's `connect(service)`
    /// tool named a connector it wants the human to approve. The tool itself does
    /// NOT stall (no `requiresUserInteraction` marker — that would raise Claude
    /// Code's own terminal dialog, which chat cannot answer); this card is the
    /// human's only surface, and the grant lands only when they tap it.
    /// Set by the `PreToolUse` hook when it recognises the connect affordance
    /// ([`crate::sessions::connect_ask::parse`]) and cleared by the same
    /// "something after it happened" events as [`permission`](Self::permission) —
    /// no hook reports the credential outcome (it never touches this plane; the
    /// card POSTs it straight to the vault). In-memory only.
    pub connect_request: Option<ConnectAsk>,
    /// **The live browser takeover ask** (`connectors.browser`): a granted bot
    /// called the Shared Browser's `request_human_takeover(reason)` — a login,
    /// a 2FA prompt, a CAPTCHA — and needs a human to finish it on the page.
    /// Set by the `PreToolUse` hook when it recognises the affordance
    /// ([`crate::sessions::takeover_ask::parse`]) AND by the tool endpoint when
    /// the call actually runs (that path also parks the agent on the drive
    /// lock), and cleared by the same "something after it happened" events as
    /// [`connect_request`](Self::connect_request), plus explicitly by the
    /// endpoint the moment the human hands the wheel back. In-memory only.
    pub browser_takeover: Option<crate::sessions::takeover_ask::TakeoverAsk>,
    /// **The live question ask** (`AskUserQuestion`): the agent called
    /// `AskUserQuestion` and is blocked on a human. Set by the `PreToolUse` hook
    /// from the STRUCTURED payload ([`crate::sessions::activity::question_ask`]) so
    /// chat can draw the real question + its options as clickable buttons rather
    /// than the generic tool-permission prompt — version-robust, since it does not
    /// depend on scraping the pty. Cleared by the same "something after it
    /// happened" events as [`permission`](Self::permission). While it is set the
    /// generic `permission` dialog for AskUserQuestion is deliberately NOT raised
    /// (the two would fight over the chat card). In-memory only.
    pub question_request: Option<QuestionAsk>,
    /// The Notification `message` for the needs-you family (permission_prompt /
    /// idle_prompt / agent_needs_input) while the session sits Waiting. In-memory,
    /// display-only; SAME clear-set as `permission` (the needs-you resolution set).
    pub waiting_message: Option<String>,
}

impl SessionActivity {
    /// Is this snapshot entirely empty (nothing to surface)? Used to prune the
    /// map entry after a clear so an idle session leaks no entry. `subagents == 0`
    /// counts as empty so a resting session leaks no map entry.
    fn is_empty(&self) -> bool {
        self.activity.is_none()
            && self.activity_kind.is_none()
            && self.error.is_none()
            && self.subagents == 0
            && self.permission.is_none()
            && self.elicitation.is_none()
            && self.connect_request.is_none()
            && self.browser_takeover.is_none()
            && self.question_request.is_none()
            && self.waiting_message.is_none()
    }
}

/// One SUBAGENT supermux has first-hand evidence of, keyed by Claude's own
/// `agent_id` ([`crate::sessions::activity::HookPayload::agent_id`]).
///
/// **This is not a count.** The outstanding-subagent count
/// ([`SessionActivity::subagents`]) can be pinned by a lost `SubagentStop` and
/// says nothing about WHICH children exist or what they are doing; it also feeds
/// the status classifier and the finish notification, so it cannot be changed
/// without changing those. These rows are a separate, purely additive record
/// built from bytes supermux already received and discarded: a row EXISTS only
/// because a hook carrying that exact `agent_id` arrived, which is why a ghost
/// is structurally impossible here.
///
/// DISPLAY-ONLY, and structurally so: written only by the `pre_tool` /
/// `post_tool` / `subagent_start` / `subagent_stop` arms of
/// [`crate::hooks`], read only by the SSE delta and the `SessionView`
/// serializer. It is passed to NOTHING else — not `StatusDetector::detect`, not
/// `notify`, not the turn boundary. (The known bug this invariant exists for:
/// `SubagentStop` once ended the MAIN turn.)
///
/// In-memory only, never persisted — same posture as the activity line, and for
/// the same reason: `label` is agent-authored text.
#[derive(Debug, Clone)]
pub struct AgentRun {
    /// The child's KIND, verbatim from the hook (`general-purpose`,
    /// `workflow-subagent`, …). Shown only when there is no `label`: workflow
    /// children have no human name anywhere on the wire, and inventing one would
    /// be the same lie as the count.
    pub agent_type: String,
    /// The [`crate::sessions::activity::activity_label`] of this agent's NEWEST
    /// tool call (`⚡ run the test suite`). `None` until its first tool hook — a
    /// `SubagentStart` proves the child exists but says nothing about its work.
    pub label: Option<String>,
    /// First sighting, for the `Ns` elapsed the client renders.
    pub started: Instant,
    /// The newest hook that carried this `agent_id`. THE staleness clock: see
    /// [`AGENT_LIVE_WINDOW`] / [`AGENT_GONE_AFTER`].
    pub last_evidence: Instant,
    /// `SubagentStop` was seen for this id. A TOMBSTONE, not a removal: hooks
    /// are fire-and-forget POSTs on a shared token, so a straggler `PostToolUse`
    /// can arrive after the stop, and a removed row would let it RESURRECT a
    /// finished agent as a row that then sits quiet for ten minutes — exactly
    /// the ghost these rows exist to abolish. Stopped rows are never rendered
    /// and are reclaimed by the same [`AGENT_GONE_AFTER`] sweep as the rest.
    pub stopped: bool,
}

impl AgentRun {
    /// Is this row past the point where we still claim to know anything about
    /// the agent? Pure over `(last_evidence, now)` so the sweep is testable
    /// without sleeping.
    fn is_gone(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_evidence) >= AGENT_GONE_AFTER
    }
}

/// The WIRE shape of one [`AgentRun`] — what `SessionView.agents` and the
/// `sessions` SSE delta carry.
///
/// Both stamps are ABSOLUTE server-clock epoch milliseconds, the same domain as
/// the delta's own `activity_at` (which is where the client's skew estimate
/// comes from). They were durations once, and that was a bug in two directions:
/// a duration is only true at the instant it was serialized, so the client had
/// to re-anchor it against its own clock on every render — which reset the
/// elapsed leaf back to the last delta's value — and a row could never cross
/// from live into quiet unless a NEW delta happened to arrive, which in the one
/// case the ladder exists for (every child silent inside a long `Bash`) is
/// exactly what does not happen. A stamp is true whenever it is read, so the
/// client ages the row itself and the server sends nothing extra.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AgentRow {
    /// Claude's `agent_id` — the React key, and the reason two rows can never
    /// merge or double-count.
    pub id: String,
    #[serde(rename = "type")]
    pub agent_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// When the first hook carrying this id arrived (server-clock epoch ms).
    /// The client counts this row's elapsed from here.
    pub started_ms: i64,
    /// When the NEWEST hook carrying it arrived, same clock. The client dims a
    /// row past [`AGENT_LIVE_WINDOW`] and says the FACT (`no tool call for 3m`)
    /// — never "stopped", never "done", never a verdict.
    pub last_evidence_ms: i64,
}

/// One server-sent event: `{ type, payload }`.
///
/// The full producer set (sessions/board/schedules/alerts/status/ping) lands in
/// later milestones; this only establishes the channel so handlers can publish.
#[derive(Debug, Clone, Serialize)]
pub struct SseEvent {
    #[serde(rename = "type")]
    pub event: String,
    pub payload: serde_json::Value,
    /// P3b — the company this frame belongs to, for per-subscriber routing.
    /// `None` = global/owner-only. NEVER serialized onto the wire (it is a
    /// routing attribute, not payload; the client already gets what it needs
    /// from `payload`); the SSE handler drops any frame a scoped viewer must not
    /// see BEFORE serialization. Producers that know the session's company stamp
    /// it via [`SseEvent::for_company`]; the rest stay `None` and, being
    /// unstamped, reach ONLY the owner/admin (fail-closed).
    #[serde(skip)]
    pub company_id: Option<i64>,
}

impl SseEvent {
    /// A global (unstamped) frame — reaches the owner/admin only once a scoped
    /// human exists; today (no humans) it reaches everyone unchanged.
    pub fn global(event: impl Into<String>, payload: serde_json::Value) -> Self {
        SseEvent {
            event: event.into(),
            payload,
            company_id: None,
        }
    }

    /// A company-stamped frame — reaches the owner/admin and members of `company`.
    pub fn for_company(
        event: impl Into<String>,
        payload: serde_json::Value,
        company: Option<i64>,
    ) -> Self {
        SseEvent {
            event: event.into(),
            payload,
            company_id: company,
        }
    }
}

/// Default fan-out capacity for the SSE broadcast channel.
const SSE_CHANNEL_CAP: usize = 256;

/// How many most-recently-active working/loading sessions get the 1s preview
/// tier (the user's "top 4"). The rest of the working/loading
/// sessions fall to the 2s tier.
pub const HOT_SET_SIZE: usize = 4;

/// One session's adaptive-cadence recency record. Updated by the
/// detector loop every tick. `last_active` is the most recent instant the
/// session was observed working/loading (active|starting); it is what the hot-set
/// ranking sorts by, so the freshest workers win the 1s tier.
#[derive(Debug, Clone, Copy)]
pub struct SessionRecency {
    /// The session's status as of its last detector tick.
    pub status: Status,
    /// The most recent instant the session was working/loading. Stays put while
    /// the session is idle/waiting so a recently-busy session keeps its place in
    /// the recency order versus an old one, but only working sessions are ever
    /// *eligible* for the hot set (the ranking filters on live status).
    pub last_active: Instant,
}

/// Pure hot-set membership test: is `name` among the top
/// [`HOT_SET_SIZE`] most-recently-active working/loading sessions in `map`?
///
/// Extracted from [`AppState::is_hot`] as a free function so the ranking is
/// unit-testable without a DB-backed `AppState`. Only sessions whose
/// last-recorded status is working/loading (active|starting) are eligible; the
/// order is `last_active` descending, ties broken by name ascending for
/// determinism. Runs O(n) over the live set with no allocation.
pub fn is_hot_in(map: &HashMap<String, SessionRecency>, name: &str) -> bool {
    let Some(me) = map.get(name) else {
        return false;
    };
    // Only working/loading sessions are eligible for the hot set.
    if !matches!(me.status, Status::Active | Status::Starting) {
        return false;
    }
    // Count how many OTHER working sessions rank strictly ahead of me. If fewer
    // than HOT_SET_SIZE are ahead, I'm in the top-4. A tie on `last_active` is
    // broken by name ascending, so the set is deterministic and exactly one
    // session occupies each rank.
    let mut ahead = 0usize;
    for (other_name, other) in map.iter() {
        if other_name == name {
            continue;
        }
        if !matches!(other.status, Status::Active | Status::Starting) {
            continue;
        }
        let more_recent = other.last_active > me.last_active
            || (other.last_active == me.last_active && other_name.as_str() < name);
        if more_recent {
            ahead += 1;
            if ahead >= HOT_SET_SIZE {
                return false;
            }
        }
    }
    true
}

/// One in-flight "edit in native editor" handoff.
///
/// When Claude's built-in `chat:externalEditor` (Ctrl+G) spawns the supermux
/// `$EDITOR` bridge, the bridge POSTs the temp-file buffer to
/// `/api/_internal/external-edit/open` (per-session hook-token auth) and then
/// long-polls `/result`. The open handler stores ONE of these per session and
/// blocks the result long-poll on `rx`; the dashboard's `/external-edit/submit`
/// (bearer auth) resolves `tx` with the edited text or a cancel. Claude itself
/// owns the serialize→edit→deserialize contract — supermux only relays the buffer
/// in and the edited text back, so there is no cell-scraping or keystroke replay.
///
/// One in-flight edit per session: Claude is BLOCKED on the child `$EDITOR`
/// process while editing, so a second legitimate open can't arrive. If one does
/// (a stale bridge, a racing retry) the prior pending edit is resolved
/// [`EditResult::Cancelled`] and replaced — the prior bridge then leaves its temp
/// file unchanged (a no-op), never corrupting Claude's buffer.
pub struct PendingEdit {
    /// The uuid minted by the open handler; only a `submit` carrying THIS id
    /// resolves the edit (a stale dashboard tab submitting an old id is ignored).
    pub request_id: String,
    /// The result channel `submit` resolves. `Some` until resolved; taken (→
    /// `None`) by the first `submit`/replace so it fires exactly once.
    pub tx: Option<oneshot::Sender<EditResult>>,
    /// The paired receiver the `/result` long-poll awaits. The open handler
    /// registers BOTH halves together (the bridge POSTs `open` then long-polls
    /// `result`, so the receiver must outlive the open call); `/result` `take`s it
    /// out and awaits it. `None` once taken — a second `/result` for the same id
    /// (the bridge never makes one) finds nothing to await.
    pub rx: Option<oneshot::Receiver<EditResult>>,
}

/// The outcome of an in-flight external edit, sent on [`PendingEdit::tx`].
#[derive(Debug)]
pub enum EditResult {
    /// The user saved — the new buffer text to write back into Claude's input.
    Text(String),
    /// The user dismissed the sheet (or the slot was superseded) — Claude's
    /// buffer is left unchanged (the bridge leaves the temp file as-is).
    Cancelled,
}

/// Most teammate conversation ids remembered per session
/// ([`AppState::note_teammate_conversation`]).
pub const TEAMMATE_CONVERSATIONS_CAP: usize = 256;

/// One session's teammate conversation ids, oldest first.
///
/// The set is behind an `Arc` so the chat tailer's sibling scan reads a
/// snapshot without copying the ids on every pass; a write (a teammate
/// starting, rare) copies on write only while a snapshot is outstanding.
#[derive(Debug, Default, Clone)]
pub struct TeammateConversations {
    order: std::collections::VecDeque<String>,
    set: Arc<std::collections::HashSet<String>>,
}

#[derive(Clone)]
pub struct AppState {
    /// SQLite connection pool (WAL, FK on).
    pub pool: SqlitePool,
    /// Immutable runtime configuration.
    pub config: Arc<Config>,
    /// When THIS server process started, in server-clock ms.
    ///
    /// Load-bearing for every guard whose evidence is in-memory only: after a
    /// restart (the in-app updater does one on every release) those maps are
    /// empty for sessions that have been running for days, so "we have not seen
    /// X yet" must be measured from the SERVER's start, not from the session's
    /// persisted `last_started`. The chat tail's no-hooks window is the first
    /// consumer ([`crate::sessions::chat::tailer::classify_pointer`]).
    pub server_start_ms: i64,
    /// Per-session serialization locks. Added on first use; removed in
    /// `sessions::delete`/`archive`.
    pub session_locks: Arc<DashMap<String, Arc<Mutex<()>>>>,
    /// Idempotency ledger for chat `POST /send`: the client-generated `send_id`s
    /// recently typed into each session, so a Retry (or a double-tapped resend)
    /// of an already-delivered message is a no-op instead of a duplicate prompt.
    /// Memory-only, self-pruned by TTL + cap; a restart simply forgets. See
    /// [`crate::sessions::send_dedup`].
    pub send_dedup: Arc<crate::sessions::send_dedup::SendDedup>,
    /// The in-flight WORKFLOW runs of this server: per-`(run, step)` advance
    /// claims and the parked step watchers' wakers. Per-server, not a `static`,
    /// because its only key (`workflow_runs.id`) is a per-database
    /// AUTOINCREMENT — see [`crate::workflows::engine::RunRegistry`].
    pub workflow_runs: Arc<crate::workflows::engine::RunRegistry>,
    /// Per-prefix spawn-guard locks for `CreateInput.unless_live_prefix`:
    /// the liveness check and the session INSERT must be atomic per prefix,
    /// or two concurrent dispatch cycles both pass the check (the TOCTOU
    /// double-boot class the server-side guard exists to close). Entries are
    /// tiny and few (one per operator identity); never cleaned up.
    pub spawn_guards: Arc<DashMap<String, Arc<Mutex<()>>>>,
    /// Per-session status watch channels (the wait-primitive seam).
    /// Empty until the detector drives updates; the map + cleanup ensures
    /// churn never leaks entries.
    pub status_watch: Arc<DashMap<String, watch::Sender<StatusUpdate>>>,
    /// Serialize the durable browser outbox worker and reconciliation. A
    /// `sending` row at the next locked tick has no remaining live writer.
    pub browser_feedback_tick_lock: Arc<Mutex<()>>,
    /// Per-session hook-token cache. Seeded on create + rotated on start;
    /// removed on delete. NEVER holds the dashboard bearer — only the narrow
    /// per-session `SUPERMUX_HOOK_TOKEN`. The `/api/_internal/hook` route reads it.
    pub hook_tokens: Arc<DashMap<String, String>>,
    /// `(session, pane) → Claude conversation id` — the PANE MAP (§R2.3).
    ///
    /// Memory-only and purely WRITE-side for now: every pointer-carrying hook
    /// that arrives from a team host's pane records the pane it came from and
    /// the conversation id it carried
    /// ([`AppState::record_pane_conversation`], called from
    /// [`crate::hooks::track_conversation_pointer`]). Its reason to exist is
    /// that a teammate is NOT an `/api/sessions` row and therefore has no other
    /// handle on its transcript: with this map a teammate pane becomes
    /// addressable as a real conversation (a teammate chat thread, a merged team
    /// feed) using the tailer/store/WS that already exist. Rebuilt from hooks, so
    /// a restart simply relearns it — never persisted, never authoritative.
    pub pane_conversations: Arc<DashMap<(String, String), String>>,
    /// Per-session TURN STATE (the "busy while thinking" fix). Written by
    /// `/api/_internal/hook` (folding each Claude `SettingsHook` event into the
    /// matching per-type timestamp via [`TurnState::apply`]); read by the status
    /// detector's turn state machine, which marks the session `Active` for the
    /// WHOLE turn (start → silent think → tool → … → Stop), not just within a 3s
    /// window of the last hook. Each timestamp is the server-side receive
    /// `Instant`, so freshness is judged locally (clock-skew safe).
    pub last_hook: Arc<DashMap<String, TurnState>>,
    /// Per-session "a background subagent last did something" instant — the
    /// ground-truth clock behind [`AppState::subagents_live`]. Bumped by the chat
    /// TAILER on every `subagents/agent-*.jsonl` APPEND (survives the main `Stop`,
    /// independent of hooks, un-fakeable by an idle roster repaint) and, as the
    /// no-chat backstop, by every `SubagentStart`/`SubagentStop` and by a parent
    /// tool hook that arrives while the outstanding-subagent count is > 0. A
    /// separate map (not on `SessionActivity`) so it survives the count draining
    /// to 0 — a hook-less Workflow subagent writing its transcript is live even
    /// though it never bumped the count. Memory-only; cleared on delete/rename;
    /// naturally decays via [`SUBAGENT_LIVE_WINDOW`] (no reaper task needed).
    pub subagent_active_at: Arc<DashMap<String, Instant>>,
    /// Per-session `agent_id → `[`AgentRun`] — the subagents supermux has
    /// FIRST-HAND evidence of, as opposed to the count next door which is a
    /// number that can drift. Fed from `agent_id`/`agent_type`, two fields every
    /// Claude hook already carried and that supermux discarded until now
    /// ([`AppState::touch_agent`] / [`AppState::stop_agent`]); read back by
    /// [`AppState::agent_rows`]. No migration, no disk walk, no new endpoint, no
    /// reaper task — rows age out on read ([`AGENT_GONE_AFTER`]).
    ///
    /// A separate map from `session_activity` on purpose: this is the one piece
    /// of subagent state that is display-only ALL THE WAY DOWN, and keeping it
    /// off `SessionActivity` means it cannot be picked up by the change-detection
    /// that gates broadcasts, the status classifier, or the finish gate.
    /// Memory-only; cleared on session start/end/delete, renamed with the session.
    pub agents: Arc<DashMap<String, HashMap<String, AgentRun>>>,
    /// Per-session "hooks are LIVE" flag. Set the moment ANY authenticated hook
    /// POST arrives from the session (`/api/_internal/hook`), so it goes true
    /// within the boot window — the `SessionStart` hook fires when Claude
    /// launches, before the user can submit (or even type) their first prompt.
    /// Read by the status detector: a hooked session is AUTHORITATIVE off the
    /// turn state machine + content bank, so the raw PTY-heartbeat "bytes ⇒
    /// Active" fallback is suppressed for it — typing at the prompt echoes bytes
    /// but must NOT read as "the agent is working" (the core fragility this fixes).
    /// `()` value = a presence set; cleared on session delete/rename.
    pub hooks_live: Arc<DashMap<String, ()>>,
    /// Per-session set of Claude conversation ids that belong to the session's
    /// IN-PROCESS TEAMMATES (agent teams), learnt from a teammate's own
    /// `SessionStart` with `source: "startup"` (`hooks.rs`, the `foreign_agent`
    /// predicate) and forgotten again when the lead's pointer adopts an id.
    /// A teammate writes its transcript as a top-level sibling of the lead's,
    /// so the chat tailer's `--resume` backstop excludes these ids from its
    /// sibling scan; otherwise every busy teammate read as "a newer
    /// conversation in this project". Bounded per session
    /// ([`TEAMMATE_CONVERSATIONS_CAP`]); cleared on delete, renamed with the
    /// session.
    pub teammate_conversations: Arc<DashMap<String, TeammateConversations>>,
    /// Per-session detector wake — "within 1s of a real Claude
    /// notification". The hook endpoint `notify_one`s this so the affected
    /// session's 2s detector loop re-ticks immediately instead of waiting out the
    /// interval; `notify_one` stores a permit so a wake is never lost to a
    /// not-yet-parked loop. One `Notify` per session keeps a `PreToolUse` storm on
    /// one agent from waking every other session's loop.
    pub detector_wake: Arc<DashMap<String, Arc<Notify>>>,
    /// Per-session CHAT POINTER wake, mirroring [`detector_wake`](Self::detector_wake).
    /// `/api/_internal/hook` `notify_one`s this the moment a hook actually
    /// CHANGES `sessions.cc_conversation_id` (a restart, a `/clear`, or a
    /// terminal-side `--resume`), so the chat tailer re-resolves its transcript
    /// path and re-seeds immediately instead of waiting for its cold-pointer
    /// backstop to notice. `notify_one` parks a permit, so a wake is never lost
    /// to a not-yet-parked loop.
    pub chat_pointer_wake: Arc<DashMap<String, Arc<Notify>>>,
    /// Per-session PTY heartbeat: the [`Instant`] the live reader last saw bytes
    /// from this session's pane. The status detector reads it for its
    /// heartbeat branch (bytes <1.5s → `Active`, silent ≥30s → `Idle`). **The
    /// reader writes `Instant::now()` here on each byte batch**; until then a
    /// missing entry reads as the cold-start sentinel (see [`Self::last_pty`]).
    pub pty_heartbeat: Arc<DashMap<String, Instant>>,
    /// Adaptive-cadence recency tracker. Each per-session detector
    /// loop writes its CURRENT status + the instant it was last "active" (the
    /// last tick it read working/loading) here every tick; [`is_hot`](Self::is_hot)
    /// ranks the working/loading sessions by recency and returns true for the top
    /// 4 — the sessions that get the 1s preview tier. Kept tiny + in-memory (no
    /// per-tick DB scan); pruned on session stop/delete via `forget_session`.
    ///
    /// A `std::sync::Mutex` (not the tokio one used elsewhere) because the
    /// critical section is a tiny synchronous map read/write that is NEVER held
    /// across an `.await` — a blocking lock is correct and cheaper here.
    pub cadence_recency: Arc<std::sync::Mutex<HashMap<String, SessionRecency>>>,
    /// Wakes background consumers when session status may have changed.
    pub status_notify: Arc<Notify>,
    /// Wakes the teams watcher when something happens that should re-publish
    /// the team list without waiting for the 30s safety poll — e.g. a lead
    /// session was archived (`teams_watcher` filters teams whose lead is
    /// archived, but it only re-runs on this notify or its own tick).
    pub teams_wake: Arc<Notify>,
    /// Broadcast channel feeding the SSE endpoint.
    pub sse_tx: broadcast::Sender<SseEvent>,
    /// Per-session live pty streams. One FIFO reader + broadcast fan-out per
    /// session, created on first WS subscribe via [`AppState::pty_for`].
    pub pty: Arc<PtyStreamer>,
    /// Per-session live background-task counter. Each per-session
    /// loop (the 2s status detector + the steering deliver loop) increments this
    /// when it spawns and decrements when it exits. `archive`/`delete` use it to
    /// run [`forget_session`](Self::forget_session) only AFTER every loop has
    /// stopped — otherwise a still-running loop's `or_insert_with` re-creates the
    /// very `DashMap` entries `forget_session` removed.
    pub session_tasks: Arc<DashMap<String, Arc<AtomicUsize>>>,
    /// Per-session live "current activity" + last-error snapshot derived from
    /// Claude hook PAYLOADS. IN-MEMORY ONLY (payloads are
    /// never persisted — spec §SECURITY); read by `SessionView`. Written by
    /// `/api/_internal/hook` as `PreToolUse`/`StopFailure`/… land; pruned to
    /// empty on `Stop`/`SessionEnd` and dropped on session delete/rename.
    pub session_activity: Arc<DashMap<String, SessionActivity>>,
    /// Per-session LIFECYCLE-forced status override. A `SessionEnd`
    /// hook forces `Stopped`; the detector loop holds it for a bounded window
    /// while the agent exits (see [`Self::held_forced_status`]), so the lifecycle
    /// signal — which the capture classifier cannot infer — sticks instead of
    /// being re-derived to `active`. `SessionStart` clears any pending override so
    /// the detector re-evaluates freely. The instant is when it was forced.
    pub forced_status: Arc<DashMap<String, (Status, Instant)>>,
    /// Per-session PER-LAUNCH "force Agent Teams ON" flag ("Start a team").
    /// The global `experimental.agent_teams` pref is the app-wide gate; this is
    /// a NARROWER, explicit per-session opt-in set by the `POST /api/teams/start`
    /// endpoint when a user spins up a team lead, so that ONE lead session gets
    /// `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1` + `teammateMode:"tmux"` even while
    /// the global pref is OFF (explicit opt-in beats the conservative default).
    /// [`crate::sessions::lifecycle::start`] reads `global_pref OR this.contains`,
    /// so it never FIGHTS the global gating — it only widens it for a flagged lead.
    /// `()` value = a presence set; persists across re-starts/wakes of that lead
    /// (a re-woken team lead should keep teams enabled), carried on rename, dropped
    /// on `forget_session`.
    pub force_agent_teams: Arc<DashMap<String, ()>>,
    /// Per-session in-flight "edit in native editor" handoff.
    /// At most one [`PendingEdit`] per session
    /// (Claude is blocked on the child `$EDITOR` while editing). The
    /// `/external-edit/open` handler inserts; `/result` awaits the oneshot;
    /// `/external-edit/submit` resolves + removes it. A `std::sync::Mutex` (not
    /// the tokio one) because every critical section is a tiny synchronous map
    /// op — insert/take a sender — never held across an `.await`.
    pub pending_edits: Arc<std::sync::Mutex<HashMap<String, PendingEdit>>>,
    /// Shared VAPID keypair for web push. Computed once at
    /// startup (loaded/generated from the data dir); the public half is served by
    /// `GET /api/push/key`, the private half signs every push. Cheap `Arc` clone.
    pub vapid: Arc<crate::push::Vapid>,
    /// In-memory bounded ring of recent `send_push` attempts. Exposed via
    /// `GET /api/push/attempts` and rendered as a "Recent activity" panel in
    /// Settings → Notifications — the diagnostic surface that answers "why
    /// didn't my phone ring?" without a log grep. Cheap `Arc` clone.
    pub push_attempts: Arc<crate::push::AttemptLog>,
    /// Native iOS push (APNs): config, signing key, cached provider token and
    /// the HTTP/2 client. Unconfigured (no key) is a normal state: devices can
    /// still register, nothing is sent. Cheap `Arc` clone.
    pub apns: Arc<crate::apns::Apns>,
    /// Per-session pending push debounce timers. On each notify-worthy
    /// status transition, `maybe_push_on_transition` cancels the prior handle
    /// for the session and starts a fresh one — the trailing-edge "wait for
    /// quiet" pattern. The timer task re-reads the session's current status
    /// when it expires, then sends only if the state still implies the same
    /// category. Collapses both the `Starting→Active→Idle` bootup flurry and
    /// the team-lead-bouncing-through-Idle pattern (a lead orchestrating
    /// teammates pulses Idle every few seconds) into one notification fired
    /// after the system actually settles. Inserting cancels the prior task
    /// via the abort handle stored alongside.
    ///
    /// # ONE WRITER PER SESSION (B5/T2 — read before adding a caller)
    ///
    /// Two subsystems can legitimately want this slot, and they must never both
    /// hold it for the same session:
    ///
    /// * [`crate::notify::notify_event`] — the hook-anchored path. Owns the
    ///   slot for every provider where
    ///   [`crate::notify::provider_emits_hooks`] is true (today: `claude`,
    ///   which includes board and scheduler sessions).
    /// * [`crate::sessions::auto_actions::maybe_push_on_transition`] — the
    ///   status-detector fallback. Owns it for every other provider
    ///   (`codex` / `shell`), which have no hooks at all.
    ///
    /// Both do `remove(name).abort()` + `insert(...)`. If both are live for one
    /// session they cancel each other's timers in whichever order they happen
    /// to land, and **the failure is silent** — a dropped push is
    /// indistinguishable from a muted one, and nothing errors. The surviving
    /// push may also be composed by the wrong writer, so even the count can
    /// look correct while the copy is wrong.
    ///
    /// A THIRD writer must therefore not be added without extending that
    /// partition. `tests/notify_one_writer.rs` asserts the split behaviourally
    /// and `tests/push_triggers.rs` asserts it structurally (exactly one
    /// `send_push_for` edge in the detector, and it is gated). Both will fail
    /// loudly rather than silently dropping notifications.
    pub pending_pushes: Arc<DashMap<String, tokio::task::AbortHandle>>,
    /// Persistent SSH ControlMaster pool. One master per
    /// remote host, shared by every `Transport::Ssh` shell-out; warmed on
    /// first use, reaped after 10min idle. Cheap `Arc` clone — actual state
    /// lives inside the [`HostPool`].
    pub host_pool: Arc<HostPool>,
    /// Per-session RUNTIME handles (the tmux-less-terminal seam). Keyed by
    /// session name, resolved lazily from the `sessions.runtime` column
    /// (migration 0024) by [`runtime_for`](Self::runtime_for) and cached here so
    /// the hot paths (every keystroke, every 2s detector tick) don't pay a DB
    /// read per operation.
    ///
    /// **Lifetime = the row's.** A session's runtime kind is fixed at create
    /// time, so a cached handle can never go stale in-place; it is dropped on
    /// `delete` (via [`forget_session`](Self::forget_session)) and re-keyed on
    /// rename (via [`rename_session`](Self::rename_session)) exactly like every
    /// other per-session map here.
    pub session_runtimes: Arc<DashMap<String, Arc<dyn SessionRuntime>>>,
    /// Hosts whose last connect failed, with the instant until which
    /// [`session_transport`](Self::session_transport) answers from this entry
    /// instead of retrying, so every caller for a session on a down host fails
    /// fast instead of each waiting out the SSH warm-up. Cleared by a
    /// successful connect and by the host's manual Check.
    pub host_down_until: Arc<DashMap<i64, std::time::Instant>>,
    /// Per-session CHAT rings (fase A2 data plane). Keyed by session name; the
    /// ring + monotonic `seq` + snapshot-and-subscribe that give the chat WS its
    /// no-gap/no-overlap seed→live boundary (see
    /// [`crate::sessions::chat::store`]).
    ///
    /// Created on first chat attach via [`chat_store_for`](Self::chat_store_for)
    /// — **never** eagerly, so a server with no chat client attached carries no
    /// transcript in memory. Consumers that must not resurrect a store (the
    /// sessions-SSE `chat_tail`) use the non-creating
    /// [`chat_store`](Self::chat_store). Released by the tailer's idle sweep
    /// ([`drop_chat_store`](Self::drop_chat_store)) so the ring's lifetime
    /// really is "while a chat client is attached, plus the grace period";
    /// also dropped on delete and re-keyed on rename like every other
    /// per-session map here.
    pub chat_stores: Arc<DashMap<String, Arc<crate::sessions::chat::store::ChatStore>>>,
    /// Per-COMPANY group-chat channels, keyed by `companies.id`.
    ///
    /// A separate map from [`chat_stores`](Self::chat_stores) on purpose: that
    /// one is keyed by session name and is created/dropped/re-keyed by the
    /// session lifecycle (the tailer's idle sweep, delete, rename), none of
    /// which a company channel takes part in. Each entry owns the append lock
    /// that makes the sidecar log single-writer, so it must NOT be evictable
    /// while a write is in flight. Created on first access (a post or a socket)
    /// by `companies::groupchat::channel`, which rehydrates the ring from the
    /// log — the ring is a cache, the log is the truth.
    pub groupchat_channels: Arc<DashMap<i64, Arc<crate::companies::groupchat::GroupChat>>>,
    /// Per-session latest Claude STATUSLINE payload (fase A2 Task 6), fed by the
    /// OPT-IN tap at `/api/_internal/statusline`. IN-MEMORY ONLY, exactly like
    /// [`session_activity`](Self::session_activity) — the payload carries the
    /// model, version, context-window percentage and running cost, and none of
    /// it is ever persisted.
    ///
    /// Empty on every host that has not installed the tap, which is the default:
    /// nothing in the session create/start path can write a `statusLine` key
    /// (pinned by `tests/statusline_optin.rs`). Never a liveness signal — the
    /// tap fires per turn, event-driven, and says nothing about whether the
    /// agent is working.
    pub statuslines: Arc<DashMap<String, crate::sessions::chat::statusline::Statusline>>,
    /// Per-session model the MAIN agent is on, as its own transcript last said
    /// it (`chat::parser::model_signal`): the fallback for
    /// `SessionView.live_model` on a host without the statusline tap. Fed by
    /// the chat tailer from lines it already drains, so it costs no read of
    /// its own; known while a chat view holds the tailer (where the chip is).
    /// In-memory only, like `statuslines`.
    pub transcript_models: Arc<DashMap<String, crate::sessions::LiveModel>>,
    /// In-UI update mechanism (v0.3.0): cached latest GitHub release + the
    /// per-job broadcast registry the SSE progress endpoint subscribes to.
    /// Cheap `Arc` clone; created once in `new()` so every handler shares the
    /// SAME cache + registry (a `/start` writer + `/progress` subscriber must
    /// rendezvous on one channel — see `crate::updates`).
    pub updates: crate::updates::UpdatesState,
    /// **Shared-Browser connector** service (phase 1). One long-lived
    /// `chrome-headless-shell` with an isolated CDP browser context per agent
    /// session and an AGENT/HUMAN drive lock per context.
    ///
    /// **Lazily started — constructing it spawns nothing.** Chrome is launched
    /// on the FIRST [`crate::connectors::browser::BrowserService::context_for`]
    /// call, so an install with no browser grants never runs a browser and its
    /// launch stays byte-identical to a build without the module. Teardown is
    /// owned by the service itself (process-group kill + temp-profile removal +
    /// a SIGTERM/SIGINT hook installed only once chrome is really running), so
    /// nothing here or in `main.rs` has to remember to stop it.
    pub browser: Arc<crate::connectors::browser::BrowserService>,
    pub browser_control: Arc<crate::browser_feedback::control::ControlBridge>,
    /// Portable agent-isolation runtime (companies §4.4): the requested
    /// [`IsolationMode`](crate::isolation::IsolationMode), the once-at-startup
    /// probe result, and the active backend. The spawn path (`lifecycle::
    /// start_locked`) consults it to build a per-spawn confinement plan for
    /// COMPANY sessions only. Cheap `Arc`; the probe (which forks once) is
    /// memoised process-wide, so building this per test `AppState` is free after
    /// the first.
    pub isolation: Arc<crate::isolation::IsolationRuntime>,
    /// The last per-spawn isolation level actually applied, keyed by session
    /// name (companies §4.4 surface). In-memory only; written when a company
    /// session is (re)started so a later surface can render a badge without
    /// re-probing. A stale entry is harmless and overwritten on the next start.
    pub isolation_applied: Arc<DashMap<String, crate::isolation::IsolationLevel>>,
    /// P3a — human identity plane runtime: the ephemeral OIDC flow store + the
    /// (swappable-for-tests) Google verifier. Config/keys live on
    /// `config.human_auth`.
    pub human_auth: Arc<crate::auth_human::HumanAuth>,
    /// The LIVE human-auth config, hot-swappable by the onboarding wizard.
    ///
    /// Seeded at boot from `config.human_auth` merged with any
    /// `<data_dir>/companies_config.toml` companion
    /// ([`crate::external_access::store::boot_overlay`]); the wizard's
    /// `POST /api/external-access/google` + `POST /api/companies/{id}/host`
    /// rewrite the companion and call [`reload_human_auth`](Self::reload_human_auth)
    /// to swap this WITHOUT a restart. Every human-auth reader consults
    /// [`human_auth_cfg`](Self::human_auth_cfg) instead of `config.human_auth`, so
    /// external access goes live in-process.
    pub human_auth_config: Arc<arc_swap::ArcSwap<crate::config::HumanAuthConfig>>,
    /// The onboarding wizard's Cloudflare + connector-runtime seams (swappable for
    /// tests, like [`human_auth`](Self::human_auth)'s verifier).
    pub external_access: Arc<crate::external_access::ExternalAccess>,
    /// P2a — the LIVE, hot-swappable set of registered connector-OAuth **apps**
    /// (non-secret `client_id` + `scopes` per `(provider, company)`). Seeded at
    /// boot from the companion `companies_config.toml`
    /// ([`crate::external_access::store::read_or_default`]) and swapped by
    /// [`reload_oauth_apps`](Self::reload_oauth_apps) after each registration write
    /// — no restart. Read (cheaply, per-card) by
    /// [`crate::connectors::api::derive_auth`] to decide the auth lane. Client
    /// SECRETS are NOT here — they are read from their 0600 file only at
    /// device-poll time.
    pub oauth_apps: Arc<arc_swap::ArcSwap<Vec<crate::external_access::store::OauthApp>>>,
    /// P2a — ephemeral RFC-8628 device-flow state, keyed by an opaque v4-UUID
    /// handle. Holds the `device_code` + `client_secret` server-side ONLY (never
    /// returned, never logged); the client holds only the handle. Entries drop on
    /// terminal status and self-prune on a poll past expiry. In-memory only.
    pub oauth_device_handles: Arc<DashMap<String, crate::connectors::oauth::DeviceHandle>>,
    /// Supermux-brokered authorization-code flows for remote MCP servers, keyed
    /// by `state`. RAM only (PKCE verifier, DCR secret, and — between the public
    /// callback and the authenticated `complete` — the exchanged tokens). Swept
    /// on every `start`/`callback`; single-use.
    pub oauth_code_flows: Arc<DashMap<String, crate::connectors::oauth_code::CodeFlow>>,
    /// The broker's outbound-URL policy. Production is `UrlPolicy::default()`
    /// (https-only, public DNS names). The ONLY way to relax it is
    /// [`set_oauth_url_policy_for_tests`](Self::set_oauth_url_policy_for_tests) —
    /// never config, never env.
    pub oauth_url_policy: Arc<arc_swap::ArcSwap<crate::connectors::oauth_code::UrlPolicy>>,
    /// The asks registry (`crate::asks`): per-session locks, the connected
    /// decision hooks waiting for an answer, and the `[asks]` config. The asks
    /// themselves live in the `asks` table.
    pub asks: Arc<crate::asks::AskRegistry>,
}

impl AppState {
    pub fn new(pool: SqlitePool, config: Config) -> Self {
        // Cloned up front: `pool` and `config` are moved into the struct literal
        // below, and the browser service needs its own DB handle (for the
        // workspace-tab rows) and the RESOLVED data dir (for the durable profile
        // — never the raw env, so a test harness lands in its own temp dir).
        let browser_pool = pool.clone();
        let browser_cfg = crate::connectors::browser::BrowserConfig::for_data_dir(&config.data_dir);
        let asks = Arc::new(crate::asks::AskRegistry::new(crate::asks::AsksConfig::load(&config.data_dir)));
        let (sse_tx, _rx) = broadcast::channel(SSE_CHANNEL_CAP);
        // Build the pty streamer before `config` is moved into the Arc.
        let pty = Arc::new(PtyStreamer::new(
            config.data_dir.join("logs"),
            config.data_dir.join("pty"),
            config.ws.broadcast_capacity,
        ));
        // Load (or first-run generate) the persisted VAPID keypair for web push
        // before `config` is moved into the Arc. Non-fatal on failure (push then
        // stays disabled; the rest of the server still boots).
        let vapid = crate::push::init_vapid(&config.data_dir, config.push_sub.as_deref());
        // Native iOS push. Reads its own top-level `apns_*` keys from
        // config.toml (+ env); a missing key leaves it unconfigured, never fatal.
        let apns = crate::apns::Apns::init(&config.data_dir);
        // SSH ControlMaster pool. Cheap to build (an empty DashMap + a
        // mkdir of `<data_dir>/ssh-control`); the actual ssh work happens
        // lazily when `transport_for` is first called for a host.
        let host_pool = HostPool::new(pool.clone(), &config.data_dir);
        // Capture the isolation policy before `config` is moved into the Arc.
        let isolation_mode = config.isolation_mode;
        let company_isolation = config.company_isolation.clone();
        // Build the P3a human-auth runtime (flow store + Google verifier) before
        // `config` is moved into the Arc. The LIVE config is the file baseline
        // MERGED with any `companies_config.toml` companion the wizard wrote, so a
        // wizard-configured box comes back configured after a restart. Absent the
        // companion this is byte-identical to `config.human_auth` (every existing
        // install + unit test).
        let live_human_auth =
            crate::external_access::store::boot_overlay(&config.data_dir, config.human_auth.clone());
        let human_auth = Arc::new(crate::auth_human::HumanAuth::new(&live_human_auth));
        let human_auth_config = Arc::new(arc_swap::ArcSwap::from_pointee(live_human_auth));
        // P2a — seed the registered connector-OAuth apps from the companion store
        // (absent file ⇒ empty Vec ⇒ byte-identical to every current install/test).
        let oauth_apps_seed = crate::external_access::store::read_or_default(&config.data_dir)
            .map(|c| c.oauth_apps)
            .unwrap_or_default();
        Self {
            pool,
            config: Arc::new(config),
            server_start_ms: chrono::Utc::now().timestamp_millis(),
            vapid,
            push_attempts: Arc::new(crate::push::AttemptLog::default()),
            apns,
            pending_pushes: Arc::new(DashMap::new()),
            session_locks: Arc::new(DashMap::new()),
            send_dedup: Arc::new(crate::sessions::send_dedup::SendDedup::default()),
            workflow_runs: Arc::new(crate::workflows::engine::RunRegistry::default()),
            spawn_guards: Arc::new(DashMap::new()),
            status_watch: Arc::new(DashMap::new()),
            browser_feedback_tick_lock: Arc::new(Mutex::new(())),
            hook_tokens: Arc::new(DashMap::new()),
            pane_conversations: Arc::new(DashMap::new()),
            last_hook: Arc::new(DashMap::new()),
            subagent_active_at: Arc::new(DashMap::new()),
            agents: Arc::new(DashMap::new()),
            hooks_live: Arc::new(DashMap::new()),
            teammate_conversations: Arc::new(DashMap::new()),
            detector_wake: Arc::new(DashMap::new()),
            chat_pointer_wake: Arc::new(DashMap::new()),
            pty_heartbeat: Arc::new(DashMap::new()),
            cadence_recency: Arc::new(std::sync::Mutex::new(HashMap::new())),
            status_notify: Arc::new(Notify::new()),
            teams_wake: Arc::new(Notify::new()),
            sse_tx,
            pty,
            session_tasks: Arc::new(DashMap::new()),
            session_activity: Arc::new(DashMap::new()),
            forced_status: Arc::new(DashMap::new()),
            force_agent_teams: Arc::new(DashMap::new()),
            pending_edits: Arc::new(std::sync::Mutex::new(HashMap::new())),
            session_runtimes: Arc::new(DashMap::new()),
            host_down_until: Arc::new(DashMap::new()),
            chat_stores: Arc::new(DashMap::new()),
            groupchat_channels: Arc::new(DashMap::new()),
            statuslines: Arc::new(DashMap::new()),
            transcript_models: Arc::new(DashMap::new()),
            host_pool,
            updates: crate::updates::UpdatesState::new(),
            // Cheap: a config struct. No process, no I/O — see the field docs.
            // The pool is attached (not passed to `new`) so that call stays
            // allocation-only, which the lazy-start invariant depends on; the
            // workspace-TAB surface is the only thing that reads it.
            browser_control: Arc::new(crate::browser_feedback::control::ControlBridge::default()),
            browser: {
                let svc = crate::connectors::browser::BrowserService::new(browser_cfg);
                svc.attach_pool(browser_pool);
                svc
            },
            // Runs (or reuses) the once-per-process isolation probe and logs the
            // honest measured level. On THIS box the systemd @system-service
            // filter blocks landlock_*, so the probe measures None and company
            // agents run UNCONFINED under BestEffort (fail-open).
            isolation: Arc::new(
                crate::isolation::IsolationRuntime::from_mode(isolation_mode)
                    .with_company_extras(company_isolation),
            ),
            isolation_applied: Arc::new(DashMap::new()),
            human_auth,
            human_auth_config,
            external_access: Arc::new(crate::external_access::ExternalAccess::new()),
            oauth_apps: Arc::new(arc_swap::ArcSwap::from_pointee(oauth_apps_seed)),
            oauth_device_handles: Arc::new(DashMap::new()),
            oauth_code_flows: Arc::new(DashMap::new()),
            oauth_url_policy: Arc::new(arc_swap::ArcSwap::from_pointee(
                crate::connectors::oauth_code::UrlPolicy::default(),
            )),
            asks,
        }
    }

    /// The broker's current outbound-URL policy (cheap `Arc` load).
    pub fn oauth_url_policy(&self) -> crate::connectors::oauth_code::UrlPolicy {
        **self.oauth_url_policy.load()
    }

    /// TEST ONLY: relax the broker's URL policy so an in-process mock
    /// authorization server on `http://127.0.0.1:<port>` can be reached. Compiled
    /// out of production binaries (`test-support` is a dev-only feature); there
    /// is deliberately no config/env path to this.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_oauth_url_policy_for_tests(&self, policy: crate::connectors::oauth_code::UrlPolicy) {
        self.oauth_url_policy.store(Arc::new(policy));
    }

    /// The LIVE human-auth config snapshot (hot-swappable by the onboarding
    /// wizard). Every human-auth reader uses this instead of `config.human_auth`
    /// so a wizard save takes effect in-process. Cheap `Arc` load.
    pub fn human_auth_cfg(&self) -> Arc<crate::config::HumanAuthConfig> {
        self.human_auth_config.load_full()
    }

    /// Rebuild the live [`crate::config::HumanAuthConfig`] from the companion store
    /// (`companies_config.toml` + the 0600 secret files) and hot-swap it, then
    /// point the OIDC verifier at the (possibly new) Google client. Called by the
    /// wizard after it writes the store, so external access + login go live WITHOUT
    /// a restart. Idempotent; safe to call repeatedly.
    pub fn reload_human_auth(&self) -> anyhow::Result<()> {
        let store = crate::external_access::store::read_or_default(&self.config.data_dir)?;
        let merged = crate::external_access::store::assemble(
            &self.config.data_dir,
            &self.config.human_auth,
            &store,
        )?;
        self.human_auth
            .set_verifier(Arc::new(crate::auth_human::oidc::GoogleOidcVerifier::new(
                merged.google_client_id.clone(),
                merged.google_client_secret.clone(),
            )));
        self.human_auth_config.store(Arc::new(merged));
        Ok(())
    }

    /// P2a — re-read the registered connector-OAuth apps from the companion store
    /// and hot-swap the in-memory snapshot. Called by `POST`/`DELETE
    /// /api/oauth/apps` after the atomic companion write, so `derive_auth` sees a
    /// freshly-registered app WITHOUT a restart. Client secrets are never cached —
    /// only the non-secret `client_id`/`scopes` ride this snapshot.
    pub fn reload_oauth_apps(&self) -> anyhow::Result<()> {
        let store = crate::external_access::store::read_or_default(&self.config.data_dir)?;
        self.oauth_apps.store(Arc::new(store.oauth_apps));
        Ok(())
    }

    // ── external edit: in-flight native-editor handoff registry ───────────────

    /// Register a fresh [`PendingEdit`] for `session`.
    /// Stores BOTH channel halves so the receiver outlives the bridge's `open` call
    /// (the bridge then long-polls `/result`, which `take`s the receiver). If a
    /// prior edit is still in flight for this session it is resolved
    /// [`EditResult::Cancelled`] and replaced (one in-flight edit per session —
    /// Claude is blocked while editing, so a second open is a stale/racing bridge
    /// whose temp file we want left unchanged). Poisoned-lock recovery: the registry
    /// is a best-effort relay, never a correctness invariant, so a poisoned mutex is
    /// recovered, not panicked.
    pub fn register_edit(&self, session: &str, request_id: String) {
        let (tx, rx) = oneshot::channel();
        let mut map = self.pending_edits.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = map.insert(
            session.to_string(),
            PendingEdit {
                request_id,
                tx: Some(tx),
                rx: Some(rx),
            },
        ) {
            // Supersede the prior in-flight edit so its bridge leaves the file as-is.
            if let Some(prev_tx) = prev.tx {
                let _ = prev_tx.send(EditResult::Cancelled);
            }
        }
    }

    /// Take the result RECEIVER for `session`'s in-flight edit so the `/result`
    /// long-poll can await it, IFF `request_id` matches.
    /// `None` for no/stale slot or an already-taken receiver (the bridge makes
    /// exactly one `/result` per `open`, so this is taken at most once) — the caller
    /// then answers a no-op `{cancelled}`. The slot stays in the map so a pending
    /// `submit` still finds the sender to resolve.
    pub fn take_edit_receiver(
        &self,
        session: &str,
        request_id: &str,
    ) -> Option<oneshot::Receiver<EditResult>> {
        let mut map = self.pending_edits.lock().unwrap_or_else(|e| e.into_inner());
        let pending = map.get_mut(session)?;
        if pending.request_id != request_id {
            return None;
        }
        pending.rx.take()
    }

    /// Resolve the in-flight edit for `session` IFF its `request_id` matches.
    /// Returns `true` when the matching pending edit
    /// was found + resolved (the slot is removed); `false` for no pending edit or a
    /// stale `request_id` (a stale dashboard tab submitting an old id) — the caller
    /// answers 409/410. Sending on the oneshot wakes the `/result` long-poll.
    pub fn resolve_edit(&self, session: &str, request_id: &str, result: EditResult) -> bool {
        let mut map = self.pending_edits.lock().unwrap_or_else(|e| e.into_inner());
        match map.get_mut(session) {
            Some(pending) if pending.request_id == request_id => {
                if let Some(tx) = pending.tx.take() {
                    let _ = tx.send(result);
                }
                map.remove(session);
                true
            }
            _ => false,
        }
    }

    /// Drop the in-flight edit for `session` IFF its `request_id` still matches.
    /// Used by the `/result` long-poll on timeout so a
    /// later `submit` for the SAME id can't resolve a receiver that has already gone
    /// away (it would no-op anyway, but clearing keeps the registry tidy). A
    /// different id means a newer edit superseded this one — leave it intact.
    pub fn clear_edit_if(&self, session: &str, request_id: &str) {
        let mut map = self.pending_edits.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(session).map(|p| p.request_id == request_id).unwrap_or(false) {
            map.remove(session);
        }
    }

    /// Mark a session as a "Start a team" LEAD: its next (and subsequent) starts
    /// inject the Agent Teams env even when the global pref is OFF. Idempotent.
    pub fn set_force_agent_teams(&self, name: &str) {
        self.force_agent_teams.insert(name.to_string(), ());
    }

    /// Was this session explicitly opted into Agent Teams via "Start a team"?
    pub fn force_agent_teams(&self, name: &str) -> bool {
        self.force_agent_teams.contains_key(name)
    }

    /// Register the start of a per-session background loop, returning a guard
    /// that decrements the live-task count when dropped. While ANY guard for
    /// `name` is alive, [`forget_session`](Self::forget_session) must not run
    /// (the loop may still re-create map entries).
    pub fn session_task_guard(&self, name: &str) -> SessionTaskGuard {
        let counter = self
            .session_tasks
            .entry(name.to_string())
            .or_insert_with(|| Arc::new(AtomicUsize::new(0)))
            .clone();
        counter.fetch_add(1, Ordering::SeqCst);
        SessionTaskGuard {
            name: name.to_string(),
            counter,
        }
    }

    /// How many per-session background loops are currently running for `name`.
    /// `archive`/`delete` poll this to 0 before calling `forget_session`.
    pub fn live_session_tasks(&self, name: &str) -> usize {
        self.session_tasks
            .get(name)
            .map(|c| c.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    // ── runtime seam: which terminal backend drives a session ─────────────────

    /// The [`SessionRuntime`] for `name`, resolved from the row's `runtime`
    /// column (migration 0024) and cached in [`session_runtimes`](Self::session_runtimes).
    ///
    /// This is the ONE replacement for the historical `Tmux::new(name)` at every
    /// session-scoped call site. A tmux session with a `host_id` runs over that
    /// host's SSH transport, resolved by [`session_transport`](Self::session_transport)
    /// (the same resolver the WS attach uses).
    ///
    /// An UNKNOWN session name is not an error: it resolves to tmux, matching
    /// `Tmux::new` on a name with no row (the call then fails naturally with
    /// tmux's own "session not found"). A row whose column holds an
    /// unrecognised value is likewise treated as tmux — a forward-compat row
    /// written by a newer build must never take a live session down.
    pub async fn runtime_for(&self, name: &str) -> anyhow::Result<Arc<dyn SessionRuntime>> {
        if let Some(rt) = self.session_runtimes.get(name) {
            return Ok(rt.value().clone());
        }
        let kind = crate::db::sessions::runtime_kind(&self.pool, name)
            .await
            .unwrap_or(None)
            .unwrap_or_else(|| runtime::RUNTIME_TMUX.to_string());
        // Native sessions are local by definition, so only tmux rows look the host up.
        let transport = if kind == runtime::RUNTIME_NATIVE {
            None
        } else {
            self.session_transport(name).await?
        };
        let rt = self.build_runtime(name, &kind, transport, None)?;
        // `insert` (not `entry`) — a concurrent resolver for the same name built
        // an equivalent handle, so last-writer-wins is correct and lock-free.
        self.session_runtimes.insert(name.to_string(), rt.clone());
        Ok(rt)
    }

    /// How long a host whose connect just failed is not retried by
    /// [`session_transport`](Self::session_transport).
    pub const HOST_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

    /// The transport `name`'s terminal runs over: `Ok(None)` is this machine,
    /// `Ok(Some)` the session's host. The ONE resolver behind
    /// [`runtime_for`](Self::runtime_for) and the WS attach, so the two can never
    /// disagree about where a session lives.
    ///
    /// - **A host that cannot be reached is an error, never a local fallback.**
    ///   After a failed connect the host is answered from
    ///   [`host_down_until`](Self::host_down_until) for [`Self::HOST_RETRY_AFTER`],
    ///   so callers fail fast instead of each waiting out the SSH warm-up.
    /// - **Sessions created before remote spawn worked** have a `host_id` but a
    ///   pane on THIS machine (#240). While that local pane is alive it is served
    ///   locally, so an upgrade never strands a running session; its next start
    ///   goes to the host.
    pub async fn session_transport(&self, name: &str) -> anyhow::Result<Option<Arc<Transport>>> {
        let Some(host_id) = crate::db::sessions::host_id(&self.pool, name).await? else {
            return Ok(None);
        };
        if crate::sessions::tmux::Tmux::new(name).exists().await.unwrap_or(false) {
            return Ok(None);
        }
        if let Some(until) = self.host_down_until.get(&host_id).map(|u| *u) {
            if std::time::Instant::now() < until {
                anyhow::bail!(
                    "session '{name}': host {host_id} is unreachable (retrying after {}s)",
                    until.saturating_duration_since(std::time::Instant::now()).as_secs()
                );
            }
        }
        match self.host_pool.transport_for(host_id).await {
            Ok(t) => {
                self.host_down_until.remove(&host_id);
                Ok(Some(t))
            }
            Err(e) => {
                self.host_down_until
                    .insert(host_id, std::time::Instant::now() + Self::HOST_RETRY_AFTER);
                Err(e.context(format!("session '{name}': host {host_id}")))
            }
        }
    }

    /// The runtime for a WS ATTACH, honouring the two things that attach path
    /// resolves for itself: the session's `transport` (local vs remote-host SSH)
    /// and an optional Agent-Teams LEAD `pane_id` to pin every capture to.
    ///
    /// NOT cached — both inputs are per-attach (a lead's pane id churns across
    /// team config writes), and the cached session-scoped handle from
    /// [`runtime_for`](Self::runtime_for) must never be replaced by a
    /// pane-pinned one.
    ///
    /// Both extras are tmux-only by construction: a native session can be
    /// neither remote (refused at create) nor a team host
    /// (`teams::resolve_lead_pane` returns `None` for it), so the native branch
    /// ignores them.
    pub async fn runtime_for_attach(
        &self,
        name: &str,
        transport: Option<Arc<Transport>>,
        pane_id: Option<String>,
    ) -> anyhow::Result<Arc<dyn SessionRuntime>> {
        let kind = crate::db::sessions::runtime_kind(&self.pool, name)
            .await
            .unwrap_or(None)
            .unwrap_or_else(|| runtime::RUNTIME_TMUX.to_string());
        self.build_runtime(name, &kind, transport, pane_id)
    }

    /// Is this session backed by the tmux runtime? Cheap column read used by the
    /// tmux-shaped guardrails (Agent Teams conversion, the `teammateMode`
    /// settings install, the lead-pane resolver). Fails OPEN to `true`: an
    /// unreadable / missing row is treated as tmux, which is what every code
    /// path assumed before the seam existed.
    pub async fn is_tmux_runtime(&self, name: &str) -> bool {
        crate::db::sessions::runtime_kind(&self.pool, name)
            .await
            .unwrap_or(None)
            .map(|k| k != runtime::RUNTIME_NATIVE)
            .unwrap_or(true)
    }

    /// Shared constructor behind both resolvers.
    fn build_runtime(
        &self,
        name: &str,
        kind: &str,
        transport: Option<Arc<Transport>>,
        pane_id: Option<String>,
    ) -> anyhow::Result<Arc<dyn SessionRuntime>> {
        if kind == runtime::RUNTIME_NATIVE {
            // The native backend keeps its spool + holder state under the data
            // dir, so that is the one thing its constructor needs besides the
            // name. Until the native-core slice lands this returns a descriptive
            // Err rather than silently falling back to tmux.
            return runtime::native_runtime_for(name, &self.config.data_dir);
        }
        Ok(Arc::new(TmuxRuntime::on(transport, name, pane_id)))
    }

    /// Drop the cached runtime handle for `name` (session deleted / renamed
    /// away). The next [`runtime_for`](Self::runtime_for) re-reads the column.
    pub fn runtime_invalidate(&self, name: &str) {
        self.session_runtimes.remove(name);
    }

    /// Drop EVERY cached runtime handle (a host was deleted: handles built over
    /// its transport must not outlive it). Handles are rebuilt lazily.
    pub fn runtime_invalidate_all(&self) {
        self.session_runtimes.clear();
    }

    /// The per-session chat ring (get-or-create). Called by the chat tailer on
    /// spawn and by the chat WS on attach — the two ends that must rendezvous
    /// on ONE store for the no-gap proof to mean anything.
    pub fn chat_store_for(&self, name: &str) -> Arc<crate::sessions::chat::store::ChatStore> {
        self.chat_stores
            .entry(name.to_string())
            .or_insert_with(|| Arc::new(crate::sessions::chat::store::ChatStore::new()))
            .clone()
    }

    /// The per-session chat ring **without** creating one. For read-only
    /// consumers (the sessions-SSE `chat_tail`) that must not spin up a store
    /// for a session nobody is watching.
    pub fn chat_store(&self, name: &str) -> Option<Arc<crate::sessions::chat::store::ChatStore>> {
        self.chat_stores.get(name).map(|s| s.clone())
    }

    /// Release `name`'s chat ring. Called by the chat tailer's idle sweep —
    /// from INSIDE the tailer-registry shard lock, so a client attaching right
    /// now either still sees the running tailer or starts a fresh pair.
    ///
    /// Without this the ring outlived its tailer for the whole process
    /// lifetime: up to `RING_CAP` sealed entries of prompts, assistant text and
    /// tool results per session anyone ever opened chat on, still being sampled
    /// by `ChatTailGate` on every detector tick from a conversation nobody
    /// tails any more.
    pub fn drop_chat_store(&self, name: &str) {
        self.chat_stores.remove(name);
    }

    /// Record `name`'s latest statusline snapshot. Returns whether anything a
    /// client renders actually CHANGED — the tap fires once per turn on every
    /// tapped session, so the caller broadcasts only on a real change (same
    /// change-only discipline as the activity delta).
    pub fn set_statusline(
        &self,
        name: &str,
        next: crate::sessions::chat::statusline::Statusline,
    ) -> bool {
        let changed = self
            .statuslines
            .get(name)
            .map(|prev| next.differs_from(&prev))
            .unwrap_or(true);
        self.statuslines.insert(name.to_string(), next);
        changed
    }

    /// The current in-memory statusline snapshot for `name`, if the opt-in tap
    /// is installed and has fired at least once.
    pub fn statusline(
        &self,
        name: &str,
    ) -> Option<crate::sessions::chat::statusline::Statusline> {
        self.statuslines.get(name).map(|s| s.clone())
    }

    /// Record the model `name`'s transcript last named for its main agent.
    /// Returns whether it changed (the caller broadcasts only then).
    pub fn set_transcript_model(&self, name: &str, next: crate::sessions::LiveModel) -> bool {
        let changed = self.transcript_models.get(name).map(|p| *p != next).unwrap_or(true);
        if changed {
            self.transcript_models.insert(name.to_string(), next);
        }
        changed
    }

    /// The transcript's last word on `name`'s main model, if the tailer has
    /// seen one.
    pub fn transcript_model(&self, name: &str) -> Option<crate::sessions::LiveModel> {
        self.transcript_models.get(name).map(|m| m.clone())
    }

    /// Get (creating on first use) the per-session [`PtyStream`] and ensure its
    /// FIFO reader is running. Errors if the session's tmux pane is not live.
    pub async fn pty_for(&self, name: &str) -> anyhow::Result<Arc<PtyStream>> {
        let stream = self.pty.for_session(name);
        // Hand the reader BOTH the heartbeat map (so it stamps freshness on every
        // byte batch) AND this session's detector wake (so a silent→active edge in
        // the byte flow re-ticks the detector immediately). The wake is
        // the SAME `Notify` the detector loop parks on, so a byte burst after an
        // idle/waiting lull surfaces `Active` within ~1s regardless of provider or
        // whether Claude hooks are wired, instead of waiting out the 4s/5s tier.
        // The reader derives its tmux target (session vs pane) from the stream
        // itself, so no `Tmux` is passed in.
        //
        // Also hand the SSH ControlMaster pool so a session with
        // `host_id = Some(...)` builds the `SshPtyReader` variant instead of
        // the local FIFO reader; for `host_id = None` (legacy + every local
        // session) the host_pool is never touched.
        stream
            .ensure_started(
                &self.pool,
                self.host_pool.clone(),
                self.pty_heartbeat.clone(),
                self.detector_wake_for(name),
            )
            .await?;
        Ok(stream)
    }

    /// Get (creating, or replacing if dead/mis-targeted) the per-session stream
    /// PINNED to the LEAD's tmux pane id for a session that is currently
    /// hosting an Agent Team. The stream key stays the session `name` (so the
    /// FIFO/log/registry slot + heartbeat key + detector wake remain unchanged
    /// for that session), only the tmux TARGET differs — `Pane(lead_pane_id)`
    /// instead of `Session(name)`. See [`PtyStreamer::for_lead_session`] for
    /// the rebuild semantics and the bug history (the routing bug that lets a
    /// teammate `split-window` silently steal the lead's pipe/send-keys/capture).
    pub async fn pty_for_lead(
        &self,
        name: &str,
        lead_pane_id: &str,
    ) -> anyhow::Result<Arc<PtyStream>> {
        let stream = self.pty.for_lead_session(name, lead_pane_id);
        stream
            .ensure_started(
                &self.pool,
                self.host_pool.clone(),
                self.pty_heartbeat.clone(),
                self.detector_wake_for(name),
            )
            .await?;
        Ok(stream)
    }

    /// Get (creating on first use) the live pty stream for a teammate PANE
    /// and ensure its FIFO reader is running. `stream_key` is a
    /// pane-unique id (`%id` or `{lead}/{member}`) — it keys the registry AND the
    /// FIFO/log basenames so the teammate never clobbers the lead's. `pane_id` is
    /// the tmux `%id` the reader pipes. The caller MUST have already validated the
    /// pane still lives in the lead's window (pane ids are reused).
    pub async fn pty_for_pane(
        &self,
        stream_key: &str,
        pane_id: &str,
    ) -> anyhow::Result<Arc<PtyStream>> {
        let stream = self.pty.for_pane(stream_key, pane_id);
        stream
            .ensure_started(
                &self.pool,
                self.host_pool.clone(),
                self.pty_heartbeat.clone(),
                self.detector_wake_for(stream_key),
            )
            .await?;
        Ok(stream)
    }

    /// Invalidate the cached live pty stream for `name` because its tmux pane was
    /// destroyed by a SESSION stop/restart. The next [`pty_for`](Self::pty_for)
    /// (a fresh WS attach) rebuilds the stream against the NEW pane, and any
    /// already-open WS reconnects onto it. A SERVER restart never calls this — it
    /// boots with an empty stream registry and rebuilds on first attach — so
    /// session-survival is untouched. See [`PtyStreamer::invalidate`].
    pub fn pty_invalidate(&self, name: &str) {
        self.pty.invalidate(name);
    }

    /// The instant this session's PTY last produced a byte, or the cold-start
    /// sentinel (`now − 5min`) when the reader has recorded nothing yet.
    /// The status detector feeds this into `StatusDetector::detect`.
    pub fn last_pty(&self, name: &str) -> Instant {
        self.pty_heartbeat
            .get(name)
            .map(|e| *e.value())
            .unwrap_or_else(|| Instant::now() - COLD_START_PTY_IDLE)
    }

    /// Fold a Claude `SettingsHook` event for `name` into its per-session
    /// [`TurnState`] at the current instant. Called by `/api/_internal/hook`
    /// after the per-session hook token validates. Unlike the old single-slot
    /// store, this bumps ONLY the matching event-type's newest timestamp, so a
    /// `PreToolUse` followed by a silent think still has a `turn_start` newer than
    /// any `turn_end` — keeping the turn `Active` (the "busy while thinking" fix).
    pub fn record_hook(&self, name: &str, event: HookEvent) {
        self.last_hook
            .entry(name.to_string())
            .or_default()
            .apply(Instant::now(), event);
    }

    /// The current per-session [`TurnState`] snapshot for `name`. Fed into
    /// `StatusDetector::detect` as the apex signal; a never-seen session returns
    /// the empty default (non-decisive, so the bank/heartbeat decide).
    pub fn turn_state(&self, name: &str) -> TurnState {
        self.last_hook.get(name).map(|e| *e.value()).unwrap_or_default()
    }

    /// Reset the per-session turn state machine to empty. Called on `SessionStart`
    /// (a brand-new Claude process must NOT inherit the previous one's in-progress
    /// turn) and `SessionEnd` (the turn is over). The in-memory `TurnState`
    /// otherwise survives a session restart (it's only dropped on delete), so a
    /// turn left with `turn_start > turn_end` (the old process was killed before a
    /// clean `Stop`, or a dangling `SubagentStop`) would pin the freshly-booted,
    /// idle session `Active` until the 15-min `TURN_SAFETY` bound. Dropping the
    /// entry makes [`turn_state`](Self::turn_state) return the empty default, so
    /// the detector classifies the new session from scratch (content + heartbeat).
    pub fn reset_turn_state(&self, name: &str) {
        self.last_hook.remove(name);
        // A brand-new process inherits no background-workflow liveness either, so
        // a restart cannot leave a stale `subagents_live` pinning the fresh,
        // idle session `Active` (the restart-stuck-loading class of bug).
        self.subagent_active_at.remove(name);
    }

    /// Mark `name`'s Claude hooks as LIVE — called by `/api/_internal/hook` on
    /// EVERY authenticated POST (any event kind, incl. `SessionStart`). Once set,
    /// the detector treats the turn state machine + content bank as authoritative
    /// and suppresses the raw PTY-heartbeat `Active` fallback for the session (so
    /// typing at the prompt can't flip the card to busy).
    pub fn mark_hooks_live(&self, name: &str) {
        self.hooks_live.entry(name.to_string()).or_insert(());
    }

    /// Remember `conv_id` as an in-process teammate's conversation under
    /// session `name`. Idempotent. Past [`TEAMMATE_CONVERSATIONS_CAP`] the
    /// OLDEST id is evicted: forgetting the longest-started teammate only
    /// re-arms the backstop for its transcript, and busy recent ones stay.
    pub fn note_teammate_conversation(&self, name: &str, conv_id: &str) {
        let conv_id = conv_id.trim();
        if conv_id.is_empty() {
            return;
        }
        let mut guard = self.teammate_conversations.entry(name.to_string()).or_default();
        let entry = &mut *guard;
        if entry.set.contains(conv_id) {
            return;
        }
        let set = Arc::make_mut(&mut entry.set);
        while set.len() >= TEAMMATE_CONVERSATIONS_CAP {
            let Some(oldest) = entry.order.pop_front() else { break };
            set.remove(&oldest);
        }
        set.insert(conv_id.to_string());
        entry.order.push_back(conv_id.to_string());
    }

    /// Drop `conv_id` from `name`'s teammate set: the lead's own pointer just
    /// adopted it, so it is the lead's conversation, never a teammate's.
    pub fn forget_teammate_conversation(&self, name: &str, conv_id: &str) {
        let Some(mut entry) = self.teammate_conversations.get_mut(name) else {
            return;
        };
        if !entry.set.contains(conv_id) {
            return;
        }
        Arc::make_mut(&mut entry.set).remove(conv_id);
        entry.order.retain(|c| c != conv_id);
    }

    /// The teammate conversation ids recorded for `name` (empty when none).
    /// A shared snapshot: no ids are copied.
    pub fn teammate_conversations_of(&self, name: &str) -> Arc<std::collections::HashSet<String>> {
        self.teammate_conversations
            .get(name)
            .map(|e| e.set.clone())
            .unwrap_or_default()
    }

    /// Record `pane` of `session` as carrying Claude conversation `conv_id`
    /// (§R2.3, the pane map). Idempotent, last-write-wins: a pane that restarts
    /// its Claude process gets a new conversation id and the map follows it.
    ///
    /// An EMPTY pane is not recorded: it identifies nothing (a non-tmux session,
    /// or a pane whose hook command predates the `pane` field), and a `("s","")`
    /// key would collide across every such hook. Same for an empty id.
    pub fn record_pane_conversation(&self, session: &str, pane: &str, conv_id: &str) {
        if pane.is_empty() || conv_id.is_empty() {
            return;
        }
        self.pane_conversations
            .insert((session.to_string(), pane.to_string()), conv_id.to_string());
    }

    /// The conversation id last seen from `session`'s `pane`, if any (§R2.3).
    /// `None` means "not learned this process lifetime" — never "no such pane".
    pub fn pane_conversation(&self, session: &str, pane: &str) -> Option<String> {
        self.pane_conversations
            .get(&(session.to_string(), pane.to_string()))
            .map(|v| v.clone())
    }

    /// Does `name` have LIVE Claude hooks (we have seen ≥1 hook POST from it)?
    /// Read by the status detector to decide whether the heartbeat `Active`
    /// fallback applies. A never-hooked session (shell / codex / claude whose
    /// hooks failed to install or have not fired yet) returns `false` and keeps
    /// the heartbeat heuristic as its liveness fallback.
    pub fn has_hooks(&self, name: &str) -> bool {
        self.hooks_live.contains_key(name)
    }

    // ── live activity + error (IN-MEMORY ONLY) ───────────────────────────────

    /// The current in-memory [`SessionActivity`] for `name`, or
    /// `None` when the session has no activity/error to surface. Read by
    /// `SessionView`. Cheap clone of a tiny struct.
    pub fn session_activity(&self, name: &str) -> Option<SessionActivity> {
        self.session_activity.get(name).map(|e| e.value().clone())
    }

    /// Mutate `name`'s activity snapshot with `f`, then prune the entry if it is
    /// empty. Returns `true` IFF the snapshot actually changed — the endpoint
    /// broadcasts a `sessions` delta only on a real change ("keep it
    /// cheap, only on change"). The whole op is a single short critical section.
    fn mutate_activity(&self, name: &str, f: impl FnOnce(&mut SessionActivity)) -> bool {
        let mut entry = self
            .session_activity
            .entry(name.to_string())
            .or_default();
        let before = entry.value().clone();
        f(entry.value_mut());
        let changed = entry.activity != before.activity
            || entry.activity_kind != before.activity_kind
            || entry.error != before.error
            || entry.subagents != before.subagents
            || entry.permission != before.permission
            || entry.elicitation != before.elicitation
            || entry.connect_request != before.connect_request
            || entry.browser_takeover != before.browser_takeover
            || entry.question_request != before.question_request
            || entry.waiting_message != before.waiting_message;
        let empty = entry.is_empty();
        drop(entry);
        if empty {
            self.session_activity.remove(name);
        }
        changed
    }

    /// Set `name`'s live activity label + kind (from a `PreToolUse` payload).
    /// Returns whether it changed (for the change-only SSE broadcast).
    pub fn set_activity(&self, name: &str, label: String, kind: String) -> bool {
        self.mutate_activity(name, |a| {
            a.activity = Some(label);
            a.activity_kind = Some(kind);
        })
    }

    /// Clear `name`'s live activity (on `Stop`/`SessionEnd`). The error (if any)
    /// is left untouched. Returns whether it changed.
    pub fn clear_activity(&self, name: &str) -> bool {
        self.mutate_activity(name, |a| {
            a.activity = None;
            a.activity_kind = None;
        })
    }

    /// Set `name`'s last error `(type, message)` (from a `StopFailure` payload).
    /// Returns whether it changed.
    pub fn set_error(&self, name: &str, error_type: String, message: String) -> bool {
        self.mutate_activity(name, |a| {
            a.error = Some((error_type, message));
        })
    }

    /// Clear `name`'s last error (on the next `UserPromptSubmit`/`SessionStart`).
    /// Returns whether it changed.
    pub fn clear_error(&self, name: &str) -> bool {
        self.mutate_activity(name, |a| {
            a.error = None;
        })
    }

    /// A Task sub-agent started → bump the live outstanding count (display-only).
    /// Returns whether it changed (for the change-only SSE broadcast).
    pub fn inc_subagents(&self, name: &str) -> bool {
        self.mutate_activity(name, |a| {
            a.subagents = a.subagents.saturating_add(1);
            // A `SubagentStart` is itself fresh open-subagent evidence.
            a.subagent_hook_at = Some(Instant::now());
        })
    }

    /// A Task sub-agent finished → decrement, saturating at 0 so more stops than
    /// starts (a missed/duplicated hook) can never underflow. Returns whether it
    /// changed.
    pub fn dec_subagents(&self, name: &str) -> bool {
        self.mutate_activity(name, |a| {
            a.subagents = a.subagents.saturating_sub(1);
            a.subagent_hook_at = Some(Instant::now());
        })
    }

    /// Stamp a parent-session HOOK (`PreToolUse`/`PostToolUse`) as open-subagent
    /// evidence, but ONLY while a subagent is outstanding (`subagents > 0`). After
    /// the main `Stop`, a subagent's own tool calls still POST on the shared
    /// parent token (anthropics/claude-code#7881); this keeps
    /// [`subagent_hook_at`](SessionActivity::subagent_hook_at) fresh through a
    /// long subagent tool call, so `subagents_live` does not lapse mid-work. A
    /// no-op (never allocates an entry) when no subagent is outstanding, so a
    /// plain single-agent turn is byte-identical. Returns whether it changed a
    /// broadcastable field (always `false` — the timestamp is not one).
    pub fn touch_subagent_tool_hook(&self, name: &str) {
        // Read-only guard first: never create an activity entry for a session
        // that has no outstanding subagent (the common case).
        let outstanding = self
            .session_activity
            .get(name)
            .map(|a| a.subagents > 0)
            .unwrap_or(false);
        if outstanding {
            self.mutate_activity(name, |a| {
                a.subagent_hook_at = Some(Instant::now());
            });
        }
    }

    /// Mark `name` as having live BACKGROUND-subagent activity RIGHT NOW — a
    /// `subagents/agent-*.jsonl` append the chat tailer observed. This is the
    /// GROUND TRUTH for [`subagents_live`](Self::subagents_live): it survives the
    /// main `Stop`, needs no hook, and a per-second idle roster repaint cannot
    /// fake it. Stored off `SessionActivity` (its own map) so it is not pruned
    /// when the outstanding count is 0.
    pub fn mark_subagent_active(&self, name: &str) {
        self.subagent_active_at
            .insert(name.to_string(), Instant::now());
    }

    /// Is there an OPEN subagent — an outstanding count paired with a FRESH
    /// subagent hook (within [`SUBAGENT_LIVE_WINDOW`])? The count alone is not
    /// enough: a lost `SubagentStop` pins it, so it must be corroborated by recent
    /// hook activity. This is the "finished" notification gate's fail-safe (a
    /// stale pinned count no longer suppresses a finish) — the property the old
    /// force-0-on-`Stop` provided.
    pub fn has_open_subagents(&self, name: &str) -> bool {
        self.session_activity
            .get(name)
            .map(|a| {
                a.subagents > 0
                    && a.subagent_hook_at
                        .is_some_and(|t| t.elapsed() < SUBAGENT_LIVE_WINDOW)
            })
            .unwrap_or(false)
    }

    /// Does `name` have a live BACKGROUND WORKFLOW — a subagent that did something
    /// within [`SUBAGENT_LIVE_WINDOW`]? True when EITHER a
    /// `subagents/agent-*.jsonl` APPEND is that fresh (the tailer ground truth,
    /// [`mark_subagent_active`](Self::mark_subagent_active)) OR there is an OPEN
    /// subagent hook ([`has_open_subagents`](Self::has_open_subagents)). Default
    /// FALSE for every session with no recent subagent signal — so a plain idle
    /// Claude session is unaffected (the stuck-`active` fix stays intact) and the
    /// status classifier's golden fixtures are byte-identical. Threaded into
    /// [`crate::sessions::status::StatusDetector::detect`] and surfaced on
    /// `SessionView` so the roster + notifications read a running workflow as
    /// WORKING, not done/idle.
    pub fn subagents_live(&self, name: &str) -> bool {
        let append_fresh = self
            .subagent_active_at
            .get(name)
            .is_some_and(|t| t.elapsed() < SUBAGENT_LIVE_WINDOW);
        append_fresh || self.has_open_subagents(name)
    }

    /// Reset the outstanding-subagent count to 0 — on a new prompt (a fresh turn)
    /// and on `SessionStart`/`SessionEnd`. NO LONGER called on the main `Stop`: a
    /// session that left a background workflow running keeps a truthful count past
    /// its main turn, and [`SUBAGENT_LIVE_WINDOW`] freshness (not a force-0) is now
    /// what keeps a lost `SubagentStop` from pinning it. Returns whether it
    /// changed.
    pub fn reset_subagents(&self, name: &str) -> bool {
        self.subagent_active_at.remove(name);
        self.mutate_activity(name, |a| {
            a.subagents = 0;
            a.subagent_hook_at = None;
        })
    }

    // ── per-agent rows (DISPLAY-ONLY, see `AgentRun`) ────────────────────────

    /// Record first-hand evidence that subagent `id` of `name` is alive: a hook
    /// that carried this `agent_id`. Upserts the row, refreshes its evidence
    /// clock, and — when the hook was a TOOL call — replaces its label with what
    /// that child is doing right now.
    ///
    /// Two rules make this safe to call from every arm:
    ///
    /// * **A stopped row is never touched.** `SubagentStop` is final for an id,
    ///   and hooks are fire-and-forget POSTs that can arrive out of order, so a
    ///   straggler must not resurrect a finished agent (see [`AgentRun::stopped`]).
    /// * **`label: None` never erases a label.** `SubagentStart` carries no tool,
    ///   and a re-notified agent must not lose the sentence it already earned.
    ///
    /// Returns whether a READER would see something different — a new row, a new
    /// label/kind, or a quiet row speaking again. A live row's evidence clock
    /// merely moving is NOT a change: the wire carries stamps, so the client is
    /// already rendering that second without being told.
    pub fn touch_agent(&self, name: &str, id: &str, agent_type: Option<&str>, label: Option<String>) -> bool {
        if id.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut runs = self.agents.entry(name.to_string()).or_default();
        if let Some(run) = runs.get_mut(id) {
            if run.stopped {
                return false;
            }
            // The dim→live edge, which only this write can produce.
            let mut changed = now.saturating_duration_since(run.last_evidence) >= AGENT_LIVE_WINDOW;
            run.last_evidence = now;
            if let Some(l) = label {
                changed |= run.label.as_deref() != Some(l.as_str());
                run.label = Some(l);
            }
            if let Some(t) = agent_type.filter(|t| !t.is_empty()) {
                changed |= run.agent_type != t;
                run.agent_type = t.to_string();
            }
            return changed;
        }
        // A NEW id. Enforce the cap before inserting, evicting the row whose
        // evidence is oldest — which is always a quiet or tombstoned one, since
        // anything working keeps bumping its own clock.
        while runs.len() >= AGENT_ROWS_MAX {
            let oldest = runs
                .iter()
                .min_by_key(|(_, r)| r.last_evidence)
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => {
                    runs.remove(&k);
                }
                None => break,
            }
        }
        runs.insert(
            id.to_string(),
            AgentRun {
                agent_type: agent_type.unwrap_or_default().to_string(),
                label,
                started: now,
                last_evidence: now,
                stopped: false,
            },
        );
        true
    }

    /// `SubagentStop` for `id`: tombstone the row so it stops rendering and can
    /// never be resurrected by a late hook. ID-KEYED, therefore idempotent — a
    /// duplicated stop is a no-op the second time and can drive nothing negative.
    ///
    /// An UNKNOWN id is deliberately not inserted: with no row there is nothing
    /// to hide, and allocating a tombstone for a child we never saw work would
    /// spend a slot of the cap on a signal that renders nothing.
    ///
    /// Returns whether a row actually stopped rendering, so the caller can
    /// broadcast. That return is load-bearing: the stop's OTHER effect
    /// ([`Self::dec_subagents`]) is `false` whenever the count is already 0,
    /// which is the normal case for a workflow child (no `SubagentStart` fires
    /// for one) and for any child outliving a `UserPromptSubmit` — so without it
    /// the row vanished server-side and stayed on screen.
    pub fn stop_agent(&self, name: &str, id: &str) -> bool {
        let mut stopped = false;
        if let Some(mut runs) = self.agents.get_mut(name) {
            if let Some(run) = runs.get_mut(id) {
                stopped = !run.stopped;
                run.stopped = true;
            }
        }
        stopped
    }

    /// The rows of `name` that still have fresh first-hand evidence, as of `now`
    /// — live children first, then in spawn order.
    ///
    /// `now` (monotonic, for the ladder) and `now_ms` (wall clock, for the wire)
    /// are BOTH parameters rather than read here so the staleness ladder is
    /// testable without sleeping; [`Self::agent_rows_now`] is the production
    /// call. Reclaims gone rows on the way through (the sweep is a read, not a
    /// task) and drops the session entry once it is empty, so an idle session
    /// leaks nothing.
    pub fn agent_rows(&self, name: &str, now: Instant, now_ms: i64) -> Vec<AgentRow> {
        let mut rows = Vec::new();
        let mut empty = false;
        if let Some(mut runs) = self.agents.get_mut(name) {
            runs.retain(|_, r| !r.is_gone(now));
            rows = runs
                .iter()
                .filter(|(_, r)| !r.stopped)
                .map(|(id, r)| AgentRow {
                    id: id.clone(),
                    agent_type: r.agent_type.clone(),
                    label: r.label.clone(),
                    started_ms: now_ms - now.saturating_duration_since(r.started).as_millis() as i64,
                    last_evidence_ms: now_ms
                        - now.saturating_duration_since(r.last_evidence).as_millis() as i64,
                })
                .collect();
            empty = runs.is_empty();
        }
        if empty {
            self.agents.remove(name);
        }
        // LIVE rows first, then oldest child first — never by recency of
        // evidence. The client draws only the first six of a fan-out that can be
        // thirty, so a rank that moves whenever any child posts a hook rotates
        // the visible six under the reader's thumb and no single agent can be
        // followed. `started` is fixed for the life of a row, so the ONLY rank
        // change left is the one the reader is meant to see: a row crossing into
        // quiet and sinking below the ones still working.
        let quiet_after = AGENT_LIVE_WINDOW.as_millis() as i64;
        rows.sort_by(|a, b| {
            let (qa, qb) = (
                now_ms - a.last_evidence_ms >= quiet_after,
                now_ms - b.last_evidence_ms >= quiet_after,
            );
            qa.cmp(&qb)
                .then_with(|| a.started_ms.cmp(&b.started_ms))
                .then_with(|| a.id.cmp(&b.id))
        });
        rows
    }

    /// [`Self::agent_rows`] against the real clock — every production caller.
    /// The wall-clock stamp is taken from the same `chrono` clock the delta's
    /// `activity_at` uses, which is what makes the two comparable on the client.
    pub fn agent_rows_now(&self, name: &str) -> Vec<AgentRow> {
        self.agent_rows(name, Instant::now(), chrono::Utc::now().timestamp_millis())
    }

    /// A new prompt: drop every row that is not PROVABLY still working as of
    /// `now`, and keep the ones that are. The asymmetry is deliberate and mirrors
    /// what the outstanding count already does on this edge: a background
    /// workflow whose children are mid-tool survives the human's next prompt,
    /// because it really is still running; everything else belongs to the turn
    /// that just ended and must not be carried into the new one.
    ///
    /// Returns whether the map actually lost a row, so the caller can broadcast
    /// the shorter list (see [`Self::stop_agent`] for why that matters).
    pub fn prune_agents_for_prompt(&self, name: &str, now: Instant) -> bool {
        let mut empty = false;
        let mut dropped = false;
        if let Some(mut runs) = self.agents.get_mut(name) {
            let before = runs.len();
            runs.retain(|_, r| {
                !r.stopped && now.saturating_duration_since(r.last_evidence) < AGENT_LIVE_WINDOW
            });
            dropped = runs.len() != before;
            empty = runs.is_empty();
        }
        if empty {
            self.agents.remove(name);
        }
        dropped
    }

    /// Drop every row for `name` — `SessionStart` / `SessionEnd`. A brand-new (or
    /// finished) Claude process inherits no children. Returns whether there were
    /// any rows to drop.
    pub fn clear_agents(&self, name: &str) -> bool {
        self.agents.remove(name).is_some_and(|(_, runs)| !runs.is_empty())
    }

    /// Set `name`'s live permission request (from a `PermissionRequest` payload:
    /// the dialog is UP and Claude is blocked on a human). Returns whether it
    /// changed — re-firing the identical dialog broadcasts nothing.
    pub fn set_permission_request(&self, name: &str, ask: PermissionAsk) -> bool {
        self.mutate_activity(name, |a| {
            a.permission = Some(ask);
            // A blocking ask outranks the connect card. The card deliberately
            // outlives its own tool call (the bot keeps working while the human
            // answers), but the chat draws ONE card at a time and the connect card
            // sits first in that chain — left in place it would hide the ask the
            // bot is actually parked on, and the pane would look stuck.
            a.connect_request = None;
        })
    }

    /// Clear `name`'s live permission request. Called from every event that can
    /// only happen once the dialog resolved — the outcome itself is never
    /// reported by a hook, so "something else happened" IS the resolution signal.
    /// Returns whether it changed.
    pub fn clear_permission_request(&self, name: &str) -> bool {
        self.mutate_activity(name, |a| {
            a.permission = None;
        })
    }

    /// Set `name`'s Notification waiting message (the needs-you family's text,
    /// shown read-only on the Waiting line). Same posture and same clear-set as
    /// the permission ask. Returns whether it changed.
    pub fn set_waiting_message(&self, name: &str, msg: String) -> bool {
        self.mutate_activity(name, |a| {
            a.waiting_message = Some(msg);
        })
    }

    /// Clear `name`'s Notification waiting message — cleared by the same
    /// resolution events as the permission ask (next Active/Stop). Returns
    /// whether it changed.
    pub fn clear_waiting_message(&self, name: &str) -> bool {
        self.mutate_activity(name, |a| {
            a.waiting_message = None;
        })
    }

    /// Set `name`'s live MCP elicitation ask (from an `Elicitation` payload: a
    /// third-party server is demanding a typed form and the session cannot
    /// continue until a human answers). Returns whether it changed — Claude Code
    /// re-raising the identical ask broadcasts nothing.
    pub fn set_elicitation(&self, name: &str, ask: ElicitationAsk) -> bool {
        self.mutate_activity(name, |a| {
            a.elicitation = Some(ask);
            // A blocking ask outranks the connect card. The card deliberately
            // outlives its own tool call (the bot keeps working while the human
            // answers), but the chat draws ONE card at a time and the connect card
            // sits first in that chain — left in place it would hide the ask the
            // bot is actually parked on, and the pane would look stuck.
            a.connect_request = None;
        })
    }

    /// Clear `name`'s live elicitation — on `ElicitationResult` (the answer
    /// landed) or on any later event that proves the tool call moved on.
    /// Returns whether it changed.
    pub fn clear_elicitation(&self, name: &str) -> bool {
        self.mutate_activity(name, |a| {
            a.elicitation = None;
        })
    }

    /// Set `name`'s live connect ask (from a `PreToolUse` payload whose tool is
    /// the store's `connect(service)` affordance). Returns whether it changed —
    /// a re-fired identical call broadcasts nothing.
    pub fn set_connect_request(&self, name: &str, ask: ConnectAsk) -> bool {
        self.mutate_activity(name, |a| {
            a.connect_request = Some(ask);
        })
    }

    /// Clear `name`'s live connect ask — on any event that proves the connect
    /// tool call moved on (the credential outcome itself is never reported by a
    /// hook, so "something after it happened" IS the resolution signal, exactly
    /// like the permission dialog). Returns whether it changed.
    pub fn clear_connect_request(&self, name: &str) -> bool {
        self.mutate_activity(name, |a| {
            a.connect_request = None;
        })
    }

    /// Set `name`'s live question ask (from an `AskUserQuestion` `PreToolUse`
    /// payload). Returns whether it changed — a re-fired identical ask broadcasts
    /// nothing.
    pub fn set_question_request(&self, name: &str, ask: QuestionAsk) -> bool {
        self.mutate_activity(name, |a| {
            a.question_request = Some(ask);
            // A blocking ask outranks the connect card. The card deliberately
            // outlives its own tool call (the bot keeps working while the human
            // answers), but the chat draws ONE card at a time and the connect card
            // sits first in that chain — left in place it would hide the ask the
            // bot is actually parked on, and the pane would look stuck.
            a.connect_request = None;
        })
    }

    /// Clear `name`'s live question ask — on any event that proves the
    /// `AskUserQuestion` call moved on (the answer itself is never reported by a
    /// hook, so "something after it happened" IS the resolution signal, exactly
    /// like the permission dialog and the connect ask). Returns whether it changed.
    pub fn clear_question_request(&self, name: &str) -> bool {
        self.mutate_activity(name, |a| {
            a.question_request = None;
        })
    }

    /// Set `name`'s live browser takeover ask — a granted bot asked a human to
    /// take the wheel of its page. Returns whether it changed (a re-fired
    /// identical ask broadcasts nothing).
    pub fn set_browser_takeover(
        &self,
        name: &str,
        ask: crate::sessions::takeover_ask::TakeoverAsk,
    ) -> bool {
        self.mutate_activity(name, |a| {
            a.browser_takeover = Some(ask);
        })
    }

    /// Clear `name`'s live browser takeover ask — the human handed the wheel
    /// back, the park timed out, or the tool call otherwise moved on. Returns
    /// whether it changed.
    pub fn clear_browser_takeover(&self, name: &str) -> bool {
        self.mutate_activity(name, |a| {
            a.browser_takeover = None;
        })
    }

    /// The live outstanding-subagent count for `name` (0 when no entry).
    pub fn subagents(&self, name: &str) -> u32 {
        self.session_activity
            .get(name)
            .map(|e| e.subagents)
            .unwrap_or(0)
    }

    /// Force `name`'s status via the lifecycle override: the detector
    /// loop holds it (see [`Self::held_forced_status`]), so a
    /// `SessionEnd`-driven `Stopped` sticks instead of being re-derived. Wakes
    /// the loop so the change surfaces within ~1s, not at the next tier edge.
    pub fn set_forced_status(&self, name: &str, status: Status) {
        self.forced_status.insert(name.to_string(), (status, Instant::now()));
        self.wake_detector(name);
    }

    /// The forced status for `name` while it is younger than `hold`. An older one
    /// is dropped and reads `None`, so the detector decides again. Called by the
    /// detector loop each tick; `None` when nothing is pending.
    pub fn held_forced_status(&self, name: &str, hold: Duration) -> Option<Status> {
        let (status, at) = *self.forced_status.get(name)?;
        if at.elapsed() < hold {
            return Some(status);
        }
        self.forced_status.remove(name);
        None
    }

    /// Take (consume) any pending lifecycle-forced status for `name`.
    pub fn take_forced_status(&self, name: &str) -> Option<Status> {
        self.forced_status.remove(name).map(|(_, (s, _))| s)
    }

    /// Clear any pending lifecycle-forced status (e.g. on `SessionStart`, so a
    /// stale `Stopped` doesn't override the re-evaluating detector).
    pub fn clear_forced_status(&self, name: &str) {
        self.forced_status.remove(name);
    }

    /// Record `name`'s current status for the adaptive-cadence hot-set.
    /// Called by the detector loop every tick. When the session is
    /// working/loading (active|starting) its `last_active` is bumped to now, so it
    /// rises in the recency order that [`is_hot`](Self::is_hot) ranks; for any
    /// other status the prior `last_active` is preserved (it stops climbing but
    /// keeps its place, and the status filter excludes it from the hot set
    /// anyway). Cheap O(1) map write under a short mutex — no DB.
    pub fn record_recency(&self, name: &str, status: Status) {
        let working = matches!(status, Status::Active | Status::Starting);
        let now = Instant::now();
        // A poisoned lock (a prior panic while holding it) is recovered, not
        // propagated — the recency map is a best-effort cadence hint, never a
        // correctness invariant, so a stale entry is far better than a panic.
        let mut map = self
            .cadence_recency
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(name.to_string()).or_insert(SessionRecency {
            status,
            last_active: now,
        });
        entry.status = status;
        if working {
            entry.last_active = now;
        }
    }

    /// Is `name` among the TOP-[`HOT_SET_SIZE`] most-recently-active
    /// working/loading sessions? Membership earns the 1s preview
    /// tier. Ranking is over only the sessions whose LAST-RECORDED status is
    /// working/loading (active|starting), ordered by `last_active` descending; a
    /// session that is idle/waiting/stopped is never hot. O(n) over the live
    /// session set (a handful), no DB scan, no allocation beyond a small partial
    /// selection.
    pub fn is_hot(&self, name: &str) -> bool {
        let map = self
            .cadence_recency
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        is_hot_in(&map, name)
    }

    /// The per-session detector wake handle (get-or-create). The detector loop
    /// holds one end; the hook endpoint `notify_one`s it for sub-second status
    /// updates ("within 1s").
    pub fn detector_wake_for(&self, name: &str) -> Arc<Notify> {
        self.detector_wake
            .entry(name.to_string())
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone()
    }

    /// Wake `name`'s detector loop so it re-ticks now rather than at its next 2s
    /// interval. `notify_one` parks a permit if the loop isn't currently waiting,
    /// so the wake survives the brief window between ticks (no lost notification).
    pub fn wake_detector(&self, name: &str) {
        self.detector_wake_for(name).notify_one();
    }

    /// The per-session chat-pointer wake handle (get-or-create). The chat tailer
    /// parks on it; the hook endpoint `notify_one`s it when a hook CHANGED the
    /// session's `cc_conversation_id`.
    pub fn chat_pointer_wake_for(&self, name: &str) -> Arc<Notify> {
        self.chat_pointer_wake
            .entry(name.to_string())
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone()
    }

    /// Tell `name`'s chat tailer that the tracked conversation MOVED, so it
    /// re-resolves the transcript path and re-seeds now. Only ever called on an
    /// actual change — a wake per hook would re-scan the project dir on every
    /// tool call.
    pub fn wake_chat_pointer(&self, name: &str) {
        self.chat_pointer_wake_for(name).notify_one();
    }

    /// The per-session status watch sender (get-or-create), seeded `("unknown", 0)`.
    /// The detector `send_replace`s `(status, ver+1)` on a status
    /// change; `agents::wait` subscribes for the long-poll. A single shared sender
    /// per session means every waiter and the detector rendezvous on one channel —
    /// the watch receiver always holds the latest value, so there is no
    /// notify-before-subscribe race.
    pub fn status_watch_for(&self, name: &str) -> watch::Sender<StatusUpdate> {
        self.status_watch
            .entry(name.to_string())
            .or_insert_with(|| watch::channel(("unknown".to_string(), 0)).0)
            .clone()
    }

    /// The human-readable reason to put in a web-push notification body for
    /// `name` transitioning into `status`. Generic by design:
    /// a parallel worker is enriching a per-session blocked
    /// reason / `last_error` in this struct; when that lands, this is the single
    /// place to prefer it (e.g. `self.last_error.get(name)` / a blocked-reason
    /// map) before falling back to these generics — keeping the push wiring
    /// additive and the fallback always-present.
    pub fn push_reason_for(&self, _name: &str, status: Status) -> String {
        match status {
            Status::Waiting => "The agent is waiting for your input.".to_string(),
            Status::Stopped => "The agent stopped.".to_string(),
            _ => "The agent needs your attention.".to_string(),
        }
    }

    /// Get (creating on first use) the per-session lock.
    pub fn lock_for(&self, name: &str) -> Arc<Mutex<()>> {
        self.session_locks
            .entry(name.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Get (creating on first use) the spawn-guard lock for `prefix`.
    /// Keyed by the prefix, not by session name: the whole point is to
    /// serialize spawns whose names differ but whose identity does not.
    pub fn spawn_guard_for(&self, prefix: &str) -> Arc<Mutex<()>> {
        self.spawn_guards
            .entry(prefix.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Drop every per-session in-memory map entry for `name` (cleanup
    /// rule). Called from `sessions::delete` so weeks of session churn don't leak
    /// `DashMap` entries.
    pub fn forget_session(&self, name: &str) {
        self.session_locks.remove(name);
        self.send_dedup.forget(name);
        self.status_watch.remove(name);
        self.hook_tokens.remove(name);
        // The pane map is keyed by (session, pane): retain-scan it so a deleted
        // session leaves no pane rows behind for a later session reusing the name.
        self.pane_conversations.retain(|(s, _), _| s != name);
        self.last_hook.remove(name);
        self.subagent_active_at.remove(name);
        self.agents.remove(name);
        self.hooks_live.remove(name);
        self.teammate_conversations.remove(name);
        self.detector_wake.remove(name);
        self.chat_pointer_wake.remove(name);
        self.pty_heartbeat.remove(name);
        self.session_tasks.remove(name);
        self.session_activity.remove(name);
        self.forced_status.remove(name);
        self.force_agent_teams.remove(name);
        self.session_runtimes.remove(name);
        // The chat ring is pure in-memory transcript for THIS name; a deleted
        // session must not leave one behind for a later session that reuses the
        // name (it would seed someone else's conversation).
        self.chat_stores.remove(name);
        // Same reasoning for the statusline snapshot: it is this name's model /
        // cost / context state and must not survive the row.
        self.statuslines.remove(name);
        self.transcript_models.remove(name);
        // The native module memoizes its own session handles (one holder
        // connection + one grid per name), so dropping only OUR cache entry
        // would leak that. A no-op for a tmux session.
        crate::sessions::native::forget(name);
        // Abort any pending debounce timer so a deleted session can't fire a
        // push 2-15s later for a session row that no longer exists. The
        // timer task's own re-read would land `Ok(None)` and skip the send,
        // but the AbortHandle would still leak until process exit.
        if let Some((_, h)) = self.pending_pushes.remove(name) {
            h.abort();
        }
        self.cadence_recency
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
        // Resolve + drop any in-flight external edit so its `/result` long-poll
        // wakes (Cancelled) instead of waiting out the server-side timeout
        // against a forgotten session.
        if let Some(pending) = self
            .pending_edits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name)
        {
            if let Some(tx) = pending.tx {
                let _ = tx.send(EditResult::Cancelled);
            }
        }
        self.pty.forget(name);
        // The shared-browser context is per-session state too — and the most
        // dangerous kind to leave behind, because it holds whatever the agent
        // logged into. A deleted/archived name can be created again minutes
        // later; the next occupant must never find this one's cookie jar. (The
        // launch-id keying in `BrowserService::context_for` is the second lock
        // on that same door.) Fire-and-forget: a session that never browsed is
        // a silent no-op.
        crate::connectors::browser::dispose_on_teardown(&self.browser, name);
    }

    /// Evict a teammate PANE stream keyed by its stream key
    /// (`{lead}/{member}`). Called when a team ends (the watcher's deregister
    /// path) so the per-pane [`PtyStream`] cached in the streamer DashMap — plus
    /// its heartbeat entry, which the reader records under the SAME key — does NOT
    /// linger forever once the team is gone. Without this the registry grows
    /// unbounded across many team starts (every `{lead}/{member}` slot is created
    /// on first attach but never removed; the session-cleanup `forget_session`
    /// only handles bare session keys). Best-effort + idempotent: an unknown key
    /// is a clean no-op, and this NEVER touches a bare session key.
    pub fn forget_teammate_stream(&self, stream_key: &str) {
        self.pty_heartbeat.remove(stream_key);
        self.detector_wake.remove(stream_key);
        self.pty.forget(stream_key);
    }

    /// Move every per-session in-memory map entry from `old` to `new` (used by
    /// `config_patch` rename so locks/tokens/watches survive a rename).
    pub fn rename_session(&self, old: &str, new: &str) {
        if let Some((_, v)) = self.session_locks.remove(old) {
            self.session_locks.insert(new.to_string(), v);
        }
        // The dedup ledger is a small TTL'd set of recently-typed ids; a rename
        // is rare and the worst case of dropping it is one retry re-delivering
        // once, so forget the old name rather than carry internals across.
        self.send_dedup.forget(old);
        if let Some((_, v)) = self.status_watch.remove(old) {
            self.status_watch.insert(new.to_string(), v);
        }
        if let Some((_, v)) = self.hook_tokens.remove(old) {
            self.hook_tokens.insert(new.to_string(), v);
        }
        // Re-key the pane map's (session, pane) pairs onto the new name so a
        // rename doesn't orphan a team host's learned teammate conversations.
        let moved: Vec<(String, String)> = self
            .pane_conversations
            .iter()
            .filter(|e| e.key().0 == old)
            .map(|e| (e.key().1.clone(), e.value().clone()))
            .collect();
        for (pane, conv) in moved {
            self.pane_conversations.remove(&(old.to_string(), pane.clone()));
            self.pane_conversations.insert((new.to_string(), pane), conv);
        }
        if let Some((_, v)) = self.last_hook.remove(old) {
            self.last_hook.insert(new.to_string(), v);
        }
        if let Some((_, v)) = self.subagent_active_at.remove(old) {
            self.subagent_active_at.insert(new.to_string(), v);
        }
        if let Some((_, v)) = self.agents.remove(old) {
            self.agents.insert(new.to_string(), v);
        }
        if let Some((_, v)) = self.hooks_live.remove(old) {
            self.hooks_live.insert(new.to_string(), v);
        }
        if let Some((_, v)) = self.teammate_conversations.remove(old) {
            self.teammate_conversations.insert(new.to_string(), v);
        }
        if let Some((_, v)) = self.detector_wake.remove(old) {
            self.detector_wake.insert(new.to_string(), v);
        }
        if let Some((_, v)) = self.chat_pointer_wake.remove(old) {
            self.chat_pointer_wake.insert(new.to_string(), v);
        }
        if let Some((_, v)) = self.pty_heartbeat.remove(old) {
            self.pty_heartbeat.insert(new.to_string(), v);
        }
        if let Some((_, v)) = self.session_tasks.remove(old) {
            self.session_tasks.insert(new.to_string(), v);
        }
        if let Some((_, v)) = self.session_activity.remove(old) {
            self.session_activity.insert(new.to_string(), v);
        }
        if let Some((_, v)) = self.forced_status.remove(old) {
            self.forced_status.insert(new.to_string(), v);
        }
        if let Some((_, v)) = self.force_agent_teams.remove(old) {
            self.force_agent_teams.insert(new.to_string(), v);
        }
        // The chat ring IS carryable: it holds the same conversation, and its
        // `seq` must stay monotonic across the rename or every attached client
        // would have to re-seed for a cosmetic change.
        if let Some((_, v)) = self.chat_stores.remove(old) {
            self.chat_stores.insert(new.to_string(), v);
        }
        // Likewise the statusline snapshot: same Claude process, same model and
        // cost — a rename must not blank the tile's line until the next turn.
        if let Some((_, v)) = self.statuslines.remove(old) {
            self.statuslines.insert(new.to_string(), v);
        }
        if let Some((_, v)) = self.transcript_models.remove(old) {
            self.transcript_models.insert(new.to_string(), v);
        }
        // The runtime handle is NAME-BOUND (a `TmuxRuntime` owns the bare name
        // it builds `supermux-<name>` from), so it can NOT be carried across a
        // rename the way the maps above are — it would keep addressing the old
        // tmux session. Drop it; the next `runtime_for(new)` rebuilds against
        // the renamed row. Same discipline as `pty_invalidate` on this path.
        self.session_runtimes.remove(old);
        self.session_runtimes.remove(new);
        crate::sessions::native::forget(old);
        // The browser registry is keyed by session NAME, so a rename would
        // strand the live context under the old key: invisible to the renamed
        // session (which would open a second one), never reaped (the map never
        // empties), and — worst — waiting under a name someone else can create.
        // Disposing it is the honest move: the agent loses a page it can
        // trivially reopen, and no authenticated context outlives its name.
        crate::connectors::browser::dispose_on_teardown(&self.browser, old);
        // Carry the debounce handle across the rename: a rename mid-debounce
        // would otherwise leak the handle under `old` and never fire (the
        // task's own re-read uses the captured task_name, which is the old
        // name, and `db::sessions::runtime(old)` returns `None` after the
        // rename → silent drop). Moving the handle keeps the slot keyed to
        // the live row; the task itself still queries under the old name and
        // skips, but at least the slot doesn't leak.
        if let Some((_, v)) = self.pending_pushes.remove(old) {
            self.pending_pushes.insert(new.to_string(), v);
        }
        {
            let mut rec = self.cadence_recency.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(v) = rec.remove(old) {
                rec.insert(new.to_string(), v);
            }
        }
        {
            let mut edits = self.pending_edits.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(v) = edits.remove(old) {
                edits.insert(new.to_string(), v);
            }
        }
        self.pty.rename(old, new);
    }
}

/// RAII guard for a per-session background loop. Increment happens
/// in [`AppState::session_task_guard`]; the decrement happens on drop, so the
/// live count is correct even if the loop panics. `archive`/`delete` wait for
/// the count to reach 0 before running `forget_session`.
pub struct SessionTaskGuard {
    name: String,
    counter: Arc<AtomicUsize>,
}

impl SessionTaskGuard {
    /// The session this guard belongs to.
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for SessionTaskGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod hot_set_tests {
    //! Adaptive-cadence hot-set ranking. Drives the pure
    //! [`is_hot_in`] over a hand-built recency map so the top-4-by-recency rule
    //! is pinned without a DB-backed `AppState`.

    use super::*;

    /// A recency record `secs_ago` seconds in the past with the given status.
    fn rec(status: Status, secs_ago: u64) -> SessionRecency {
        SessionRecency {
            status,
            last_active: Instant::now() - Duration::from_secs(secs_ago),
        }
    }

    #[test]
    fn top_four_working_sessions_are_hot_rest_are_not() {
        // Six working sessions; the four most-recently-active are hot, the two
        // oldest are not — the exact "top 4 most-recently-active" rule.
        let mut map = HashMap::new();
        map.insert("s0".to_string(), rec(Status::Active, 0)); // newest
        map.insert("s1".to_string(), rec(Status::Active, 1));
        map.insert("s2".to_string(), rec(Status::Starting, 2)); // loading counts
        map.insert("s3".to_string(), rec(Status::Active, 3));
        map.insert("s4".to_string(), rec(Status::Active, 4));
        map.insert("s5".to_string(), rec(Status::Active, 5)); // oldest

        for hot in ["s0", "s1", "s2", "s3"] {
            assert!(is_hot_in(&map, hot), "{hot} should be in the top-4 hot set");
        }
        for cold in ["s4", "s5"] {
            assert!(!is_hot_in(&map, cold), "{cold} should be below the top-4");
        }
    }

    #[test]
    fn only_working_sessions_are_eligible() {
        // Idle/waiting/stopped sessions are NEVER hot, even when they are the
        // most-recently-touched record in the map.
        let mut map = HashMap::new();
        map.insert("idle".to_string(), rec(Status::Idle, 0));
        map.insert("waiting".to_string(), rec(Status::Waiting, 0));
        map.insert("stopped".to_string(), rec(Status::Stopped, 0));
        map.insert("working".to_string(), rec(Status::Active, 10));

        assert!(!is_hot_in(&map, "idle"));
        assert!(!is_hot_in(&map, "waiting"));
        assert!(!is_hot_in(&map, "stopped"));
        // The lone working session is hot despite being the OLDEST record —
        // non-working records don't occupy a hot slot.
        assert!(is_hot_in(&map, "working"));
    }

    #[test]
    fn idle_sessions_do_not_consume_hot_slots() {
        // Many idle sessions newer than five working ones must not push a working
        // session out of the top-4: only working sessions count toward the cap.
        let mut map = HashMap::new();
        for i in 0..10 {
            map.insert(format!("idle{i}"), rec(Status::Idle, 0));
        }
        map.insert("w0".to_string(), rec(Status::Active, 5));
        map.insert("w1".to_string(), rec(Status::Active, 6));
        map.insert("w2".to_string(), rec(Status::Active, 7));
        map.insert("w3".to_string(), rec(Status::Active, 8));

        for w in ["w0", "w1", "w2", "w3"] {
            assert!(is_hot_in(&map, w), "{w} hot — idle sessions don't take slots");
        }
    }

    #[test]
    fn fewer_than_four_workers_all_hot() {
        let mut map = HashMap::new();
        map.insert("a".to_string(), rec(Status::Active, 0));
        map.insert("b".to_string(), rec(Status::Starting, 1));
        map.insert("c".to_string(), rec(Status::Active, 2));
        for w in ["a", "b", "c"] {
            assert!(is_hot_in(&map, w));
        }
    }

    #[test]
    fn ties_are_broken_deterministically_by_name() {
        // Five working sessions sharing the EXACT same last_active: the cap still
        // admits exactly four, broken by name ascending, so the result is stable.
        let t = Instant::now();
        let mut map = HashMap::new();
        for n in ["e", "d", "c", "b", "a"] {
            map.insert(n.to_string(), SessionRecency { status: Status::Active, last_active: t });
        }
        // a,b,c,d sort ahead → hot; e is the 5th → not hot.
        for hot in ["a", "b", "c", "d"] {
            assert!(is_hot_in(&map, hot), "{hot} hot under name tie-break");
        }
        assert!(!is_hot_in(&map, "e"), "e is the 5th by name → not hot");
    }

    #[test]
    fn unknown_session_is_not_hot() {
        let map = HashMap::new();
        assert!(!is_hot_in(&map, "ghost"));
    }
}

#[cfg(test)]
mod pending_edit_tests {
    //! The in-flight native-editor handoff registry.
    //! `register_edit`/`resolve_edit`/`clear_edit_if` are pure synchronous map ops
    //! over an in-memory `AppState` (a temp DB only because `new` needs a pool), so
    //! the request-id matching + one-in-flight-per-session + supersede rules are
    //! pinned without driving real HTTP or tmux.

    use super::*;
    use crate::config::Config;

    async fn test_state() -> (AppState, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("supermux-edit-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config {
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

    #[tokio::test]
    async fn matching_submit_resolves_the_long_poll() {
        let (state, dir) = test_state().await;
        state.register_edit("w1", "req-1".into());
        // The `/result` long-poll takes the receiver to await.
        let mut rx = state.take_edit_receiver("w1", "req-1").expect("receiver");

        // A matching submit resolves the receiver with the edited text.
        assert!(state.resolve_edit("w1", "req-1", EditResult::Text("hello".into())));
        match rx.try_recv() {
            Ok(EditResult::Text(t)) => assert_eq!(t, "hello"),
            other => panic!("expected Text(hello), got {other:?}"),
        }
        // The slot is gone — a repeat submit is a no-op (stale, → 409 at the route).
        assert!(!state.resolve_edit("w1", "req-1", EditResult::Cancelled));

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stale_request_id_does_not_resolve() {
        let (state, dir) = test_state().await;
        state.register_edit("w1", "req-1".into());
        let mut rx = state.take_edit_receiver("w1", "req-1").expect("receiver");
        // A stale id can't take the receiver either.
        assert!(state.take_edit_receiver("w1", "other-id").is_none());

        // A submit carrying the WRONG id (a stale dashboard tab) is ignored, and the
        // genuine receiver stays pending (not yet resolved).
        assert!(!state.resolve_edit("w1", "other-id", EditResult::Text("x".into())));
        assert!(matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));

        // The correct id still resolves it.
        assert!(state.resolve_edit("w1", "req-1", EditResult::Cancelled));
        assert!(matches!(rx.try_recv(), Ok(EditResult::Cancelled)));

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn second_open_supersedes_the_prior_as_cancelled() {
        let (state, dir) = test_state().await;
        state.register_edit("w1", "req-1".into());
        let mut first = state.take_edit_receiver("w1", "req-1").expect("first receiver");
        // A second open for the same session supersedes the first (one in-flight
        // per session): the prior receiver resolves Cancelled, the new one is live.
        state.register_edit("w1", "req-2".into());
        let mut second = state.take_edit_receiver("w1", "req-2").expect("second receiver");
        assert!(matches!(first.try_recv(), Ok(EditResult::Cancelled)));

        // The OLD id can no longer resolve the new edit.
        assert!(!state.resolve_edit("w1", "req-1", EditResult::Text("late".into())));
        // The new id does.
        assert!(state.resolve_edit("w1", "req-2", EditResult::Text("new".into())));
        match second.try_recv() {
            Ok(EditResult::Text(t)) => assert_eq!(t, "new"),
            other => panic!("expected Text(new), got {other:?}"),
        }

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn clear_edit_if_only_clears_the_matching_id() {
        let (state, dir) = test_state().await;
        state.register_edit("w1", "req-1".into());
        // A timeout for a stale id must NOT clear a newer edit.
        state.clear_edit_if("w1", "old-id");
        assert!(state.resolve_edit("w1", "req-1", EditResult::Cancelled));

        // Re-register, then clear with the matching id → the slot is gone.
        state.register_edit("w1", "req-2".into());
        state.clear_edit_if("w1", "req-2");
        assert!(!state.resolve_edit("w1", "req-2", EditResult::Cancelled));

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn subagents_live_from_a_tailer_append() {
        let (state, dir) = test_state().await;
        // No signal → not live (the default for every plain session).
        assert!(!state.subagents_live("s"));
        // A tailer-observed subagent transcript append marks it live, with NO hook
        // count involved — a hook-less Workflow subagent writing its transcript.
        state.mark_subagent_active("s");
        assert!(state.subagents_live("s"), "a fresh subagent append reads live");
        assert!(!state.has_open_subagents("s"), "append alone is not an open-hook count");
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn subagents_live_from_an_open_subagent_hook_survives_stop() {
        let (state, dir) = test_state().await;
        // SubagentStart → an OPEN subagent (count>0 + fresh hook) reads live.
        state.inc_subagents("s");
        assert!(state.has_open_subagents("s"));
        assert!(state.subagents_live("s"));
        // The main `Stop` no longer force-0s the count (hooks.rs) — the count and
        // its liveness survive, so a left-open workflow keeps reading working.
        // (Simulate the Stop side effects that DO run: clear_activity only.)
        state.clear_activity("s");
        assert!(state.has_open_subagents("s"), "the count survives the main Stop");
        assert!(state.subagents_live("s"));
        // Draining it (SubagentStop) drops both — a clean multi-agent finish.
        state.dec_subagents("s");
        assert!(!state.has_open_subagents("s"), "count 0 → no open subagent");
        assert!(!state.subagents_live("s"));
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn staleness_reaper_a_pinned_count_alone_is_not_live() {
        let (state, dir) = test_state().await;
        // A lost `SubagentStop` pins the count > 0…
        state.inc_subagents("s");
        // …but if the hook signal is stale (older than SUBAGENT_LIVE_WINDOW) the
        // count alone can no longer keep it live — the reaper that replaces the old
        // force-0-on-Stop fail-safe. Age the stamp past the window.
        if let Some(mut a) = state.session_activity.get_mut("s") {
            a.subagent_hook_at = Some(Instant::now() - Duration::from_secs(30));
        }
        assert!(
            !state.has_open_subagents("s"),
            "a pinned count with a stale hook is NOT an open subagent"
        );
        assert!(!state.subagents_live("s"), "so the session is not subagents_live");
        // The raw count is still there (display), but it can no longer pin status.
        assert_eq!(state.session_activity("s").map(|a| a.subagents), Some(1));
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reset_subagents_clears_liveness() {
        let (state, dir) = test_state().await;
        state.inc_subagents("s");
        state.mark_subagent_active("s");
        assert!(state.subagents_live("s"));
        // A new prompt / SessionStart resets both the count and the append clock.
        state.reset_subagents("s");
        assert!(!state.subagents_live("s"), "a fresh turn inherits no stale liveness");
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }
}
