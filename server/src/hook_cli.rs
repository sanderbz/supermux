//! `supermux-message` / `-notify` / `-task` / `-schedule` — the bot→app hook CLIs.
//!
//! **Why these exist at all: permission prompts.** The four capability hooks
//! (`/api/hook/delegate`, `/api/hook/notify`, `/api/hook/board/*`,
//! `/api/hook/schedule/create`) were only ever reachable from a pane as a `curl`
//! line, and `Bash(curl …)` is exactly the shape Claude Code's auto-mode
//! classifier stops on: an unattended bot's message to a teammate hung on a
//! dialog nobody was there to answer. A named wrapper can be pre-approved
//! DETERMINISTICALLY instead — `Bash(supermux-message *)` in the per-session
//! `--settings` overlay skips the classifier entirely — which is the same trade
//! `supermux-memory` already made ([`crate::bot_memory::install_scripts`]).
//!
//! **They add no authority.** Each wrapper is an `exec` of THIS server binary
//! with the hidden `__hook-cli` subcommand; it reads `SUPERMUX_URL` /
//! `SUPERMUX_SESSION` / `SUPERMUX_HOOK_TOKEN` from the pane's own environment and
//! POSTs the SAME body the skill's `curl` posted, to the SAME endpoint, with the
//! SAME `X-Supermux-Hook-Token` header. The hook token already authorized those
//! routes, and every scope rule (own pane, own issue, same company) is enforced
//! server-side, so this is a spelling change, not a new door.
//!
//! The arg→(endpoint, body) mapping is [`plan`], a pure function, so the shape of
//! every call is testable without a server, a pane, or a token.

use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde_json::{json, Map, Value};

/// Header the wrappers set to the pane's `$SUPERMUX_HOOK_TOKEN` — the same one
/// `hooks.rs`, the board/scheduler hooks and the `$EDITOR` bridge use.
const HOOK_TOKEN_HEADER: &str = "X-Supermux-Hook-Token";

/// Client-side cap on the one POST. Bounded so a wedged/unreachable server can
/// never hang the pane the bot is thinking in — but generous, because a
/// `supermux-message` to a STOPPED teammate makes the server wake that bot
/// first (`deliver_delegation` → `wake_for_send`), and that boot path budgets
/// well over half a minute (ready poll + background-session recovery). A cap
/// under that budget turned a delivered message into an "error" the bot then
/// re-sent — twice in the teammate's pane.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(180);

/// The wrapper names installed into `<data_dir>/bin`. ONE list: the installer
/// writes these, [`crate::sessions::connector_config`] allow-lists these, and
/// [`plan`] dispatches on these — so a fifth wrapper cannot be half-added.
pub const WRAPPERS: [&str; 5] = [
    "supermux-message",
    "supermux-notify",
    "supermux-task",
    "supermux-schedule",
    "supermux-browser",
];

/// One resolved call: which hook endpoint, and the exact JSON body to POST.
#[derive(Debug, PartialEq)]
pub struct Call {
    /// Path under the server base URL (always a `/api/hook/…` route).
    pub path: &'static str,
    /// The request body, `session` already set to the authenticated pane.
    pub body: Value,
}

/// Map one wrapper invocation to its endpoint + body. `cmd` is the wrapper name,
/// `argv` everything the user typed after it, `session` the pane's
/// `$SUPERMUX_SESSION` (which is what the hook token authenticates — a payload
/// can never name another session, so we always write it ourselves).
///
/// Every command also takes `--json <body>` as an escape hatch: for a payload
/// field the positional form does not cover (a schedule's `done_action`, say) the
/// bot hands over the whole object and we only stamp `session` into it.
pub fn plan(cmd: &str, argv: &[String], session: &str) -> Result<Call> {
    match cmd {
        "supermux-message" => plan_message(argv, session),
        "supermux-notify" => plan_notify(argv, session),
        "supermux-task" => plan_task(argv, session),
        "supermux-schedule" => plan_schedule(argv, session),
        "supermux-browser" => plan_browser(argv, session),
        other => Err(anyhow!(
            "unknown command '{other}' (expected one of: {})",
            WRAPPERS.join(", ")
        )),
    }
}

