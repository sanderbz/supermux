//! OpenCode (https://opencode.ai) as a session provider, terminal only.
//!
//! OpenCode 2.x draws a full-screen TUI and has no supermux hooks, so both the
//! send path and the status detector read its screen. Everything that depends on
//! how that screen looks lives here. Captured live from OpenCode 2.5.1:
//!
//! ```text
//!   ┃
//!   ┃  the draft
//!   ┃
//!   ┃  Build auto · <model> <provider>
//!   ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
//!    ■■■■■⬝⬝⬝ esc interrupt              ctrl+p commands
//! ```
//!
//! A permission or question dialog REPLACES the composer: the same `┃` rows, but
//! no `╹▀▀▀` edge under them.

use serde_json::{json, Map, Value};

pub const PROVIDER: &str = "opencode";

/// Rows to capture for this provider. The start screen draws the composer in the
/// middle of the terminal, so the usual 30-row tail can miss it on a tall window.
pub const CAPTURE_LINES: usize = 150;

/// At most this many non-blank rows sit under a live composer (its footer, and
/// the version on the start screen). More means the frame is quoted text.
const MAX_ROWS_UNDER: usize = 3;

fn bar(line: &str) -> Option<&str> {
    line.trim_start().strip_prefix('┃').map(str::trim)
}

/// The live composer: its draft, and the rows under it.
fn frame(screen: &str) -> Option<(String, Vec<&str>)> {
    let lines: Vec<&str> = screen.lines().collect();
    let edge = lines.iter().rposition(|l| l.trim_start().starts_with("╹▀▀▀"))?;
    let under: Vec<&str> = lines[edge + 1..].iter().copied().filter(|l| !l.trim().is_empty()).collect();
    if under.len() > MAX_ROWS_UNDER {
        return None;
    }
    let mut rows: Vec<&str> = lines[..edge].iter().rev().map_while(|l| bar(l)).collect();
    // Bottom-up: the agent/model row first, then the draft.
    let model = rows.iter().position(|r| !r.is_empty())?;
    rows.drain(..=model);
    rows.reverse();
    let draft = rows.join("\n").trim().to_string();
    // The placeholder of an empty composer: `Ask anything… "What is …?"`.
    Some((if draft.starts_with("Ask anything") { String::new() } else { draft }, under))
}

/// The composer's draft (`""` when empty), or `None` when no composer is on screen.
pub fn composer(screen: &str) -> Option<String> {
    frame(screen).map(|(draft, _)| draft)
}

/// A turn is running: the footer shows the progress blocks and `esc interrupt`
/// (cut to `esc ...rupt` on a narrow terminal).
pub fn busy(screen: &str) -> bool {
    frame(screen).is_some_and(|(_, under)| {
        under.first().is_some_and(|footer| {
            footer.contains("esc interrupt") || footer.chars().filter(|c| matches!(c, '■' | '⬝')).count() >= 3
        })
    })
}

/// A permission or question dialog holds the screen; it takes keys, not text.
pub fn dialog(screen: &str) -> bool {
    let block: Vec<&str> = screen
        .lines()
        .rev()
        .skip_while(|l| l.trim().is_empty())
        .map_while(bar)
        .collect();
    block.iter().any(|r| {
        r.contains("Permission required")
            || r.contains("enter confirm")
            || r.contains("enter submit")
            || r.contains("esc dismiss")
    })
}

/// `[Pasted ~<n> lines]`, what a long paste collapses to.
pub fn paste_placeholder_of(text: &str, prompt: &str) -> bool {
    let count = |s: &str| s.matches('\n').count() + 1;
    text.strip_prefix("[Pasted ~")
        .and_then(|r| r.strip_suffix(" lines]"))
        .and_then(|n| n.parse::<usize>().ok())
        .is_some_and(|n| n == count(prompt) || n == count(prompt.trim_end()))
}

/// `provider/model`, optionally `#variant`. Which models exist depends on the
/// user's own OpenCode config, so this checks the shape and not a list.
pub fn valid_model(model: &str) -> bool {
    model.len() <= 200
        && model.split_once('/').is_some_and(|(p, m)| !p.is_empty() && !m.is_empty())
        && model.starts_with(|c: char| c.is_ascii_alphanumeric())
        && model.chars().all(|c| c.is_ascii_alphanumeric() || "._:/#@+-".contains(c))
}

