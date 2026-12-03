//! Durable browser-feedback capabilities and outbox. Tokens are SHA-256 only.
use serde::Serialize;
use sqlx::{Sqlite, SqlitePool, Transaction};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Pairing {
    pub id: String,
    pub token_hash: String,
    pub origin: String,
    pub expires_at: i64,
    pub binding_id: Option<String>,
    /// `origin` (exact website) or `all` (owner-only, 24 h, blocklisted).
    pub scope: String,
    /// `one` (the claiming agent) or `all` (every agent on this server).
    pub agents: String,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Binding {
    pub id: String,
    pub origin: String,
    pub session: String,
    pub token_hash: String,
    pub revoked_at: Option<i64>,
    pub company_id: Option<i64>,
    pub paired_by_user_id: Option<i64>,
    pub paired_by_company_id: Option<i64>,
    /// `origin` (exact website) or `all` (owner-only, 24 h, blocklisted).
    pub scope: String,
    /// Hard expiry (Unix seconds) of an `all` binding; `None` for `origin`
    /// and for an all-agents binding (it lasts until the owner revokes it).
    pub expires_at: Option<i64>,
    /// `one` (the claiming agent only) or `all` (every agent on this server;
    /// always with scope `all`, owner-only).
    pub agents: String,
}

impl Binding {
    pub fn all_sites(&self) -> bool {
        self.scope == "all"
    }
    /// "All my agents": any agent on this server may use this browser.
    pub fn all_agents(&self) -> bool {
        self.all_sites() && self.agents == "all"
    }
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize)]
pub struct Feedback {
    pub id: String,
    pub binding_id: String,
    pub client_id: String,
    pub status: String,
    pub reason: Option<String>,
    /// The chat this feedback goes to when it is not the connection's own.
    pub session: Option<String>,
    #[serde(skip)]
    pub artifact_dir: String,
    #[serde(skip)]
    pub prompt: String,
}

/// Atomic rolling-minute limit; shared across requests and server restarts.
pub async fn admit(
    tx: &mut Transaction<'_, Sqlite>,
    key: &str,
    max: i64,
    now: i64,
) -> sqlx::Result<bool> {
    let window = now / 60;
    sqlx::query("INSERT INTO browser_feedback_limits(key,window,attempts) VALUES(?,?,1) ON CONFLICT(key) DO UPDATE SET attempts=CASE WHEN window=excluded.window THEN attempts+1 ELSE 1 END,window=excluded.window")
        .bind(key).bind(window).execute(&mut **tx).await?;
    let n: i64 = sqlx::query_scalar("SELECT attempts FROM browser_feedback_limits WHERE key=?")
        .bind(key)
        .fetch_one(&mut **tx)
        .await?;
    Ok(n <= max)
}

pub async fn pairing(pool: &SqlitePool, id: &str) -> sqlx::Result<Option<Pairing>> {
    sqlx::query_as("SELECT id,token_hash,origin,expires_at,binding_id,scope,agents FROM browser_feedback_pairings WHERE id=?").bind(id).fetch_optional(pool).await
}
pub async fn binding(pool: &SqlitePool, id: &str) -> sqlx::Result<Option<Binding>> {
    sqlx::query_as(
        "SELECT id,origin,session,token_hash,revoked_at,company_id,paired_by_user_id,paired_by_company_id,scope,expires_at,agents FROM browser_feedback_bindings WHERE id=?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}
pub async fn binding_for_token(pool: &SqlitePool, hash: &str) -> sqlx::Result<Option<Binding>> {
    sqlx::query_as("SELECT id,origin,session,token_hash,revoked_at,company_id,paired_by_user_id,paired_by_company_id,scope,expires_at,agents FROM browser_feedback_bindings WHERE token_hash=? AND revoked_at IS NULL").bind(hash).fetch_optional(pool).await
}
pub async fn bindings(pool: &SqlitePool, session: &str) -> sqlx::Result<Vec<Binding>> {
    sqlx::query_as("SELECT id,origin,session,token_hash,revoked_at,company_id,paired_by_user_id,paired_by_company_id,scope,expires_at,agents FROM browser_feedback_bindings WHERE session=? AND revoked_at IS NULL ORDER BY created_at DESC").bind(session).fetch_all(pool).await
}
/// Unrevoked "All my agents" bindings (any session).
pub async fn all_agent_bindings(pool: &SqlitePool) -> sqlx::Result<Vec<Binding>> {
    sqlx::query_as("SELECT id,origin,session,token_hash,revoked_at,company_id,paired_by_user_id,paired_by_company_id,scope,expires_at,agents FROM browser_feedback_bindings WHERE agents='all' AND scope='all' AND revoked_at IS NULL ORDER BY created_at DESC").fetch_all(pool).await
}
pub async fn by_client(
    pool: &SqlitePool,
    binding: &str,
    client: &str,
) -> sqlx::Result<Option<Feedback>> {
    sqlx::query_as("SELECT id,binding_id,client_id,status,reason,session,artifact_dir,prompt FROM browser_feedback WHERE binding_id=? AND client_id=?").bind(binding).bind(client).fetch_optional(pool).await
}
pub async fn get(pool: &SqlitePool, id: &str) -> sqlx::Result<Option<Feedback>> {
    sqlx::query_as("SELECT id,binding_id,client_id,status,reason,session,artifact_dir,prompt FROM browser_feedback WHERE id=?").bind(id).fetch_optional(pool).await
}
pub async fn queued(pool: &SqlitePool) -> sqlx::Result<Vec<Feedback>> {
    sqlx::query_as("SELECT f.id,f.binding_id,f.client_id,f.status,f.reason,f.session,f.artifact_dir,f.prompt FROM browser_feedback f JOIN browser_feedback_bindings b ON b.id=f.binding_id WHERE f.status='queued' AND b.revoked_at IS NULL AND NOT EXISTS (SELECT 1 FROM browser_feedback earlier JOIN browser_feedback_bindings eb ON eb.id=earlier.binding_id WHERE COALESCE(earlier.session,eb.session)=COALESCE(f.session,b.session) AND eb.revoked_at IS NULL AND earlier.status IN ('queued','sending') AND earlier.rowid<f.rowid) ORDER BY f.updated_at,f.rowid LIMIT 20").fetch_all(pool).await
}
pub async fn transition(
    pool: &SqlitePool,
    id: &str,
    from: &str,
    to: &str,
    reason: Option<&str>,
) -> sqlx::Result<bool> {
    let n = sqlx::query(
        "UPDATE browser_feedback SET status=?,reason=?,updated_at=? WHERE id=? AND status=?",
    )
    .bind(to)
    .bind(reason)
    .bind(chrono::Utc::now().timestamp())
    .bind(id)
    .bind(from)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n == 1)
}
pub async fn recover(pool: &SqlitePool) -> sqlx::Result<u64> {
    fail_inflight(
        pool,
        "Server restarted during delivery. Check the terminal before resending.",
    )
    .await
}
pub async fn fail_inflight(pool: &SqlitePool, reason: &str) -> sqlx::Result<u64> {
    Ok(sqlx::query(
        "UPDATE browser_feedback SET status='failed',reason=?,updated_at=? WHERE status='sending'",
    )
    .bind(reason)
    .bind(chrono::Utc::now().timestamp())
    .execute(pool)
    .await?
    .rows_affected())
}
