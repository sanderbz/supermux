//! Forward agent messages to a URL (`[[forward]]` in `config.toml`).
//!
//! When a session sends another session a message with `supermux-message`
//! (the hook route), every matching rule queues a copy in `forward_outbox`. A
//! worker posts each copy to the rule's URL, so another system (a task tracker,
//! a chat bridge, an orchestrator) sees what agents report to a given session.
//!
//! ```toml
//! [[forward]]
//! name = "tracker"                          # names the rule in the outbox and audit log
//! to = "lead"                               # messages sent to this session
//! url = "https://tracker.example/inbox"
//! token_file = "tracker.token"              # optional; sent as Bearer, relative to the data dir
//! exclude_from = ["lead"]                   # optional; senders left out (any case)
//! exclude_from_prefix = ["sys-"]            # optional; sender-name prefixes left out
//! from_prefix = "box1/"                     # optional; put before the sender in the body
//! idempotency_prefix = "supermux:"          # optional; the Idempotency-Key is this + the message id
//! max_text_chars = 20000                    # optional; longer text is cut and ends in …
//! ```
//!
//! - **Off by default.** Without a `[[forward]]` section nothing is queued or
//!   sent. The section is re-read on every message, so adding, changing or
//!   removing a rule needs no restart.
//! - **What is forwarded.** Only messages a session sent with `supermux-message`
//!   (its sender is proven by its own hook token) that were delivered. Messages
//!   a person types are never forwarded.
//! - **The request.** `POST <url>` with `Idempotency-Key` and, with a token
//!   file, `Authorization: Bearer <token>`. Body:
//!   `{"event":"delegation","id":…,"from":"<from_prefix><sender>","to":…,"text":…,"ts":"<RFC3339>"}`.
//! - **Delivery.** The message itself never waits for the receiver and never
//!   fails because of it. 2xx = sent, 409 = the receiver already has it, any
//!   other 4xx = give up, 5xx / timeout / no connection / a missing token file =
//!   try again (30 s, doubling, at most 30 min) until the copy is a day old.
//!   Every final outcome is in the audit log as `session.forward`; finished
//!   rows are removed after 30 days.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::SqlitePool;
use tokio::sync::Notify;

use crate::db;
use crate::state::AppState;

const GIVE_UP_AFTER_S: i64 = 24 * 3600;
const FIRST_RETRY_S: i64 = 30;
const MAX_RETRY_S: i64 = 30 * 60;
const POST_TIMEOUT: Duration = Duration::from_secs(10);
const KEEP_DONE_S: i64 = 30 * 24 * 3600;

/// One `[[forward]]` rule.
#[derive(Debug, Clone, Deserialize)]
pub struct Rule {
    pub name: String,
    pub to: String,
    pub url: String,
    #[serde(default)]
    pub token_file: Option<PathBuf>,
    #[serde(default)]
    pub exclude_from: Vec<String>,
    #[serde(default)]
    pub exclude_from_prefix: Vec<String>,
    #[serde(default)]
    pub from_prefix: String,
    #[serde(default = "default_idempotency_prefix")]
    pub idempotency_prefix: String,
    #[serde(default = "default_max_text_chars")]
    pub max_text_chars: usize,
}

fn default_idempotency_prefix() -> String {
    "supermux:".into()
}

fn default_max_text_chars() -> usize {
    20_000
}

