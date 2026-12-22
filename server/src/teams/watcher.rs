//! Agent-Teams watcher loop: keeps the live [`Team`] snapshot fresh
//! and broadcasts it over the existing SSE channel.
//!
//! **Why both a watcher AND a slow safety poll.** FSEvents can be
//! missed (debounced, dropped under churn) and the experimental Claude schema
//! WILL drift; a slow unconditional re-scan guarantees the snapshot self-heals.
//! When the `notify` crate is available we wake on `~/.claude/teams` changes for
//! sub-second freshness; the periodic tick runs regardless.
//!
//! **`%id` validation EVERY tick.** tmux pane ids are a server-global
//! reused counter, so config.json's `tmuxPaneId` is re-read and re-validated
//! against the lead window's live panes on every tick — never cached across
//! ticks. A `%id` absent from the live set is dropped immediately. We also use
//! the live-pane scan to MAP a team to the supermux session hosting its lead:
//! whichever `supermux-<name>` window contains the team's member panes.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;

use crate::db;
use crate::sessions::status::Status;
use crate::sessions::tmux::Tmux;
use crate::state::{AppState, SseEvent};

use super::model::{MemberStatus, Team};
use super::scan;

/// Slow safety re-scan cadence. Tolerates missed FSEvents + schema drift; cheap
/// (a directory walk + a few `tmux list-panes`), so 3s is comfortable.
const POLL_INTERVAL: Duration = Duration::from_secs(3);

/// Debounce window after an FS event before re-scanning, so a burst of writes
/// (config + N task files + inboxes during a team spin-up) collapses to one scan.
const FS_DEBOUNCE: Duration = Duration::from_millis(400);

/// How many CONSECUTIVE ticks a previously-detected team must be absent before
/// supermux deregisters its board. FSEvents can be dropped and a
/// half-written `config.json` can momentarily fail to parse — a team that
/// flickers absent for a tick or two is almost certainly a transient glitch, not
/// an ended team. Only after `DEREGISTER_AFTER_ABSENT_TICKS` straight misses (≈
/// `POLL_INTERVAL` × this) do we tear the board down (a CASCADE delete of its
/// cards), so the policy is conservative against a missed event.
const DEREGISTER_AFTER_ABSENT_TICKS: u32 = 3;

/// Spawn the teams watcher (fire-and-forget). Idempotent to call once at boot.
/// Does NOT gate on the `experimental.agent_teams` setting: the on-disk files
/// exist (and should be surfaced) whenever Claude wrote them; the setting only
/// controls whether supermux ENABLES the feature for new sessions. When
/// no team files exist, each tick is a cheap empty scan and broadcasts nothing.
pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        // Best-effort FS watcher; the poll loop runs regardless of whether it
        // arms successfully (e.g. the teams dir doesn't exist yet).
        let fs_wake = Arc::new(Notify::new());
        let _watcher = arm_fs_watcher(fs_wake.clone());

        let mut last_payload: Option<serde_json::Value> = None;
        // The last SUCCESSFULLY-READ opted-in host set. Carried across ticks so a
        // transient `db::sessions::list()` failure STOPS UPDATING the teams
        // surface (reuses this) instead of CLEARING it to empty — the change-only
        // broadcast at the bottom of the loop would otherwise latch that empty
        // payload until the next diff (ec1ce9e fail-closed regression, FIX 1).
        let mut prev_opted: HashSet<String> = HashSet::new();
        // Deregister safety: per team, how many CONSECUTIVE ticks it has been
        // absent from the detected set. Reset to 0 the instant a team reappears;
        // a team is only torn down after DEREGISTER_AFTER_ABSENT_TICKS straight
        // misses (guards against a transient FS glitch / missed FSEvents).
        let mut absent_ticks: HashMap<String, u32> = HashMap::new();
        // The same counter for session BACKLINKS. Kept apart from `absent_ticks`
        // on purpose: that one is keyed by teams that own a BOARD, and a team
        // can be backlinked without ever having had one.
        let mut absent_backlinks: HashMap<String, u32> = HashMap::new();
        let mut tick = tokio::time::interval(POLL_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            // Wake on the slow poll, an FS event (debounced), OR an explicit
            // wake from lifecycle::archive/unarchive (a lead's archived flag
            // flipping is invisible to the FS watch, so without this wake the
            // overview would lag up to 30s before the team disappears).
            tokio::select! {
                _ = tick.tick() => {}
                _ = fs_wake.notified() => {
                    tokio::time::sleep(FS_DEBOUNCE).await;
                }
                _ = state.teams_wake.notified() => {}
            }

            // Boards + deregistration key off the RAW on-disk set (`all_teams`),
            // NOT the display-filtered view built below. A team merely hidden from
            // the sidebar (rosterless after a dismiss, or a dedup loser) still
            // exists on disk; treating it as deregistered would prune its board +
            // dismissals and resurrect the dismissed member next tick. Display
            // filtering is a sidebar-only concern.
            let all_teams = scan_and_enrich_raw(&state).await;

            // Reconcile boards + deregistration FIRST — both only BORROW the raw
            // set — so the display pipeline below can then CONSUME `all_teams` by
            // value (no per-tick clone of the whole Vec<Team> just to filter it).
            // Wire the detected teams onto their OWN boards: register each team's
            // board idempotently + mirror its on-disk tasks as cards, then
            // (conservatively) deregister boards whose team has ended. Runs every
            // tick regardless of the SSE change-detection below (a team's task
            // files can change without the `teams` DTO diffing — e.g. a task
            // description edit doesn't alter member status — so the board must
            // reconcile independently). Defensive: each team's reconcile swallows
            // its own errors; one bad team never blocks the rest or the broadcast.
            // Opt-in gate (fix): an implicit subagent "team" — a normal session
            // whose Task subagents Claude Code recorded as tmux-pane members —
            // has a host that never tagged itself `team`. Keep only teams whose
            // resolved host explicitly opted in, so board registration +
            // deregistration AND the sidebar all skip implicit ones; an
            // already-created implicit board is then torn down ONCE by
            // `reconcile_deregistrations` (it goes absent from the filtered set).
            // The backlink reaper below is deliberately left on the RAW set: the
            // raw scan's `persist_team_name` still maintains an implicit team's
            // backlink each tick, so reaping against the filtered set would thrash
            // it (clear → rewrite → clear …). See [`retain_opted_in_team_hosts`].
            let teams = retain_opted_in_team_hosts(&state, &all_teams, &mut prev_opted).await;

            let mut board_changed = false;
            for team in &teams {
                board_changed |= super::board_sync::reconcile_team(&state, team).await;
            }
            board_changed |=
                reconcile_deregistrations(&state, &teams, &mut absent_ticks).await;
            // …and the same conservatism for the `team_name` BACKLINK, which
            // outlives the team dir that justified it. Keyed off the RAW set to
            // stay in lockstep with the raw scan's backlink WRITER
            // (`persist_team_name`), never the opt-in-filtered view.
            reap_orphan_backlinks(&state, &all_teams, &mut absent_backlinks).await;
            if board_changed {
                crate::board::emit_board(&state).await;
            }

            // Build the display-filtered sidebar view by CONSUMING the opted-in
            // set now that reconciliation is done: hide rosterless teams, then
            // collapse duplicate host mappings (see [`scan_and_enrich`]).
            let display = dedup_by_host(drop_rosterless(teams));
            let payload = serde_json::to_value(&display).unwrap_or(serde_json::Value::Null);

            // Change-only broadcast (keep it cheap). The
            // first non-empty scan always publishes; thereafter only on a diff.
            if last_payload.as_ref() != Some(&payload) {
                let _ = state.sse_tx.send(SseEvent {
                    event: "teams".to_string(),
                    company_id: None,
                    payload: payload.clone(),
                });
                last_payload = Some(payload);
            }
        }
    });
}

/// Scan the on-disk team files, then enrich each team with live tmux truth:
/// validate every member `%id` against the lead window's live panes and map the
/// team to the supermux session hosting its lead.
///
/// This is the RAW set: every team that exists on disk this tick, enriched but
/// NOT display-filtered. Board reconciliation and deregistration key off THIS
/// (on-disk truth), so a team that is merely hidden from the sidebar
/// (rosterless after a dismiss, or a dedup loser) is never mistaken for a deleted
/// team and never has its board or dismissals pruned. Use [`scan_and_enrich`] for
/// the sidebar / `GET /api/teams` view.
pub async fn scan_and_enrich_raw(state: &AppState) -> Vec<Team> {
    let mut teams = scan::scan_teams(&scan::claude_config_dir());
    if teams.is_empty() {
        return teams;
    }

    // Build `supermux-<name> → live pane ids` ONCE per tick for the live claude
    // sessions, so a team's panes can be located + validated against the right
    // window. We never cache this across ticks (the whole point of pane-id reuse).
    let pane_map = live_pane_map(state).await;

    for team in &mut teams {
        // Map team → supermux session via a multi-key resolver that tolerates
        // the (common) state where no teammate has a tmuxPaneId yet: lead just
        // booted but hasn't invoked Spawn, in-process teammates, half-written
        // config.json mid-write, transient pane churn between watcher ticks.
        // Pane-id intersection (the docstring's original promise) is
        // kept as the strongest signal AND the final fallback.
        let host = resolve_host_session(state, team, &pane_map).await;

        let live_ids: &[String] = host
            .as_deref()
            .and_then(|h| pane_map.get(h))
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        // Re-validate every `%id` against the host's live panes THIS tick.
        scan::validate_pane_ids(team, live_ids);
        scan::map_lead_session(team, |_| host.clone());

        // ROSTERLESS = the team's only record is the lead's OWN row, which
        // `scan` strips (the phantom "team-lead" chip). Claude Code writes such
        // a `~/.claude/teams/session-<id>/` for EVERY session once agent teams
        // are enabled, so this is the shape of an ordinary solo session, not of
        // a multiplexed lead window. Read BEFORE the dismissed filter below: a
        // real team whose members the user merely hid is still a real team.
        let rosterless = team.members.is_empty();

        // Drop any member the user has dismissed (supermux-side hide). Loaded
        // ONCE per team per tick (small table). Unconditional, regardless of
        // live/offline, so a live-case removal (kill pane THEN dismiss) sticks
        // across the tick before the killed pane fully leaves the live set.
        // See [`crate::db::teams_dismissed`] for the no-auto-rearm limitation.
        match db::teams_dismissed::list_for_team(&state.pool, &team.team_name).await {
            Ok(dismissed) => retain_undismissed(team, &dismissed),
            Err(e) => {
                tracing::debug!(
                    error = %e,
                    team = %team.team_name,
                    "teams watcher: dismissed-set load failed; showing all members this tick",
                );
            }
        }

        // Auto-reconcile the roster of a STOPPED host: hide every teammate that
        // no longer has a live pane. Claude Code tears its own roster down one
        // member at a time on a graceful team shutdown, but `lifecycle::stop`
        // hard-kills the lead after a short grace window, so that cleanup dies
        // mid-flight and the orphaned `members[]` entries stay in Claude's
        // `config.json` forever — rendering as dead "offline" cards under a
        // session that is not even running (measured: 20 ghost cards under one
        // stopped session) until the user trashes each one by hand.
        //
        // A pure DISPLAY filter, deliberately NOT a `teams_dismissed` write:
        // nothing is persisted, so there is no stale row to un-arm later. A
        // mis-attributed host self-heals the instant its status stops reading
        // `stopped`, and restarting the lead brings the whole crew back with
        // zero DB surgery. `tmux_pane_id` is already re-validated against the
        // host's LIVE panes this tick (`validate_pane_ids` above), so `Some(_)`
        // means the pane genuinely exists right now — an in-flight teammate is
        // never hidden.
        //
        // Runs AFTER `rosterless` is read, so the backlink writer below keeps
        // keying off Claude's on-disk truth (a real team whose crew this filter
        // emptied must not lose its `team_name` backlink, or `archive` would
        // stop parking its dir). Board sync reads `members` only for a card's
        // colour tag — the same exposure the dismissed filter already has.
        if let Some(host_name) = host.as_deref() {
            if should_reconcile_host(state, team, host_name).await {
                retain_live_paned(team);
            }
        }

        // Persist the team_name backlink on the host session so
        // `lifecycle::archive` knows which `~/.claude/teams/<name>/` dir to
        // park in `.archived/` when the user archives the session. Only fires
        // when host resolved AND the value would change (cheap dedupe avoids
        // an UPDATE-per-tick on a steady-state team). Then CLEAR the backlink
        // off any OTHER session that still points at this team — otherwise a
        // host move leaves a stale backlink whose later archive would park the
        // LIVE team's config (see `clear_stale_team_backlinks`).
        //
        // A ROSTERLESS team is never backlinked, and an existing backlink to
        // one is REMOVED. It is hidden from the sidebar anyway (`drop_rosterless`),
        // but the row it wrote is not cosmetic: `team_name` is the column every
        // team-shaped decision keys off (it used to make `chat_eligible` 404 the
        // chat plane for an ordinary Claude session — measured: 17 of 38 live
        // sessions on this host; that refusal is gone since S1, but the column
        // now gates the pane-attributed pointer guard
        // (`hooks::track_conversation_pointer`), so a phantom backlink would put
        // an ordinary session on the team path for nothing).
        // What is lost by not writing it: `lifecycle::archive` no longer parks
        // that team dir under `.archived/` — a dir holding nothing but the
        // lead's own record, invisible in the UI either way.
        if let Some(host_name) = host.as_deref() {
            if rosterless {
                clear_rosterless_backlink(state, host_name, &team.team_name).await;
            } else {
                persist_team_name(state, host_name, &team.team_name).await;
                clear_stale_team_backlinks(state, host_name, &team.team_name).await;
            }
        }
    }

    teams
}

