//! Follow-up after an owner-approved Claude account switch.
//!
//! When the owner moves a host's Claude login to another account and the
//! orchestrator restarts the running sessions with their conversation, Claude
//! Code leaves two kinds of screen behind, and neither is something an agent may
//! answer:
//!
//! * **"This session belongs to another account"** with `Exit Claude Code` /
//!   `Change login` / `Copy to <account> and continue`. supermux treats it as a
//!   login, so the session is frozen for every automatic writer (see
//!   [`super::login`]) and agents' keys are refused.
//! * **The limit menu** (`/rate-limit-options`): `Stop and wait for limit to
//!   reset` / `Wait here, then continue automatically at …` / `Switch to usage
//!   credits`.
//!
//! `POST /api/account-switch/followup {to, sessions, ask}` answers exactly those
//! two screens for the named sessions, and nothing else:
//!
//! * the account dialog only when it says `Logged in as <to>` AND offers exactly
//!   `Copy to <to> and continue`; then that option, and the freeze is lifted once
//!   the dialog is gone;
//! * the limit menu: it is a leftover of the OLD account's limit (the session
//!   is still running on that login), so it is closed with Escape and the
//!   result is `dismissed`. The caller (the orchestrator) then restarts the
//!   session on the current login and calls again for any account dialog.
//!   Nothing in the menu is ever chosen, so `usage credits` never;
//! * anything else on screen: nothing is typed, and the reply says why.
//!
//! Who may call it: the owner bearer, or the separate follow-up token whose
//! SHA-256 (hex) sits in `<data_dir>/account-switch-followup.sha256`. That token
//! opens this one route and no other; an agent's hook token never works here.
//! Every decision lands in the audit log with the caller and the approval id.

use axum::{extract::State, http::HeaderMap, routing::post, Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

use crate::error::AppError;
use crate::state::AppState;

pub fn router_for(state: AppState) -> Router {
    Router::new()
        .route("/api/account-switch/followup", post(followup_handler))
        .with_state(state)
}

/// The file holding the SHA-256 (hex) of the follow-up token, in the data dir.
pub const TOKEN_HASH_FILE: &str = "account-switch-followup.sha256";

const ACCOUNT_HEADER: &str = "This session belongs to another account";
const LOGGED_IN_AS: &str = "Logged in as";
const LIMIT_HEADER: &str = "What do you want to do?";
const LIMIT_STOP: &str = "Stop and wait for limit to reset";
const CONFIRM_FOOTER: &str = "enter to confirm";
/// A dialog must sit this close to the bottom of the screen to be the live one.
const BOTTOM_WINDOW: usize = 30;

/// One selectable menu as it is drawn: the option labels (a wrapped label is
/// joined back into one line) and the row the caret `❯` is on.
#[derive(Debug, Clone, PartialEq)]
pub struct Menu {
    pub options: Vec<String>,
    pub caret: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Screen {
    Account { logged_in_as: String, menu: Menu },
    Limit(Menu),
}

/// Read the live dialog at the bottom of `capture`, if it is one of the two.
pub fn read_screen(capture: &str) -> Option<Screen> {
    let lines: Vec<&str> = capture.lines().collect();
    let tail_start = lines.len().saturating_sub(BOTTOM_WINDOW);
    let tail = &lines[tail_start..];
    if let Some(h) = tail.iter().rposition(|l| l.trim() == ACCOUNT_HEADER) {
        return read_account(&tail[h + 1..]);
    }
    if let Some(h) = tail.iter().rposition(|l| l.trim() == LIMIT_HEADER) {
        let menu = read_menu(&tail[h + 1..], true)?;
        if menu.options.iter().any(|o| o.starts_with(LIMIT_STOP)) {
            return Some(Screen::Limit(menu));
        }
    }
    None
}

fn read_account(after_header: &[&str]) -> Option<Screen> {
    let at = after_header.iter().position(|l| l.trim_start().starts_with(LOGGED_IN_AS))?;
    let logged_in_as = after_header[at].trim_start()[LOGGED_IN_AS.len()..].trim().to_string();
    if logged_in_as.is_empty() || logged_in_as.contains(char::is_whitespace) {
        return None;
    }
    let menu = read_menu(&after_header[at + 1..], false)?;
    Some(Screen::Account { logged_in_as, menu })
}

/// Options between the header block and the `enter to confirm` footer. With
/// `numbered`, a label starts with `N. ` and an unnumbered row continues the
/// previous label (a wrapped line); without it every row is one label.
fn read_menu(rows: &[&str], numbered: bool) -> Option<Menu> {
    let footer = rows.iter().position(|l| l.trim_start().starts_with(CONFIRM_FOOTER))?;
    // The LIVE dialog is the last thing drawn: below its footer only the pane's
    // separator rows may follow. Anything else means the dialog is old output
    // that the agent's prompt has already replaced.
    if rows[footer + 1..].iter().any(|l| {
        let t = l.trim();
        !t.is_empty() && !t.starts_with('─')
    }) {
        return None;
    }
    let mut options: Vec<String> = Vec::new();
    let mut caret = None;
    for row in &rows[..footer] {
        let t = row.trim();
        if t.is_empty() || t.chars().all(|c| c == '─') {
            continue;
        }
        let (has_caret, rest) = match t.strip_prefix('❯') {
            Some(r) => (true, r.trim_start()),
            None => (false, t),
        };
        if numbered {
            match strip_number(rest) {
                Some(label) => {
                    if has_caret {
                        caret = Some(options.len());
                    }
                    options.push(label.to_string());
                }
                None => match options.last_mut() {
                    Some(last) => {
                        last.push(' ');
                        last.push_str(rest);
                    }
                    None => return None,
                },
            }
        } else {
            if has_caret {
                caret = Some(options.len());
            }
            options.push(rest.to_string());
        }
    }
    let caret = caret?;
    (!options.is_empty()).then_some(Menu { options, caret })
}

fn strip_number(s: &str) -> Option<&str> {
    let (num, rest) = s.split_once(". ")?;
    (!num.is_empty() && num.chars().all(|c| c.is_ascii_digit())).then(|| rest.trim())
}

/// The keys that move the caret from `from` to `to` and confirm.
pub fn keys_to(from: usize, to: usize) -> Vec<&'static str> {
    let mut keys = Vec::new();
    if to > from {
        keys.extend(std::iter::repeat("Down").take(to - from));
    } else {
        keys.extend(std::iter::repeat("Up").take(from - to));
    }
    keys.push("Enter");
    keys
}

/// What to do with one session's screen, decided without I/O.
#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    /// Move to option `target` (from `caret`) and confirm.
    Choose { caret: usize, target: usize },
    /// Close the limit menu with Escape; the caller restarts the session.
    Dismiss,
    Skip(String),
}