impl Rule {
    fn valid(&self) -> Result<(), &'static str> {
        if self.name.trim().is_empty() || self.to.trim().is_empty() {
            return Err("`name` and `to` are required");
        }
        if !(self.url.starts_with("http://") || self.url.starts_with("https://")) {
            return Err("`url` must start with http:// or https://");
        }
        if self.max_text_chars < 2 {
            return Err("`max_text_chars` must be at least 2");
        }
        Ok(())
    }

    /// Whether a message from `from` to `to` is forwarded by this rule.
    pub fn matches(&self, from: &str, to: &str) -> bool {
        let lower = from.to_ascii_lowercase();
        to == self.to
            && !self
                .exclude_from
                .iter()
                .any(|x| from.eq_ignore_ascii_case(x))
            && !self
                .exclude_from_prefix
                .iter()
                .any(|p| lower.starts_with(&p.to_ascii_lowercase()))
    }

    /// The bearer token, `Ok(None)` without a token file, `Err` when the file
    /// is configured but missing or empty (the copy then waits).
    fn token(&self, data_dir: &Path) -> Result<Option<String>, String> {
        let Some(file) = &self.token_file else {
            return Ok(None);
        };
        let path = if file.is_absolute() {
            file.clone()
        } else {
            data_dir.join(file)
        };
        match std::fs::read_to_string(&path) {
            Ok(t) if !t.trim().is_empty() => Ok(Some(t.trim().to_string())),
            _ => Err(format!("token file {} is missing or empty", path.display())),
        }
    }

    fn body(&self, delegation_id: i64, from: &str, to: &str, text: &str, ts: i64) -> Value {
        json!({
            "event": "delegation",
            "id": delegation_id,
            "from": format!("{}{from}", self.from_prefix),
            "to": to,
            "text": clip(text, self.max_text_chars),
            "ts": chrono::DateTime::from_timestamp(ts, 0).map(|t| t.to_rfc3339()),
        })
    }
}

#[derive(Debug, Default, Deserialize)]
struct Section {
    #[serde(default)]
    forward: Vec<Rule>,
}

/// The valid rules in `config.toml` at `path`; none when the file or the
/// section is missing. A broken section or rule is logged and skipped.
pub fn rules_at(path: &Path) -> Vec<Rule> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let section: Section = match toml::from_str(&text) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(error = %e, "config.toml: [[forward]] could not be read; forwarding is off");
            return Vec::new();
        }
    };
    section
        .forward
        .into_iter()
        .filter(|r| match r.valid() {
            Ok(()) => true,
            Err(why) => {
                tracing::warn!(rule = %r.name, why, "config.toml: [[forward]] rule skipped");
                false
            }
        })
        .collect()
}

fn rules() -> Vec<Rule> {
    rules_at(&crate::config::config_file_path())
}

fn wake() -> &'static Notify {
    static WAKE: OnceLock<Notify> = OnceLock::new();
    WAKE.get_or_init(Notify::new)
}

/// Queue a copy of a delivered message for every matching rule. Errors are
/// logged, never returned: the message already arrived and must not fail on
/// the receiver's account.
pub async fn enqueue(state: &AppState, delegation_id: i64, from: &str, to: &str, text: &str) {
    enqueue_with(&state.pool, &rules(), delegation_id, from, to, text).await
}

async fn enqueue_with(
    pool: &SqlitePool,
    rules: &[Rule],
    delegation_id: i64,
    from: &str,
    to: &str,
    text: &str,
) {
    let now = chrono::Utc::now().timestamp();
    let mut queued = false;
    for rule in rules.iter().filter(|r| r.matches(from, to)) {
        let res = sqlx::query(
            "INSERT OR IGNORE INTO forward_outbox
                 (rule, delegation_id, from_session, to_session, text, next_try_at, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&rule.name)
        .bind(delegation_id)
        .bind(from)
        .bind(to)
        .bind(text)
        .bind(now)
        .bind(now)
        .execute(pool)
        .await;
        match res {
            Ok(_) => queued = true,
            Err(e) => {
                tracing::warn!(rule = %rule.name, delegation_id, error = %e, "could not queue a forward")
            }
        }
    }
    if queued {
        wake().notify_one();
    }
}

/// At most `max` characters; a longer text ends in `…`.
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('…');
    out
}

fn retry_after(attempts: i64) -> i64 {
    let shift = attempts.clamp(0, 16) as u32;
    (FIRST_RETRY_S << shift).min(MAX_RETRY_S)
}