fn plan_browser(argv: &[String], session: &str) -> Result<Call> {
    if argv == ["list"] {
        return Ok(Call {
            path: "/api/hook/browser/tool",
            body: json!({"session":session,"tool":"extension_list","args":{}}),
        });
    }
    // Lent tabs of the shared browser (no MCP reconnect needed after an upgrade).
    match argv.first().map(String::as_str) {
        Some("tabs") if argv.len() == 1 => {
            return Ok(Call {
                path: "/api/hook/browser/tool",
                body: json!({"session":session,"tool":"list_tabs","args":{}}),
            });
        }
        Some("type") if argv.len() == 4 => {
            return Ok(Call {
                path: "/api/hook/browser/tool",
                body: json!({"session":session,"tool":"type",
                    "args":{"tab":argv[1],"selector":argv[2],"text":argv[3]}}),
            });
        }
        Some("type") if argv.len() == 3 && argv[1] == "--json" => {
            let mut args: Value = serde_json::from_str(&argv[2])
                .map_err(|e| anyhow!("--json is not valid JSON: {e}"))?;
            let obj = args.as_object_mut().ok_or_else(|| anyhow!("--json must be an object"))?;
            obj.remove("session");
            return Ok(Call {
                path: "/api/hook/browser/tool",
                body: json!({"session":session,"tool":"type","args":args}),
            });
        }
        Some("type") => return Err(anyhow!("usage: supermux-browser type <tab> <selector> <text> | type --json '{{\"tab\":\"tb_…\",\"selector\":\"…\",\"text\":\"…\",\"key\":\"Enter\"}}'")),
        _ => {}
    }
    // "All my agents": pick up a tab of the owner's Chrome, or open one.
    let tab_call = |args: Value| Call {
        path: "/api/hook/browser/tool",
        body: json!({"session":session,"tool":"tab","args":args}),
    };
    let pick = |what: &str| match what.parse::<i64>() {
        Ok(id) => json!({"tab_id":id}),
        Err(_) => json!({"match":what}),
    };
    match (argv.first().map(String::as_str), argv.len()) {
        (Some("open"), 2) => return Ok(tab_call(json!({"url":argv[1]}))),
        (Some("open"), 3) if argv[1] == "--front" => {
            return Ok(tab_call(json!({"url":argv[2],"active":true})));
        }
        (Some("use"), 2) => return Ok(tab_call(pick(&argv[1]))),
        (Some("front"), 2) => {
            let mut args = pick(&argv[1]);
            args["active"] = json!(true);
            return Ok(tab_call(args));
        }
        (Some("close"), 2) => {
            let id = argv[1].parse::<i64>().map_err(|_| anyhow!("usage: supermux-browser close <tab_id>"))?;
            return Ok(tab_call(json!({"tab_id":id,"close":true})));
        }
        (Some("secret"), _) => {
            // supermux-browser secret <target> --selector <css> --to <path> [--overwrite]
            let usage = || anyhow!("usage: supermux-browser secret <target> --selector <css> --to <path> [--overwrite]");
            let target = argv.get(1).filter(|t| !t.starts_with("--")).ok_or_else(usage)?;
            let (mut selector, mut to, mut overwrite) = (None, None, false);
            let mut i = 2;
            while i < argv.len() {
                match argv[i].as_str() {
                    "--selector" => { selector = argv.get(i + 1).cloned(); i += 2; }
                    "--to" => { to = argv.get(i + 1).cloned(); i += 2; }
                    "--overwrite" => { overwrite = true; i += 1; }
                    _ => return Err(usage()),
                }
            }
            let (Some(selector), Some(to)) = (selector, to) else { return Err(usage()) };
            return Ok(Call {
                path: "/api/hook/browser/tool",
                body: json!({"session":session,"tool":"field_to_file","args":{"target":target,"selector":selector,"to":to,"overwrite":overwrite}}),
            });
        }
        (Some("open" | "use" | "front" | "close"), _) => {
            return Err(anyhow!("usage: supermux-browser use <tab_id|host|part of URL> | front <tab_id|host> | open [--front] <url> | close <tab_id>"));
        }
        _ => {}
    }
    let mut args = json_escape_hatch(argv, session)?.ok_or_else(|| anyhow!("{}", "usage: supermux-browser list | use <tab_id|host> | front <tab_id|host> | open [--front] <url> | close <tab_id> | secret <target> --selector <css> --to <path> | tabs | type <tab> <selector> <text> | --json '{\"target\":\"…\",\"steps\":[{\"action\":\"snapshot\"}]}'"))?;
    args.as_object_mut().unwrap().remove("session");
    Ok(Call {
        path: "/api/hook/browser/tool",
        body: json!({"session":session,"tool":"actions","args":args}),
    })
}

/// `supermux-message <teammate> <prompt…>` → `/api/hook/delegate`.
fn plan_message(argv: &[String], session: &str) -> Result<Call> {
    const USAGE: &str = "usage: supermux-message <teammate> <prompt…>";
    if let Some(body) = json_escape_hatch(argv, session)? {
        return Ok(Call { path: "/api/hook/delegate", body });
    }
    let (to, rest) = argv
        .split_first()
        .ok_or_else(|| anyhow!("a teammate name is required — {USAGE}"))?;
    if rest.is_empty() {
        return Err(anyhow!("a prompt is required — {USAGE}"));
    }
    Ok(Call {
        path: "/api/hook/delegate",
        body: json!({ "session": session, "to": to, "prompt": rest.join(" ") }),
    })
}

/// `supermux-notify <message…> [--title <t>]` → `/api/hook/notify`.
///
/// The endpoint requires a non-empty `title`; the natural thing a bot types is
/// the sentence, so the positional words are the BODY and the title defaults to
/// this bot's own name — which is precisely what the human needs on a lock
/// screen to know who is pinging ("acme-a — the 08:00 release went green").
fn plan_notify(argv: &[String], session: &str) -> Result<Call> {
    const USAGE: &str = "usage: supermux-notify <message…> [--title <title>]";
    if let Some(body) = json_escape_hatch(argv, session)? {
        return Ok(Call { path: "/api/hook/notify", body });
    }
    // `--title` is recognised in the leading position only, so a message that
    // mentions the flag stays a message.
    let (title, words): (Option<String>, Vec<&str>) = match argv.first().map(String::as_str) {
        Some("--title") => (
            Some(
                argv.get(1)
                    .ok_or_else(|| anyhow!("--title needs a value — {USAGE}"))?
                    .clone(),
            ),
            argv.iter().skip(2).map(String::as_str).collect(),
        ),
        _ => (None, argv.iter().map(String::as_str).collect()),
    };
    if words.is_empty() {
        return Err(anyhow!("a message is required — {USAGE}"));
    }
    Ok(Call {
        path: "/api/hook/notify",
        body: json!({
            "session": session,
            "title": title.unwrap_or_else(|| session.to_string()),
            "body": words.join(" "),
        }),
    })
}