pub fn plan(screen: Option<&Screen>, to: &str) -> Plan {
    match screen {
        Some(Screen::Account { logged_in_as, menu }) => {
            if logged_in_as != to {
                return Plan::Skip("the session is logged in as another account than the approved one".into());
            }
            let want = format!("Copy to {to} and continue");
            match menu.options.iter().position(|o| *o == want) {
                Some(target) => Plan::Choose { caret: menu.caret, target },
                None => Plan::Skip("the dialog does not offer 'Copy to <account> and continue' for the approved account".into()),
            }
        }
        Some(Screen::Limit(_)) => Plan::Dismiss,
        None => Plan::Skip("neither the account dialog nor the limit menu is on screen".into()),
    }
}

#[derive(Debug, Deserialize)]
struct Body {
    to: String,
    sessions: Vec<String>,
    #[serde(default)]
    ask: Option<String>,
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    let v = headers.get(axum::http::header::AUTHORIZATION)?.to_str().ok()?.trim();
    let t = v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer "))?.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// `owner` for the owner bearer, `followup-token` for the scoped token.
fn authorize(state: &AppState, headers: &HeaderMap) -> Result<&'static str, AppError> {
    let Some(token) = bearer(headers) else {
        return Err(AppError::Unauthorized);
    };
    if crate::auth::token_matches(&state.config.auth_token, &token) {
        return Ok("owner");
    }
    let path = state.config.data_dir.join(TOKEN_HASH_FILE);
    if let Ok(expected) = std::fs::read_to_string(&path) {
        let expected = expected.trim();
        if expected.len() == 64
            && crate::auth::token_matches(expected, &crate::auth_human::sha256_hex(&token))
        {
            return Ok("followup-token");
        }
    }
    Err(AppError::Unauthorized)
}