enum Outcome {
    Sent,
    Duplicate,
    GiveUp(String),
    Retry(String),
}

async fn post(
    client: &reqwest::Client,
    rule: &Rule,
    token: Option<&str>,
    delegation_id: i64,
    body: &Value,
) -> Outcome {
    let mut req = client
        .post(&rule.url)
        .header(
            "Idempotency-Key",
            format!("{}{delegation_id}", rule.idempotency_prefix),
        )
        .json(body);
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => return Outcome::Retry(format!("no answer: {}", e.without_url())),
    };
    let status = resp.status();
    if status.is_success() {
        return Outcome::Sent;
    }
    if status == reqwest::StatusCode::CONFLICT {
        return Outcome::Duplicate;
    }
    let text: String = resp
        .text()
        .await
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect();
    let note = format!("{status}: {text}");
    if status.is_client_error() {
        Outcome::GiveUp(note)
    } else {
        Outcome::Retry(note)
    }
}

#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    rule: String,
    delegation_id: i64,
    from_session: String,
    to_session: String,
    text: String,
    attempts: i64,
    created_at: i64,
}

/// One pass over the due rows. Returns how many reached a final state.
async fn deliver_due(
    pool: &SqlitePool,
    rules: &[Rule],
    data_dir: &Path,
    client: &reqwest::Client,
    now: i64,
) -> sqlx::Result<usize> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, rule, delegation_id, from_session, to_session, text, attempts, created_at
           FROM forward_outbox
          WHERE status = 'queued' AND next_try_at <= ?
          ORDER BY id LIMIT 20",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    let mut finished = 0;
    for row in rows {
        let rule = rules.iter().find(|r| r.name == row.rule);
        let outcome = if now - row.created_at > GIVE_UP_AFTER_S {
            Outcome::GiveUp("no answer within a day".into())
        } else if let Some(rule) = rule {
            match rule.token(data_dir) {
                Ok(token) => {
                    let body = rule.body(
                        row.delegation_id,
                        &row.from_session,
                        &row.to_session,
                        &row.text,
                        row.created_at,
                    );
                    post(client, rule, token.as_deref(), row.delegation_id, &body).await
                }
                Err(e) => Outcome::Retry(e),
            }
        } else {
            Outcome::GiveUp("the rule is no longer in config.toml".into())
        };
        let (status, error) = match outcome {
            Outcome::Sent => ("sent", None),
            Outcome::Duplicate => ("duplicate", None),
            Outcome::GiveUp(e) if now - row.created_at > GIVE_UP_AFTER_S => ("expired", Some(e)),
            Outcome::GiveUp(e) if rule.is_none() => ("dropped", Some(e)),
            Outcome::GiveUp(e) => ("failed", Some(e)),
            Outcome::Retry(e) => {
                sqlx::query(
                    "UPDATE forward_outbox
                        SET attempts = attempts + 1, next_try_at = ?, last_error = ?
                      WHERE id = ?",
                )
                .bind(now + retry_after(row.attempts))
                .bind(&e)
                .bind(row.id)
                .execute(pool)
                .await?;
                continue;
            }
        };
        sqlx::query(
            "UPDATE forward_outbox
                SET status = ?, attempts = attempts + 1, last_error = ?, done_at = ?
              WHERE id = ?",
        )
        .bind(status)
        .bind(&error)
        .bind(now)
        .bind(row.id)
        .execute(pool)
        .await?;
        let _ = db::audit::log(
            pool,
            "supermux",
            "session.forward",
            &row.from_session,
            json!({
                "rule": row.rule,
                "delegation_id": row.delegation_id,
                "status": status,
                "attempts": row.attempts + 1,
                "error": error,
            }),
        )
        .await;
        finished += 1;
    }
    Ok(finished)
}

async fn purge_done(pool: &SqlitePool, now: i64) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM forward_outbox WHERE status <> 'queued' AND done_at < ?")
        .bind(now - KEEP_DONE_S)
        .execute(pool)
        .await
        .map(|_| ())
}

