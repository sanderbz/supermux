//! Mirror a session's `supermux-message max …` to MaxMax Core as a report.
//!
//! Project sessions sometimes report to Max with `supermux-message max` instead
//! of `max-message`. Max reads it, but Core never sees it, so the run and its
//! waiting point stay open. After the hook route has delivered such a message,
//! [`enqueue`] puts a copy in `core_report_outbox`; the worker started by
//! [`spawn`] posts it to Core's `POST /v1/agent-messages`.
//!
//! - **Who is mirrored.** Only the hook route (a bot authenticated by its own
//!   hook token, so `from` is not a claim), only `to == "max"`, never from
//!   `max`, `MaxMax`, `supermux` or an `mm-*` session ([`forwards`]).
//! - **Switch.** Off unless `<data_dir>/core-agent-messages.token` exists. Only
//!   the mini has that file; supermux made the token itself and Core holds only
//!   its SHA-256. The file is read on every post, so replacing it needs no
//!   restart, and its contents never reach a log.
//! - **Delivery.** The delegate never waits for Core and never fails because of
//!   it. `Idempotency-Key: supermux:mini:<delegation-id>`. 2xx = sent, 409 =
//!   Core already has it, any other 4xx = give up, 5xx / timeout / no
//!   connection = try again with a growing pause, until the row is a day old.
//!   Every final outcome lands in the audit log as `session.core_report`.

use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{json, Value};
use sqlx::SqlitePool;
use tokio::sync::Notify;

use crate::db;
use crate::state::AppState;

/// Where Core listens on the mini.
pub const CORE_URL: &str = "http://127.0.0.1:8840/v1/agent-messages";
/// The token supermux sends; Core only knows its SHA-256.
pub const TOKEN_FILE: &str = "core-agent-messages.token";
const TOKEN_PREFIX: &str = "mmc_sx_";
/// Core caps `text` at this many characters.
const TEXT_MAX_CHARS: usize = 20_000;
const SUBJECT_MAX_CHARS: usize = 120;
/// A row older than this is given up on.
const GIVE_UP_AFTER_S: i64 = 24 * 3600;
const FIRST_RETRY_S: i64 = 30;
const MAX_RETRY_S: i64 = 30 * 60;
const POST_TIMEOUT: Duration = Duration::from_secs(10);
const KEEP_DONE_S: i64 = 30 * 24 * 3600;

fn wake() -> &'static Notify {
    static WAKE: OnceLock<Notify> = OnceLock::new();
    WAKE.get_or_init(Notify::new)
}

/// Whether a delegation from `from` to `to` is mirrored to Core.
pub fn forwards(from: &str, to: &str) -> bool {
    to == "max"
        && !["max", "maxmax", "supermux"]
            .iter()
            .any(|own| from.eq_ignore_ascii_case(own))
        && !from.to_ascii_lowercase().starts_with("mm-")
}

/// The token, or `None` when the switch is off (no file, or not one of ours).
fn read_token(data_dir: &Path) -> Option<String> {
    let token = std::fs::read_to_string(data_dir.join(TOKEN_FILE)).ok()?;
    let token = token.trim();
    (token.starts_with(TOKEN_PREFIX) && token.len() >= TOKEN_PREFIX.len() + 43)
        .then(|| token.to_string())
}