/// A new conversation id. OpenCode creates the session when it does not exist,
/// so every later start continues the same conversation.
pub fn new_session_id() -> String {
    format!("ses_{}", uuid::Uuid::new_v4().simple())
}

/// The launch environment: OpenCode merges both values over the user's own config
/// files. `launch_flags` is the connector word list Claude would get.
pub fn launch_env(model: &str, role_file: Option<&str>, launch_flags: &[String]) -> [(String, String); 2] {
    let mut config = Map::new();
    if valid_model(model) {
        config.insert("model".into(), json!(model));
    }
    if let Some(path) = role_file {
        config.insert("instructions".into(), json!([path]));
    }
    let servers = mcp_servers(launch_flags);
    if !servers.is_empty() {
        config.insert("mcp".into(), json!({ "servers": servers }));
    }
    // One conversation per pane, and no sidebar next to the composer: the screen
    // readers above expect the composer's rows to hold nothing else. One row per
    // wheel report (the default is three), so a swipe moves the text with the finger.
    let cli = json!({
        "tabs": { "mode": "off" },
        "session": { "sidebar": "hide" },
        "highlights": false,
        "scroll": { "speed": 1, "acceleration": false },
    });
    [
        ("OPENCODE_CONFIG_CONTENT".into(), Value::Object(config).to_string()),
        ("OPENCODE_CLI_CONFIG_CONTENT".into(), cli.to_string()),
    ]
}

/// Claude's `--mcp-config` servers in OpenCode's shape. Secrets stay in the launch
/// env: `${NAME}` becomes OpenCode's own `{env:NAME}`. `connect` and the browser's
/// control server are left out, because both need a Claude hook.
fn mcp_servers(launch_flags: &[String]) -> Map<String, Value> {
    let config = launch_flags
        .iter()
        .position(|f| f == "--mcp-config")
        .and_then(|i| launch_flags.get(i + 1))
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let mut out = Map::new();
    let Some(servers) = config.as_ref().and_then(|c| c.get("mcpServers")).and_then(Value::as_object) else {
        return out;
    };
    for (id, server) in servers {
        if id == "connect" || id == "supermux_browser_control" {
            continue;
        }
        let entry = if let Some(command) = server.get("command") {
            let mut argv = vec![env_refs(command)];
            argv.extend(server.get("args").and_then(Value::as_array).into_iter().flatten().map(env_refs));
            json!({
                "type": "local",
                "command": argv,
                "environment": env_refs(server.get("env").unwrap_or(&json!({}))),
            })
        } else if let Some(url) = server.get("url") {
            let mut entry = json!({ "type": "remote", "url": env_refs(url) });
            if let Some(headers) = server.get("headers") {
                entry["headers"] = env_refs(headers);
                entry["oauth"] = json!(false);
            }
            entry
        } else {
            continue;
        };
        out.insert(id.clone(), entry);
    }
    out
}