/// The display-filtered team view for the sidebar + `GET /api/teams`. Applies two
/// pure filters over the raw enriched set (order matters): (1) hide lead-only
/// teams whose roster is empty after the lead-filter + dismiss-filter — a solo
/// session is not a team and already renders as a plain tile; THEN (2) collapse
/// duplicate host mappings so at most one team card points at any given supermux
/// session (orphaned `session-<uuid>` dirs from restarts all cwd-match the one
/// live session — without this they triple the card). Empty-roster drop runs
/// FIRST so those orphans are gone before dedup even looks at hosts.
///
/// These filters affect ONLY what renders. Board + deregistration lifecycle key
/// off [`scan_and_enrich_raw`] (on-disk truth), never this filtered set.
pub async fn scan_and_enrich(state: &AppState) -> Vec<Team> {
    let raw = scan_and_enrich_raw(state).await;
    // One-shot request path (no cross-tick state): a fresh empty carry set means a
    // DB error yields an empty view for THIS response only — there is no SSE latch
    // to clear here (that is the watcher loop's concern, where the carry lives).
    let opted = retain_opted_in_team_hosts(state, &raw, &mut HashSet::new()).await;
    dedup_by_host(drop_rosterless(opted))
}

/// Keep only teams whose resolved host session explicitly OPTED IN to being a
/// team — the display/lifecycle gate that stops a normal subagent-spawning
/// session from being surfaced (and relabelled) as a team.
///
/// With the experimental Agent Teams feature enabled globally, Claude Code
/// records every session's Task subagents as tmux-pane "members" in
/// `~/.claude/teams/session-<id>/config.json`. That populates the roster of an
/// ordinary solo session, so `drop_rosterless` (the only other guard) lets it
/// through and it surfaces as a team card relabelled with the Claude auto-name
/// `session-<id8>` instead of the session's own name. The reliable,
/// already-persisted discriminator between an explicit team and an implicit
/// subagent one is the HOST session's `team` tag (set by `start_team` /
/// `convert_to_team` before boot), with `creator == "team"` as a secondary
/// signal. Load the session list once, build the opted-in name set, and keep a
/// team iff its resolved `lead_supermux_session` is in it.
///
/// A host-unresolved (`None`) team is dropped too, which is desired: a genuine
/// team's host is tagged the instant it is created (before its teammates even
/// spawn), so it never needs the unmapped placeholder to represent it.
///
/// A DB error CARRIES THE PREVIOUS tick's opted-in set forward (FIX 1) rather
/// than fail-closing to empty: distinguishing "DB unreadable this tick" from "no
/// teams opted in" means a momentary SQLite-pool error STOPS UPDATING the teams
/// surface instead of CLEARING it (the change-only broadcast in [`spawn`] would
/// otherwise latch the empty payload until the next diff). The opt-in TEST itself
/// is unchanged — only the error branch differs. Borrows the raw set so the
/// caller can still key the backlink reaper off it (see [`spawn`]); clones only
/// the — typically few — opted-in teams it keeps. `prev_opted` is refreshed on a
/// successful read and reused on failure.
async fn retain_opted_in_team_hosts(
    state: &AppState,
    teams: &[Team],
    prev_opted: &mut HashSet<String>,
) -> Vec<Team> {
    let fresh: Option<HashSet<String>> = match db::sessions::list(&state.pool).await {
        Ok(sessions) => Some(
            sessions
                .into_iter()
                .filter(|s| {
                    s.creator == "team"
                        || serde_json::from_str::<Vec<String>>(&s.tags)
                            .map(|t| t.iter().any(|x| x == "team"))
                            .unwrap_or(false)
                })
                .map(|s| s.name)
                .collect(),
        ),
        Err(e) => {
            tracing::debug!(
                error = %e,
                "teams watcher: opt-in session list failed; carrying previous opted-in set forward this tick",
            );
            None
        }
    };

    retain_with_carried_opt_in(teams, fresh, prev_opted)
}

/// Pure core of [`retain_opted_in_team_hosts`] (unit-testable without a DB).
///
/// `fresh` is `Some(set)` for a successful `db::sessions::list()` read and `None`
/// when the read ERRORED this tick. On success the carried set is REPLACED with
/// the fresh one; on error the previously-carried set is reused, so a transient
/// DB error never clears the teams surface. Either way, only teams whose resolved
/// host is in the (possibly carried-forward) opted-in set survive — the invariant
/// that a non-opted-in / implicit-subagent team stays hidden holds on both arms.
fn retain_with_carried_opt_in(
    teams: &[Team],
    fresh: Option<HashSet<String>>,
    prev_opted: &mut HashSet<String>,
) -> Vec<Team> {
    if let Some(set) = fresh {
        *prev_opted = set;
    }
    let opted = &*prev_opted;

    teams
        .iter()
        .filter(|t| {
            t.lead_supermux_session
                .as_deref()
                .is_some_and(|h| opted.contains(h))
        })
        .cloned()
        .collect()
}

/// Drop every team whose roster is EMPTY (fix 1). After the per-team loop has
/// filtered out the lead entry (`scan_one_team`) and the user's dismissed members
/// (`retain_undismissed`), a team with no members left is a solo session, not a
/// team — it already renders as a normal SessionTile, so surfacing it as a team
/// card is the lead-only-orphan duplicate. Pure over `Vec<Team>` (unit-testable).
fn drop_rosterless(teams: Vec<Team>) -> Vec<Team> {
    teams.into_iter().filter(|t| !t.members.is_empty()).collect()
}

/// Enforce "at most one team per host session" (fix 2). When 2+ teams resolved to
/// the SAME `Some(lead_supermux_session)`, keep the winner and drop the rest;
/// teams with host `None` are never dropped. Pure over `Vec<Team>`.
///
/// Winner = the max of [`dedup_rank_key`]: most live members, then most members
/// total, then newest `created_at`, then lexically smallest `team_name`. The last
/// tier makes the choice fully deterministic (no true ties between distinct teams).
fn dedup_by_host(teams: Vec<Team>) -> Vec<Team> {
    use std::collections::HashMap;

    // First pass: the winning index for each resolved host (None hosts ignored).
    let mut winner: HashMap<String, usize> = HashMap::new();
    for (i, t) in teams.iter().enumerate() {
        let Some(host) = t.lead_supermux_session.clone() else {
            continue;
        };
        let replace = match winner.get(&host) {
            Some(&best) => dedup_rank_key(t) > dedup_rank_key(&teams[best]),
            None => true,
        };
        if replace {
            winner.insert(host, i);
        }
    }

    // Second pass: keep host=None teams and the per-host winners only.
    teams
        .into_iter()
        .enumerate()
        .filter(|(i, t)| match t.lead_supermux_session.as_deref() {
            None => true,
            Some(host) => winner.get(host) == Some(i),
        })
        .map(|(_, t)| t)
        .collect()
}

/// A team's LIVE member count (status != Offline). A real team with live
/// teammates beats an empty/dead orphan in the host-dedup tiebreak.
fn live_member_count(team: &Team) -> usize {
    team.members
        .iter()
        .filter(|m| m.status != MemberStatus::Offline)
        .count()
}

/// The host-dedup ranking key — HIGHER is better, so the winner is the max.
/// Tiebreak chain (best first): most live members, then most members total, then
/// newest `created_at`, then lexically smallest `team_name` (wrapped in
/// [`std::cmp::Reverse`] so a smaller name yields a LARGER key).
fn dedup_rank_key(team: &Team) -> (usize, usize, i64, std::cmp::Reverse<String>) {
    (
        live_member_count(team),
        team.members.len(),
        team.created_at,
        std::cmp::Reverse(team.team_name.clone()),
    )
}

/// Drop every member the user has dismissed (supermux-side hide). Pure, so the
/// filter policy is unit-testable apart from the DB. Unconditional, regardless
/// of a member's live/offline state, so the live-case removal (kill pane THEN
/// dismiss) sticks across the tick before the killed pane leaves the live set.
/// A no-op when `dismissed` is empty.
fn retain_undismissed(team: &mut Team, dismissed: &[String]) {
    if dismissed.is_empty() {
        return;
    }
    team.members
        .retain(|m| !dismissed.iter().any(|d| d == &m.agent_id));
}

/// How long a host session must have read `stopped` before its paneless
/// teammates are hidden. The settle window is the whole reason this is not an
/// instant filter: a stop→start bounce writes `stopped` and then `starting`
/// (`lifecycle::stop` then `lifecycle::start`) within a second or two, and a
/// watcher tick landing in that gap would blink the entire crew out of the
/// roster and back — with the team card itself vanishing via `drop_rosterless`
/// on the way through.
const STOPPED_SETTLE_SECS: i64 = 10;

/// Whether the host session's runtime row has been settled `stopped` for at
/// least [`STOPPED_SETTLE_SECS`]. Pure over the row + the clock, so the gate is
/// unit-testable apart from the DB.
fn settled_stopped(rt: &db::sessions::SessionRuntime, now: i64) -> bool {
    rt.last_status == Status::Stopped.as_str()
        && now.saturating_sub(rt.last_status_at) >= STOPPED_SETTLE_SECS
}

/// Should this tick reconcile `host_name`'s roster down to its live panes?
///
/// Two gates, cheapest first. Both fail toward `false` (leave the roster exactly
/// as it is): hiding members is the more surprising outcome, so anything unknown
/// must never trigger it.
///
/// 1. SETTLE GATE — the host's `session_runtime` row has read `stopped` for at
///    least [`STOPPED_SETTLE_SECS`] ([`settled_stopped`]). Read first so a
///    healthy or running team costs exactly one narrow row read per tick and
///    never reaches the list read below.
///
/// 2. AMBIGUITY GUARD — a stopped session has no tmux window, so it can never be
///    resolved by any of the pane-map steps in `resolve_host_session`: a settled
///    stopped host is ALWAYS attributed by cwd. [`match_host_by_cwd`] takes the
///    FIRST claude session whose dir matches, in list order (pinned, then last
///    send) and with NO liveness preference, so when two claude sessions share
///    that dir the winner is decided by sort order rather than by evidence — and
///    a stopped sibling can be handed a still-RUNNING lead's team. The damage
///    then compounds: `live_ids` comes from the RESOLVED host's panes, so a
///    mis-attributed host nulls every member's `%id`, this filter empties the
///    roster, and `drop_rosterless` deletes the live team's card outright. So:
///    reconcile nothing while the cwd attribution is ambiguous. The guard
///    relaxes by itself once one of the colliding sessions goes away.
///
/// Ported from Paul's `pjbakker/feat/teams-auto-dismiss` (537a43827, 6bf3bcf4),
/// whose persistence model we did not take but whose guard is the hole ours had.
async fn should_reconcile_host(state: &AppState, team: &Team, host_name: &str) -> bool {
    let settled = match db::sessions::runtime(&state.pool, host_name).await {
        Ok(Some(rt)) => settled_stopped(&rt, chrono::Utc::now().timestamp()),
        Ok(None) => false,
        Err(e) => {
            tracing::debug!(
                error = %e,
                host = %host_name,
                "teams watcher: host runtime read failed; leaving the roster untouched this tick",
            );
            false
        }
    };
    if !settled {
        return false;
    }

    // Best-effort like the rest: an unreadable session list reconciles nothing.
    match db::sessions::list(&state.pool).await {
        Ok(sessions) => {
            let matches = cwd_host_match_count(
                team,
                sessions.iter().map(|s| SessionRef {
                    name: &s.name,
                    dir: &s.dir,
                    provider: &s.provider,
                }),
            );
            if matches > 1 {
                tracing::debug!(
                    team = %team.team_name,
                    host = %host_name,
                    matches,
                    "teams watcher: ambiguous cwd host attribution; leaving the roster untouched",
                );
                return false;
            }
            true
        }
        Err(e) => {
            tracing::debug!(
                error = %e,
                team = %team.team_name,
                "teams watcher: session list failed; leaving the roster untouched this tick",
            );
            false
        }
    }
}

