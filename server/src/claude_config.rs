//! Claude Code `~/.claude/settings.json` hook installer (transport-aware).
//!
//! supermux drives its multi-signal status detector partly off Claude Code
//! `SettingsHook` events: on each tool call / notification / turn end, Claude runs
//! a tiny `curl` that POSTs to `/api/_internal/hook`. [`install_hooks`] writes
//! those hook entries into the user's global `~/.claude/settings.json`.
//!
//! **Three invariants — atomic + non-destructive:**
//! 1. **Idempotent.** Every supermux command carries the literal marker
//!    [`MARKER`]; re-installing replaces the marked entry in place rather than
//!    appending a duplicate.
//! 2. **Coexistence-safe.** Only entries that are ours (matcher `"*"` AND a
//!    command containing the marker) are touched — a user's own hooks and any
//!    foreign `supermux`/cmux hooks pass through unchanged.
//! 3. **Atomic.** We write a sibling temp file, then `rename(2)` over the
//!    original (atomic on POSIX same-fs; SFTP RENAME is required atomic per
//!    RFC 5; for SshFileTransport's shell-out `mv` is atomic on the same
//!    filesystem) — a crash mid-write never leaves a truncated settings file.
//!
//! **Transport-aware.** The merge + atomic-write core funnels through a
//! [`FileTransport`] so both the local `~/.claude/settings.json` AND a remote
//! host's `~/.claude/settings.json` (over the [`HostPool`]'s ControlMaster) are
//! served by the same code path. The invariants above hold for both — both
//! transports implement `rename` atomically and `write` to a temp sibling first.
//!
//! **Security.** The per-session token is delivered to the command through
//! the tmux pane env (`$SUPERMUX_HOOK_TOKEN`), never written into this world-shared
//! file. The command references `$SUPERMUX_HOOK_TOKEN` / `$SUPERMUX_SESSION` / `$SUPERMUX_URL`,
//! all resolved at fire time inside the session's own pane.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::files::transport::FileTransport;

/// Identifiability marker injected into every supermux hook command. Its
/// presence is how a re-install finds the entry it owns.
const MARKER: &str = "supermux-hook";

/// The Claude `SettingsHook` events supermux installs, paired with the `event`
/// token sent in the POST body (consumed by [`crate::sessions::status::HookEvent`]).
///
/// `UserPromptSubmit` is the turn-start signal: it fires the moment the user
/// submits a prompt — BEFORE the model's first (often silent) "thinking" and
/// before any tool call — so the turn state machine in
/// [`crate::sessions::status`] can mark the session `Active` for the whole turn,
/// not just while a tool is running (the "busy while thinking" fix).
/// `SessionStart`/`SessionEnd`/`StopFailure` extend the set
/// for the lifecycle + error-badge features: `SessionStart` clears a stale
/// stopped/error, `SessionEnd` forces `Stopped` + clears activity, `StopFailure`
/// records the agent error (`rate_limit`/`billing_error`/…).
///
/// `PostToolUseFailure` + `PermissionRequest` are the chat data plane's live
/// overlay (both verified firing on Claude Code 2.1.227 and 2.1.231):
/// * `PostToolUseFailure` — the DEDICATED tool-failure event (payload adds
///   `tool_use_id`, `error`, `is_interrupt`, `duration_ms`); it makes the
///   `error`-carrying-`PostToolUse` heuristic a fallback rather than the only
///   signal.
/// * `PermissionRequest` — fires the moment Claude DISPLAYS a permission dialog,
///   BEFORE any decision, carrying `tool_name` / `tool_input` /
///   `permission_mode`. This hook's STDOUT is how a hook decides the dialog, so
///   supermux's entry is the DECISION hook ([`decision_command`]): it prints a
///   decision only when a bearer-authenticated client answered the ask through
///   `POST /api/asks/{id}/answer`, and nothing otherwise — never a decision of
///   supermux's own. Pinned by `decision_hook_prints_nothing_without_an_answer`
///   and `decision_hook_prints_exactly_the_servers_answer`.
/// `Elicitation` + `ElicitationResult` are the MCP form family
/// (`mcp.elicitation_form`), and they are the ONLY out-of-band signal there is:
/// an MCP server that demands typed input mid-tool-call parks Claude Code on a
/// dialog that writes NOTHING to the transcript, fires no other hook, and ends
/// no turn — the session simply stops, wearing a green Idle dot.
/// * `Elicitation` — fired when the ask is raised, carrying `mcp_server_name`,
///   `message` and `requested_schema` (the JSON Schema of the form).
/// * `ElicitationResult` — fired after the human answers, carrying
///   `mcp_server_name`, `action` (accept/decline/cancel), `content`, `mode` and
///   `elicitation_id`. The one dialog family whose OUTCOME is observable.
///
/// An `Elicitation` hook's STDOUT *answers the form*
/// (`hookSpecificOutput.action` = accept/decline/cancel, plus `content`), and
/// Claude Code runs it BEFORE drawing the form. supermux's `Elicitation` entry
/// is the decision hook, which the server answers at once with "no decision"
/// unless the operator opted in to remote form answers
/// (`[asks] elicitation_hold_secs`); only an explicit API answer is ever
/// printed. `ElicitationResult` (whose stdout would REWRITE the human's
/// answer) stays observe-only, pinned by
/// `elicitation_result_hook_is_inert_emits_no_stdout`.
const EVENTS: [(&str, &str); 14] = [
    ("UserPromptSubmit", "user_prompt"),
    ("PreToolUse", "pre_tool"),
    ("PostToolUse", "post_tool"),
    ("Notification", "notification"),
    ("Stop", "stop"),
    // A Task sub-agent started/finished. Both POST on the PARENT session's token
    // (subagents share the parent session_id), so they drive the display-only
    // outstanding-subagent count — never the status turn boundary.
    ("SubagentStart", "subagent_start"),
    ("SubagentStop", "subagent_stop"),
    ("SessionStart", "session_start"),
    ("SessionEnd", "session_end"),
    ("StopFailure", "stop_failure"),
    ("PostToolUseFailure", "post_tool_failure"),
    // The decision hook (see the note above): prints only an API answer.
    ("PermissionRequest", "permission_request"),
    // The decision hook too; the server holds it only when opted in.
    ("Elicitation", "elicitation"),
    // Observe-only: stdout here would rewrite the human's own answer.
    ("ElicitationResult", "elicitation_result"),
];

/// Install (or idempotently refresh) supermux's Claude hooks for a session.
///
/// `session_name` is for diagnostics; `hook_token` is the per-session secret —
/// taken to make the caller's mint→install ordering explicit and to refuse a
/// session that would start firing unauthenticated hooks. The token is
/// deliberately NOT written into the global settings file; it travels via
/// `$SUPERMUX_HOOK_TOKEN` in the pane env.
///
/// `transport` is the [`FileTransport`] to use — `LocalFileTransport` for a
/// local session, a `SshFileTransport` (from the [`HostPool`]) for a remote
/// session. The atomic-rename + marker-based idempotent merge invariants hold
/// across both: both impls implement `rename` atomically on the same filesystem
/// (POSIX `rename(2)` / shell-out `mv -f`).
///
/// `settings_path` is an optional explicit path to the settings file. When
/// `None`, the default is `<claude_config_dir>/settings.json` for the local
/// transport (`$CLAUDE_CONFIG_DIR` env override else `~/.claude`), and the
/// relative `.claude/settings.json` (resolved against the SSH session's $HOME)
/// for a remote transport — both are equivalent to the documented "user-global
/// settings file" path on Claude Code's docs.
pub async fn install_hooks(
    session_name: &str,
    hook_token: &str,
    transport: &dyn FileTransport,
    settings_path: Option<&Path>,
) -> Result<()> {
    if hook_token.is_empty() {
        anyhow::bail!("refusing to install hooks for '{session_name}': empty hook token");
    }
    let path = resolve_settings_path(transport, settings_path);
    tracing::debug!(
        session = %session_name,
        is_local = transport.is_local(),
        path = %path.display(),
        "installing supermux Claude hooks",
    );
    install_hooks_at_path(transport, &path).await
}

/// Resolve Claude's config directory for the LOCAL host: `$CLAUDE_CONFIG_DIR`
/// (Claude Code's own override — also what tests target) else `~/.claude`.
fn claude_config_dir() -> PathBuf {
    if let Ok(d) = std::env::var("CLAUDE_CONFIG_DIR") {
        let d = d.trim();
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".claude")
}

/// Resolve the settings file path for the given transport. An explicit
/// `override_path` always wins. Otherwise:
///
/// * Local transport → `<claude_config_dir>/settings.json` (env override or
///   `~/.claude/settings.json`).
/// * Remote transport → `.claude/settings.json` — a relative path that the
///   ssh shell-out resolves against the remote login's `$HOME`. This matches
///   Claude Code's documented "user-global settings" location on the remote.
fn resolve_settings_path(transport: &dyn FileTransport, override_path: Option<&Path>) -> PathBuf {
    if let Some(p) = override_path {
        return p.to_path_buf();
    }
    if transport.is_local() {
        claude_config_dir().join("settings.json")
    } else {
        PathBuf::from(".claude/settings.json")
    }
}