async fn followup_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Body>,
) -> Result<Json<Value>, AppError> {
    let caller = authorize(&state, &headers)?;
    let to = body.to.trim().to_string();
    if to.is_empty() || to.len() > 200 || to.contains(char::is_whitespace) {
        return Err(AppError::BadRequest("`to` must be the account label as Claude shows it".into()));
    }
    if body.sessions.is_empty() || body.sessions.len() > 200 {
        return Err(AppError::BadRequest("`sessions` must list 1 to 200 sessions".into()));
    }
    let ask = body.ask.unwrap_or_default();
    let mut results = Vec::with_capacity(body.sessions.len());
    for name in &body.sessions {
        let (result, reason) = follow_one(&state, name, &to).await;
        let _ = crate::db::audit::log(
            &state.pool,
            &format!("account-switch:{caller}"),
            "session.account_switch_followup",
            name,
            json!({ "to": to, "ask": ask, "result": result, "reason": reason }),
        )
        .await;
        results.push(json!({ "session": name, "result": result, "reason": reason }));
    }
    Ok(Json(json!({ "ok": true, "data": results })))
}

/// `(result, reason)`; result is `copied`, `dismissed` or `skipped`.
async fn follow_one(state: &AppState, name: &str, to: &str) -> (&'static str, String) {
    match crate::db::sessions::exists(&state.pool, name).await {
        Ok(true) => {}
        Ok(false) => return ("skipped", "no such session".into()),
        Err(e) => return ("skipped", format!("session lookup failed: {e}")),
    }
    let capture = match super::lifecycle::peek(state, name, 80).await {
        Ok(c) => c,
        Err(e) => return ("skipped", format!("could not read the screen: {e}")),
    };
    let screen = read_screen(&capture);
    match plan(screen.as_ref(), to) {
        Plan::Skip(reason) => ("skipped", reason),
        Plan::Choose { caret, target } => match copy(state, name, caret, target).await {
            Ok(()) => ("copied", String::new()),
            Err(reason) => ("skipped", reason),
        },
        Plan::Dismiss => {
            if let Err(e) = press(state, name, vec!["Escape"]).await {
                return ("skipped", format!("could not close the limit menu: {e}"));
            }
            if wait_until(state, name, |s| !matches!(s, Some(Screen::Limit(_)))).await {
                ("dismissed", String::new())
            } else {
                ("skipped", "Escape was sent but the limit menu is still on screen".into())
            }
        }
    }
}

async fn copy(state: &AppState, name: &str, caret: usize, target: usize) -> Result<(), String> {
    let rt = state
        .runtime_for(name)
        .await
        .map_err(|e| format!("no runtime: {e}"))?;
    if !rt.alive().await {
        return Err("session is not running".into());
    }
    let lock = state.lock_for(name);
    let _guard = lock.lock().await;
    let mut at = caret;
    while at != target {
        let (key, next) = if target > at { ("Down", at + 1) } else { ("Up", at - 1) };
        rt.send_key(key).await.map_err(|e| format!("could not send {key}: {e}"))?;
        let mut moved = false;
        for _ in 0..12 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let Ok(now) = super::lifecycle::peek(state, name, 80).await else { continue };
            if let Some(Screen::Account { menu, .. }) = read_screen(&now) {
                if menu.caret == next {
                    moved = true;
                    break;
                }
            }
        }
        if !moved {
            return Err(format!("after {key} the caret was not on option {next}; nothing was confirmed"));
        }
        at = next;
    }
    super::lifecycle::submit_gap_for(rt.as_ref()).await;
    rt.send_key("Enter").await.map_err(|e| format!("could not send Enter: {e}"))?;
    if !wait_until(state, name, |s| s.is_none()).await {
        return Err("Enter was sent but the account dialog is still on screen".into());
    }
    if rt.shell_is_foreground().await == Some(true) {
        return Err("the dialog is gone but Claude is no longer running in the pane".into());
    }
    super::login::unfreeze(name);
    Ok(())
}

/// Poll the screen (up to 10 s) until `done` holds for what is on it.
async fn wait_until(state: &AppState, name: &str, done: impl Fn(Option<&Screen>) -> bool) -> bool {
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let Ok(now) = super::lifecycle::peek(state, name, 80).await else { continue };
        if done(read_screen(&now).as_ref()) {
            return true;
        }
    }
    false
}