/// Drop every member whose pane is gone — the dead crew of a stopped lead. Pure,
/// so the reconcile policy is unit-testable apart from the DB. `tmux_pane_id` is
/// `Some` only for a pane validated against the host's LIVE panes this tick
/// (`scan::validate_pane_ids`), so a teammate that is still running survives even
/// while the gate is open.
fn retain_live_paned(team: &mut Team) {
    team.members.retain(|m| m.tmux_pane_id.is_some());
}

/// Cheap-deduped UPDATE: only fire when the session's current team_name
/// differs from the team we just mapped to it. A DB error is logged at debug
/// and swallowed — the cleanup-on-archive degrades to "leaves a stale config
/// behind" (the previous-band-aid worst case), never to a broken tick.
async fn persist_team_name(state: &AppState, session_name: &str, team_name: &str) {
    match db::sessions::team_name(&state.pool, session_name).await {
        Ok(Some(cur)) if cur == team_name => return,
        Ok(_) => {}
        Err(e) => {
            tracing::debug!(error = %e, session = %session_name, "teams watcher: read team_name failed");
            return;
        }
    }
    if let Err(e) = db::sessions::set_team_name(&state.pool, session_name, Some(team_name)).await {
        tracing::debug!(
            error = %e,
            session = %session_name,
            team = %team_name,
            "teams watcher: persist team_name failed",
        );
    }
}

/// Drop the `team_name` backlink `host_name` holds to a ROSTERLESS team.
///
/// The mirror of [`persist_team_name`], and equally cheap-deduped: only sessions
/// that actually point at THIS team are touched, so a session backlinked to a
/// real team it hosts is never cleared by a rosterless namesake, and a
/// steady-state solo session costs one SELECT per tick and no UPDATE.
async fn clear_rosterless_backlink(state: &AppState, session_name: &str, team_name: &str) {
    match db::sessions::team_name(&state.pool, session_name).await {
        Ok(Some(cur)) if cur == team_name => {}
        // Already clear, pointing elsewhere, or unreadable — nothing to do.
        _ => return,
    }
    if let Err(e) = db::sessions::set_team_name(&state.pool, session_name, None).await {
        tracing::debug!(
            error = %e,
            session = %session_name,
            team = %team_name,
            "teams watcher: clear rosterless team_name failed",
        );
    }
}

/// After resolving `host_name` as the team's host, CLEAR the `team_name`
/// backlink off any OTHER session that still points at this team. When host
/// resolution MOVES a team to a new session (e.g. the lead's cwd now matches a
/// different supermux session than last tick's), the OLD host would otherwise
/// keep `team_name` pointing at the still-live team — and a later
/// `lifecycle::archive` of that old session reads the stale backlink and parks
/// the LIVE team's config under `.archived/`, vanishing it from the UI.
/// Idempotent + cheap: the UPDATE only touches rows where `team_name = team AND
/// name <> host`, so a steady-state team (only the host points at it) is 0 rows.
async fn clear_stale_team_backlinks(state: &AppState, host_name: &str, team_name: &str) {
    match db::sessions::clear_team_name_except(&state.pool, team_name, host_name).await {
        Ok(0) => {}
        Ok(n) => tracing::debug!(
            team = %team_name,
            host = %host_name,
            cleared = n,
            "teams watcher: cleared stale team_name backlink(s) after host move",
        ),
        Err(e) => tracing::debug!(
            error = %e,
            team = %team_name,
            host = %host_name,
            "teams watcher: clear stale team_name backlinks failed",
        ),
    }
}

/// Resolve a team's host supermux session, trying cheapest signals first so the
/// mapping survives transient teammate-pane churn AND the new-team window before
/// any teammate is spawned. Order:
///   (1) `leadSessionId` as a supermux name — a cheap O(1) fast path, but
///       Claude Code assigns its OWN session UUID here (FIX-TEAMS ground truth:
///       viral-news-hunt), so this rarely fires; the live-map presence check
///       means a non-matching UUID just falls through.
///   (2) `team_name` as a supermux name — another cheap fast path. As of Claude
///       Code v2.1.178 the team is auto-named `session-<id8>` (it's the session's
///       single implicit team — supermux no longer picks the name), so this too
///       essentially never matches a supermux session name and falls through.
///       Kept only because it's a free hashmap probe that would still win if a
///       future Claude build ever named a team after its host.
///   (3) Pane-id intersection — THE authoritative signal once teammates have
///       spawned: for any teammate `%id` live in the roster, find the supermux
///       session whose window contains it. Does NOT depend on `leadSessionId` or
///       the team name matching anything (the FIX-TEAMS bug 2 case, and what
///       makes the v2.1.178 auto-naming a non-issue for detection).
///   (4) Lead-cwd match — last resort: the LEAD's own `cwd` matching a live
///       Claude DB session's `dir` (handles the moment when teammates exist on
///       disk but their panes haven't shown up in tmux yet, e.g. mid-spawn).
///       The lead's cwd is authoritative — a teammate can work in a
///       worktree/subdir that collides with an UNRELATED session's dir, so only
///       the lead's cwd decides the host (see [`match_host_by_cwd`]).
async fn resolve_host_session(
    state: &AppState,
    team: &Team,
    pane_map: &HashMap<String, Vec<String>>,
) -> Option<String> {
    // (1) leadSessionId-as-supermux-name. Trust if present in the live map.
    let lead_id = team.lead_session.trim();
    if !lead_id.is_empty() && pane_map.contains_key(lead_id) {
        return Some(lead_id.to_string());
    }
    // (2) team_name-as-supermux-name.
    if pane_map.contains_key(&team.team_name) {
        return Some(team.team_name.clone());
    }
    // (3) Pane-id intersection — the FIX-TEAMS bug 2 fix path. When the lead's
    //     `leadSessionId` is a Claude UUID (NOT the supermux name) and the
    //     team-name doesn't match a live session either, we still have a strong
    //     signal: any teammate `%id` from config that is actually present in
    //     some live `supermux-*` window IS the host. Locates the host without
    //     trusting the lead-id key at all.
    if let Some(host) = host_session_for(team, pane_map) {
        return Some(host);
    }
    // (4) Lead-cwd match. The LEAD's `cwd` (captured from the filtered-out lead
    //     row) matched against the live Claude sessions' `dir` — the lead's
    //     working directory IS the team's host directory. A teammate can work in
    //     a worktree/subdir that collides with an unrelated session's dir, so the
    //     lead's cwd is authoritative here (teammate cwds are only a fallback when
    //     the lead cwd is unknown). Last resort because it scans the session list
    //     (cheap, but later than the in-pane-map checks above).
    cwd_match_session(state, team).await
}

/// Find a live Claude session whose `dir` matches the team's authoritative host
/// cwd. Used as the final host-session fallback when neither `leadSessionId`, the
/// team-name, nor pane-id intersection resolves. A thin DB wrapper over the pure
/// [`match_host_by_cwd`]: a DB error or no match yields `None` — the team is then
/// surfaced as unmapped (a calm UI state, never wrong).
async fn cwd_match_session(state: &AppState, team: &Team) -> Option<String> {
    let sessions = match db::sessions::list(&state.pool).await {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!(error = %e, "teams watcher: cwd-match session list failed");
            return None;
        }
    };
    match_host_by_cwd(
        team,
        sessions.iter().map(|s| SessionRef {
            name: &s.name,
            dir: &s.dir,
            provider: &s.provider,
        }),
    )
}

/// A live session as the pure cwd matcher consumes it: its `name`, working
/// `dir`, and `provider`. Borrowed (not owned) so the caller hands the DB rows
/// straight through without cloning the whole session list.
#[derive(Clone, Copy)]
struct SessionRef<'a> {
    name: &'a str,
    dir: &'a str,
    provider: &'a str,
}

/// Normalize a directory for host-attribution comparison: strip surrounding
/// whitespace and any trailing `/` so `/a/b`, `/a/b/`, and `" /a/b "` all match.
/// Case is folded at the comparison site (`eq_ignore_ascii_case`).
fn norm_dir(s: &str) -> &str {
    s.trim().trim_end_matches('/')
}

/// The directories that may legitimately claim this team in a cwd-based host
/// attribution: the LEAD's own cwd when known (authoritative), else the unique
/// non-empty teammate cwds. Shared by [`match_host_by_cwd`], which PICKS a host
/// from them, and [`cwd_host_match_count`], which measures how ambiguous that
/// pick was — extracted so the picker and the ambiguity measure can never drift
/// apart. Normalized via [`norm_dir`]; compared case-insensitively.
fn host_cwd_candidates(team: &Team) -> Vec<&str> {
    // Authoritative candidate: the lead's own cwd. Fall back to the unique
    // non-empty teammate cwds ONLY when the lead cwd is unknown.
    let lead = norm_dir(&team.lead_cwd);
    if !lead.is_empty() {
        return vec![lead];
    }
    let mut cwds: Vec<&str> = team
        .members
        .iter()
        .map(|m| norm_dir(&m.cwd))
        .filter(|c| !c.is_empty())
        .collect();
    cwds.sort_unstable();
    cwds.dedup();
    cwds
}

/// How many claude sessions a cwd-based host attribution has to choose from.
/// Counts every NON-ARCHIVED claude session on the team's cwd, stopped ones
/// included: the caller feeds it `db::sessions::list` (archived rows excluded,
/// running and stopped alike), and counting the stopped siblings is the whole
/// point, since a stopped session is exactly what can win the pick and be handed
/// a running lead's team. [`match_host_by_cwd`] returns the FIRST match in list
/// order (pinned, then most recently sent to) with no liveness preference, so a
/// count above 1 means the winner was decided by list order, not by evidence.
/// Pure, so the ambiguity policy is unit-testable apart from the DB.
fn cwd_host_match_count<'a>(team: &Team, sessions: impl Iterator<Item = SessionRef<'a>>) -> usize {
    let candidates = host_cwd_candidates(team);
    if candidates.is_empty() {
        return 0;
    }
    sessions
        .filter(|s| s.provider == "claude")
        .filter(|s| {
            let d = norm_dir(s.dir);
            !d.is_empty() && candidates.iter().any(|c| c.eq_ignore_ascii_case(d))
        })
        .count()
}

/// Pure cwd→session matcher (no DB), so the host-attribution policy is unit
/// testable. Given the live sessions as [`SessionRef`]s, return the first
/// `provider == "claude"` session whose `dir` equals the team's host cwd.
///
/// **The lead's cwd is authoritative.** We match on `team.lead_cwd` FIRST — it is
/// the team's true working directory. Only when it is empty (an in-process lead,
/// or a drifted config with no lead cwd) do we fall back to the pre-fix behavior
/// of scanning the teammates' cwds. A teammate can legitimately work in a
/// worktree/subdir that collides with an UNRELATED session's dir, so a teammate
/// cwd must never win host attribution over the lead's own cwd.
///
/// Normalization matches the rest of the resolver via [`norm_dir`]: trailing `/`
/// stripped, case-insensitive compare.
fn match_host_by_cwd<'a>(
    team: &Team,
    sessions: impl Iterator<Item = SessionRef<'a>>,
) -> Option<String> {
    let candidates = host_cwd_candidates(team);
    if candidates.is_empty() {
        return None;
    }
    for s in sessions {
        if s.provider != "claude" {
            continue;
        }
        let s_dir = norm_dir(s.dir);
        if s_dir.is_empty() {
            continue;
        }
        if candidates.iter().any(|c| c.eq_ignore_ascii_case(s_dir)) {
            return Some(s.name.to_string());
        }
    }
    None
}