/// `${NAME}` → `{env:NAME}` in every string of `value`.
fn env_refs(value: &Value) -> Value {
    static VAR: once_cell::sync::Lazy<regex::Regex> =
        once_cell::sync::Lazy::new(|| regex::Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap());
    match value {
        Value::String(s) => json!(VAR.replace_all(s, "{env:$1}")),
        Value::Array(a) => a.iter().map(env_refs).collect(),
        Value::Object(o) => Value::Object(o.iter().map(|(k, v)| (k.clone(), env_refs(v))).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EDGE: &str = "  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀";

    fn screen(draft: &str, footer: &str) -> String {
        format!("  ┃\n  ┃  an earlier message\n  ┃\n\n     an answer\n\n  ┃\n  ┃  {draft}\n  ┃\n  ┃  Build auto · Some Model Venice AI\n{EDGE}\n{footer}\n")
    }

    #[test]
    fn reads_the_composer() {
        let idle = "  /home/me/project        9.2K (1%) · $0.00  ctrl+p commands";
        assert_eq!(composer(&screen("", idle)).as_deref(), Some(""));
        assert_eq!(composer(&screen("hello", idle)).as_deref(), Some("hello"));
        assert_eq!(composer(&screen("one\n  ┃  two", idle)).as_deref(), Some("one\ntwo"));
        let start = screen("Ask anything… \"What is the tech stack of this project?\"", idle) + "\n\n\n      2.5.1\n";
        assert_eq!(composer(&start).as_deref(), Some(""));
        assert!(!busy(&start) && !dialog(&start));
        // Back at a shell, or quoted in another agent's transcript.
        assert_eq!(composer("user@host %"), None);
        assert_eq!(composer(&(screen("x", idle) + "a\nb\nc\nd\n")), None);
    }

    #[test]
    fn reads_a_running_turn() {
        assert!(busy(&screen("", "   ■■■■■⬝⬝⬝ esc interrupt      ↓ 1 shell · $0.00  ctrl+p commands")));
        assert!(busy(&screen("a draft", "  ■■■■■■⬝⬝esc ...rrupt  ↓ 1 shell · $0.00")));
        assert!(!busy(&screen("esc interrupt", "  /home/me/project")));
    }

    #[test]
    fn reads_dialogs() {
        let permission = "     ⠦ Read .env\n\n  ┃\n  ┃  △ Permission required\n  ┃    → Read .env\n  ┃\n  ┃   Allow once   Always allow   Reject      ctrl+f fullscreen  ⇆ select  enter confirm\n  ┃\n\n";
        let question = "  ┃  Questions\n  ┃\n  ┃  Tea or coffee?\n  ┃  1. Tea\n  ┃\n  ┃  ↑↓ select  enter submit  esc dismiss\n  ┃\n";
        for s in [permission, question] {
            assert!(dialog(s));
            assert!(!busy(s) && composer(s).is_none());
        }
        assert!(!dialog(&screen("Permission required", "  /home/me")));
    }

    #[test]
    fn recognises_a_collapsed_paste() {
        assert!(paste_placeholder_of("[Pasted ~1 lines]", &"x".repeat(400)));
        assert!(paste_placeholder_of("[Pasted ~3 lines]", "a\nb\nc\n"));
        assert!(!paste_placeholder_of("[Pasted ~5 lines]", "a\nb\nc"));
    }

    #[test]
    fn model_ids() {
        assert!(valid_model("venice/deepseek-v4-1-flash-1017-uncensored"));
        assert!(valid_model("openrouter/anthropic/claude-x:free#high"));
        for bad in ["", "opus", "/x", "x/", "-m/x", "a/b c", "a/$(id)", "a/b;c", "a/'b"] {
            assert!(!valid_model(bad), "{bad}");
        }
    }

    #[test]
    fn launch_env_carries_model_role_and_connectors() {
        let mcp = r#"{"mcpServers":{"mail":{"command":"python3","args":["/x/mail.py"],"env":{"PW":"${MAIL_PW}"}},"docs":{"url":"https://x/mcp","headers":{"Authorization":"Bearer ${TOK}"}},"connect":{"command":"c"}}}"#;
        let flags = vec!["--mcp-config".to_string(), mcp.to_string()];
        let [(key, value), _] = launch_env("venice/m", Some("/data/bot-role/a.md"), &flags);
        assert_eq!(key, "OPENCODE_CONFIG_CONTENT");
        let v: Value = serde_json::from_str(&value).unwrap();
        assert_eq!(v["model"], "venice/m");
        assert_eq!(v["instructions"], json!(["/data/bot-role/a.md"]));
        assert_eq!(v["mcp"]["servers"]["mail"]["command"], json!(["python3", "/x/mail.py"]));
        assert_eq!(v["mcp"]["servers"]["mail"]["environment"]["PW"], "{env:MAIL_PW}");
        assert_eq!(v["mcp"]["servers"]["docs"]["headers"]["Authorization"], "Bearer {env:TOK}");
        assert!(v["mcp"]["servers"].get("connect").is_none());
        assert_eq!(launch_env("", None, &[])[0].1, "{}");
    }
}