/// The atomic-write + idempotent-merge core, factored out so tests + the
/// `install_agent_teams_setting` path share one code path. Reads `path`
/// through the transport, merges, writes a sibling temp, renames.
async fn install_hooks_at_path(transport: &dyn FileTransport, path: &Path) -> Result<()> {
    let lock = settings_write_lock(path);
    let _guard = lock.lock().await;
    let mut root = read_settings_or_empty(transport, path).await?;
    merge_supermux_hooks(&mut root);
    atomic_write_settings(transport, path, &root).await
}

/// The LOCAL settings file path (`$CLAUDE_CONFIG_DIR/settings.json`, else
/// `~/.claude/settings.json`). Exposed for the opt-in statusline tap
/// ([`crate::sessions::chat::statusline`]), which edits the SAME file through
/// the SAME atomic-write core rather than growing a second, subtly-different
/// settings writer.
pub(crate) fn local_settings_path() -> PathBuf {
    claude_config_dir().join("settings.json")
}

/// Atomic JSON write through `transport` — the shared temp-sibling + rename
/// core, exposed for the statusline tap's settings file and its sidecar.
pub(crate) async fn atomic_write_json(
    transport: &dyn FileTransport,
    path: &Path,
    root: &Value,
) -> Result<()> {
    atomic_write_settings(transport, path, root).await
}

/// Read + parse the settings file at `path` via the transport. Returns an
/// empty JSON object when the file does not exist or is empty. Returns Err
/// for a present-but-unparseable file (we NEVER clobber a real user's
/// settings we failed to understand) or for a top-level non-object root.
pub(crate) async fn read_settings_or_empty(
    transport: &dyn FileTransport,
    path: &Path,
) -> Result<Value> {
    // `FileTransport::exists` is DEFINITIVE: `Ok(false)` only when the
    // transport proved the file is absent. An indeterminate answer is an
    // `Err` and aborts the install — never an empty object.
    //
    // This used to be `transport.stat(path).await.is_ok()`, which conflated
    // "absent" with "could not ask" and made every stat failure a silent
    // reset of the user's settings.json: `root` became `{}`, the merge added
    // only supermux's hooks, and the atomic write renamed that over the real
    // file, destroying `statusLine`, `permissions`, `env` and the user's own
    // hooks. It was reachable in practice — the remote `stat` shells out to
    // GNU `stat -c` (see `files::transport`), which exits non-zero on a
    // BSD/macOS host, so every session start against such a host wiped the
    // remote settings; a momentarily unavailable ssh mux did the same.
    let exists = transport.exists(path).await.with_context(|| {
        format!(
            "cannot determine whether {} exists; refusing to overwrite it",
            path.display()
        )
    })?;
    let root: Value = if exists {
        let bytes = transport
            .read(path)
            .await
            .with_context(|| format!("reading {}", path.display()))?;
        let text = String::from_utf8(bytes).with_context(|| {
            format!(
                "{} is not valid UTF-8; refusing to overwrite it",
                path.display()
            )
        })?;
        if text.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(&text).with_context(|| {
                format!(
                    "{} is not valid JSON; refusing to overwrite it",
                    path.display()
                )
            })?
        }
    } else {
        json!({})
    };

    if !root.is_object() {
        anyhow::bail!(
            "{} is not a JSON object; refusing to overwrite it",
            path.display()
        );
    }
    Ok(root)
}