/// `supermux-task <comment|done|needs-input|check|link> …` → `/api/hook/board/*`.
fn plan_task(argv: &[String], session: &str) -> Result<Call> {
    const USAGE: &str = "usage: supermux-task done | needs-input <question…> | comment <text…> | check <item_id> [off] | link pr|commit <ref> [label…]";
    let (sub, rest) = argv
        .split_first()
        .ok_or_else(|| anyhow!("a subcommand is required — {USAGE}"))?;
    // The endpoint is chosen by the SUBCOMMAND, so `--json` rides behind it
    // (`supermux-task comment --json '{"body":"…"}'`), unlike the single-endpoint
    // wrappers where it can stand alone.
    let path = match sub.as_str() {
        "comment" => "/api/hook/board/comment",
        "done" => "/api/hook/board/status",
        "needs-input" => "/api/hook/board/needs-input",
        "check" => "/api/hook/board/check",
        "link" => "/api/hook/board/link",
        other => return Err(anyhow!("unknown subcommand '{other}' — {USAGE}")),
    };
    if let Some(body) = json_escape_hatch(rest, session)? {
        return Ok(Call { path, body });
    }
    let body = match sub.as_str() {
        "comment" => {
            if rest.is_empty() {
                return Err(anyhow!("comment needs text — {USAGE}"));
            }
            json!({ "session": session, "body": rest.join(" ") })
        }
        // `done` is the status hook with the one status an agent reaches for at
        // the end of its task; any other column is the human's move on the board.
        "done" => json!({ "session": session, "status": "done" }),
        "needs-input" => {
            if rest.is_empty() {
                return Err(anyhow!("needs-input needs a question — {USAGE}"));
            }
            json!({ "session": session, "question": rest.join(" ") })
        }
        "check" => {
            let id: i64 = rest
                .first()
                .ok_or_else(|| anyhow!("check needs an item id — {USAGE}"))?
                .parse()
                .map_err(|_| anyhow!("check needs a NUMERIC item id — {USAGE}"))?;
            let done = match rest.get(1).map(String::as_str) {
                None => true,
                Some("off") => false,
                Some(other) => {
                    return Err(anyhow!("check's second argument is 'off' or nothing (got '{other}') — {USAGE}"))
                }
            };
            json!({ "session": session, "item_id": id, "done": done })
        }
        "link" => {
            let kind = rest
                .first()
                .ok_or_else(|| anyhow!("link needs a kind ('pr' or 'commit') — {USAGE}"))?;
            let r#ref = rest
                .get(1)
                .ok_or_else(|| anyhow!("link needs a ref — {USAGE}"))?;
            json!({
                "session": session,
                "kind": kind,
                "ref": r#ref,
                "label": rest.get(2..).unwrap_or(&[]).join(" "),
            })
        }
        _ => unreachable!("the subcommand was validated above"),
    };
    Ok(Call { path, body })
}

/// `supermux-schedule <title> <schedule_expr> <prompt…>` → `/api/hook/schedule/create`.
/// Those three are the whole of what the create handler requires; anything else
/// it accepts (`done_action`, a step chain) goes through `--json`.
///
/// `list`, `disable <id>`, `enable <id>`, `delete <id>` and
/// `edit <id> title|expr|prompt <value…>` manage the session's own workflows.
/// The short ones match only at their exact arity, so a create whose title
/// happens to be "list" (three or more arguments) stays a create; `edit` needs
/// one of its three field names in the third place.
fn plan_schedule(argv: &[String], session: &str) -> Result<Call> {
    const USAGE: &str =
        "usage: supermux-schedule <title> <schedule_expr> <prompt…>   (e.g. supermux-schedule 'Deploy check' 'every weekday at 08:00' Check the 08:00 deploy)\n       supermux-schedule list | disable <id> | enable <id> | delete <id>\n       supermux-schedule edit <id> title|expr|prompt <new value…>";
    if let Some(body) = json_escape_hatch(argv, session)? {
        return Ok(Call { path: "/api/hook/schedule/create", body });
    }
    match (argv.first().map(String::as_str), argv.len()) {
        (Some("list"), 1) => {
            return Ok(Call { path: "/api/hook/workflow/list", body: json!({ "session": session }) })
        }
        (Some(verb @ ("disable" | "delete")), 2) => {
            let path = if verb == "disable" {
                "/api/hook/workflow/disable"
            } else {
                "/api/hook/workflow/delete"
            };
            return Ok(Call { path, body: json!({ "session": session, "id": argv[1] }) });
        }
        (Some("enable"), 2) => {
            return Ok(Call {
                path: "/api/hook/workflow/update",
                body: json!({ "session": session, "id": argv[1], "enabled": true }),
            });
        }
        (Some("edit"), n) if n >= 4 && matches!(argv[2].as_str(), "title" | "expr" | "prompt") => {
            let field = match argv[2].as_str() {
                "title" => "title",
                "expr" => "schedule_expr",
                _ => "prompt",
            };
            let mut body = json!({ "session": session, "id": argv[1] });
            body[field] = json!(argv[3..].join(" "));
            return Ok(Call { path: "/api/hook/workflow/update", body });
        }
        _ => {}
    }
    let title = argv
        .first()
        .ok_or_else(|| anyhow!("a title is required — {USAGE}"))?;
    let expr = argv
        .get(1)
        .ok_or_else(|| anyhow!("a schedule expression is required — {USAGE}"))?;
    let prompt = argv.get(2..).unwrap_or(&[]);
    if prompt.is_empty() {
        return Err(anyhow!("a prompt is required — {USAGE}"));
    }
    Ok(Call {
        path: "/api/hook/schedule/create",
        body: json!({
            "session": session,
            "title": title,
            "schedule_expr": expr,
            "prompt": prompt.join(" "),
        }),
    })
}