/// The worker: a pass when something is queued, and every 20 s for retries.
pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let client = match reqwest::Client::builder().timeout(POST_TIMEOUT).build() {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error = %e, "forward worker: no HTTP client");
                return;
            }
        };
        let mut tick = tokio::time::interval(Duration::from_secs(20));
        let mut last_purge = 0;
        loop {
            tokio::select! {
                _ = tick.tick() => {},
                _ = wake().notified() => {},
            }
            let now = chrono::Utc::now().timestamp();
            let rules = rules();
            if let Err(e) =
                deliver_due(&state.pool, &rules, &state.config.data_dir, &client, now).await
            {
                tracing::warn!(error = %e, "forward pass failed");
            }
            if now - last_purge > 3600 {
                let _ = purge_done(&state.pool, now).await;
                last_purge = now;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use axum::{extract::State as AxState, http::HeaderMap, routing::post as axpost, Json, Router};

    use crate::config::Config;

    async fn test_state() -> (AppState, PathBuf) {
        let dir = std::env::temp_dir().join(format!("supermux-forward-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config {
            swarm_reaper: Default::default(),
            data_dir: dir.clone(),
            bind: "127.0.0.1:0".parse().unwrap(),
            extra_binds: vec![],
            tls: Default::default(),
            auth_token: "test-token".to_string(),
            provider_defaults: Default::default(),
            ws: Default::default(),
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

    /// Parse rules from a config.toml text, the way the server does.
    fn parse(dir: &Path, text: &str) -> Vec<Rule> {
        let path = dir.join("config.toml");
        std::fs::write(&path, text).unwrap();
        rules_at(&path)
    }

    fn rule(url: &str) -> String {
        format!(
            r#"bind = "127.0.0.1:8823"
[[forward]]
name = "tracker"
to = "lead"
url = "{url}"
token_file = "tracker.token"
exclude_from = ["lead", "Coordinator"]
exclude_from_prefix = ["sys-"]
from_prefix = "box1/"
idempotency_prefix = "supermux:box1:"
"#
        )
    }

    #[derive(Clone, Default)]
    struct Fake {
        /// Status codes to answer with, in order; the last one repeats.
        answers: Arc<Mutex<Vec<u16>>>,
        seen: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
    }

    async fn fake_receiver(answers: &[u16]) -> (String, Fake) {
        let fake = Fake {
            answers: Arc::new(Mutex::new(answers.to_vec())),
            ..Default::default()
        };
        async fn handle(
            AxState(f): AxState<Fake>,
            h: HeaderMap,
            Json(b): Json<Value>,
        ) -> axum::http::StatusCode {
            f.seen.lock().unwrap().push((h, b));
            let mut a = f.answers.lock().unwrap();
            let code = if a.len() > 1 { a.remove(0) } else { a[0] };
            axum::http::StatusCode::from_u16(code).unwrap()
        }
        let app = Router::new()
            .route("/inbox", axpost(handle))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/inbox"), fake)
    }

    async fn rows(state: &AppState) -> Vec<(String, i64)> {
        sqlx::query_as("SELECT status, attempts FROM forward_outbox ORDER BY id")
            .fetch_all(&state.pool)
            .await
            .unwrap()
    }

    fn cleanup(dir: PathBuf) {
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn no_section_means_no_rules_and_bad_rules_are_skipped() {
        let dir = std::env::temp_dir().join(format!("supermux-forward-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(rules_at(&dir.join("missing.toml")).is_empty());
        assert!(parse(&dir, "bind = \"127.0.0.1:8823\"\n").is_empty());
        assert!(parse(&dir, "[[forward]]\nname = 3\n").is_empty());
        let rules = parse(
            &dir,
            "[[forward]]\nname = \"a\"\nto = \"lead\"\nurl = \"ftp://x\"\n\
             [[forward]]\nname = \"b\"\nto = \"lead\"\nurl = \"https://x.example/in\"\n",
        );
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].name, "b");
        assert_eq!(rules[0].idempotency_prefix, "supermux:");
        assert_eq!(rules[0].max_text_chars, 20_000);
        cleanup(dir);
    }

    #[test]
    fn a_rule_matches_its_receiver_and_skips_excluded_senders() {
        let dir = std::env::temp_dir().join(format!("supermux-forward-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let r = &parse(&dir, &rule("https://x.example/inbox"))[0];
        assert!(r.matches("bot-a", "lead"));
        assert!(!r.matches("bot-a", "other"));
        assert!(
            !r.matches("bot-a", "Lead"),
            "the receiver is matched exactly"
        );
        for sender in ["lead", "coordinator", "COORDINATOR", "sys-1", "SYS-x"] {
            assert!(!r.matches(sender, "lead"), "{sender} is excluded");
        }
        cleanup(dir);
    }

    #[test]
    fn the_body_is_neutral_and_long_text_is_cut() {
        let dir = std::env::temp_dir().join(format!("supermux-forward-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let r = &parse(
            &dir,
            &format!("{}max_text_chars = 10\n", rule("https://x.example/inbox")),
        )[0];
        let b = r.body(7, "bot-a", "lead", "0123456789abc", 0);
        assert_eq!(
            b,
            json!({"event":"delegation","id":7,"from":"box1/bot-a","to":"lead","text":"012345678…","ts":"1970-01-01T00:00:00+00:00"})
        );
        assert_eq!(clip(&"é".repeat(5), 5), "ééééé");
        cleanup(dir);
    }

    #[tokio::test]
    async fn a_message_is_posted_once_with_its_key_and_token() {
        let (state, dir) = test_state().await;
        let (url, fake) = fake_receiver(&[201]).await;
        std::fs::write(dir.join("tracker.token"), "secret-1\n").unwrap();
        let rules = parse(&dir, &rule(&url));
        enqueue_with(&state.pool, &rules, 7, "bot-a", "lead", "done").await;
        enqueue_with(&state.pool, &rules, 7, "bot-a", "lead", "done").await; // same message: one row
        enqueue_with(&state.pool, &rules, 8, "sys-1", "lead", "own").await; // excluded
        enqueue_with(&state.pool, &rules, 9, "bot-a", "other", "elsewhere").await; // other receiver
        let client = reqwest::Client::new();
        let now = chrono::Utc::now().timestamp();
        assert_eq!(
            deliver_due(&state.pool, &rules, &dir, &client, now)
                .await
                .unwrap(),
            1
        );
        assert_eq!(rows(&state).await, vec![("sent".to_string(), 1)]);
        let seen = fake.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        let (h, b) = &seen[0];
        assert_eq!(h["authorization"], "Bearer secret-1");
        assert_eq!(h["idempotency-key"], "supermux:box1:7");
        assert_eq!(b["from"], "box1/bot-a");
        assert_eq!(b["text"], "done");
        assert_eq!(
            deliver_due(&state.pool, &rules, &dir, &client, now + 3600)
                .await
                .unwrap(),
            0
        );
        assert_eq!(fake.seen.lock().unwrap().len(), 1);
        state.pool.close().await;
        cleanup(dir);
    }

    #[tokio::test]
    async fn without_a_token_file_setting_no_authorization_is_sent() {
        let (state, dir) = test_state().await;
        let (url, fake) = fake_receiver(&[200]).await;
        let rules = parse(
            &dir,
            &format!("[[forward]]\nname = \"open\"\nto = \"lead\"\nurl = \"{url}\"\n"),
        );
        enqueue_with(&state.pool, &rules, 1, "bot-a", "lead", "hi").await;
        let now = chrono::Utc::now().timestamp();
        deliver_due(&state.pool, &rules, &dir, &reqwest::Client::new(), now)
            .await
            .unwrap();
        let seen = fake.seen.lock().unwrap().clone();
        assert!(seen[0].0.get("authorization").is_none());
        assert_eq!(seen[0].0["idempotency-key"], "supermux:1");
        state.pool.close().await;
        cleanup(dir);
    }

    #[tokio::test]
    async fn server_errors_retry_409_is_done_and_other_4xx_gives_up() {
        let (state, dir) = test_state().await;
        std::fs::write(dir.join("tracker.token"), "t").unwrap();
        let (url, _fake) = fake_receiver(&[503, 409]).await;
        let rules = parse(&dir, &rule(&url));
        let client = reqwest::Client::new();
        let now = chrono::Utc::now().timestamp();
        enqueue_with(&state.pool, &rules, 1, "bot-a", "lead", "a").await;
        assert_eq!(
            deliver_due(&state.pool, &rules, &dir, &client, now)
                .await
                .unwrap(),
            0
        );
        assert_eq!(rows(&state).await, vec![("queued".to_string(), 1)]);
        assert_eq!(
            deliver_due(&state.pool, &rules, &dir, &client, now + 10)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            deliver_due(&state.pool, &rules, &dir, &client, now + 31)
                .await
                .unwrap(),
            1
        );
        assert_eq!(rows(&state).await, vec![("duplicate".to_string(), 2)]);

        let (url, _fake) = fake_receiver(&[422]).await;
        let rules = parse(&dir, &rule(&url));
        enqueue_with(&state.pool, &rules, 2, "bot-a", "lead", "b").await;
        deliver_due(&state.pool, &rules, &dir, &client, now + 40)
            .await
            .unwrap();
        assert_eq!(rows(&state).await[1], ("failed".to_string(), 1));
        let (n,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM audit_log WHERE action = 'session.forward'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(n, 2);
        state.pool.close().await;
        cleanup(dir);
    }

    #[tokio::test]
    async fn a_receiver_that_stays_down_is_given_up_after_a_day() {
        let (state, dir) = test_state().await;
        std::fs::write(dir.join("tracker.token"), "t").unwrap();
        // Nothing listens on port 9 of localhost.
        let rules = parse(&dir, &rule("http://127.0.0.1:9/inbox"));
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let now = chrono::Utc::now().timestamp();
        enqueue_with(&state.pool, &rules, 1, "bot-a", "lead", "a").await;
        deliver_due(&state.pool, &rules, &dir, &client, now)
            .await
            .unwrap();
        assert_eq!(rows(&state).await, vec![("queued".to_string(), 1)]);
        assert_eq!(retry_after(0), 30);
        assert_eq!(retry_after(3), 240);
        assert_eq!(retry_after(12), MAX_RETRY_S);
        deliver_due(
            &state.pool,
            &rules,
            &dir,
            &client,
            now + GIVE_UP_AFTER_S + 1,
        )
        .await
        .unwrap();
        assert_eq!(rows(&state).await, vec![("expired".to_string(), 2)]);
        state.pool.close().await;
        cleanup(dir);
    }

    #[tokio::test]
    async fn a_missing_token_waits_and_a_removed_rule_drops_the_copy() {
        let (state, dir) = test_state().await;
        let (url, fake) = fake_receiver(&[201]).await;
        let rules = parse(&dir, &rule(&url));
        let client = reqwest::Client::new();
        let now = chrono::Utc::now().timestamp();
        enqueue_with(&state.pool, &rules, 1, "bot-a", "lead", "a").await;
        deliver_due(&state.pool, &rules, &dir, &client, now)
            .await
            .unwrap();
        assert_eq!(rows(&state).await, vec![("queued".to_string(), 1)]);
        assert!(fake.seen.lock().unwrap().is_empty());
        deliver_due(&state.pool, &[], &dir, &client, now + 60)
            .await
            .unwrap();
        assert_eq!(rows(&state).await, vec![("dropped".to_string(), 2)]);
        state.pool.close().await;
        cleanup(dir);
    }
}