/// Atomic write: serialize `root`, write to a temp sibling, then rename over
/// the original — atomic on POSIX same-fs; SFTP RENAME atomic per
/// RFC 5; SshFileTransport's shell-out `mv` is atomic on the same fs.
///
/// The transport's `write` impls both create parent dirs as needed, so we
/// don't have to pre-create `~/.claude` ourselves.
async fn atomic_write_settings(
    transport: &dyn FileTransport,
    path: &Path,
    root: &Value,
) -> Result<()> {
    let tmp = sibling_tmp(path);
    let body = serde_json::to_string_pretty(root)? + "\n";
    transport
        .write(&tmp, body.as_bytes())
        .await
        .with_context(|| format!("writing {}", tmp.display()))?;
    transport
        .rename(&tmp, path)
        .await
        .with_context(|| format!("renaming {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

/// Compute the sibling temp path used by the atomic write — same directory
/// as `path` so `rename(2)` is same-filesystem (and therefore atomic). The
/// `.supermux-tmp` infix keeps the legacy prefix (a crash-recovery cleanup
/// script globbing `*.supermux-tmp*` still finds leftovers) but the name is
/// made UNIQUE per writer.
///
/// Uniqueness is not cosmetic. `install_hooks` runs on every session start,
/// from independent tasks (HTTP start, scheduler, board dispatch, teams), so
/// two installs can overlap. With one fixed temp name they wrote the SAME
/// temp file and then both renamed it: the loser's `rename` hit ENOENT (that
/// session silently got no hooks) and, worse, one writer's `O_TRUNC` on the
/// temp was visible to the other's rename, briefly publishing a partial
/// settings.json to any Claude Code booting at that instant. A unique name
/// per write makes each temp private; [`settings_write_lock`] then serialises
/// the read→merge→write→rename so neither merge is lost.
fn sibling_tmp(path: &Path) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings.json".to_string());
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    dir.join(format!(
        "{name}.supermux-tmp.{}.{n}",
        std::process::id()
    ))
}

/// Per-settings-path write lock. The merge is read→modify→write, so two
/// concurrent writers against the same file both read the pre-state and the
/// second rename discards the first one's merge (e.g. the teams task's
/// `teammateMode` + `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS` silently vanishing
/// because a scheduled session's hook install landed after it). Holding this
/// mutex across the whole sequence makes the merge atomic with respect to
/// other supermux writers in this process.
///
/// `pub(crate)` because the hook install is no longer the only writer of this
/// file: the A2 statusline tap ([`crate::sessions::chat::statusline`]) also
/// does a read→modify→write of `~/.claude/settings.json`, and `install_hooks`
/// fires on EVERY session start from independent tasks. Without a shared lock
/// an install/uninstall of the tap that overlaps a hook install loses one of
/// the two merges — either supermux's hooks or the user's own `statusLine`.
///
/// Keyed by path string so unrelated files (local vs. a remote's
/// `.claude/settings.json`) never block each other. Note the key is the path
/// only — for remote transports two different hosts share the same relative
/// path, so they serialise with each other; installs are sub-second and rare,
/// so the extra contention is not worth a host-aware key.
pub(crate) fn settings_write_lock(path: &Path) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let key = path.to_string_lossy().into_owned();
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.entry(key).or_default().clone()
}

/// Write Claude Code's `teammateMode` setting + the
/// `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1` env entry into the user's
/// `~/.claude/settings.json` so that, when the experimental Agent Teams
/// feature is enabled, a LEAD session spawns its teammates as
/// **tmux split-panes in the lead's own window** (`"tmux"`) — landing them
/// on supermux's process-pinned socket where we can address/stream them —
/// rather than the `in-process` backend (invisible: no pane to render).
/// Only meaningful alongside `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1`
/// injected into the pane env (see [`crate::sessions::lifecycle`]).
///
/// Same three invariants as [`install_hooks`]: idempotent (it just sets one
/// top-level key + one env var), coexistence-safe (every other key/hook is
/// preserved), and atomic (temp-sibling → rename). A present-but-unparseable
/// settings file is left ALONE (never clobbered).
///
/// Non-destructive on disable: passing `enabled = false` does NOT strip the key
/// (a user may have set `teammateMode` themselves, and the env-gate is the real
/// switch) — disable is a no-op here so we never trample a manual setting. The
/// authoritative OFF gate is the absent `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS`
/// env var.
pub async fn install_agent_teams_setting(
    session_name: &str,
    transport: &dyn FileTransport,
    settings_path: Option<&Path>,
) -> Result<()> {
    let path = resolve_settings_path(transport, settings_path);
    tracing::debug!(
        session = %session_name,
        is_local = transport.is_local(),
        path = %path.display(),
        "writing teammateMode=tmux + env.CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1 for agent teams"
    );
    set_top_level_string_at(transport, &path, "teammateMode", "tmux").await?;
    // Belt-and-suspenders: ALSO write the env-gate into settings.json's `env`
    // block. The doc (code.claude.com/docs/en/agent-teams) recommends the
    // settings.json `env` path as the most reliable for headless launches —
    // process env (via lifecycle::build_env) and settings.json env BOTH work,
    // but the settings.json route survives spawn paths that don't inherit the
    // process env perfectly. Without this, the team-formation tools never
    // load and the lead silently falls back to the regular Task tool.
    set_env_var_at(transport, &path, "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS", "1").await
}

/// Merge-set `env.<key> = <value>` in the settings file, creating the `env`
/// object if absent. Same atomic + idempotent discipline as
/// [`set_top_level_string_at`]: temp-sibling → rename, only writes when the
/// value differs, preserves every other key + the whole `hooks` subtree.
async fn set_env_var_at(
    transport: &dyn FileTransport,
    path: &Path,
    key: &str,
    value: &str,
) -> Result<()> {
    let lock = settings_write_lock(path);
    let _guard = lock.lock().await;
    let mut root = read_settings_or_empty(transport, path).await?;

    let env_entry = root
        .as_object_mut()
        .unwrap()
        .entry("env".to_string())
        .or_insert_with(|| json!({}));
    if !env_entry.is_object() {
        *env_entry = json!({});
    }
    let env_obj = env_entry.as_object_mut().unwrap();

    // Idempotent: only write when the value actually differs.
    if env_obj.get(key).and_then(Value::as_str) == Some(value) {
        return Ok(());
    }
    env_obj.insert(key.to_string(), json!(value));

    atomic_write_settings(transport, path, &root).await
}

/// Merge-set a single top-level STRING key in the settings file, preserving
/// every other key + the whole `hooks` subtree. Shares the atomic write
/// discipline of [`install_hooks_at_path`]. Factored out so it is
/// unit-testable against a temp dir + the local transport.
async fn set_top_level_string_at(
    transport: &dyn FileTransport,
    path: &Path,
    key: &str,
    value: &str,
) -> Result<()> {
    let lock = settings_write_lock(path);
    let _guard = lock.lock().await;
    let mut root = read_settings_or_empty(transport, path).await?;

    // Idempotent: only write when the value actually differs.
    if root.get(key).and_then(Value::as_str) == Some(value) {
        return Ok(());
    }
    root.as_object_mut()
        .unwrap()
        .insert(key.to_string(), json!(value));

    atomic_write_settings(transport, path, &root).await
}

/// Set/replace supermux's marked entry under each `hooks.<Event>` array, preserving
/// every foreign entry and any other top-level keys.
fn merge_supermux_hooks(root: &mut Value) {
    let obj = root.as_object_mut().expect("checked is_object by caller");

    // Ensure `hooks` is an object (a non-object value would be a malformed file;
    // replace only that subtree, never the whole file).
    let hooks = obj.entry("hooks").or_insert_with(|| json!({}));
    if !hooks.is_object() {
        *hooks = json!({});
    }
    let hooks = hooks.as_object_mut().unwrap();

    for (event_name, event_token) in EVENTS {
        let entry = supermux_entry(event_token);
        let arr = hooks.entry(event_name).or_insert_with(|| json!([]));
        if !arr.is_array() {
            *arr = json!([]);
        }
        let arr = arr.as_array_mut().unwrap();
        match arr.iter_mut().find(|e| is_supermux_entry(e)) {
            Some(slot) => *slot = entry,
            None => arr.push(entry),
        }
    }
}

/// One Claude hook matcher block firing supermux's command. `blocking:false` +
/// `--max-time 1` + `|| true` guarantee a down supermux-server never stalls a
/// Claude tool call.
///
/// The two DECISION events ([`DECISION_EVENTS`]) get [`decision_command`]
/// instead: a long-poll that waits for an API answer (`crate::asks`). Claude
/// Code's own `timeout` is raised above the server's longest hold so Claude
/// never kills a hook that is still legitimately waiting — a killed hook reads
/// as "the request was cancelled".
fn supermux_entry(event_token: &str) -> Value {
    if DECISION_EVENTS.contains(&event_token) {
        return json!({
            "matcher": "*",
            "hooks": [ {
                "type": "command",
                "command": decision_command(event_token),
                "timeout": DECISION_HOOK_TIMEOUT_SECS,
            } ]
        });
    }
    json!({
        "matcher": "*",
        "hooks": [ { "type": "command", "blocking": false, "command": hook_command(event_token) } ]
    })
}

/// The event tokens whose hook can carry an API answer back to Claude Code.
///
/// * `permission_request` — Claude Code (verified 2.1.293 / 2.1.300) runs
///   PermissionRequest hooks ALONGSIDE the terminal dialog: the dialog renders
///   and stays usable while the hook waits, and whichever answers first wins.
///   So a waiting hook takes nothing away from a human at the keyboard. This
///   is also the event an `AskUserQuestion` dialog raises, which is how a
///   question (multi-select included) is answered without keystrokes.
/// * `elicitation` — Claude Code runs Elicitation hooks BEFORE it draws the
///   form, so the server answers immediately ("no decision") unless the
///   operator opted in with `[asks] elicitation_hold_secs`.
///
/// `PreToolUse` is deliberately NOT one: it runs before the dialog too, so a
/// waiting PreToolUse hook would hide every question from the terminal.
const DECISION_EVENTS: [&str; 2] = ["permission_request", "elicitation"];

/// Claude Code's per-hook `timeout` for the decision hooks (seconds): above
/// the server's maximum hold ([`crate::asks::MAX_HOLD_SECS`]) plus margin.
const DECISION_HOOK_TIMEOUT_SECS: u64 = crate::asks::MAX_HOLD_SECS + 600;

/// curl's own bound on one decision long-poll: above the maximum hold, below
/// Claude's timeout.
const DECISION_CURL_MAX_TIME: u64 = crate::asks::MAX_HOLD_SECS + 300;

/// How often the PermissionRequest decision hook reconnects after the server
/// went away (a restart or deploy) before it gives up and leaves the dialog to
/// the terminal. Harmless to the human: Claude Code draws that dialog
/// alongside the running hook.
const DECISION_RETRIES: u32 = 45;

/// The Elicitation decision hook never reconnects, and gives up on a server it
/// cannot reach within this many seconds: Claude Code draws the MCP form only
/// AFTER this hook returns, so a hook still trying to reach a stopped or
/// restarting supermux would hide the form (measured: ~92 s with the
/// PermissionRequest retry budget). The old observe-only hook's bound was 1 s.
const ELICITATION_CONNECT_TIMEOUT_SECS: u32 = 1;

/// Per decision event: (reconnect budget, `--connect-timeout` clause).
fn decision_limits(event_token: &str) -> (u32, String) {
    if event_token == "elicitation" {
        (0, format!("--connect-timeout {ELICITATION_CONNECT_TIMEOUT_SECS} "))
    } else {
        (DECISION_RETRIES, String::new())
    }
}

/// The decision hook command (see [`DECISION_EVENTS`]).
///
/// Shape and why:
/// * `D=$(cat)` — buffer Claude's stdin JSON whole (no size cap: a cap would
///   cut it mid-token, and the body must be the exact payload because an
///   AskUserQuestion answer is built from it), then stream it with
///   `--data-binary @-` (no argv-length limit, no shell quoting of JSON).
/// * `[ -n "$SUPERMUX_URL" ] || exit 0` — a Claude Code started outside
///   supermux shares this settings file; there the hook is a silent no-op.
/// * stdout is ONLY what the server answered (`-o "$T"`, then `cat` on exit 0):
///   an empty body ("no decision") prints nothing, so Claude's dialog behaves
///   exactly as if the hook were not there. `-f` makes an HTTP error (a server
///   that predates this endpoint 404s it) print nothing too.
/// * curl runs in the background with a `wait` + TERM/INT/HUP trap that kills
///   it: Claude Code kills the hook when it cancels the request (interrupt, a
///   "No" at the terminal), and that must close the connection — the server
///   reads the hang-up as "this ask is gone". A foreground curl would be
///   orphaned instead (the shell defers traps until its child exits).
/// * exit 7/52/56 (could not connect / empty reply / connection reset — the
///   server restarted) → reconnect every 2s, `attempt=$n`, so the ask stays
///   answerable across a supermux restart. Anything else → give up quietly.
///   The retry budget counts only QUICK failures: an attempt that stayed
///   connected for over 30s resets it, so a proxy that drops idle
///   connections (a remote host behind a tunnel) cannot exhaust it over a
///   long hold. The Elicitation hook has NO reconnect budget and a 1 s
///   connect timeout ([`decision_limits`]): it runs before the form is drawn.
/// * `attended=` / `entry=` tell the server whether this Claude Code can show
///   a dialog at all (`$CLAUDE_CODE_SESSION_ATTENDED`, and
///   `$CLAUDE_CODE_ENTRYPOINT` normalised to `cli`/`other` as the fallback). A
///   headless `claude -p` started inside a pane inherits the `SUPERMUX_*` env
///   and reaches this endpoint too; the server answers it at once
///   (`crate::asks::hook`). Normalised by `case`, so no env value can reach the
///   URL unescaped.
/// * Always `exit 0`.
fn decision_command(event_token: &str) -> String {
    let (retries, connect) = decision_limits(event_token);
    format!(
        ": {MARKER}; D=$(cat); [ -n \"$SUPERMUX_URL\" ] || exit 0; [ -z \"$D\" ] && D='{{}}'; \
         case \"$CLAUDE_CODE_SESSION_ATTENDED\" in 1) A=1;; 0) A=0;; *) A=;; esac; \
         case \"$CLAUDE_CODE_ENTRYPOINT\" in cli) E=cli;; '') E=;; *) E=other;; esac; \
         T=$(mktemp 2>/dev/null) || exit 0; C=; \
         trap '[ -n \"$C\" ] && kill $C 2>/dev/null; rm -f \"$T\"; exit 0' TERM INT HUP; \
         n=0; while :; do t0=$(date +%s); \
         printf '%s' \"$D\" | curl -sf -o \"$T\" {connect}--max-time {DECISION_CURL_MAX_TIME} -X POST \
         -H 'Content-Type: application/json' \
         -H \"X-Supermux-Hook-Token: $SUPERMUX_HOOK_TOKEN\" \
         -H \"X-Supermux-Session: $SUPERMUX_SESSION\" \
         -H \"X-Supermux-Pane: $TMUX_PANE\" \
         --data-binary @- \"$SUPERMUX_URL/api/_internal/ask?event={event_token}&attempt=$n&attended=$A&entry=$E\" & C=$!; \
         wait $C; r=$?; C=; \
         [ $(( $(date +%s) - t0 )) -gt 30 ] && n=0; \
         case $r in 0) cat \"$T\"; break;; 7|52|56) n=$((n+1)); [ $n -gt {retries} ] && break; sleep 2;; *) break;; esac; \
         done; rm -f \"$T\"; exit 0"
    )
}

/// The shell command Claude runs for an event. The leading
/// `: supermux-hook;` is a no-op that embeds the [`MARKER`] for idempotent
/// detection without affecting execution.
///
/// **What's forwarded.** Claude delivers the event's rich JSON on the hook's
/// STDIN. We slurp a SIZE-CAPPED slice (`head -c 16384` — 16KB easily covers
/// `tool_name`/`tool_input.command`/`description`/`file_path`/`pattern`/`message`/
/// `error_type`; the only big field, Edit/Write `content`, is unneeded and may be
/// truncated) and splice it in as the `payload` of the POST body. If STDIN was
/// empty we substitute `{}` so the body stays valid JSON
/// (`{"session":…,"event":…,"payload":{}}`). A truncation cuts `$D` mid-token
/// and therefore invalidates the WHOLE body, not just the payload — the server
/// salvages `session`+`event` from the intact prefix and drops the payload
/// (`hooks::salvage_truncated_body`), and parses `payload` LENIENTLY besides
/// (every field optional; a parse failure is a no-op), so a clipped tail
/// neither loses the event nor trips a tool call.
///
/// **Robustness.** `--max-time 1` + `|| true` (and `blocking:false` upstream)
/// guarantee a down/slow supermux-server never stalls a Claude tool call.
///
/// **Outside supermux.** `[ -n "$SUPERMUX_URL" ] || exit 0`, as in the decision
/// hook: a Claude Code started outside supermux shares this settings file, and
/// there is nothing to POST to.
///
/// **Silence.** `-o /dev/null` discards the server's `{"ok":true}` response
/// body: a hook's stdout is fed back into Claude's context as a
/// `hook_success` attachment, so without it every hook fire injected a noise
/// line (measured: 832 of 3397 lines (~25%) of a live transcript).
///
/// **Attended.** The body carries `"attended"` / `"entry"` — the same
/// normalised flags the decision hook sends — so a headless `claude -p` run
/// inside a pane (which inherits the pane's hook env) can be told apart from
/// the pane's own agent: its events never open or close the pane's asks
/// (`hooks::explicitly_unattended`).
///
/// **Pane attribution.** The body also carries `"pane":"$TMUX_PANE"` — the ONE
/// field that tells the server WHICH pane of a session fired the hook. It costs
/// nothing (tmux exports it into every pane; it expands to the empty string
/// outside tmux — native sessions and any odd shell) and it is what makes a team
/// lead servable: teammate panes inherit `$SUPERMUX_SESSION` +
/// `$SUPERMUX_HOOK_TOKEN` from the tmux SESSION environment, so without it a
/// teammate's `SessionStart` is indistinguishable from the lead's and repoints
/// the lead at the teammate's transcript (measured live —
/// `~/team-gap/PHASE0-PROBE.md`). Consumed by
/// [`crate::hooks::track_conversation_pointer`]. The MARKER-based idempotency
/// replaces a marked entry IN PLACE and `install_hooks` runs per session start,
/// so this upgrade lands on the next start of any session — no migration.
///
/// **Security.** Uses `$SUPERMUX_HOOK_TOKEN` (the per-session secret, NOT
/// the dashboard `$SUPERMUX_TOKEN`) and `$SUPERMUX_URL` (so a reconfigured bind
/// doesn't break hooks). The payload is held in-memory only server-side and is
/// never persisted.
fn hook_command(event_token: &str) -> String {
    // `Content-Type: application/json` is REQUIRED: curl's `-d` defaults to
    // `application/x-www-form-urlencoded`, which axum's `Json` extractor rejects
    // with 415 — so without this header EVERY hook POST silently fails (the
    // `|| true` swallows it) and the turn state machine, the detector's
    // authoritative signal, never receives a single event. That dead-hooks state
    // is what made the heartbeat the de-facto only signal and let typing-echo
    // flip a session to busy. Sending the header makes the hooks actually land.
    //
    // `attended` / `entry` are normalised in the shell exactly like the
    // decision hook's (`1`/`0`/empty, `cli`/`other`/empty), so no raw env value
    // reaches the body, and they sit BEFORE `payload` so a truncated payload
    // never costs them (`hooks::salvage_truncated_body` keeps the envelope).
    format!(
        ": {MARKER}; D=$(head -c 16384); [ -n \"$SUPERMUX_URL\" ] || exit 0; [ -z \"$D\" ] && D='{{}}'; \
         case \"$CLAUDE_CODE_SESSION_ATTENDED\" in 1) A=1;; 0) A=0;; *) A=;; esac; \
         case \"$CLAUDE_CODE_ENTRYPOINT\" in cli) E=cli;; '') E=;; *) E=other;; esac; \
         curl -fsS -o /dev/null --max-time 1 -X POST \
         -H \"Content-Type: application/json\" \
         -H \"X-Supermux-Hook-Token: $SUPERMUX_HOOK_TOKEN\" \
         \"$SUPERMUX_URL/api/_internal/hook\" \
         -d \"{{\\\"session\\\":\\\"$SUPERMUX_SESSION\\\",\\\"event\\\":\\\"{event_token}\\\",\\\"pane\\\":\\\"$TMUX_PANE\\\",\\\"attended\\\":\\\"$A\\\",\\\"entry\\\":\\\"$E\\\",\\\"payload\\\":$D}}\" || true"
    )
}

/// Is `entry` one supermux installed? Matcher `"*"` AND a first command carrying the
/// marker — the idempotency predicate.
fn is_supermux_entry(entry: &Value) -> bool {
    let matcher_ok = entry.get("matcher").and_then(Value::as_str) == Some("*");
    let command_marked = entry
        .get("hooks")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|h| h.get("command"))
        .and_then(Value::as_str)
        .map(|c| c.contains(MARKER))
        .unwrap_or(false);
    matcher_ok && command_marked
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::transport::LocalFileTransport;

    fn temp_dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("supermux-claude-cfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn read_json(path: &Path) -> Value {
        let text = std::fs::read_to_string(path).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    /// Local-transport convenience wrapper for tests: drive
    /// [`install_hooks_at_path`] against a temp dir's settings.json with the
    /// real [`LocalFileTransport`]. Mirrors the legacy `install_hooks_at(dir)`
    /// helper so the existing golden snapshots stay byte-for-byte stable.
    async fn install_hooks_at(dir: &Path) -> Result<()> {
        let path = dir.join("settings.json");
        let t = LocalFileTransport;
        install_hooks_at_path(&t, &path).await
    }

    /// A settings.json with the shapes a real user has and that a clobber
    /// would destroy: their own Stop hook, a statusLine, permissions, env.
    const USER_SETTINGS: &str = r#"{
      "model": "opus",
      "statusLine": { "type": "command", "command": "~/bin/my-statusline" },
      "permissions": { "allow": ["Bash(git status)"] },
      "env": { "MY_VAR": "1" },
      "hooks": { "Stop": [ { "matcher": "*", "hooks": [ { "type": "command", "command": "notify-send done" } ] } ] }
    }"#;

    fn write_user_settings(dir: &Path) -> PathBuf {
        let path = dir.join("settings.json");
        std::fs::write(&path, USER_SETTINGS).unwrap();
        path
    }

    fn assert_user_keys_intact(v: &Value) {
        assert_eq!(v["model"], json!("opus"), "model must survive");
        assert_eq!(
            v["statusLine"]["command"],
            json!("~/bin/my-statusline"),
            "the user's statusLine must survive (the A2 statusline tap wraps it — losing it loses the original)"
        );
        assert_eq!(v["permissions"]["allow"][0], json!("Bash(git status)"));
        assert_eq!(v["env"]["MY_VAR"], json!("1"));
        let stop = v["hooks"]["Stop"].as_array().unwrap();
        assert!(
            stop.iter().any(|e| e["hooks"][0]["command"]
                .as_str()
                .is_some_and(|c| c.contains("notify-send"))),
            "the user's own Stop hook must survive"
        );
    }

    /// Delegates everything to the real local transport, but lets a test
    /// break `stat` and/or `exists` independently.
    struct ProbeTransport {
        inner: LocalFileTransport,
        /// `stat` always fails — models a remote whose `stat -c` is not GNU
        /// (macOS/BSD), or a blipped ssh ControlMaster.
        break_stat: bool,
        /// `exists` cannot answer — models the indeterminate case.
        break_exists: bool,
    }

    #[async_trait::async_trait]
    impl FileTransport for ProbeTransport {
        async fn read(&self, path: &Path) -> Result<Vec<u8>> {
            self.inner.read(path).await
        }
        async fn write(&self, path: &Path, content: &[u8]) -> Result<()> {
            self.inner.write(path, content).await
        }
        async fn list_dir(&self, path: &Path) -> Result<Vec<crate::files::transport::DirEntry>> {
            self.inner.list_dir(path).await
        }
        async fn stat(&self, path: &Path) -> Result<crate::files::transport::Stat> {
            if self.break_stat {
                anyhow::bail!("stat: illegal option -- c");
            }
            self.inner.stat(path).await
        }
        async fn delete(&self, path: &Path) -> Result<()> {
            self.inner.delete(path).await
        }
        async fn rename(&self, from: &Path, to: &Path) -> Result<()> {
            self.inner.rename(from, to).await
        }
        async fn mkdir(&self, path: &Path) -> Result<()> {
            self.inner.mkdir(path).await
        }
        async fn copy(&self, from: &Path, to: &Path) -> Result<()> {
            self.inner.copy(from, to).await
        }
        async fn exists(&self, path: &Path) -> Result<bool> {
            if self.break_exists {
                anyhow::bail!("ssh: connection closed");
            }
            self.inner.exists(path).await
        }
    }

    /// REGRESSION: existence must not be derived from `stat`. A remote whose
    /// `stat -c` is unsupported (BSD/macOS) used to read as "no settings file
    /// yet" — and since `write` + `rename` still worked, the merge published a
    /// document containing ONLY supermux's hooks over the user's real file, on
    /// every session start.
    #[tokio::test]
    async fn broken_stat_does_not_clobber_existing_settings() {
        let dir = temp_dir();
        let path = write_user_settings(&dir);
        let t = ProbeTransport {
            inner: LocalFileTransport,
            break_stat: true,
            break_exists: false,
        };
        install_hooks_at_path(&t, &path).await.unwrap();
        let v = read_json(&path);
        assert_user_keys_intact(&v);
        assert!(
            v["hooks"]["PreToolUse"].is_array(),
            "the install itself must still have happened"
        );
    }

    /// When the transport genuinely cannot tell whether the file exists, the
    /// install FAILS and the file is left byte-identical. "Could not ask" must
    /// never be merged as "empty".
    #[tokio::test]
    async fn indeterminate_existence_refuses_to_write() {
        let dir = temp_dir();
        let path = write_user_settings(&dir);
        let before = std::fs::read_to_string(&path).unwrap();
        let t = ProbeTransport {
            inner: LocalFileTransport,
            break_stat: false,
            break_exists: true,
        };
        let err = install_hooks_at_path(&t, &path).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("refusing to overwrite"),
            "unexpected error: {err:#}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "settings.json must be untouched when existence is unknown"
        );
    }

    /// Concurrent installs against the same settings file must not lose each
    /// other's merges, must not fight over one temp path, and must leave no
    /// temp files behind. `install_hooks` runs on every session start from
    /// independent tasks (HTTP start, scheduler, board dispatch, teams), so
    /// this overlap is routine.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_installs_do_not_lose_merges() {
        let dir = temp_dir();
        let path = write_user_settings(&dir);
        let mut tasks = Vec::new();
        for i in 0..6 {
            let p = path.clone();
            tasks.push(tokio::spawn(async move {
                let t = LocalFileTransport;
                if i % 2 == 0 {
                    install_hooks_at_path(&t, &p).await
                } else {
                    set_top_level_string_at(&t, &p, &format!("key{i}"), "v").await
                }
            }));
        }
        for t in tasks {
            t.await.unwrap().expect("every concurrent install must succeed");
        }
        let v = read_json(&path);
        assert_user_keys_intact(&v);
        assert!(v["hooks"]["PreToolUse"].is_array(), "hooks lost");
        for i in [1, 3, 5] {
            assert_eq!(
                v[format!("key{i}")],
                json!("v"),
                "concurrent writer {i}'s merge was lost"
            );
        }
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("supermux-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left behind: {leftovers:?}");
    }

    #[tokio::test]
    async fn fresh_install_writes_all_events() {
        let dir = temp_dir();
        install_hooks_at(&dir).await.unwrap();
        let v = read_json(&dir.join("settings.json"));
        let hooks = v["hooks"].as_object().unwrap();
        for (event, token) in EVENTS {
            let arr = hooks[event].as_array().unwrap();
            assert_eq!(arr.len(), 1, "{event} should have exactly one entry");
            let cmd = arr[0]["hooks"][0]["command"].as_str().unwrap();
            assert!(cmd.contains(MARKER), "{event} command missing marker");
            if DECISION_EVENTS.contains(&token) {
                // The decision hook has its own shape (pinned below).
                assert!(cmd.contains("$SUPERMUX_HOOK_TOKEN"), "{event} must use the hook token");
                assert!(!cmd.contains("$SUPERMUX_TOKEN"), "{event} must NOT leak the dashboard bearer");
                assert!(cmd.contains(&format!("event={token}")), "{event} token");
                continue;
            }
            assert!(cmd.contains("$SUPERMUX_HOOK_TOKEN"), "{event} must use the hook token");
            assert!(!cmd.contains("$SUPERMUX_TOKEN"), "{event} must NOT leak the dashboard bearer");
            assert!(cmd.contains("--max-time 1"), "{event} must bound curl");
            assert!(cmd.contains("|| true"), "{event} must never fail the tool call");
            // The response body ({"ok":true}) must be discarded: hook stdout is
            // re-injected into Claude's context as a `hook_success` attachment,
            // and without -o /dev/null it was ~25% of a live transcript.
            assert!(
                cmd.contains("-o /dev/null"),
                "{event} must discard curl stdout or the hook response pollutes Claude's context"
            );
            // Content-Type is REQUIRED — axum's Json extractor 415s a curl `-d`
            // POST (default form-urlencoded) without it, silently killing every
            // hook (the regression that left the turn state machine dead).
            assert!(
                cmd.contains("Content-Type: application/json"),
                "{event} must send Content-Type: application/json or the Json extractor 415s it"
            );
            assert!(cmd.contains(&format!("\\\"event\\\":\\\"{token}\\\"")), "{event} token");
            // Forward Claude's STDIN JSON as `payload`, size-capped,
            // defaulting to `{}` when empty so the body stays valid JSON.
            assert!(cmd.contains("head -c 16384"), "{event} must size-cap the payload");
            assert!(cmd.contains("D='{}'"), "{event} must default empty stdin to {{}}");
            assert!(cmd.contains("\\\"payload\\\":$D"), "{event} must splice the payload");
            // Attended flags, normalised in the shell and placed BEFORE the
            // payload so a truncated payload never costs them.
            assert!(
                cmd.contains("\\\"attended\\\":\\\"$A\\\",\\\"entry\\\":\\\"$E\\\",\\\"payload\\\":$D"),
                "{event} must report attended/entry ahead of the payload"
            );
            assert!(
                cmd.contains("in 1) A=1;; 0) A=0;; *) A=;; esac")
                    && cmd.contains("in cli) E=cli;; '') E=;; *) E=other;; esac"),
                "{event} must normalise the attended flags (no raw env value in the body)"
            );
            // S2 (§R2.2): the pane discriminator. `$TMUX_PANE` is exported by
            // tmux into every pane and is EMPTY outside tmux, so this is the one
            // field that separates a teammate's hook from the lead's on a team
            // host. Without it the lead's conversation pointer is repointable by
            // any teammate (measured — ~/team-gap/PHASE0-PROBE.md).
            assert!(
                cmd.contains("\\\"pane\\\":\\\"$TMUX_PANE\\\""),
                "{event} must carry the pane discriminator"
            );
            assert_eq!(arr[0]["hooks"][0]["blocking"], json!(false));
        }
    }

    #[tokio::test]
    async fn installs_the_subagent_start_hook() {
        // Required so Claude fires a live "a Task subagent began" signal — without
        // it the outstanding-subagent count can only ever decrement. Feeds the
        // display-only parallelism count; never a turn-boundary signal.
        let dir = temp_dir();
        install_hooks_at(&dir).await.unwrap();
        let v = read_json(&dir.join("settings.json"));
        let arr = v["hooks"]["SubagentStart"]
            .as_array()
            .expect("SubagentStart hook installed");
        let cmd = arr[0]["hooks"][0]["command"].as_str().unwrap();
        assert!(
            cmd.contains("\\\"event\\\":\\\"subagent_start\\\""),
            "SubagentStart must POST the subagent_start token"
        );
    }

    #[tokio::test]
    async fn installs_the_post_tool_failure_hook() {
        // Claude Code DOES have a dedicated `PostToolUseFailure` event
        // (live-verified on 2.1.227 + 2.1.231): the payload adds `tool_use_id`,
        // `error`, `is_interrupt`, `duration_ms` to the usual tool fields. Without
        // this entry a failed tool is only visible via the `error`-carrying
        // `PostToolUse` heuristic.
        let dir = temp_dir();
        install_hooks_at(&dir).await.unwrap();
        let v = read_json(&dir.join("settings.json"));
        let arr = v["hooks"]["PostToolUseFailure"]
            .as_array()
            .expect("PostToolUseFailure hook installed");
        assert_eq!(arr.len(), 1);
        let cmd = arr[0]["hooks"][0]["command"].as_str().unwrap();
        assert!(
            cmd.contains("\\\"event\\\":\\\"post_tool_failure\\\""),
            "PostToolUseFailure must POST the post_tool_failure token"
        );
    }

    #[tokio::test]
    async fn installs_the_permission_request_hook() {
        // Fires when Claude DISPLAYS a permission dialog, before any decision —
        // the live "waiting on you, for this tool" signal (payload carries
        // `tool_name`, `tool_input`, `permission_mode`).
        let dir = temp_dir();
        install_hooks_at(&dir).await.unwrap();
        let v = read_json(&dir.join("settings.json"));
        let arr = v["hooks"]["PermissionRequest"]
            .as_array()
            .expect("PermissionRequest hook installed");
        assert_eq!(arr.len(), 1);
        let cmd = arr[0]["hooks"][0]["command"].as_str().unwrap();
        assert!(
            cmd.contains("/api/_internal/ask?event=permission_request"),
            "PermissionRequest must be the decision hook"
        );
        // Claude's own timeout must outlast the longest server hold, or Claude
        // kills a hook that is still legitimately waiting.
        let timeout = arr[0]["hooks"][0]["timeout"].as_u64().unwrap();
        assert!(timeout > crate::asks::MAX_HOLD_SECS, "timeout {timeout}");
        assert!(arr[0]["hooks"][0].get("blocking").is_none());
    }

    // ── the decision hook, run for real ──────────────────────────────────────
    //
    // These RUN `decision_command` in a real shell against a throwaway HTTP
    // server, because what Claude Code evaluates is the command's stdout and
    // exit code — not this file's intentions.

    type Reply = std::sync::Arc<dyn Fn() -> (u16, String) + Send + Sync>;

    /// A one-route test server for `/api/_internal/ask`. `reply` decides the
    /// response; `dropped` flips when a request's handler future is dropped
    /// before finishing (the hook hung up).
    async fn ask_server(
        reply: Reply,
        hold: bool,
        dropped: std::sync::Arc<std::sync::atomic::AtomicBool>,
        listener: Option<tokio::net::TcpListener>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use axum::routing::post;
        struct OnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>, bool);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                if !self.1 {
                    self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
        }
        let listener = match listener {
            Some(l) => l,
            None => tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
        };
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().route(
            "/api/_internal/ask",
            post(move |body: axum::body::Bytes| {
                let reply = reply.clone();
                let dropped = dropped.clone();
                async move {
                    let mut guard = OnDrop(dropped, false);
                    assert!(!body.is_empty(), "the hook must stream Claude's payload");
                    if hold {
                        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                    }
                    guard.1 = true;
                    let (code, text) = reply();
                    (axum::http::StatusCode::from_u16(code).unwrap(), text)
                }
            }),
        );
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (url, task)
    }

    fn shells() -> Vec<&'static str> {
        // Claude Code runs hook commands through a shell; cover POSIX sh and
        // zsh (the macOS login shell) when present.
        ["sh", "/bin/zsh"]
            .into_iter()
            .filter(|s| *s == "sh" || std::path::Path::new(s).exists())
            .collect()
    }

    async fn run_hook(shell: &str, url: Option<&str>, stdin: &str) -> std::process::Output {
        use tokio::io::AsyncWriteExt;
        let mut cmd = tokio::process::Command::new(shell);
        cmd.arg("-c")
            .arg(decision_command("permission_request"))
            .env("SUPERMUX_HOOK_TOKEN", "t")
            .env("SUPERMUX_SESSION", "s")
            .env_remove("SUPERMUX_URL")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        if let Some(u) = url {
            cmd.env("SUPERMUX_URL", u);
        }
        let mut child = cmd.spawn().expect("spawn the hook");
        let mut i = child.stdin.take().unwrap();
        i.write_all(stdin.as_bytes()).await.unwrap();
        drop(i);
        tokio::time::timeout(std::time::Duration::from_secs(30), child.wait_with_output())
            .await
            .expect("hook finished")
            .unwrap()
    }

    const PAYLOAD: &str = r#"{"hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{"command":"echo 'it''s \"quoted\" $HOME `x`'"}}"#;

    /// SAFETY PIN: the decision hook prints NOTHING unless the server answered
    /// with a body — a PermissionRequest hook's stdout decides the dialog, so
    /// "no answer" must be byte-for-byte empty, with exit 0, whether the server
    /// says nothing (200, empty), predates the endpoint (404), errors (500), or
    /// the pane is not a supermux pane at all (no `$SUPERMUX_URL`).
    #[tokio::test]
    async fn decision_hook_prints_nothing_without_an_answer() {
        for shell in shells() {
            for (code, body) in [(200u16, ""), (404, "not found"), (500, "{\"ok\":false}")] {
                let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let b = body.to_string();
                let (url, task) =
                    ask_server(std::sync::Arc::new(move || (code, b.clone())), false, dropped, None).await;
                let out = run_hook(shell, Some(&url), PAYLOAD).await;
                assert!(
                    out.stdout.is_empty(),
                    "{shell}: HTTP {code} must print nothing, got {:?}",
                    String::from_utf8_lossy(&out.stdout)
                );
                assert!(out.status.success(), "{shell}: the hook must always exit 0");
                task.abort();
            }
            let out = run_hook(shell, None, PAYLOAD).await;
            assert!(out.stdout.is_empty() && out.status.success(), "{shell}: no SUPERMUX_URL → silent no-op");
        }
    }

    /// The hook prints exactly the server's answer — the decision JSON — and
    /// streams Claude's payload byte-for-byte (quotes, `$`, backticks intact).
    #[tokio::test]
    async fn decision_hook_prints_exactly_the_servers_answer() {
        let answer = r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}"#;
        for shell in shells() {
            let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let a = answer.to_string();
            let (url, task) = ask_server(std::sync::Arc::new(move || (200, a.clone())), false, dropped, None).await;
            let out = run_hook(shell, Some(&url), PAYLOAD).await;
            assert_eq!(String::from_utf8_lossy(&out.stdout), answer, "{shell}");
            assert!(out.status.success());
            task.abort();
        }
    }

    /// A supermux restart must not orphan the dialog: the hook reconnects
    /// (connection refused → retry every 2s) and still prints the answer.
    #[tokio::test]
    async fn decision_hook_reconnects_after_the_server_comes_back() {
        // Reserve a port, then free it so the first attempts are refused.
        let addr = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let url = format!("http://{addr}");
        let answer = r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"deny"}}}"#;
        let hook = tokio::spawn({
            let url = url.clone();
            async move { run_hook("sh", Some(&url), PAYLOAD).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let a = answer.to_string();
        let (_u, task) =
            ask_server(std::sync::Arc::new(move || (200, a.clone())), false, dropped, Some(listener)).await;
        let out = hook.await.unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), answer);
        task.abort();
    }

    /// When Claude Code kills the hook (it cancelled the request), the
    /// connection must close — the server reads that hang-up as "this ask is
    /// gone". A foreground curl would be orphaned and keep it open for hours.
    #[tokio::test]
    async fn killing_the_decision_hook_hangs_up_on_the_server() {
        for shell in shells() {
            let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (url, task) =
                ask_server(std::sync::Arc::new(|| (200, String::new())), true, dropped.clone(), None).await;
            let mut child = tokio::process::Command::new(shell)
                .arg("-c")
                .arg(decision_command("permission_request"))
                .env("SUPERMUX_URL", &url)
                .env("SUPERMUX_HOOK_TOKEN", "t")
                .env("SUPERMUX_SESSION", "s")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            {
                use tokio::io::AsyncWriteExt;
                let mut i = child.stdin.take().unwrap();
                i.write_all(PAYLOAD.as_bytes()).await.unwrap();
            }
            // Let the request reach the server and park.
            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            assert!(!dropped.load(std::sync::atomic::Ordering::SeqCst));
            let pid = child.id().unwrap().to_string();
            // SIGTERM to the shell only — exactly what a Node `child.kill()` does.
            std::process::Command::new("kill").args(["-TERM", &pid]).status().unwrap();
            let out = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait_with_output())
                .await
                .expect("the hook exits promptly on SIGTERM")
                .unwrap();
            assert!(out.stdout.is_empty(), "{shell}: a killed hook prints nothing");
            let mut closed = false;
            for _ in 0..50 {
                if dropped.load(std::sync::atomic::Ordering::SeqCst) {
                    closed = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            assert!(closed, "{shell}: killing the hook must close its connection to the server");
            task.abort();
        }
    }

    /// Run `decision_command(event)` in `sh` with an explicit Claude Code env
    /// (the test process may itself run inside Claude Code, whose
    /// `CLAUDE_CODE_*` vars would otherwise leak in).
    async fn run_decision(
        event: &str,
        url: &str,
        claude_env: &[(&str, &str)],
    ) -> (std::process::Output, std::time::Duration) {
        use tokio::io::AsyncWriteExt;
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(decision_command(event))
            .env("SUPERMUX_URL", url)
            .env("SUPERMUX_HOOK_TOKEN", "t")
            .env("SUPERMUX_SESSION", "s")
            .env_remove("CLAUDE_CODE_SESSION_ATTENDED")
            .env_remove("CLAUDE_CODE_ENTRYPOINT")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        for (k, v) in claude_env {
            cmd.env(k, v);
        }
        let t0 = std::time::Instant::now();
        let mut child = cmd.spawn().expect("spawn the hook");
        let mut i = child.stdin.take().unwrap();
        i.write_all(PAYLOAD.as_bytes()).await.unwrap();
        drop(i);
        let out = tokio::time::timeout(std::time::Duration::from_secs(120), child.wait_with_output())
            .await
            .expect("hook finished")
            .unwrap();
        (out, t0.elapsed())
    }

    /// The hook tells the server whether its Claude Code can show a dialog:
    /// `attended` from `$CLAUDE_CODE_SESSION_ATTENDED`, `entry` from
    /// `$CLAUDE_CODE_ENTRYPOINT` (normalised; no raw env value reaches the URL).
    #[tokio::test]
    async fn decision_hook_reports_whether_the_session_is_attended() {
        use axum::routing::post;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let app = axum::Router::new().route(
            "/api/_internal/ask",
            post({
                let seen = seen.clone();
                move |uri: axum::http::Uri| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push(uri.query().unwrap_or_default().to_string());
                        ""
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let cases: [(&[(&str, &str)], &str); 4] = [
            // Interactive Claude Code 2.1.300.
            (
                &[("CLAUDE_CODE_SESSION_ATTENDED", "1"), ("CLAUDE_CODE_ENTRYPOINT", "cli")],
                "attended=1&entry=cli",
            ),
            // `claude -p` (also when started from inside an interactive one).
            (
                &[("CLAUDE_CODE_SESSION_ATTENDED", "0"), ("CLAUDE_CODE_ENTRYPOINT", "sdk-cli")],
                "attended=0&entry=other",
            ),
            // A Claude Code that exports neither.
            (&[], "attended=&entry="),
            // Junk never reaches the URL verbatim.
            (
                &[("CLAUDE_CODE_SESSION_ATTENDED", "1&x=y"), ("CLAUDE_CODE_ENTRYPOINT", "a b#c")],
                "attended=&entry=other",
            ),
        ];
        for (env, want) in cases {
            let (out, _) = run_decision("permission_request", &url, env).await;
            assert!(out.status.success() && out.stdout.is_empty());
            let q = seen.lock().unwrap().pop().expect("the hook reached the server");
            assert!(q.ends_with(want), "{env:?}: query {q:?} should end with {want:?}");
            assert!(q.starts_with("event=permission_request&attempt=0&"), "{q}");
        }
        task.abort();
    }

    /// Claude Code draws an MCP form only after the Elicitation hook returns,
    /// so a supermux that is down must not hide the form: that hook gives up at
    /// once (no reconnect loop), like the old observe hook's 1 s bound. The
    /// PermissionRequest hook keeps its reconnect loop (its dialog is drawn
    /// alongside), pinned by `decision_hook_reconnects_after_the_server_comes_back`.
    #[tokio::test]
    async fn the_elicitation_hook_never_waits_for_a_server_that_is_down() {
        let addr = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let (out, took) = run_decision(
            "elicitation",
            &format!("http://{addr}"),
            &[("CLAUDE_CODE_SESSION_ATTENDED", "1")],
        )
        .await;
        assert!(out.status.success() && out.stdout.is_empty());
        assert!(took < std::time::Duration::from_secs(3), "took {took:?}");
        // An unroutable address (no RST): bounded by the connect timeout.
        let (out, took) = run_decision(
            "elicitation",
            "http://10.255.255.1:9",
            &[("CLAUDE_CODE_SESSION_ATTENDED", "1")],
        )
        .await;
        assert!(out.status.success() && out.stdout.is_empty());
        assert!(took < std::time::Duration::from_secs(4), "took {took:?}");
        assert!(decision_command("elicitation").contains("--connect-timeout 1 "));
        assert!(!decision_command("permission_request").contains("--connect-timeout"));
    }

    #[tokio::test]
    async fn installs_the_elicitation_pair() {
        // The MCP form family: `Elicitation` when a third-party server demands
        // typed input mid-tool-call, `ElicitationResult` when the human answers.
        // Without them an MCP-using session parks on a dialog that no other
        // plane can see (`mcp.elicitation_form`).
        let dir = temp_dir();
        install_hooks_at(&dir).await.unwrap();
        let v = read_json(&dir.join("settings.json"));
        for (event, token) in [
            ("Elicitation", "elicitation"),
            ("ElicitationResult", "elicitation_result"),
        ] {
            let arr = v["hooks"][event]
                .as_array()
                .unwrap_or_else(|| panic!("{event} hook installed"));
            assert_eq!(arr.len(), 1);
            let cmd = arr[0]["hooks"][0]["command"].as_str().unwrap();
            assert!(
                cmd.contains(&format!("\\\"event\\\":\\\"{token}\\\""))
                    || cmd.contains(&format!("/api/_internal/ask?event={token}&")),
                "{event} must POST the {token} token"
            );
        }
        // Elicitation is the decision hook; ElicitationResult stays observe-only.
        let e = v["hooks"]["Elicitation"][0]["hooks"][0]["command"].as_str().unwrap();
        assert!(e.contains("/api/_internal/ask?event=elicitation&"));
        let r = v["hooks"]["ElicitationResult"][0]["hooks"][0]["command"].as_str().unwrap();
        assert!(r.contains("-o /dev/null"));
    }

    /// SAFETY PIN for `ElicitationResult`: its stdout can REWRITE the human's
    /// answer to an MCP server on its way out, so supermux's entry must stay
    /// observe-only. This RUNS the real command in `sh` (pointed at a dead port
    /// so curl fails fast) and asserts not one byte reaches stdout, with exit 0.
    #[tokio::test]
    async fn elicitation_result_hook_is_inert_emits_no_stdout() {
        let cmd = hook_command("elicitation_result");
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&cmd)
            .env("SUPERMUX_URL", "http://127.0.0.1:1")
            .env("SUPERMUX_HOOK_TOKEN", "t")
            .env("SUPERMUX_SESSION", "s")
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run the hook command");
        assert!(
            out.stdout.is_empty(),
            "an elicitation_result hook that prints to stdout rewrites the human's \
             answer; got {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(out.status.success(), "the hook must always exit 0");
    }

    /// The observe hook reports whether its Claude Code is attended, normalised
    /// in the shell: RUNS the real command against a capturing server and
    /// parses the body it sent. A raw `$CLAUDE_CODE_ENTRYPOINT` (here one that
    /// would break the JSON) never reaches the body.
    #[tokio::test]
    async fn observe_hook_reports_whether_the_session_is_attended() {
        use axum::routing::post;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let app = axum::Router::new().route(
            "/api/_internal/hook",
            post({
                let seen = seen.clone();
                move |body: axum::body::Bytes| {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push(serde_json::from_slice(&body).expect("valid JSON body"));
                        "{\"ok\":true}"
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cases: [(&[(&str, &str)], &str, &str); 4] = [
            (&[("CLAUDE_CODE_SESSION_ATTENDED", "1"), ("CLAUDE_CODE_ENTRYPOINT", "cli")], "1", "cli"),
            (&[("CLAUDE_CODE_SESSION_ATTENDED", "0"), ("CLAUDE_CODE_ENTRYPOINT", "sdk-cli")], "0", "other"),
            (&[("CLAUDE_CODE_ENTRYPOINT", "x\"},\"evil\":{\"")], "", "other"),
            (&[], "", ""),
        ];
        for (env, attended, entry) in cases {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c")
                .arg(hook_command("stop"))
                .env("SUPERMUX_URL", &url)
                .env("SUPERMUX_HOOK_TOKEN", "t")
                .env("SUPERMUX_SESSION", "s")
                .env_remove("CLAUDE_CODE_SESSION_ATTENDED")
                .env_remove("CLAUDE_CODE_ENTRYPOINT")
                .env_remove("TMUX_PANE")
                .stdin(std::process::Stdio::piped());
            for (k, v) in env {
                cmd.env(k, v);
            }
            let mut child = cmd.spawn().expect("spawn the hook");
            {
                use tokio::io::AsyncWriteExt;
                let mut i = child.stdin.take().unwrap();
                i.write_all(b"{\"hook_event_name\":\"Stop\"}").await.unwrap();
            }
            assert!(child.wait().await.unwrap().success(), "the hook must always exit 0");
            let body = seen.lock().unwrap().pop().expect("the hook posted");
            assert_eq!(body["attended"], json!(attended), "{env:?}");
            assert_eq!(body["entry"], json!(entry), "{env:?}");
            assert_eq!(body["event"], json!("stop"));
            assert_eq!(body["payload"]["hook_event_name"], json!("Stop"));
            assert!(body.get("evil").is_none(), "a raw env value leaked into the body");
        }
        server.abort();
    }

    #[tokio::test]
    async fn upgrade_adds_a_newly_added_event_without_duplicating_or_clobbering() {
        // THE upgrade path: a user already running supermux has a settings.json
        // with the OLD hook set (no SubagentStart / PostToolUseFailure /
        // PermissionRequest). Upgrading the binary + starting any session re-runs
        // install_hooks, which must ADD each new event to the existing config —
        // without duplicating the events already there and without touching the
        // user's own foreign hooks/keys.
        const ADDED_LATER: [(&str, &str); 5] = [
            ("SubagentStart", "subagent_start"),
            ("PostToolUseFailure", "post_tool_failure"),
            ("PermissionRequest", "permission_request"),
            ("Elicitation", "elicitation"),
            ("ElicitationResult", "elicitation_result"),
        ];
        let dir = temp_dir();
        let path = dir.join("settings.json");

        // 1. Simulate a PRE-UPGRADE install: write the current set, then strip the
        //    later-added events so the file looks like an older supermux version.
        install_hooks_at(&dir).await.unwrap();
        let mut old = read_json(&path);
        for (event, _) in ADDED_LATER {
            old["hooks"].as_object_mut().unwrap().remove(event);
        }
        // 2. Add a foreign top-level key + a foreign Stop hook the user owns.
        old.as_object_mut().unwrap().insert("theirSetting".into(), json!("keep-me"));
        old["hooks"]["Stop"].as_array_mut().unwrap().push(json!({
            "matcher": "*",
            "hooks": [ { "type": "command", "command": "echo their-own-stop-hook" } ]
        }));
        std::fs::write(&path, serde_json::to_string_pretty(&old).unwrap()).unwrap();
        for (event, _) in ADDED_LATER {
            assert!(old["hooks"].get(event).is_none(), "precondition: no {event}");
        }

        // 3. The UPGRADE: a session start re-installs hooks.
        install_hooks_at(&dir).await.unwrap();
        let v = read_json(&path);

        // Each later-added event is now present, exactly once, with its token.
        for (event, token) in ADDED_LATER {
            let arr = v["hooks"][event]
                .as_array()
                .unwrap_or_else(|| panic!("{event} added on upgrade"));
            assert_eq!(arr.len(), 1, "exactly one {event} entry");
            assert!(arr[0]["hooks"][0]["command"].as_str().unwrap().contains(token));
        }

        // No supermux event got duplicated (each has exactly ONE marked entry).
        for (event, _) in EVENTS {
            let arr = v["hooks"][event].as_array().unwrap();
            let marked = arr.iter().filter(|e| is_supermux_entry(e)).count();
            assert_eq!(marked, 1, "{event}: exactly one supermux entry after upgrade");
        }

        // The user's foreign key + foreign Stop hook survived untouched.
        assert_eq!(v["theirSetting"], json!("keep-me"), "foreign top-level key preserved");
        let stop = v["hooks"]["Stop"].as_array().unwrap();
        assert!(
            stop.iter().any(|e| e["hooks"][0]["command"] == json!("echo their-own-stop-hook")),
            "user's own Stop hook preserved alongside supermux's"
        );
    }

    #[tokio::test]
    async fn reinstall_is_idempotent() {
        let dir = temp_dir();
        install_hooks_at(&dir).await.unwrap();
        install_hooks_at(&dir).await.unwrap();
        install_hooks_at(&dir).await.unwrap();
        let v = read_json(&dir.join("settings.json"));
        for (event, _) in EVENTS {
            let arr = v["hooks"][event].as_array().unwrap();
            assert_eq!(arr.len(), 1, "{event}: re-install must not duplicate");
        }
    }

    #[tokio::test]
    async fn preserves_foreign_hooks_and_keys() {
        let dir = temp_dir();
        // A user's own settings: an unrelated top-level key, a foreign Stop hook,
        // and a foreign PreToolUse matcher supermux must not disturb.
        let seed = json!({
            "model": "opus",
            "hooks": {
                "Stop": [ { "matcher": "Bash", "hooks": [ { "type":"command", "command":"echo mine" } ] } ],
                "PreToolUse": [ { "matcher": "*", "hooks": [ { "type":"command", "command":"echo user-pretool" } ] } ]
            }
        });
        std::fs::write(
            dir.join("settings.json"),
            serde_json::to_string_pretty(&seed).unwrap(),
        )
        .unwrap();

        install_hooks_at(&dir).await.unwrap();
        let v = read_json(&dir.join("settings.json"));

        // Unrelated key survives.
        assert_eq!(v["model"], json!("opus"));
        // Foreign Stop hook survives; supermux's marked Stop entry is appended.
        let stop = v["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2, "foreign Stop hook kept + supermux added");
        assert!(stop.iter().any(|e| e["hooks"][0]["command"] == json!("echo mine")));
        assert_eq!(stop.iter().filter(|e| is_supermux_entry(e)).count(), 1);
        // The user's `*`-matcher PreToolUse (no marker) is foreign → kept; supermux's
        // own `*`-matcher entry is added alongside it.
        let pre = v["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2, "foreign user *-hook kept + supermux added");
        assert!(pre.iter().any(|e| e["hooks"][0]["command"] == json!("echo user-pretool")));
        assert_eq!(pre.iter().filter(|e| is_supermux_entry(e)).count(), 1);
    }

    #[tokio::test]
    async fn teammate_mode_sets_top_level_key_and_preserves_hooks() {
        let dir = temp_dir();
        // Seed an existing settings file with hooks + a user key.
        install_hooks_at(&dir).await.unwrap();
        let before = read_json(&dir.join("settings.json"));
        let stop_len = before["hooks"]["Stop"].as_array().unwrap().len();

        let t = LocalFileTransport;
        set_top_level_string_at(&t, &dir.join("settings.json"), "teammateMode", "tmux")
            .await
            .unwrap();
        let v = read_json(&dir.join("settings.json"));
        assert_eq!(v["teammateMode"], json!("tmux"));
        // The hooks subtree is untouched.
        assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), stop_len);
    }

    #[tokio::test]
    async fn teammate_mode_is_idempotent() {
        let dir = temp_dir();
        let t = LocalFileTransport;
        set_top_level_string_at(&t, &dir.join("settings.json"), "teammateMode", "tmux")
            .await
            .unwrap();
        set_top_level_string_at(&t, &dir.join("settings.json"), "teammateMode", "tmux")
            .await
            .unwrap();
        let v = read_json(&dir.join("settings.json"));
        assert_eq!(v["teammateMode"], json!("tmux"));
    }

    #[tokio::test]
    async fn teammate_mode_refuses_unparseable_settings() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        std::fs::write(&path, "not { json").unwrap();
        let t = LocalFileTransport;
        assert!(set_top_level_string_at(&t, &path, "teammateMode", "tmux")
            .await
            .is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not { json");
    }

    #[tokio::test]
    async fn refuses_to_clobber_unparseable_settings() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        std::fs::write(&path, "this is not { valid json").unwrap();
        let err = install_hooks_at(&dir).await;
        assert!(err.is_err(), "must refuse to overwrite an unparseable file");
        // The original bytes are untouched.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "this is not { valid json"
        );
    }
}