/// The shared `--json <body>` escape hatch. Returns the parsed object with
/// `session` STAMPED to the authenticated pane (never taken from the payload —
/// the hook token binds it anyway, so a bot's own `session` field could only ever
/// 401), or `None` when the caller used the positional form.
fn json_escape_hatch(argv: &[String], session: &str) -> Result<Option<Value>> {
    // Leading position only: a prompt that merely MENTIONS `--json` ("explain
    // the --json flag") must stay a prompt.
    if argv.first().map(String::as_str) != Some("--json") {
        return Ok(None);
    }
    let i = 0;
    let raw = argv
        .get(i + 1)
        .ok_or_else(|| anyhow!("--json needs a JSON object"))?;
    let parsed: Value = serde_json::from_str(raw).map_err(|e| anyhow!("--json is not valid JSON: {e}"))?;
    let mut obj: Map<String, Value> = match parsed {
        Value::Object(o) => o,
        _ => return Err(anyhow!("--json must be a JSON object")),
    };
    obj.insert("session".to_string(), Value::String(session.to_string()));
    Ok(Some(Value::Object(obj)))
}

/// Whether `url` names this box's own loopback listener (`127.0.0.1`, `::1`,
/// `localhost`) — the only case where a self-signed cert is acceptable.
fn is_loopback_url(url: &str) -> bool {
    let rest = url
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.trim_start_matches('[');
    let host = host
        .rsplit_once(':')
        .filter(|(h, port)| !h.contains(':') || h.ends_with(']'))
        .map(|(h, _)| h)
        .unwrap_or(host)
        .trim_end_matches(']');
    matches!(host, "127.0.0.1" | "::1" | "localhost")
}

/// Install (idempotently) one wrapper per [`WRAPPERS`] entry into
/// `<data_dir>/bin`, each an `exec` of the running server binary with the hidden
/// `__hook-cli` subcommand — so a wrapper is always version-matched to the server
/// that installed it, exactly like `supermux-memory`.
///
/// Best-effort: a write failure is logged and costs a bot the deterministic grant
/// (it falls back to the `curl` in the skill, prompt and all), never the server.
pub fn install_scripts(data_dir: &Path) {
    let bin_dir = data_dir.join("bin");
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "supermux-server".to_string());
    // The `headersHelper` wrapper rides the same install but is NOT in
    // [`WRAPPERS`]: Claude Code runs it for a brokered MCP server, the bot never
    // types it, so it gets no `Bash(…)` allow rule.
    for name in WRAPPERS.iter().copied().chain([crate::connectors::oauth_code::HEADERS_HELPER_WRAPPER]) {
        let path = bin_dir.join(name);
        let body = format!("#!/bin/sh\nexec \"{exe}\" __hook-cli {name} \"$@\"\n");
        if let Err(e) = crate::bot_memory::write_executable(&bin_dir, &path, &body) {
            tracing::warn!(path = %path.display(), error = %e, "could not install the {name} hook wrapper");
        }
    }
}

/// The `__hook-cli <name> …` subcommand body, dispatched from `main` before any
/// server boot (no DB, no listener) — the `__memory-save` discipline. Prints the
/// hook's response body on success; on a non-2xx (or a missing env / bad args)
/// it returns an `Err` the caller prints and exits non-zero on, so `set -e`-style
/// agent scripts and the pane's own eyes both see the failure.
pub async fn run(argv: &[String]) -> Result<()> {
    let cmd = argv
        .first()
        .cloned()
        .ok_or_else(|| anyhow!("__hook-cli needs a command name"))?;
    // `<wrapper> --version`: which supermux this box runs. Offline (no env, no
    // POST), so a bot can check it before relying on a feature its skill
    // describes. The wrapper execs the installed binary, so this is that build.
    if argv.get(1..) == Some(&["--version".to_string()][..]) {
        println!("{}", version_line());
        return Ok(());
    }
    if cmd == crate::connectors::oauth_code::HEADERS_HELPER_WRAPPER {
        return run_headers_helper(argv.get(1..).unwrap_or(&[]))
            .await
            .map_err(|e| anyhow!("{cmd}: {e}"));
    }
    run_inner(&cmd, argv.get(1..).unwrap_or(&[]))
        .await
        .map_err(|e| anyhow!("{cmd}: {e}"))
}

/// Client cap for the `headersHelper` call. Claude Code gives a helper about
/// ten seconds; a refresh is one token-endpoint round trip, so stay under that.
const HEADERS_HELPER_TIMEOUT: Duration = Duration::from_secs(8);