/// Tear down team boards whose team has ENDED, conservatively. For
/// every `kind='team'` board in the DB whose `team_name` is NOT in this tick's
/// detected set, bump a per-team consecutive-absence counter; once a team has
/// been absent for [`DEREGISTER_AFTER_ABSENT_TICKS`] straight ticks, delete its
/// board (CASCADE-deleting its cards). A team that reappears resets its counter,
/// so a transient FS glitch / missed FSEvents never tears a live team's board
/// down. Returns `true` if any board was removed (so the caller re-publishes).
async fn reconcile_deregistrations(
    state: &AppState,
    teams: &[Team],
    absent_ticks: &mut HashMap<String, u32>,
) -> bool {
    use std::collections::HashSet;

    let detected: HashSet<&str> = teams.iter().map(|t| t.team_name.as_str()).collect();

    // The set of team boards currently registered (the only candidates for
    // deregistration). A DB error → skip this tick's deregister pass entirely
    // (never tear a board down on an unknown DB state).
    let boards = match db::boards::list(&state.pool).await {
        Ok(b) => b,
        Err(e) => {
            tracing::debug!(error = %e, "teams watcher: board list failed; skipping deregister pass");
            return false;
        }
    };

    let mut removed = false;
    // Track which team boards we saw so we can prune stale counter entries.
    let mut seen_team_boards: HashSet<String> = HashSet::new();

    for board in &boards {
        let Some(team_name) = board.team_name.as_deref() else {
            continue; // the fixed main board has no team_name.
        };
        seen_team_boards.insert(team_name.to_string());

        if detected.contains(team_name) {
            // Present this tick → reset its absence streak.
            absent_ticks.remove(team_name);
            continue;
        }

        // Absent this tick → bump the streak; deregister once it crosses the bar.
        let n = absent_ticks.entry(team_name.to_string()).or_insert(0);
        *n += 1;
        if *n >= DEREGISTER_AFTER_ABSENT_TICKS {
            if super::board_sync::deregister_team(state, team_name).await {
                removed = true;
            }
            // The team is gone, so drop its dismissals so the table stays bounded
            // to live teams. Best-effort: a DB error just leaves stale rows
            // behind (harmless; they only match a team that no longer exists).
            if let Err(e) = db::teams_dismissed::prune_team(&state.pool, team_name).await {
                tracing::debug!(error = %e, team = %team_name, "teams watcher: prune dismissals on deregister failed");
            }
            absent_ticks.remove(team_name);
        }
    }

    // Prune counters for teams whose board no longer exists (deregistered, or a
    // board deleted out from under us) so the map can't grow unbounded.
    absent_ticks.retain(|k, _| seen_team_boards.contains(k));

    removed
}

/// Clear a `sessions.team_name` backlink whose team no longer exists on disk.
///
/// [`clear_rosterless_backlink`] heals a session whose team is still THERE and
/// merely empty; this is the other half — the team dir is gone (deleted,
/// renamed, archived by hand) and nothing will ever scan it again, so no other
/// pass can reach the row. The backlink then sits there forever, and every
/// consumer reads it as "this is a team lead window" — today that means the
/// pane-attributed pointer guard (`hooks::track_conversation_pointer`) treats an
/// ordinary session as a team host for good.
///
/// Same conservatism as [`reconcile_deregistrations`], and for the same reason:
/// a dropped FS event or a half-written `config.json` makes a live team blink
/// out for a tick, and clearing on the first miss would drop the backlink an
/// `archive` still needs. Only after `DEREGISTER_AFTER_ABSENT_TICKS` straight
/// misses does the row change.
async fn reap_orphan_backlinks(
    state: &AppState,
    teams: &[Team],
    absent: &mut HashMap<String, u32>,
) {
    use std::collections::HashSet;

    let detected: HashSet<&str> = teams.iter().map(|t| t.team_name.as_str()).collect();

    // A DB error → skip this tick entirely (never clear on an unknown state).
    let sessions = match db::sessions::list(&state.pool).await {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!(error = %e, "teams watcher: session list failed; skipping backlink reap");
            return;
        }
    };

    let mut seen: HashSet<String> = HashSet::new();
    for s in &sessions {
        let Some(team) = s.team_name.as_deref() else {
            continue;
        };
        seen.insert(team.to_string());
        if detected.contains(team) {
            absent.remove(team);
            continue;
        }
        let n = absent.entry(team.to_string()).or_insert(0);
        *n += 1;
        if *n >= DEREGISTER_AFTER_ABSENT_TICKS {
            if let Err(e) = db::sessions::set_team_name(&state.pool, &s.name, None).await {
                tracing::debug!(
                    error = %e,
                    session = %s.name,
                    team = %team,
                    "teams watcher: clear orphan team_name failed",
                );
            } else {
                tracing::info!(
                    session = %s.name,
                    team = %team,
                    "teams watcher: cleared a backlink to a team that no longer exists",
                );
            }
        }
    }
    // The counter map follows the rows that still carry a backlink.
    absent.retain(|k, _| seen.contains(k));
}

/// The supermux session whose live pane set best contains `team`'s member panes.
/// `None` when no candidate window contains any of them (e.g. an orphaned team,
/// or panes that churned this tick).
fn host_session_for(team: &Team, pane_map: &HashMap<String, Vec<String>>) -> Option<String> {
    let member_panes: Vec<&str> = team
        .members
        .iter()
        .filter_map(|m| m.tmux_pane_id.as_deref())
        .collect();
    if member_panes.is_empty() {
        return None;
    }
    let mut best: Option<(String, usize)> = None;
    for (sess, panes) in pane_map {
        let hits = member_panes.iter().filter(|id| panes.iter().any(|p| p == *id)).count();
        if hits == 0 {
            continue;
        }
        match &best {
            Some((_, b)) if *b >= hits => {}
            _ => best = Some((sess.clone(), hits)),
        }
    }
    best.map(|(s, _)| s)
}

/// Map every live (tmux-present) supermux session to its window's pane ids. Only
/// `supermux-<name>` sessions are consulted (the team panes live inside one).
/// Best-effort: a session whose `list-panes` fails is skipped.
async fn live_pane_map(state: &AppState) -> HashMap<String, Vec<String>> {
    let mut map = HashMap::new();
    let sessions = match db::sessions::list(&state.pool).await {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!(error = %e, "teams watcher: session list failed; no pane validation this tick");
            return map;
        }
    };
    for s in sessions {
        // Teams are Claude-only; skip shell/codex hosts.
        if s.provider != "claude" {
            continue;
        }
        let tmux = Tmux::new(&s.name);
        if let Ok(ids) = tmux.list_pane_ids().await {
            if !ids.is_empty() {
                map.insert(s.name, ids);
            }
        }
    }
    map
}