async fn press(state: &AppState, name: &str, keys: Vec<&'static str>) -> anyhow::Result<()> {
    let rt = state.runtime_for(name).await?;
    if !rt.alive().await {
        anyhow::bail!("session is not running");
    }
    let lock = state.lock_for(name);
    let _guard = lock.lock().await;
    let last = keys.len().saturating_sub(1);
    for (i, key) in keys.iter().enumerate() {
        if i == last {
            super::lifecycle::submit_gap_for(rt.as_ref()).await;
        }
        rt.send_key(key).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACCOUNT: &str = "operator@example.com";

    fn account_screen(caret_row: usize, logged_in: &str) -> String {
        let opts = ["Exit Claude Code", "Change login", &format!("Copy to {ACCOUNT} and continue")];
        let mut s = String::from(
            "✻ Sautéed for 15s · done Wednesday 2:15 PM\n  ⎿  You've hit your weekly limit · resets Dec 17, 12pm (Europe/Amsterdam)\n────────────────────────────────────────\n  This session belongs to another account\n  Started as    another account\n",
        );
        s.push_str(&format!("  Logged in as  {logged_in}\n"));
        for (i, o) in opts.iter().enumerate() {
            s.push_str(if i == caret_row { "  ❯ " } else { "    " });
            s.push_str(o);
            s.push('\n');
        }
        s.push_str("  enter to confirm · esc to exit\n──────────────────── Sanne-Support ─\n");
        s
    }

    const LIMIT: &str = "❯ /rate-limit-options\n────────────────────────────────────────────────────\n  What do you want to do?\n  ❯ 1. Stop and wait for limit to reset\n    2. Wait here, then continue automatically at\n       Dec 17, 12pm\n    3. Switch to usage credits\n  enter to confirm · esc to cancel\n──────────────────────────────────────── developer ─\n";

    #[test]
    fn reads_the_account_dialog() {
        let s = read_screen(&account_screen(0, ACCOUNT)).unwrap();
        let Screen::Account { logged_in_as, menu } = s else { panic!("not the account dialog") };
        assert_eq!(logged_in_as, ACCOUNT);
        assert_eq!(menu.caret, 0);
        assert_eq!(menu.options.len(), 3);
        assert_eq!(menu.options[2], format!("Copy to {ACCOUNT} and continue"));
    }

    #[test]
    fn copies_only_to_the_approved_account() {
        let s = read_screen(&account_screen(0, ACCOUNT));
        assert_eq!(plan(s.as_ref(), ACCOUNT), Plan::Choose { caret: 0, target: 2 });
        assert!(matches!(plan(s.as_ref(), "someone@else.example"), Plan::Skip(_)));
        let other = read_screen(&account_screen(0, "someone@else.example"));
        assert!(matches!(plan(other.as_ref(), ACCOUNT), Plan::Skip(_)), "logged in as another account");
        assert_eq!(keys_to(0, 2), vec!["Down", "Down", "Enter"]);
        let from_bottom = read_screen(&account_screen(2, ACCOUNT));
        assert_eq!(plan(from_bottom.as_ref(), ACCOUNT), Plan::Choose { caret: 2, target: 2 });
        assert_eq!(keys_to(2, 2), vec!["Enter"]);
    }

    #[test]
    fn the_limit_menu_is_closed_never_answered() {
        // It belongs to the OLD login: close it (the caller restarts the
        // session on the new one). Choosing any option (wait for that
        // account's reset, or usage credits) would be wrong.
        let s = read_screen(LIMIT).unwrap();
        let Screen::Limit(menu) = &s else { panic!("not the limit menu") };
        assert_eq!(menu.options[1], "Wait here, then continue automatically at Dec 17, 12pm", "a wrapped label is joined");
        assert_eq!(plan(Some(&s), ACCOUNT), Plan::Dismiss);
    }

    #[test]
    fn anything_else_is_left_alone() {
        let chrome_intro = "  Claude in Chrome\n  Claude can use Chrome through its extension.\n  enter to continue · esc to close\n";
        assert_eq!(read_screen(chrome_intro), None);
        assert!(matches!(plan(None, ACCOUNT), Plan::Skip(_)));
        let old = format!("{}\n{}", account_screen(0, ACCOUNT), "x\n".repeat(BOTTOM_WINDOW + 5));
        assert_eq!(read_screen(&old), None, "a dialog scrolled out of view is not the live one");
        let answered = format!("{}{}", account_screen(2, ACCOUNT), "────────\n❯ \n────────\n  ? for shortcuts\n");
        assert_eq!(read_screen(&answered), None, "a dialog with the prompt drawn below it is already answered");
        let unrelated_menu = "  What do you want to do?\n  ❯ 1. Yes\n    2. No\n  enter to confirm\n";
        assert_eq!(read_screen(unrelated_menu), None, "only the limit menu, not any question");
    }
}