/// `supermux-mcp-headers <connector_id>` — Claude Code's `headersHelper` for a
/// brokered-OAuth MCP server. Prints ONLY the headers object on stdout (that is
/// the helper contract); every failure goes to stderr with a non-zero exit, and
/// Claude Code then keeps the static launch header.
async fn run_headers_helper(argv: &[String]) -> Result<()> {
    let [connector] = argv else {
        return Err(anyhow!("usage: {} <connector_id>", crate::connectors::oauth_code::HEADERS_HELPER_WRAPPER));
    };
    let url = env_required("SUPERMUX_URL")?;
    let session = env_required("SUPERMUX_SESSION")?;
    let token = env_required("SUPERMUX_HOOK_TOKEN")?;
    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(is_loopback_url(&url))
        .timeout(HEADERS_HELPER_TIMEOUT)
        .build()
        .map_err(|e| anyhow!("building http client: {e}"))?;
    let res = client
        .post(format!("{}/api/hook/mcp-token", url.trim_end_matches('/')))
        .header(HOOK_TOKEN_HEADER, &token)
        .json(&json!({ "session": session, "connector": connector }))
        .send()
        .await
        .map_err(|e| anyhow!("POST /api/hook/mcp-token: {e}"))?;
    let status = res.status();
    let text = res.text().await.map_err(|e| anyhow!("reading hook response: {e}"))?;
    if !status.is_success() {
        return Err(anyhow!("{status} from /api/hook/mcp-token — {text}"));
    }
    let value: Value = serde_json::from_str(&text).map_err(|e| anyhow!("unreadable answer: {e}"))?;
    let headers = value
        .get("headers")
        .filter(|h| h.is_object())
        .ok_or_else(|| anyhow!("answer carries no headers"))?;
    println!("{headers}");
    Ok(())
}

/// `supermux v0.7.9 (abc1234)` — the tag and short sha `build.rs` baked in.
fn version_line() -> String {
    let sha = crate::updates::version::CURRENT_SHA;
    format!("supermux {} ({})", crate::updates::version::CURRENT_TAG, &sha[..sha.len().min(7)])
}

/// Private per-invocation identity; callers cannot choose a different batch's
/// cancellation id through the CLI's JSON escape hatch.
fn prepare_browser_cancel(call: &mut Call) -> Result<Call> {
    let target = call.body["args"]["target"]
        .as_str()
        .ok_or_else(|| anyhow!("browser target is required"))?
        .to_owned();
    let request_id = format!("cli_{}", uuid::Uuid::new_v4().simple());
    call.body["args"]["request_id"] = json!(request_id);
    Ok(Call {
        path: call.path,
        body: json!({"session":call.body["session"],"tool":"cancel_actions","args":{"target":target,"request_id":request_id}}),
    })
}

async fn run_inner(cmd: &str, argv: &[String]) -> Result<()> {
    let url = env_required("SUPERMUX_URL")?;
    let session = env_required("SUPERMUX_SESSION")?;
    let token = env_required("SUPERMUX_HOOK_TOKEN")?;
    let mut call = plan(cmd, argv, &session)?;

    // Accept a self-signed cert ONLY when the URL is this box's own loopback
    // listener (the https self-signed bind) — the connection never leaves the
    // host, so there is nothing to verify. A remote pane gets `SUPERMUX_URL`
    // pointed at the Tailscale hostname or a reverse tunnel, and there the hook
    // token rides a real network: verify like the `curl -fsS` this replaces did.
    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(is_loopback_url(&url))
        .timeout(CLIENT_TIMEOUT)
        .build()
        .map_err(|e| anyhow!("building http client: {e}"))?;
    let cancel = if cmd == "supermux-browser" && call.body["tool"] == "actions" {
        Some(prepare_browser_cancel(&mut call)?)
    } else {
        None
    };
    let request = async {
        let res = client
            .post(format!("{}{}", url.trim_end_matches('/'), call.path))
            .header(HOOK_TOKEN_HEADER, &token)
            .json(&call.body)
            .send()
            .await
            .map_err(|e| {
                if cancel.is_some() {
                    anyhow!(
                        "browser batch outcome may be unknown; inspect before trying again: {e}"
                    )
                } else {
                    anyhow!("POST {}: {e}", call.path)
                }
            })?;
        let status = res.status();
        let text=res.text().await.map_err(|e| if cancel.is_some() {anyhow!("browser response was lost; outcome may be unknown; inspect before trying again: {e}")} else {anyhow!("reading hook response: {e}")})?;
        Ok::<_, anyhow::Error>((status, text))
    };
    let (status, text) = if let Some(cancel) = &cancel {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = request => result?,
            _ = async { tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} } } => {
                let _ = client.post(format!("{}{}",url.trim_end_matches('/'),cancel.path))
                    .header(HOOK_TOKEN_HEADER,&token).json(&cancel.body).timeout(Duration::from_secs(5)).send().await;
                return Err(anyhow!("browser batch interrupted; its outcome may be unknown; inspect the page before trying again"));
            }
        }
    } else {
        request.await?
    };
    if !status.is_success() {
        // The hook endpoints answer a refusal with a readable sentence; hand it
        // back verbatim so the agent can act on it instead of retrying blind.
        return Err(anyhow!("{status} from {} — {text}", call.path));
    }
    if cmd == "supermux-browser" {
        let mut value: Value = serde_json::from_str(&text)?;
        save_browser_images(&mut value, &std::env::temp_dir())?;
        println!("{}", value);
        if value["result"]["ok"] == false {
            return Err(anyhow!(
                "browser batch did not complete; inspect its result before retrying"
            ));
        }
    } else {
        println!("{text}");
    }
    Ok(())
}