/// Arm a best-effort `notify` recursive watcher on `~/.claude/teams`, pinging
/// `wake` on any change. Returns the watcher handle (kept alive by the caller);
/// `None` when it could not be armed (dir absent / platform error) — the slow
/// poll then carries the load. The watch is intentionally coarse (the whole
/// teams subtree); precise event routing isn't needed since the tick re-scans.
fn arm_fs_watcher(wake: Arc<Notify>) -> Option<notify::RecommendedWatcher> {
    use notify::{RecursiveMode, Watcher};

    let teams = scan::teams_dir();
    // Watch the PARENT (`~/.claude`) too so the first-ever creation of the
    // `teams/` dir is caught even though it doesn't exist yet at boot.
    let root = scan::claude_config_dir();

    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if res.is_ok() {
            wake.notify_one();
        }
    })
    .ok()?;

    // Ensure the root exists so the watch can attach (don't fail if it can't).
    let _ = std::fs::create_dir_all(&root);
    let mut armed = false;
    if watcher.watch(&root, RecursiveMode::Recursive).is_ok() {
        armed = true;
    }
    // Also explicitly watch the teams dir if it already exists (belt + braces).
    if teams.exists() {
        let _ = watcher.watch(&teams, RecursiveMode::Recursive);
        armed = true;
    }
    if armed {
        Some(watcher)
    } else {
        tracing::debug!("teams FS watcher could not arm; falling back to slow poll only");
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::teams::board_sync;
    use crate::teams::model::{Member, MemberStatus, Team, TeamTask};
    use std::path::PathBuf;

    async fn test_state() -> (AppState, PathBuf) {
        let dir = std::env::temp_dir()
            .join(format!("supermux-teamwatch-test-{}", uuid::Uuid::new_v4()));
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
        let pool = db::init(&config).await.expect("init pool");
        (AppState::new(pool, config), dir)
    }

    fn team(name: &str) -> Team {
        Team {
            team_name: name.to_string(),
            lead_session: "lead".into(),
            lead_supermux_session: None,
            lead_cwd: String::new(),
            members: vec![Member {
                name: "alice".into(),
                agent_id: "alice@sq".into(),
                model: "opus".into(),
                color: "blue".into(),
                tmux_pane_id: Some("%1".into()),
                is_active: true,
                status: MemberStatus::Working,
                cwd: String::new(),
            }],
            tasks: vec![TeamTask {
                id: "01".into(),
                subject: "build".into(),
                description: "d".into(),
                status: "pending".into(),
                assigned_to: "alice".into(),
                blocks: vec![],
                blocked_by: vec![],
            }],
            created_at: 0,
        }
    }

    /// The board is only deregistered after DEREGISTER_AFTER_ABSENT_TICKS
    /// CONSECUTIVE absent ticks — a single missed tick does NOT tear it down, and
    /// a reappearance resets the streak (conservative against transient glitches).
    #[tokio::test]
    async fn deregister_only_after_consecutive_absent_ticks() {
        let (state, dir) = test_state().await;
        let alpha = team("alpha");

        // Register alpha's board (one detected tick of the real reconcile path).
        board_sync::reconcile_team(&state, &alpha).await;
        assert!(db::boards::get_by_team(&state.pool, "alpha").await.unwrap().is_some());

        let mut absent: HashMap<String, u32> = HashMap::new();

        // Absent for (N-1) ticks → board MUST survive (transient absence).
        for tick in 1..DEREGISTER_AFTER_ABSENT_TICKS {
            let removed = reconcile_deregistrations(&state, &[], &mut absent).await;
            assert!(!removed, "no removal on tick {tick} (< threshold)");
            assert!(
                db::boards::get_by_team(&state.pool, "alpha").await.unwrap().is_some(),
                "board survives transient absence at tick {tick}"
            );
        }

        // A reappearance BEFORE the threshold resets the streak.
        assert!(!reconcile_deregistrations(&state, &[alpha.clone()], &mut absent).await);
        assert!(
            absent.get("alpha").is_none(),
            "reappearance clears the absence counter"
        );
        assert!(db::boards::get_by_team(&state.pool, "alpha").await.unwrap().is_some());

        // Now stay absent for the FULL threshold of consecutive ticks → removed.
        let mut removed_at = None;
        for tick in 1..=DEREGISTER_AFTER_ABSENT_TICKS {
            if reconcile_deregistrations(&state, &[], &mut absent).await {
                removed_at = Some(tick);
                break;
            }
        }
        assert_eq!(
            removed_at,
            Some(DEREGISTER_AFTER_ABSENT_TICKS),
            "removed exactly on the Nth consecutive absent tick"
        );
        assert!(
            db::boards::get_by_team(&state.pool, "alpha").await.unwrap().is_none(),
            "ended team's board torn down after N consecutive misses"
        );

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    // ── FIX-TEAMS bug 2: lead not mapped when leadSessionId is a UUID ───────────

    /// Helper: build a team whose `leadSessionId` is a Claude UUID (NOT a
    /// supermux name) and whose members carry the lead's cwd. Mirrors the
    /// ground-truth viral-news-hunt config from FIX-TEAMS.
    fn uuid_lead_team(team_name: &str, cwd: &str, pane_ids: &[&str]) -> Team {
        use super::super::model::{Member, MemberStatus};
        Team {
            team_name: team_name.into(),
            lead_session: "8a7e1f9e-10f5-4e9c-a9de-29201ec5708f".into(),
            lead_supermux_session: None,
            // Empty: these fixtures exercise the teammate-cwd FALLBACK path.
            lead_cwd: String::new(),
            members: pane_ids
                .iter()
                .enumerate()
                .map(|(i, pid)| Member {
                    name: format!("m{i}"),
                    agent_id: format!("m{i}@{team_name}"),
                    model: "opus".into(),
                    color: "blue".into(),
                    tmux_pane_id: Some((*pid).to_string()),
                    is_active: true,
                    status: MemberStatus::Working,
                    cwd: cwd.into(),
                })
                .collect(),
            tasks: vec![],
            created_at: 0,
        }
    }

    /// FIX-TEAMS bug 2: pane-id intersection resolves the host EVEN when
    /// `leadSessionId` is a UUID that doesn't match any supermux session.
    /// Reproduces the viral-news-hunt scenario where (1) lead-id is `8a7e…`,
    /// (2) team_name `viral-news-hunt` is NOT a session, but (3) teammate
    /// panes `%123/%124` ARE live in the supermux session that hosts the lead.
    #[tokio::test]
    async fn resolve_host_via_pane_intersection_when_lead_id_is_uuid() {
        let (state, dir) = test_state().await;
        let mut team = uuid_lead_team("viral-news-hunt", "/opt/projects/ipc-astro",
                                       &["%123", "%124"]);
        // The live supermux-`ipc-astro` window contains both teammate panes
        // (the lead's split-window children) — pane intersection MUST win even
        // though neither the UUID lead-id nor the team_name matches.
        let mut pane_map: HashMap<String, Vec<String>> = HashMap::new();
        pane_map.insert(
            "ipc-astro".into(),
            vec!["%1".into(), "%123".into(), "%124".into()],
        );
        // A red herring — another live session with NO teammate panes.
        pane_map.insert("supermux-dev".into(), vec!["%7".into()]);

        let host = resolve_host_session(&state, &team, &pane_map).await;
        assert_eq!(host.as_deref(), Some("ipc-astro"));

        // And the watcher's overall enrichment uses that host's pane list to
        // validate %ids — both teammate panes survive validate_pane_ids.
        scan::validate_pane_ids(&mut team, &pane_map["ipc-astro"]);
        assert_eq!(team.members[0].tmux_pane_id.as_deref(), Some("%123"));
        assert_eq!(team.members[1].tmux_pane_id.as_deref(), Some("%124"));

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// FIX-TEAMS bug 2 final fallback: when no teammate pane has shown up in
    /// the live pane map yet (a fresh team mid-spawn), a member's `cwd` can
    /// still map the team to its host supermux session via the session row's
    /// `dir` — so the "Lead not mapped" placeholder doesn't flash during the
    /// spawn window even with a UUID lead-id.
    #[tokio::test]
    async fn resolve_host_via_cwd_match_when_pane_map_is_empty() {
        let (state, dir) = test_state().await;
        // Register a real session whose dir matches the team's member cwd.
        let _ = crate::sessions::create(
            &state,
            crate::sessions::CreateInput {
                name: "ipc-astro".into(),
                display_name: None,
                dir: Some("/opt/projects/ipc-astro".into()),
                desc: None,
                provider: Some("claude".into()),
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
            },
        )
        .await
        .unwrap();

        let team = uuid_lead_team("viral-news-hunt", "/opt/projects/ipc-astro", &["%999"]);
        // Empty pane map → cwd-match is the only remaining signal.
        let pane_map: HashMap<String, Vec<String>> = HashMap::new();

        let host = resolve_host_session(&state, &team, &pane_map).await;
        assert_eq!(host.as_deref(), Some("ipc-astro"));

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Archive cleanup unit: `persist_team_name` upserts the host → team
    /// backlink so a later `lifecycle::archive(host)` can move
    /// `~/.claude/teams/<name>/` into `.archived/`. Dedupes when the value
    /// hasn't changed so a steady-state team doesn't UPDATE every tick.
    ///
    /// User-facing rule: archive a team-host session → its on-disk team
    /// config is parked in `.archived/`, so the next scan can't surface a
    /// ghost team that shadows a new team spawned in the same cwd.
    #[tokio::test]
    async fn persist_team_name_writes_then_dedupes() {
        let (state, dir) = test_state().await;
        crate::sessions::create(
            &state,
            crate::sessions::CreateInput {
                name: "team-alpha-lead".into(),
                display_name: None,
                dir: Some("/opt/projects/alpha".into()),
                desc: Some("Team lead — alpha".into()),
                provider: Some("claude".into()),
                creator: Some("team".into()),
                flags: None,
                bypass_permissions: None,
                tags: Some(vec!["team".into()]),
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
            },
        )
        .await
        .unwrap();

        // Initial: no backlink.
        assert_eq!(
            db::sessions::team_name(&state.pool, "team-alpha-lead").await.unwrap(),
            None,
        );

        // First persist writes the value.
        persist_team_name(&state, "team-alpha-lead", "viral-news-hunt").await;
        assert_eq!(
            db::sessions::team_name(&state.pool, "team-alpha-lead").await.unwrap(),
            Some("viral-news-hunt".to_string()),
        );

        // Second persist with the SAME value is a no-op (dedupe).
        persist_team_name(&state, "team-alpha-lead", "viral-news-hunt").await;
        assert_eq!(
            db::sessions::team_name(&state.pool, "team-alpha-lead").await.unwrap(),
            Some("viral-news-hunt".to_string()),
        );

        // Different value → updates (a new team took over this host).
        persist_team_name(&state, "team-alpha-lead", "viral-telecom-angle").await;
        assert_eq!(
            db::sessions::team_name(&state.pool, "team-alpha-lead").await.unwrap(),
            Some("viral-telecom-angle".to_string()),
        );

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The implicit-solo-team pollution: Claude Code writes a
    /// `~/.claude/teams/session-<id>/` for EVERY session once agent teams are
    /// enabled, whose only record is the lead's own row. `scan` strips that row,
    /// so the team arrives here ROSTERLESS — and the backlink it used to write
    /// made `chat_eligible` refuse chat history + the chat WS for an ordinary
    /// solo Claude session (measured: 17 of 38 live sessions on the dev host).
    /// The refusal is gone (S1), but the column still selects the team path, so
    /// the hygiene this proves is still load-bearing.
    ///
    /// Proves both halves: a rosterless team never writes a backlink, and an
    /// EXISTING one is cleared — while a backlink to a DIFFERENT (real) team is
    /// left alone, so a rosterless namesake can never disown a live team.
    #[tokio::test]
    async fn rosterless_team_never_backlinks_and_clears_an_existing_one() {
        let (state, dir) = test_state().await;
        crate::sessions::create(
            &state,
            crate::sessions::CreateInput {
                name: "solo-claude".into(),
                display_name: None,
                dir: Some("/opt/projects/solo".into()),
                desc: None,
                provider: Some("claude".into()),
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
            },
        )
        .await
        .unwrap();

        // A stale backlink from before this fix (or from an earlier tick).
        persist_team_name(&state, "solo-claude", "session-d69ab1ac").await;
        assert_eq!(
            db::sessions::team_name(&state.pool, "solo-claude").await.unwrap(),
            Some("session-d69ab1ac".to_string()),
        );

        // The rosterless tick clears it → chat_eligible sees None again.
        clear_rosterless_backlink(&state, "solo-claude", "session-d69ab1ac").await;
        assert_eq!(
            db::sessions::team_name(&state.pool, "solo-claude").await.unwrap(),
            None,
            "an implicit solo team must not keep a session off the chat data plane",
        );

        // Idempotent on an already-clear row.
        clear_rosterless_backlink(&state, "solo-claude", "session-d69ab1ac").await;
        assert_eq!(
            db::sessions::team_name(&state.pool, "solo-claude").await.unwrap(),
            None,
        );

        // A REAL team's backlink is never collateral: a rosterless team with a
        // different name leaves it exactly where it was.
        persist_team_name(&state, "solo-claude", "viral-news-hunt").await;
        clear_rosterless_backlink(&state, "solo-claude", "session-d69ab1ac").await;
        assert_eq!(
            db::sessions::team_name(&state.pool, "solo-claude").await.unwrap(),
            Some("viral-news-hunt".to_string()),
        );

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A backlink to a team that no longer exists on disk is the OTHER way a
    /// session gets stuck off the chat data plane: `clear_rosterless_backlink`
    /// only ever runs for a team the scan still finds, so a deleted / renamed /
    /// hand-archived team dir leaves a row nothing can reach. Debounced like the
    /// board deregistration — a live team that blinks out for one tick keeps its
    /// backlink, and only three straight misses clear it.
    #[tokio::test]
    async fn an_orphan_backlink_is_cleared_after_the_absence_debounce() {
        let (state, dir) = test_state().await;
        crate::sessions::create(
            &state,
            crate::sessions::CreateInput {
                name: "stranded".into(),
                display_name: None,
                dir: Some("/opt/projects/stranded".into()),
                desc: None,
                provider: Some("claude".into()),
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
            },
        )
        .await
        .unwrap();
        persist_team_name(&state, "stranded", "session-gone").await;

        let mut absent: HashMap<String, u32> = HashMap::new();
        let live = vec![host_team("session-gone", Some("stranded"), vec![], 0)];

        // Present → nothing happens, however many ticks pass.
        for _ in 0..5 {
            reap_orphan_backlinks(&state, &live, &mut absent).await;
        }
        assert_eq!(
            db::sessions::team_name(&state.pool, "stranded").await.unwrap(),
            Some("session-gone".to_string()),
            "a team the scan still finds keeps its backlink",
        );

        // Absent, but not for long enough yet.
        reap_orphan_backlinks(&state, &[], &mut absent).await;
        reap_orphan_backlinks(&state, &[], &mut absent).await;
        assert_eq!(
            db::sessions::team_name(&state.pool, "stranded").await.unwrap(),
            Some("session-gone".to_string()),
            "two misses is a dropped FS event, not an ended team",
        );

        // One blink back resets the streak.
        reap_orphan_backlinks(&state, &live, &mut absent).await;
        reap_orphan_backlinks(&state, &[], &mut absent).await;
        reap_orphan_backlinks(&state, &[], &mut absent).await;
        assert_eq!(
            db::sessions::team_name(&state.pool, "stranded").await.unwrap(),
            Some("session-gone".to_string()),
        );

        // Three straight misses → the row is freed and chat_eligible passes.
        reap_orphan_backlinks(&state, &[], &mut absent).await;
        assert_eq!(
            db::sessions::team_name(&state.pool, "stranded").await.unwrap(),
            None,
        );

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Host-move safety: when a team's resolved host moves from session A to B,
    /// the tick MUST clear A's stale `team_name` backlink (else a later archive
    /// of A would park the LIVE team's config, vanishing it). Reproduces the
    /// HIGH-severity review finding: persist writes only the new host's backlink,
    /// so without the explicit clear the old host keeps pointing at the team.
    ///
    /// Proves the three post-conditions: (1) B.team_name = team, (2) A.team_name
    /// cleared to NULL, and (3) the archive path — which keys entirely off
    /// `db::sessions::team_name(name)` — now reads None for A, so archiving A no
    /// longer archives the (still-live) team. Idempotent: a repeat clear is 0 rows.
    #[tokio::test]
    async fn host_move_clears_old_backlink_so_archiving_old_host_spares_the_team() {
        let (state, dir) = test_state().await;
        let mk = |name: &str, d: &str| crate::sessions::CreateInput {
            name: name.into(),
            display_name: None,
            dir: Some(d.into()),
            desc: None,
            provider: Some("claude".into()),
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
        };
        crate::sessions::create(&state, mk("old-host", "/old")).await.unwrap();
        crate::sessions::create(&state, mk("new-host", "/new")).await.unwrap();

        // Pre-move steady state: the team is hosted by old-host.
        persist_team_name(&state, "old-host", "session-abc").await;
        clear_stale_team_backlinks(&state, "old-host", "session-abc").await;
        assert_eq!(
            db::sessions::team_name(&state.pool, "old-host").await.unwrap(),
            Some("session-abc".to_string()),
        );

        // The tick after the host moves to new-host: persist the new backlink,
        // then clear the stale one — exactly the scan_and_enrich sequence.
        persist_team_name(&state, "new-host", "session-abc").await;
        clear_stale_team_backlinks(&state, "new-host", "session-abc").await;

        // (1) new host now carries the backlink …
        assert_eq!(
            db::sessions::team_name(&state.pool, "new-host").await.unwrap(),
            Some("session-abc".to_string()),
        );
        // (2) … and the OLD host's stale backlink is cleared, so (3) the archive
        // path (`if let Ok(Some(team)) = team_name(old-host)`) reads None and the
        // LIVE team's config is spared.
        assert_eq!(
            db::sessions::team_name(&state.pool, "old-host").await.unwrap(),
            None,
            "old host's stale team_name must be cleared → archiving it spares the live team",
        );

        // Idempotent: re-running the clear on a steady-state team touches 0 rows.
        let again = db::sessions::clear_team_name_except(&state.pool, "session-abc", "new-host")
            .await
            .unwrap();
        assert_eq!(again, 0, "steady-state clear is a no-op");

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A truly orphaned team (no UUID match, no name match, no pane match, no
    /// cwd match) stays unmapped — the watcher SURFACES it (so the user can see
    /// the on-disk team) but the card renders the calm "unmapped" placeholder.
    /// Regression guard: the new fallbacks must not invent a wrong mapping.
    #[tokio::test]
    async fn truly_orphaned_team_stays_unmapped() {
        let (state, dir) = test_state().await;
        let team = uuid_lead_team("ghost-team", "/no/such/dir", &["%999"]);
        let pane_map: HashMap<String, Vec<String>> = HashMap::new();

        let host = resolve_host_session(&state, &team, &pane_map).await;
        assert!(host.is_none(), "no false positive when nothing matches");

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    // ── lead-cwd host attribution (pure match_host_by_cwd) ──────────────────────

    /// Build a team with an explicit `lead_cwd` and a single teammate whose cwd
    /// may differ (the worktree/subdir case). Panes irrelevant to cwd matching.
    fn lead_cwd_team(team_name: &str, lead_cwd: &str, teammate_cwd: &str) -> Team {
        use super::super::model::{Member, MemberStatus};
        Team {
            team_name: team_name.into(),
            lead_session: "some-uuid".into(),
            lead_supermux_session: None,
            lead_cwd: lead_cwd.into(),
            members: vec![Member {
                name: "m0".into(),
                agent_id: format!("m0@{team_name}"),
                model: "opus".into(),
                color: "blue".into(),
                tmux_pane_id: Some("%0".into()),
                is_active: true,
                status: MemberStatus::Working,
                cwd: teammate_cwd.into(),
            }],
            tasks: vec![],
            created_at: 0,
        }
    }

    /// Sessions as the pure helper consumes them: `(name, dir, provider)`.
    fn sess(rows: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
        rows.iter()
            .map(|(n, d, p)| (n.to_string(), d.to_string(), p.to_string()))
            .collect()
    }

    /// THE regression test for the mis-attribution bug: a teammate works in a
    /// worktree (`dirB`) that coincides with an UNRELATED session's dir (App),
    /// while the lead's cwd (`dirA`) is the true host (Full). The resolver MUST
    /// pick Full (matched by the lead's cwd), never App (the teammate's cwd).
    #[test]
    fn match_host_prefers_lead_cwd_over_teammate_cwd() {
        let dir_a = "/home/p/projects/mobsters-united";
        let dir_b = "/home/p/projects/mobsters-united/game.mobsters-united.com";
        let team = lead_cwd_team("session-37a40788", dir_a, dir_b);
        let rows = sess(&[
            ("Mobsters-United-Full", dir_a, "claude"),
            ("Mobsters-United-Game", dir_b, "claude"),
        ]);

        let host = match_host_by_cwd(
            &team,
            rows.iter().map(|(n, d, p)| SessionRef { name: n, dir: d, provider: p }),
        );
        assert_eq!(host.as_deref(), Some("Mobsters-United-Full"));
        assert_ne!(host.as_deref(), Some("Mobsters-United-Game"));
    }

    /// Fallback: when `lead_cwd` is empty (in-process lead / schema drift), the
    /// teammate cwd still resolves the host — preserves the pre-fix behavior.
    #[test]
    fn match_host_falls_back_to_teammate_cwd_when_lead_cwd_empty() {
        let dir_b = "/opt/projects/ipc-astro";
        let team = lead_cwd_team("t", "", dir_b);
        let rows = sess(&[
            ("other", "/opt/projects/unrelated", "claude"),
            ("ipc-astro", dir_b, "claude"),
        ]);

        let host = match_host_by_cwd(
            &team,
            rows.iter().map(|(n, d, p)| SessionRef { name: n, dir: d, provider: p }),
        );
        assert_eq!(host.as_deref(), Some("ipc-astro"));
    }

    /// No session dir matches the lead cwd (nor, in fallback, any teammate) →
    /// `None`. The team surfaces unmapped rather than pinning to a wrong host.
    #[test]
    fn match_host_returns_none_when_nothing_matches() {
        let team = lead_cwd_team("t", "/no/such/dir", "/also/nope");
        let rows = sess(&[("live", "/opt/projects/real", "claude")]);
        let host = match_host_by_cwd(
            &team,
            rows.iter().map(|(n, d, p)| SessionRef { name: n, dir: d, provider: p }),
        );
        assert!(host.is_none());
    }

    /// The `provider == "claude"` filter and trailing-slash/case normalization
    /// are preserved: a non-claude session with the same dir is skipped, and a
    /// dir differing only by a trailing slash / letter case still matches.
    #[test]
    fn match_host_filters_provider_and_normalizes_dir() {
        let team = lead_cwd_team("t", "/home/P/Proj", "");
        // A shell session with the exact dir must NOT win (provider filter).
        let rows = sess(&[
            ("shell-host", "/home/P/Proj", "shell"),
            ("claude-host", "/home/p/proj/", "claude"),
        ]);
        let host = match_host_by_cwd(
            &team,
            rows.iter().map(|(n, d, p)| SessionRef { name: n, dir: d, provider: p }),
        );
        assert_eq!(host.as_deref(), Some("claude-host"));
    }

    /// The dismissed-teammate filter: given members [alice, bob] with bob
    /// dismissed, only alice survives; nothing dismissed → both survive.
    #[test]
    fn retain_undismissed_drops_dismissed_members() {
        use super::super::model::{Member, MemberStatus};
        let mk = |agent: &str| Member {
            name: agent.split('@').next().unwrap().into(),
            agent_id: agent.into(),
            model: "opus".into(),
            color: "blue".into(),
            tmux_pane_id: None,
            is_active: false,
            status: MemberStatus::Offline,
            cwd: String::new(),
        };
        let mut t = team("sq");
        t.members = vec![mk("alice@sq"), mk("bob@sq")];

        // Nothing dismissed → both survive (and the empty-set fast path is a no-op).
        retain_undismissed(&mut t, &[]);
        assert_eq!(t.members.len(), 2);

        // bob dismissed → only alice remains.
        retain_undismissed(&mut t, &["bob@sq".to_string()]);
        let ids: Vec<&str> = t.members.iter().map(|m| m.agent_id.as_str()).collect();
        assert_eq!(ids, vec!["alice@sq"]);
    }

    /// prune-on-deregister: once a team crosses the absence threshold and its
    /// board is torn down, its dismissals are pruned too (table stays bounded).
    #[tokio::test]
    async fn deregister_prunes_team_dismissals() {
        let (state, dir) = test_state().await;
        let alpha = team("alpha");
        board_sync::reconcile_team(&state, &alpha).await;

        // Record a dismissal for the team.
        db::teams_dismissed::dismiss(&state.pool, "alpha", "bob@alpha", 1)
            .await
            .unwrap();
        assert_eq!(
            db::teams_dismissed::list_for_team(&state.pool, "alpha").await.unwrap(),
            vec!["bob@alpha"],
        );

        // Stay absent for the full threshold → board torn down AND dismissals pruned.
        let mut absent: HashMap<String, u32> = HashMap::new();
        for _ in 0..DEREGISTER_AFTER_ABSENT_TICKS {
            reconcile_deregistrations(&state, &[], &mut absent).await;
        }
        assert!(
            db::boards::get_by_team(&state.pool, "alpha").await.unwrap().is_none(),
            "board deregistered after the threshold",
        );
        assert!(
            db::teams_dismissed::list_for_team(&state.pool, "alpha").await.unwrap().is_empty(),
            "the deregistered team's dismissals are pruned",
        );

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A detected team is never deregistered, and its absence counter never grows.
    #[tokio::test]
    async fn detected_team_is_never_deregistered() {
        let (state, dir) = test_state().await;
        let alpha = team("alpha");
        board_sync::reconcile_team(&state, &alpha).await;

        let mut absent: HashMap<String, u32> = HashMap::new();
        for _ in 0..(DEREGISTER_AFTER_ABSENT_TICKS + 5) {
            let removed =
                reconcile_deregistrations(&state, &[alpha.clone()], &mut absent).await;
            assert!(!removed, "a present team is never torn down");
        }
        assert!(db::boards::get_by_team(&state.pool, "alpha").await.unwrap().is_some());
        assert!(absent.is_empty(), "present team accrues no absence");

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Regression (the dismiss-resurrection loop): dismissing a team's LAST
    /// teammate makes its roster empty, but the team still EXISTS on disk. The
    /// watcher tick feeds `reconcile_deregistrations` the RAW on-disk set (which
    /// includes rosterless teams), so a present-but-rosterless team is never
    /// deregistered and its dismissals are never pruned. The bug: the tick passed
    /// the DISPLAY-filtered set (which `drop_rosterless` removes the team from), so
    /// the team looked deleted, its dismissals were pruned, and the dismissed
    /// member resurfaced the next tick. This asserts the contract the fix restores.
    #[tokio::test]
    async fn rosterless_but_present_team_keeps_its_dismissals() {
        let (state, dir) = test_state().await;

        // The team's only teammate was just dismissed -> empty roster, but the dir
        // is still on disk, so it is still in the raw detected set passed here.
        let mut rosterless = team("alpha");
        rosterless.members.clear();

        db::teams_dismissed::dismiss(&state.pool, "alpha", "bob@alpha", 1)
            .await
            .unwrap();

        let mut absent: HashMap<String, u32> = HashMap::new();
        for _ in 0..(DEREGISTER_AFTER_ABSENT_TICKS + 5) {
            reconcile_deregistrations(&state, std::slice::from_ref(&rosterless), &mut absent).await;
        }

        assert_eq!(
            db::teams_dismissed::list_for_team(&state.pool, "alpha").await.unwrap(),
            vec!["bob@alpha"],
            "a present-but-rosterless team keeps its dismissals (member stays dismissed)",
        );
        assert!(absent.is_empty(), "a present team accrues no absence");

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    // ── fix: one team card per session (drop_rosterless + dedup_by_host) ─────────

    /// A member with an explicit status. `is_active` tracks the status so the
    /// fixture stays self-consistent (offline == not active).
    fn member_with(agent: &str, status: MemberStatus) -> Member {
        Member {
            name: agent.split('@').next().unwrap_or(agent).into(),
            agent_id: agent.into(),
            model: "opus".into(),
            color: "blue".into(),
            tmux_pane_id: None,
            is_active: status != MemberStatus::Offline,
            status,
            cwd: String::new(),
        }
    }

    /// A team with an explicit host, roster, and `created_at` for the pure
    /// post-processing transforms (no tmux/DB).
    fn host_team(name: &str, host: Option<&str>, members: Vec<Member>, created_at: i64) -> Team {
        Team {
            team_name: name.into(),
            lead_session: "lead".into(),
            lead_supermux_session: host.map(str::to_string),
            lead_cwd: String::new(),
            members,
            tasks: vec![],
            created_at,
        }
    }

    /// fix 1: a team whose roster is empty (all-lead-only, after the lead filter +
    /// dismiss filter) is dropped; a team whose only member is OFFLINE-but-present
    /// is kept — offline is not the same as absent.
    #[test]
    fn drop_rosterless_removes_empty_and_keeps_offline_member() {
        let empty = host_team("empty", Some("Full"), vec![], 0);
        let offline = host_team(
            "offline",
            Some("Full"),
            vec![member_with("a@offline", MemberStatus::Offline)],
            0,
        );
        let out = drop_rosterless(vec![empty, offline]);
        let names: Vec<&str> = out.iter().map(|t| t.team_name.as_str()).collect();
        assert_eq!(names, vec!["offline"], "empty dropped; offline-but-present kept");
    }

    /// fix 2, tier 1: same host → the team with more LIVE members (status !=
    /// Offline) wins; a dead orphan loses even if it were newer.
    #[test]
    fn dedup_by_host_keeps_more_live_members() {
        let dead = host_team(
            "dead",
            Some("Full"),
            vec![member_with("a@dead", MemberStatus::Offline)],
            100,
        );
        let live = host_team(
            "live",
            Some("Full"),
            vec![member_with("a@live", MemberStatus::Working)],
            1,
        );
        let out = dedup_by_host(vec![dead, live]);
        let names: Vec<&str> = out.iter().map(|t| t.team_name.as_str()).collect();
        assert_eq!(names, vec!["live"], "a live teammate beats a dead orphan");
    }

    /// fix 2, tier 2: equal live count → more members TOTAL wins.
    #[test]
    fn dedup_by_host_breaks_tie_on_total_members() {
        let more = host_team(
            "more",
            Some("Full"),
            vec![
                member_with("a@more", MemberStatus::Working),
                member_with("b@more", MemberStatus::Offline),
            ],
            1,
        );
        let fewer = host_team(
            "fewer",
            Some("Full"),
            vec![member_with("a@fewer", MemberStatus::Working)],
            100,
        );
        // Both have exactly 1 live member; `more` has 2 total → it wins.
        let out = dedup_by_host(vec![more, fewer]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].team_name, "more", "equal live → more total members wins");
    }

    /// fix 2, tier 3: equal live AND total → newest `created_at` wins.
    #[test]
    fn dedup_by_host_breaks_tie_on_created_at() {
        let old = host_team(
            "old",
            Some("Full"),
            vec![member_with("a@old", MemberStatus::Working)],
            100,
        );
        let new = host_team(
            "new",
            Some("Full"),
            vec![member_with("a@new", MemberStatus::Working)],
            200,
        );
        let out = dedup_by_host(vec![old, new]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].team_name, "new", "equal roster → newest created_at wins");
    }

    /// fix 2, tier 4: full tie on live/total/created_at → lexically smallest
    /// `team_name` wins (the final deterministic tiebreak).
    #[test]
    fn dedup_by_host_breaks_tie_on_team_name() {
        let b = host_team(
            "bbb",
            Some("Full"),
            vec![member_with("a@bbb", MemberStatus::Working)],
            50,
        );
        let a = host_team(
            "aaa",
            Some("Full"),
            vec![member_with("a@aaa", MemberStatus::Working)],
            50,
        );
        // Insertion order is bbb-then-aaa to prove the winner is chosen by the
        // key, not by position.
        let out = dedup_by_host(vec![b, a]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].team_name, "aaa", "full tie → smallest team_name wins");
    }

    /// fix 2: dedup only collapses teams that SHARE a host — a team mapping to a
    /// different host is untouched, and a team with host `None` is never dropped
    /// (two unmapped teams both survive even though they share `None`).
    #[test]
    fn dedup_by_host_leaves_other_hosts_and_none_alone() {
        let full_a = host_team(
            "full-a",
            Some("Full"),
            vec![member_with("a@full-a", MemberStatus::Working)],
            2,
        );
        let full_b = host_team(
            "full-b",
            Some("Full"),
            vec![member_with("a@full-b", MemberStatus::Offline)],
            1,
        );
        let other = host_team(
            "other",
            Some("Other"),
            vec![member_with("a@other", MemberStatus::Working)],
            1,
        );
        let unmapped1 = host_team(
            "unmapped-1",
            None,
            vec![member_with("a@unmapped-1", MemberStatus::Working)],
            1,
        );
        let unmapped2 = host_team(
            "unmapped-2",
            None,
            vec![member_with("a@unmapped-2", MemberStatus::Working)],
            1,
        );
        let out = dedup_by_host(vec![full_a, full_b, other, unmapped1, unmapped2]);
        let mut names: Vec<&str> = out.iter().map(|t| t.team_name.as_str()).collect();
        names.sort();
        assert_eq!(
            names,
            vec!["full-a", "other", "unmapped-1", "unmapped-2"],
            "Full collapses to its live winner; a different host and both host=None teams survive",
        );
    }

    /// fix 2, the both-live case the review flagged: two teams share a host and
    /// BOTH have a LIVE member (live_member_count > 0). In the real system this
    /// should not persist — a supermux session hosts a SINGLE implicit team (Claude
    /// Code v2.1.178) and the orphaned `session-<uuid>` dirs that share a host by
    /// cwd are DEAD (their panes are gone → offline/rosterless), so at most one
    /// same-host team is ever truly live. The dedup is nonetheless defensive and
    /// fully deterministic if two live teams transiently overlap (e.g. old panes
    /// linger a tick after a restart while the new team's panes are already up):
    /// the ranking key picks ONE winner and the loser's whole card — including its
    /// members' kill/remove affordances — is dropped for that tick. Here both have
    /// exactly 1 live member and equal totals, so the newest `created_at` decides
    /// it; the next tick (orphan panes dead) collapses it permanently.
    #[test]
    fn dedup_by_host_two_live_same_host_keeps_one_deterministic_winner() {
        let older_live = host_team(
            "session-old",
            Some("Full"),
            vec![member_with("a@session-old", MemberStatus::Working)],
            100,
        );
        let newer_live = host_team(
            "session-new",
            Some("Full"),
            vec![member_with("a@session-new", MemberStatus::Working)],
            200,
        );
        // Insertion order older-then-newer to prove position doesn't decide it.
        let out = dedup_by_host(vec![older_live, newer_live]);
        assert_eq!(out.len(), 1, "two live same-host teams collapse to exactly one card");
        assert_eq!(
            out[0].team_name, "session-new",
            "both live + equal roster → newest created_at is the deterministic winner",
        );
    }

    /// The exact reported scenario: one live session with THREE orphaned lead-only
    /// `session-<uuid>` dirs, all cwd-mapped to it. drop_rosterless removes all
    /// three (empty rosters) BEFORE dedup runs, so nothing is left to collapse and
    /// the session renders as a plain tile (zero team cards).
    #[test]
    fn combined_three_lead_only_teams_sharing_a_host_all_disappear() {
        let t1 = host_team("session-0a0af9dd", Some("Mobsters-United-Full"), vec![], 3);
        let t2 = host_team("session-2dbb48ec", Some("Mobsters-United-Full"), vec![], 2);
        let t3 = host_team("session-37a40788", Some("Mobsters-United-Full"), vec![], 1);
        let out = dedup_by_host(drop_rosterless(vec![t1, t2, t3]));
        assert!(
            out.is_empty(),
            "all three lead-only cards vanish (empty-drop before dedup)",
        );
    }

    // ── opt-in gate: normal subagent sessions stay normal ───────────────────────

    /// Seed a claude session row on an EXPLICIT dir, for the cwd-ambiguity guard.
    /// Deliberately `db::sessions::create` and nothing else: the service-layer
    /// `sessions::create` spawns the status + deliver loops, whose detector writes
    /// the very `session_runtime.last_status` column this gate reads.
    async fn seed_session_in(state: &AppState, name: &str, dir: &str) {
        db::sessions::create(
            &state.pool,
            &db::sessions::NewSession {
                name: name.into(),
                display_name: name.into(),
                dir: dir.into(),
                desc: String::new(),
                provider: "claude".into(),
                creator: "team".into(),
                flags: String::new(),
                tags: "[]".into(),
                branch: String::new(),
                mcp: String::new(),
                worktree: false,
                worktree_repo: String::new(),
                host_id: None,
                runtime: "native".into(),
                model: String::new(),
                company_id: None,
                archive_on_stop: false,
                config_dir: String::new(),
                agent_bin: Default::default(),
                no_history: Default::default(),
            },
        )
        .await
        .expect("seed session");
    }

    /// Seed a session row with the given `tags` JSON and `creator` so the opt-in
    /// gate has a DB to read. Uses the full create path so both discriminators
    /// (`tags` + `creator`) are persisted.
    async fn seed_session(state: &AppState, name: &str, tags: &str, creator: &str) {
        db::sessions::create(
            &state.pool,
            &db::sessions::NewSession {
                name: name.into(),
                display_name: name.into(),
                dir: format!("/tmp/{name}"),
                desc: String::new(),
                provider: "claude".into(),
                creator: creator.into(),
                flags: String::new(),
                tags: tags.into(),
                branch: String::new(),
                mcp: String::new(),
                worktree: false,
                worktree_repo: String::new(),
                host_id: None,
                runtime: "native".into(),
                model: String::new(),
                company_id: None,
                archive_on_stop: false,
                config_dir: String::new(),
                agent_bin: Default::default(),
                no_history: Default::default(),
            },
        )
        .await
        .expect("seed session");
    }

    /// A working teammate so the team is NOT rosterless — the opt-in gate is the
    /// only thing that can drop it.
    fn one_member(agent: &str) -> Vec<Member> {
        vec![member_with(agent, MemberStatus::Working)]
    }

    /// The reported bug: `ipc` is a normal session (tags `[]`, creator `""`) that
    /// merely spawned subagents. Its implicit team resolves its host to `ipc`, but
    /// `ipc` never opted in → the team is dropped, so `ipc` renders as its own
    /// normal tile with its own name (not relabelled `session-<id8>`).
    #[tokio::test]
    async fn implicit_subagent_team_dropped_when_host_untagged() {
        let (state, dir) = test_state().await;
        seed_session(&state, "ipc", "[]", "").await;

        let implicit = host_team("session-78e8f229", Some("ipc"), one_member("a@ipc"), 0);
        let out = retain_opted_in_team_hosts(&state, &[implicit], &mut HashSet::new()).await;

        assert!(out.is_empty(), "a normal session's implicit team is not a team");

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A genuine team's host carries the `team` tag (set at start_team /
    /// convert_to_team). It is kept, so real teams keep working.
    #[tokio::test]
    async fn genuine_team_kept_when_host_tagged_team() {
        let (state, dir) = test_state().await;
        seed_session(&state, "supermux", "[\"team\"]", "").await;

        let genuine = host_team("session-62644456", Some("supermux"), one_member("a@sm"), 0);
        let out = retain_opted_in_team_hosts(&state, &[genuine], &mut HashSet::new()).await;

        let names: Vec<&str> = out.iter().map(|t| t.team_name.as_str()).collect();
        assert_eq!(names, vec!["session-62644456"], "tag-`team` host keeps its team");

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `creator == "team"` is the secondary opt-in signal (a team whose host row
    /// records the team creator even if the tag were somehow absent).
    #[tokio::test]
    async fn creator_team_is_a_second_opt_in_signal() {
        let (state, dir) = test_state().await;
        seed_session(&state, "crew", "[]", "team").await;

        let genuine = host_team("session-aaaa1111", Some("crew"), one_member("a@crew"), 0);
        let out = retain_opted_in_team_hosts(&state, &[genuine], &mut HashSet::new()).await;

        assert_eq!(out.len(), 1, "creator=team host keeps its team");

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A host-unresolved (`None`) team is dropped — a genuine team's host is
    /// tagged the instant it is created, so it never needs the unmapped placeholder.
    #[tokio::test]
    async fn host_unresolved_team_is_dropped() {
        let (state, dir) = test_state().await;

        let unmapped = host_team("session-orphan", None, one_member("a@x"), 0);
        let out = retain_opted_in_team_hosts(&state, &[unmapped], &mut HashSet::new()).await;

        assert!(out.is_empty(), "unmapped team drops (never the placeholder)");

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Mixed tick: only the opted-in team survives; the implicit one and the
    /// unmapped one both drop. Proves the gate is per-team, not all-or-nothing.
    #[tokio::test]
    async fn only_opted_in_teams_survive_a_mixed_tick() {
        let (state, dir) = test_state().await;
        seed_session(&state, "ipc", "[]", "").await;
        seed_session(&state, "supermux", "[\"team\"]", "").await;

        let implicit = host_team("session-78e8f229", Some("ipc"), one_member("a@ipc"), 0);
        let genuine = host_team("session-62644456", Some("supermux"), one_member("a@sm"), 0);
        let unmapped = host_team("session-orphan", None, one_member("a@x"), 0);

        let out = retain_opted_in_team_hosts(&state, &[implicit, genuine, unmapped], &mut HashSet::new()).await;
        let names: Vec<&str> = out.iter().map(|t| t.team_name.as_str()).collect();
        assert_eq!(names, vec!["session-62644456"], "only the tag-`team` host's team survives");

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// FIX 1 (f). On a simulated `db::sessions::list()` Err (`fresh == None`) the
    /// previously-carried opted-in set is REUSED — the teams surface stops updating
    /// instead of collapsing to empty (the ec1ce9e fail-closed regression) — while
    /// a non-opted-in host still stays excluded. Exercises the pure carry core.
    #[test]
    fn retain_carries_previous_opt_in_forward_on_db_error() {
        // Last successful read had exactly `supermux` opted in.
        let mut prev: HashSet<String> = HashSet::new();
        prev.insert("supermux".to_string());

        let genuine = host_team("session-genuine", Some("supermux"), one_member("a@sm"), 0);
        let implicit = host_team("session-implicit", Some("ipc"), one_member("a@ipc"), 0);

        // Simulated DB error this tick → `fresh = None` → carry `prev` forward.
        let out = retain_with_carried_opt_in(
            &[genuine, implicit],
            None,
            &mut prev,
        );
        let names: Vec<&str> = out.iter().map(|t| t.team_name.as_str()).collect();
        assert_eq!(
            names,
            vec!["session-genuine"],
            "the carried-forward opted-in host survives (NOT empty); a non-opted-in host stays excluded",
        );
        // The carry set is untouched by an error tick (still just `supermux`).
        assert!(prev.contains("supermux") && prev.len() == 1);

        // CONTROL: a SUCCESSFUL read (`fresh = Some`) REPLACES the carry set.
        let genuine2 = host_team("session-genuine", Some("supermux"), one_member("a@sm"), 0);
        let mut fresh: HashSet<String> = HashSet::new();
        fresh.insert("other-host".to_string());
        let out2 = retain_with_carried_opt_in(&[genuine2], Some(fresh), &mut prev);
        assert!(out2.is_empty(), "after a fresh read `supermux` is no longer opted in");
        assert!(
            prev.contains("other-host") && !prev.contains("supermux"),
            "a successful read refreshes the carried set",
        );
    }

    /// A `session_runtime` row as the settle gate reads it. Only the two fields
    /// [`settled_stopped`] looks at carry meaning.
    fn runtime_row(status: &str, at: i64) -> db::sessions::SessionRuntime {
        db::sessions::SessionRuntime {
            name: "host".into(),
            rate_limit_reset_at: 0,
            hibernated: 0,
            restarting: 0,
            last_claude_alive_pid: 0,
            last_status: status.into(),
            last_status_at: at,
            last_capture: String::new(),
            last_capture_ansi: String::new(),
            hook_token: String::new(),
        }
    }

    /// The settle gate: only a host that has read `stopped` for at least
    /// STOPPED_SETTLE_SECS opens it. A stop→start bounce (9s in, and any
    /// non-`stopped` status at all) leaves the roster alone.
    #[test]
    fn settle_gate_needs_a_settled_stopped_host() {
        let now = 1_000_000i64;

        assert!(
            !settled_stopped(&runtime_row("stopped", now - 9), now),
            "9s after the stop the gate is still shut (a restart bounce must not blink the crew)",
        );
        assert!(
            settled_stopped(&runtime_row("stopped", now - 11), now),
            "11s after the stop the gate is open",
        );
        assert!(
            settled_stopped(&runtime_row("stopped", now - STOPPED_SETTLE_SECS), now),
            "the boundary itself counts as settled",
        );
        for alive in ["active", "idle", "waiting", "starting", "unknown"] {
            assert!(
                !settled_stopped(&runtime_row(alive, now - 3600), now),
                "a `{alive}` host is never reconciled, however long it has held that status",
            );
        }
    }

    /// The reconcile itself: a stopped lead's paneless ghosts go, a teammate whose
    /// `%id` is still live this tick stays. Pure, so no tmux/DB is involved.
    #[test]
    fn retain_live_paned_drops_only_the_paneless() {
        let mut ghost = member_with("ghost@sq", MemberStatus::Offline);
        let mut alive = member_with("alive@sq", MemberStatus::Working);
        alive.tmux_pane_id = Some("%7".into());
        let mut team = host_team("sq", Some("lead"), vec![ghost.clone(), alive], 0);

        retain_live_paned(&mut team);

        let names: Vec<&str> = team.members.iter().map(|m| m.agent_id.as_str()).collect();
        assert_eq!(names, vec!["alive@sq"], "only the live-paned teammate survives");

        // A crew that is dead to the last member empties the roster — which is the
        // POINT: `drop_rosterless` then removes the stale team card too, and the
        // stopped session renders as a plain tile again.
        ghost.tmux_pane_id = None;
        let mut all_dead = host_team("sq", Some("lead"), vec![ghost], 0);
        retain_live_paned(&mut all_dead);
        assert!(all_dead.members.is_empty());
        assert!(drop_rosterless(vec![all_dead]).is_empty(), "the ghost team card goes too");
    }

    /// The DB wiring: the gate reads the HOST's runtime row. A live host, a host
    /// that only just stopped, and a host with no runtime row at all all answer
    /// `false` (fail toward leaving the roster exactly as it is); only a host that
    /// stopped longer ago than the settle window answers `true`.
    #[tokio::test]
    async fn host_settled_stopped_reads_the_host_runtime_row() {
        let (state, dir) = test_state().await;
        seed_session(&state, "lead", "[\"team\"]", "team").await;
        // `seed_session` puts the row on /tmp/<name>, so this team's cwd is
        // claimed by exactly one claude session and the ambiguity guard is open.
        let team = lead_cwd_team("sq", "/tmp/lead", "");

        assert!(
            !should_reconcile_host(&state, &team, "lead").await,
            "no runtime row yet → never reconcile",
        );
        assert!(
            !should_reconcile_host(&state, &team, "no-such-session").await,
            "an unresolvable host → never reconcile",
        );

        db::sessions::ensure_runtime(&state.pool, "lead", "tok").await.unwrap();
        db::sessions::set_last_status(&state.pool, "lead", "active").await.unwrap();
        assert!(
            !should_reconcile_host(&state, &team, "lead").await,
            "a running lead is untouched"
        );

        // Just stopped: inside the settle window, so still shut.
        db::sessions::set_last_status(&state.pool, "lead", "stopped").await.unwrap();
        assert!(
            !should_reconcile_host(&state, &team, "lead").await,
            "inside the settle window"
        );

        // Backdate the stamp past the window — the only way to age it without
        // sleeping in a test.
        let aged = chrono::Utc::now().timestamp() - STOPPED_SETTLE_SECS - 1;
        sqlx::query("UPDATE session_runtime SET last_status_at = ? WHERE name = ?")
            .bind(aged)
            .bind("lead")
            .execute(&state.pool)
            .await
            .unwrap();
        assert!(
            should_reconcile_host(&state, &team, "lead").await,
            "settled stopped → reconcile"
        );

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Ported from Paul's branch (537a43827): the pure half of the ambiguity
    /// guard. Only claude sessions on one of the team's cwd candidates count,
    /// trailing-slash differences normalize away, and a team with no cwd
    /// candidate at all is not "ambiguous" — its host came from a stronger
    /// signal than cwd, so the guard has nothing to say about it.
    #[test]
    fn cwd_host_match_count_counts_only_claude_sessions_on_the_team_cwd() {
        let dir = "/home/p/projects/mobsters-united";
        let team = lead_cwd_team("session-abc", dir, "");
        let rows = sess(&[
            ("live-lead", dir, "claude"),
            ("stopped-sibling", &format!("{dir}/"), "claude"),
            ("a-shell", dir, "shell"),
            ("elsewhere", "/opt/other", "claude"),
        ]);
        let count = cwd_host_match_count(
            &team,
            rows.iter().map(|(n, d, p)| SessionRef { name: n, dir: d, provider: p }),
        );
        assert_eq!(count, 2, "two claude sessions share the cwd (the shell doesn't count)");

        let only_one = sess(&[("live-lead", dir, "claude"), ("elsewhere", "/opt/other", "claude")]);
        assert_eq!(
            cwd_host_match_count(
                &team,
                only_one.iter().map(|(n, d, p)| SessionRef { name: n, dir: d, provider: p }),
            ),
            1,
            "one claimant → unambiguous",
        );

        let no_cwd = lead_cwd_team("session-xyz", "", "");
        assert_eq!(
            cwd_host_match_count(
                &no_cwd,
                rows.iter().map(|(n, d, p)| SessionRef { name: n, dir: d, provider: p }),
            ),
            0,
            "no cwd candidates → not ambiguous (the host came from a stronger signal)",
        );
    }

    /// THE mis-attribution guard, end to end. A settled-stopped host is ALWAYS
    /// attributed by cwd, and `match_host_by_cwd` takes the FIRST claude session
    /// with that dir in list order — so a stopped sibling sharing the directory
    /// can be handed a running lead's team. Reconciling there would empty a LIVE
    /// team's roster and let `drop_rosterless` delete its card. The positive
    /// control in the same test proves the guard is not a blanket off-switch: the
    /// identical team on a cwd only ONE session claims still reconciles.
    ///
    /// Ported from Paul's branch (537a43827) onto our display filter; the fixture
    /// uses `seed_session_in` (a pure `db::sessions::create`) rather than his
    /// service-layer helper, which would spawn the status + deliver loops that
    /// race the very `last_status` column this gate reads.
    #[tokio::test]
    async fn reconcile_skips_when_two_claude_sessions_share_the_team_cwd() {
        let (state, dir) = test_state().await;
        let shared = "/work/shared";

        // Two claude sessions on the SAME dir: the stopped one is what a cwd
        // attribution can wrongly hand the running one's team to.
        seed_session_in(&state, "stopped-sibling", shared).await;
        seed_session_in(&state, "running-lead", shared).await;
        for name in ["stopped-sibling", "running-lead"] {
            db::sessions::ensure_runtime(&state.pool, name, "tok").await.unwrap();
            db::sessions::set_last_status(&state.pool, name, "stopped").await.unwrap();
        }
        let aged = chrono::Utc::now().timestamp() - STOPPED_SETTLE_SECS - 1;
        sqlx::query("UPDATE session_runtime SET last_status_at = ?")
            .bind(aged)
            .execute(&state.pool)
            .await
            .unwrap();

        let ambiguous = lead_cwd_team("sq", shared, "");
        assert!(
            !should_reconcile_host(&state, &ambiguous, "stopped-sibling").await,
            "two claude sessions claim this cwd → the attribution is a coin flip, reconcile nothing",
        );

        // Positive control: the same settled-stopped host on a cwd only it
        // claims still reconciles, so the guard has not turned the feature off.
        seed_session_in(&state, "solo", "/work/solo").await;
        db::sessions::ensure_runtime(&state.pool, "solo", "tok").await.unwrap();
        db::sessions::set_last_status(&state.pool, "solo", "stopped").await.unwrap();
        sqlx::query("UPDATE session_runtime SET last_status_at = ? WHERE name = ?")
            .bind(aged)
            .bind("solo")
            .execute(&state.pool)
            .await
            .unwrap();
        let solo = lead_cwd_team("sq2", "/work/solo", "");
        assert!(
            should_reconcile_host(&state, &solo, "solo").await,
            "one claimant → unambiguous, reconcile as before",
        );

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }
}