/// Queue a copy of a delivered delegation. Errors are logged, never returned:
/// the delegate already reached Max and must not fail on Core's account.
pub async fn enqueue(state: &AppState, delegation_id: i64, from: &str, to: &str, text: &str) {
    if !forwards(from, to) || read_token(&state.config.data_dir).is_none() {
        return;
    }
    let now = chrono::Utc::now().timestamp();
    let res = sqlx::query(
        "INSERT OR IGNORE INTO core_report_outbox
             (delegation_id, from_session, text, next_try_at, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(delegation_id)
    .bind(from)
    .bind(text)
    .bind(now)
    .bind(now)
    .execute(&state.pool)
    .await;
    match res {
        Ok(_) => wake().notify_one(),
        Err(e) => tracing::warn!(delegation_id, error = %e, "could not queue the Core report"),
    }
}

/// The body Core expects.
fn body(from: &str, text: &str) -> Value {
    let mut out = json!({ "kind": "report", "from": format!("mini/{from}"), "text": clip(text, TEXT_MAX_CHARS) });
    if let Some(line) = text.lines().map(str::trim).find(|l| !l.is_empty()) {
        out["subject"] = json!(clip(line, SUBJECT_MAX_CHARS));
    }
    out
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
    url: &str,
    token: &str,
    delegation_id: i64,
    body: &Value,
) -> Outcome {
    let res = client
        .post(url)
        .bearer_auth(token)
        .header("Idempotency-Key", format!("supermux:mini:{delegation_id}"))
        .json(body)
        .send()
        .await;
    let resp = match res {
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
    delegation_id: i64,
    from_session: String,
    text: String,
    attempts: i64,
    created_at: i64,
}

/// One pass over the due rows. Returns how many reached a final state.
async fn deliver_due(
    pool: &SqlitePool,
    data_dir: &Path,
    client: &reqwest::Client,
    url: &str,
    now: i64,
) -> sqlx::Result<usize> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, delegation_id, from_session, text, attempts, created_at
           FROM core_report_outbox
          WHERE status = 'queued' AND next_try_at <= ?
          ORDER BY id LIMIT 20",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    let mut finished = 0;
    for row in rows {
        let outcome = if now - row.created_at > GIVE_UP_AFTER_S {
            None
        } else if let Some(token) = read_token(data_dir) {
            Some(
                post(
                    client,
                    url,
                    &token,
                    row.delegation_id,
                    &body(&row.from_session, &row.text),
                )
                .await,
            )
        } else {
            Some(Outcome::Retry("token file missing".into()))
        };
        let (status, error) = match outcome {
            None => (
                "expired",
                Some("no answer from Core within a day".to_string()),
            ),
            Some(Outcome::Sent) => ("sent", None),
            Some(Outcome::Duplicate) => ("duplicate", None),
            Some(Outcome::GiveUp(e)) => ("failed", Some(e)),
            Some(Outcome::Retry(e)) => {
                sqlx::query(
                    "UPDATE core_report_outbox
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
            "UPDATE core_report_outbox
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
            "session.core_report",
            &row.from_session,
            json!({ "delegation_id": row.delegation_id, "status": status, "attempts": row.attempts + 1, "error": error }),
        )
        .await;
        finished += 1;
    }
    Ok(finished)
}

async fn purge_done(pool: &SqlitePool, now: i64) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM core_report_outbox WHERE status <> 'queued' AND done_at < ?")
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
                tracing::error!(error = %e, "Core report worker: no HTTP client");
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
            if let Err(e) =
                deliver_due(&state.pool, &state.config.data_dir, &client, CORE_URL, now).await
            {
                tracing::warn!(error = %e, "Core report pass failed");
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

    const TOKEN: &str = "mmc_sx_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    async fn test_state(with_token: bool) -> (AppState, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("supermux-corereport-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        if with_token {
            std::fs::write(dir.join(TOKEN_FILE), format!("{TOKEN}\n")).unwrap();
        }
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

    #[derive(Clone, Default)]
    struct Fake {
        /// Status codes to answer with, in order; the last one repeats.
        answers: Arc<Mutex<Vec<u16>>>,
        seen: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
    }

    async fn fake_core(answers: &[u16]) -> (String, Fake) {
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
            .route("/v1/agent-messages", axpost(handle))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/v1/agent-messages"), fake)
    }

    async fn rows(state: &AppState) -> Vec<(String, i64)> {
        sqlx::query_as("SELECT status, attempts FROM core_report_outbox ORDER BY id")
            .fetch_all(&state.pool)
            .await
            .unwrap()
    }

    #[test]
    fn only_reports_to_max_from_project_sessions() {
        assert!(forwards("MTBway-schedule", "max"));
        assert!(forwards("keuze-ios-codex", "max"));
        assert!(!forwards("MTBway-schedule", "MTB"));
        assert!(!forwards("MTBway-schedule", "MaxMax"));
        for own in ["max", "MaxMax", "maxmax", "supermux", "mm-bouwer", "MM-x"] {
            assert!(!forwards(own, "max"), "{own} is not mirrored");
        }
    }

    #[test]
    fn long_text_is_clipped_and_the_subject_is_the_first_line() {
        let long = format!("\n  MTB-SCHEDULE: klaar  \n{}", "x".repeat(30_000));
        let b = body("MTB", &long);
        assert_eq!(b["kind"], "report");
        assert_eq!(b["from"], "mini/MTB");
        let text = b["text"].as_str().unwrap();
        assert_eq!(text.chars().count(), TEXT_MAX_CHARS);
        assert!(text.ends_with('…'));
        assert_eq!(b["subject"], "MTB-SCHEDULE: klaar");
        assert!(b.get("to").is_none() && b.get("via").is_none());
        assert_eq!(clip(&"é".repeat(200), 120).chars().count(), 120);
    }

    #[tokio::test]
    async fn nothing_is_queued_without_the_token_file() {
        let (state, dir) = test_state(false).await;
        enqueue(&state, 1, "MTB", "max", "klaar").await;
        assert!(rows(&state).await.is_empty());
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_report_is_posted_once_with_its_key() {
        let (state, dir) = test_state(true).await;
        let (url, fake) = fake_core(&[201]).await;
        enqueue(&state, 7, "MTB", "max", "MTB-SCHEDULE klaar").await;
        enqueue(&state, 7, "MTB", "max", "MTB-SCHEDULE klaar").await; // same delegation: one row
        enqueue(&state, 8, "MaxMax", "max", "eigen bericht").await; // excluded
        let client = reqwest::Client::new();
        let now = chrono::Utc::now().timestamp();
        assert_eq!(
            deliver_due(&state.pool, &dir, &client, &url, now)
                .await
                .unwrap(),
            1
        );
        assert_eq!(rows(&state).await, vec![("sent".to_string(), 1)]);
        let seen = fake.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        let (h, b) = &seen[0];
        assert_eq!(h["authorization"], format!("Bearer {TOKEN}").as_str());
        assert_eq!(h["idempotency-key"], "supermux:mini:7");
        assert_eq!(b["from"], "mini/MTB");
        // A second pass sends nothing more.
        assert_eq!(
            deliver_due(&state.pool, &dir, &client, &url, now + 3600)
                .await
                .unwrap(),
            0
        );
        assert_eq!(fake.seen.lock().unwrap().len(), 1);
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn server_errors_retry_409_is_done_and_other_4xx_gives_up() {
        let (state, dir) = test_state(true).await;
        let (url, _fake) = fake_core(&[503, 409]).await;
        let client = reqwest::Client::new();
        let now = chrono::Utc::now().timestamp();
        enqueue(&state, 1, "MTB", "max", "a").await;
        assert_eq!(
            deliver_due(&state.pool, &dir, &client, &url, now)
                .await
                .unwrap(),
            0
        );
        assert_eq!(rows(&state).await, vec![("queued".to_string(), 1)]);
        // Not due again before the pause is over.
        assert_eq!(
            deliver_due(&state.pool, &dir, &client, &url, now + 10)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            deliver_due(&state.pool, &dir, &client, &url, now + 31)
                .await
                .unwrap(),
            1
        );
        assert_eq!(rows(&state).await, vec![("duplicate".to_string(), 2)]);

        let (url, _fake) = fake_core(&[422]).await;
        enqueue(&state, 2, "MTB", "max", "b").await;
        deliver_due(&state.pool, &dir, &client, &url, now + 40)
            .await
            .unwrap();
        assert_eq!(rows(&state).await[1], ("failed".to_string(), 1));
        let (n,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM audit_log WHERE action = 'session.core_report'")
                .fetch_one(&state.pool)
                .await
                .unwrap();
        assert_eq!(n, 2);
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn core_down_keeps_trying_for_a_day_then_gives_up() {
        let (state, dir) = test_state(true).await;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        // Nothing listens on port 9 of localhost.
        let url = "http://127.0.0.1:9/v1/agent-messages";
        let now = chrono::Utc::now().timestamp();
        enqueue(&state, 1, "MTB", "max", "a").await;
        deliver_due(&state.pool, &dir, &client, url, now)
            .await
            .unwrap();
        assert_eq!(rows(&state).await, vec![("queued".to_string(), 1)]);
        assert_eq!(retry_after(0), 30);
        assert_eq!(retry_after(3), 240);
        assert_eq!(retry_after(12), MAX_RETRY_S);
        deliver_due(&state.pool, &dir, &client, url, now + GIVE_UP_AFTER_S + 1)
            .await
            .unwrap();
        assert_eq!(rows(&state).await, vec![("expired".to_string(), 2)]);
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_missing_token_at_send_time_waits_instead_of_failing() {
        let (state, dir) = test_state(true).await;
        enqueue(&state, 1, "MTB", "max", "a").await;
        std::fs::remove_file(dir.join(TOKEN_FILE)).unwrap();
        let (url, fake) = fake_core(&[201]).await;
        let client = reqwest::Client::new();
        let now = chrono::Utc::now().timestamp();
        deliver_due(&state.pool, &dir, &client, &url, now)
            .await
            .unwrap();
        assert_eq!(rows(&state).await, vec![("queued".to_string(), 1)]);
        assert!(fake.seen.lock().unwrap().is_empty());
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }
}