/// CLI screenshots become private local files instead of base64 in agent text.
fn save_browser_images(value: &mut Value, root: &Path) -> Result<()> {
    use base64::Engine;
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    match value {
        Value::Array(items) => {
            for item in items {
                save_browser_images(item, root)?;
            }
        }
        Value::Object(object) => {
            if let Some(data) = object.get("data_base64").and_then(Value::as_str) {
                if object.get("mime").and_then(Value::as_str) == Some("image/png") {
                    if data.len() > 6 * 1024 * 1024 {
                        return Err(anyhow!("browser screenshot is too large"));
                    }
                    let bytes = base64::engine::general_purpose::STANDARD.decode(data)?;
                    if bytes.len() > 4 * 1024 * 1024 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                        return Err(anyhow!("invalid browser screenshot"));
                    }
                    let dir = root.join(format!("supermux-browser-{}", uuid::Uuid::new_v4()));
                    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
                    let path = dir.join("screenshot.png");
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&path)?;
                    file.write_all(&bytes)?;
                    object.remove("data_base64");
                    object.insert("path".into(), json!(path));
                }
            }
            for item in object.values_mut() {
                save_browser_images(item, root)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Read an env var, erroring if missing/empty. All three are injected per-pane by
/// `sessions::lifecycle`; a missing one means this is not a supermux pane.
fn env_required(key: &str) -> Result<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| anyhow!("{key} is not set (run this inside a supermux session)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn browser_interrupt_cancels_only_the_private_invocation_and_scoped_target() {
        let mut call = plan(
            "supermux-browser",
            &[
                "--json".into(),
                r#"{"target":"bct_owned","request_id":"not_trusted","steps":[{"action":"click"}]}"#
                    .into(),
            ],
            "agent",
        )
        .unwrap();
        let cancel = prepare_browser_cancel(&mut call).unwrap();
        assert_eq!(cancel.path, "/api/hook/browser/tool");
        assert_eq!(cancel.body["session"], "agent");
        assert_eq!(cancel.body["tool"], "cancel_actions");
        assert_eq!(cancel.body["args"]["target"], "bct_owned");
        assert_eq!(
            cancel.body["args"]["request_id"],
            call.body["args"]["request_id"]
        );
        assert!(cancel.body["args"]["request_id"]
            .as_str()
            .unwrap()
            .starts_with("cli_"));
        assert_ne!(cancel.body["args"]["request_id"], "not_trusted");
        assert_eq!(call.body["tool"], "actions");
    }

    #[test]
    fn browser_cli_types_into_a_lent_tab() {
        let tabs = plan("supermux-browser", &args(&["tabs"]), "alpha").unwrap();
        assert_eq!(tabs.body["tool"], "list_tabs");
        let typed = plan("supermux-browser", &args(&["type", "tb_1", "#a", "3253ND 66"]), "alpha").unwrap();
        assert_eq!(typed.path, "/api/hook/browser/tool");
        assert_eq!(typed.body, json!({"session":"alpha","tool":"type","args":{"tab":"tb_1","selector":"#a","text":"3253ND 66"}}));
        let json = plan("supermux-browser", &args(&["type", "--json", r#"{"tab":"tb_1","text":"x","key":"Enter","session":"beta"}"#]), "alpha").unwrap();
        assert_eq!(json.body["session"], "alpha");
        assert_eq!(json.body["args"], json!({"tab":"tb_1","text":"x","key":"Enter"}));
        assert!(plan("supermux-browser", &args(&["type", "tb_1"]), "alpha").is_err());
    }

    #[test]
    fn browser_cli_picks_up_or_opens_a_tab_of_the_owners_chrome() {
        let by_id = plan("supermux-browser", &args(&["use", "42"]), "alpha").unwrap();
        assert_eq!(by_id.body, json!({"session":"alpha","tool":"tab","args":{"tab_id":42}}));
        let by_host = plan("supermux-browser", &args(&["use", "business.facebook.com"]), "alpha").unwrap();
        assert_eq!(by_host.body["args"], json!({"match":"business.facebook.com"}));
        let open = plan("supermux-browser", &args(&["open", "https://ads.google.com/"]), "alpha").unwrap();
        assert_eq!(open.body["args"], json!({"url":"https://ads.google.com/"}));
        assert!(plan("supermux-browser", &args(&["use"]), "alpha").is_err());
        let front = plan("supermux-browser", &args(&["front", "42"]), "alpha").unwrap();
        assert_eq!(front.body["args"], json!({"tab_id":42,"active":true}));
        let close = plan("supermux-browser", &args(&["close", "42"]), "alpha").unwrap();
        assert_eq!(close.body["args"], json!({"tab_id":42,"close":true}));
        let opened = plan("supermux-browser", &args(&["open", "--front", "https://ads.google.com/"]), "alpha").unwrap();
        assert_eq!(opened.body["args"], json!({"url":"https://ads.google.com/","active":true}));
        assert!(plan("supermux-browser", &args(&["close", "ads.google.com"]), "alpha").is_err());
        let secret = plan("supermux-browser", &args(&["secret", "bct_1", "--selector", "#secret", "--to", "~/s/google.txt"]), "alpha").unwrap();
        assert_eq!(secret.body, json!({"session":"alpha","tool":"field_to_file","args":{"target":"bct_1","selector":"#secret","to":"~/s/google.txt","overwrite":false}}));
        assert!(plan("supermux-browser", &args(&["secret", "bct_1", "--to", "~/x"]), "alpha").is_err());
    }

    #[test]
    fn browser_cli_stamps_identity_and_writes_screenshots_as_private_files() {
        use base64::Engine;
        use std::os::unix::fs::PermissionsExt;
        let list = plan("supermux-browser", &args(&["list"]), "alpha").unwrap();
        assert_eq!(
            list.body,
            json!({"session":"alpha","tool":"extension_list","args":{}})
        );
        let call = plan(
            "supermux-browser",
            &args(&[
                "--json",
                r#"{"session":"victim","target":"bct_live","steps":[{"action":"snapshot"}]}"#,
            ]),
            "alpha",
        )
        .unwrap();
        assert_eq!(call.body["session"], "alpha");
        assert!(call.body["args"].get("session").is_none());
        let dir =
            std::env::temp_dir().join(format!("supermux-browser-cli-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let png = b"\x89PNG\r\n\x1a\nfixture";
        let mut reply = json!({"result":{"ok":true,"results":[{"mime":"image/png","data_base64":base64::engine::general_purpose::STANDARD.encode(png)}]}});
        save_browser_images(&mut reply, &dir).unwrap();
        assert!(reply["result"]["results"][0].get("data_base64").is_none());
        let path = Path::new(reply["result"]["results"][0]["path"].as_str().unwrap());
        assert_eq!(std::fs::read(path).unwrap(), png);
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn message_joins_the_prompt_and_sends_as_this_session() {
        let call = plan(
            "supermux-message",
            &args(&["billing-bot", "reconcile", "invoice", "#91"]),
            "acme-a",
        )
        .unwrap();
        assert_eq!(call.path, "/api/hook/delegate");
        assert_eq!(
            call.body,
            json!({ "session": "acme-a", "to": "billing-bot", "prompt": "reconcile invoice #91" })
        );
    }

    #[test]
    fn notify_titles_with_the_bot_name_unless_told_otherwise() {
        let call = plan("supermux-notify", &args(&["release", "is", "green"]), "acme-a").unwrap();
        assert_eq!(call.path, "/api/hook/notify");
        assert_eq!(
            call.body,
            json!({ "session": "acme-a", "title": "acme-a", "body": "release is green" })
        );
        // A leading `--title` wins, and its value never leaks into the body.
        let call = plan(
            "supermux-notify",
            &args(&["--title", "Deploy done", "release", "is", "green"]),
            "acme-a",
        )
        .unwrap();
        assert_eq!(
            call.body,
            json!({ "session": "acme-a", "title": "Deploy done", "body": "release is green" })
        );
    }

    #[test]
    fn task_maps_each_subcommand_to_its_board_endpoint() {
        let done = plan("supermux-task", &args(&["done"]), "acme-a").unwrap();
        assert_eq!(done.path, "/api/hook/board/status");
        assert_eq!(done.body, json!({ "session": "acme-a", "status": "done" }));

        let c = plan("supermux-task", &args(&["comment", "tests", "pass"]), "acme-a").unwrap();
        assert_eq!(c.path, "/api/hook/board/comment");
        assert_eq!(c.body, json!({ "session": "acme-a", "body": "tests pass" }));

        let n = plan("supermux-task", &args(&["needs-input", "drop", "the", "column?"]), "acme-a").unwrap();
        assert_eq!(n.path, "/api/hook/board/needs-input");
        assert_eq!(n.body, json!({ "session": "acme-a", "question": "drop the column?" }));

        let tick = plan("supermux-task", &args(&["check", "42"]), "acme-a").unwrap();
        assert_eq!(tick.path, "/api/hook/board/check");
        assert_eq!(tick.body, json!({ "session": "acme-a", "item_id": 42, "done": true }));
        let untick = plan("supermux-task", &args(&["check", "42", "off"]), "acme-a").unwrap();
        assert_eq!(untick.body, json!({ "session": "acme-a", "item_id": 42, "done": false }));

        let link = plan(
            "supermux-task",
            &args(&["link", "pr", "https://example.test/pull/1", "the", "fix"]),
            "acme-a",
        )
        .unwrap();
        assert_eq!(link.path, "/api/hook/board/link");
        assert_eq!(
            link.body,
            json!({
                "session": "acme-a",
                "kind": "pr",
                "ref": "https://example.test/pull/1",
                "label": "the fix",
            })
        );
    }

    #[test]
    fn schedule_takes_title_expression_then_prompt() {
        let call = plan(
            "supermux-schedule",
            &args(&["Deploy check", "every weekday at 08:00", "Check", "the", "deploy"]),
            "acme-a",
        )
        .unwrap();
        assert_eq!(call.path, "/api/hook/schedule/create");
        assert_eq!(
            call.body,
            json!({
                "session": "acme-a",
                "title": "Deploy check",
                "schedule_expr": "every weekday at 08:00",
                "prompt": "Check the deploy",
            })
        );
    }

    #[test]
    fn version_line_names_the_build() {
        let line = version_line();
        assert!(line.starts_with("supermux "), "{line}");
        assert!(line.contains(crate::updates::version::CURRENT_TAG), "{line}");
    }

    #[tokio::test]
    async fn dash_dash_version_answers_without_env_or_server() {
        // No SUPERMUX_* env is read: this must succeed in a bare shell.
        let argv = args(&["supermux-schedule", "--version"]);
        assert!(run(&argv).await.is_ok());
    }

    #[test]
    fn schedule_list_disable_and_delete_match_only_at_their_exact_arity() {
        let call = plan("supermux-schedule", &args(&["list"]), "acme-a").unwrap();
        assert_eq!(call.path, "/api/hook/workflow/list");
        assert_eq!(call.body, json!({ "session": "acme-a" }));

        let call = plan("supermux-schedule", &args(&["disable", "WF-1"]), "acme-a").unwrap();
        assert_eq!(call.path, "/api/hook/workflow/disable");
        assert_eq!(call.body, json!({ "session": "acme-a", "id": "WF-1" }));

        let call = plan("supermux-schedule", &args(&["delete", "WF-1"]), "acme-a").unwrap();
        assert_eq!(call.path, "/api/hook/workflow/delete");
        assert_eq!(call.body, json!({ "session": "acme-a", "id": "WF-1" }));

        // A create whose title is one of the verbs stays a create.
        let call = plan("supermux-schedule", &args(&["list", "in 20m", "Tidy", "up"]), "acme-a")
            .unwrap();
        assert_eq!(call.path, "/api/hook/schedule/create");
        assert_eq!(call.body["title"], json!("list"));
    }

    #[test]
    fn schedule_enable_and_edit_go_to_the_update_route() {
        let call = plan("supermux-schedule", &args(&["enable", "WF-1"]), "acme-a").unwrap();
        assert_eq!(call.path, "/api/hook/workflow/update");
        assert_eq!(call.body, json!({ "session": "acme-a", "id": "WF-1", "enabled": true }));

        for (field, key) in [("title", "title"), ("expr", "schedule_expr"), ("prompt", "prompt")] {
            let call = plan("supermux-schedule", &args(&["edit", "WF-1", field, "daily", "at", "9am"]), "acme-a")
                .unwrap();
            assert_eq!(call.path, "/api/hook/workflow/update", "{field}");
            assert_eq!(call.body, json!({ "session": "acme-a", "id": "WF-1", key: "daily at 9am" }), "{field}");
        }

        // Not one of the three fields: an ordinary create titled "edit".
        let call = plan("supermux-schedule", &args(&["edit", "in 20m", "Check", "it"]), "acme-a").unwrap();
        assert_eq!(call.path, "/api/hook/schedule/create");
        assert_eq!(call.body["title"], json!("edit"));
    }

    #[test]
    fn the_json_escape_hatch_always_stamps_the_authenticated_session() {
        // A field the positional form does not cover…
        let call = plan(
            "supermux-schedule",
            &args(&[
                "--json",
                r#"{"title":"CI","schedule_expr":"in 20m","prompt":"look","done_action":"notify"}"#,
            ]),
            "acme-a",
        )
        .unwrap();
        assert_eq!(call.path, "/api/hook/schedule/create");
        assert_eq!(call.body["done_action"], json!("notify"));
        assert_eq!(call.body["session"], json!("acme-a"));

        // …and a payload that names ANOTHER session is overwritten, never sent.
        let call = plan(
            "supermux-message",
            &args(&["--json", r#"{"session":"someone-else","to":"b","prompt":"hi"}"#]),
            "acme-a",
        )
        .unwrap();
        assert_eq!(call.body["session"], json!("acme-a"));

        // On the board wrappers the escape hatch rides BEHIND the subcommand,
        // because the subcommand is what picks the endpoint.
        let call = plan(
            "supermux-task",
            &args(&["comment", "--json", r#"{"body":"multi\nline"}"#]),
            "acme-a",
        )
        .unwrap();
        assert_eq!(call.path, "/api/hook/board/comment");
        assert_eq!(call.body, json!({ "session": "acme-a", "body": "multi\nline" }));
    }

    #[test]
    fn a_missing_argument_is_a_usage_error_not_a_half_built_call() {
        for (cmd, argv) in [
            ("supermux-message", vec!["billing-bot"]),
            ("supermux-notify", vec![]),
            ("supermux-task", vec![]),
            ("supermux-task", vec!["check"]),
            ("supermux-task", vec!["link", "pr"]),
            ("supermux-schedule", vec!["title only"]),
        ] {
            let err = plan(cmd, &args(&argv), "acme-a").unwrap_err().to_string();
            assert!(err.contains("usage"), "{cmd} {argv:?} → {err}");
        }
        // An unknown wrapper name and an unknown board subcommand are refused too.
        assert!(plan("supermux-nope", &[], "acme-a").is_err());
        assert!(plan("supermux-task", &args(&["archive"]), "acme-a").is_err());
        // A non-numeric acceptance id is refused rather than silently sent.
        assert!(plan("supermux-task", &args(&["check", "x"]), "acme-a").is_err());
    }

    #[test]
    fn flags_count_only_in_the_leading_position() {
        let argv: Vec<String> = ["bob", "explain", "the", "--json", "flag"].iter().map(|s| s.to_string()).collect();
        let c = plan("supermux-message", &argv, "me").unwrap();
        assert_eq!(c.body["prompt"], "explain the --json flag");
        let argv: Vec<String> = ["release", "went", "green,", "see", "--title"].iter().map(|s| s.to_string()).collect();
        let c = plan("supermux-notify", &argv, "me").unwrap();
        assert_eq!(c.body["body"], "release went green, see --title");
        assert_eq!(c.body["title"], "me");
        let argv: Vec<String> = ["--title", "Deploy", "went", "green"].iter().map(|s| s.to_string()).collect();
        let c = plan("supermux-notify", &argv, "me").unwrap();
        assert_eq!(c.body["title"], "Deploy");
        assert_eq!(c.body["body"], "went green");
    }

    #[test]
    fn self_signed_certs_are_tolerated_on_loopback_only() {
        assert!(is_loopback_url("https://127.0.0.1:8824"));
        assert!(is_loopback_url("http://localhost:8823/"));
        assert!(is_loopback_url("https://[::1]:8824/api"));
        assert!(!is_loopback_url("https://supermux-strato.taild681cb.ts.net"));
        assert!(!is_loopback_url("http://100.84.2.102:8823"));
    }

}
