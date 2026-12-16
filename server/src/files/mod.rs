//! Files browser + editor + uploader.
//!
//! Endpoints (all bearer-protected — merged into the protected router so the auth
//! layer wraps them; there is no localhost/loopback bypass):
//!
//! | Method | Path                       | Purpose                              |
//! |--------|----------------------------|--------------------------------------|
//! | GET    | `/api/ls`                  | list a directory                     |
//! | GET    | `/api/file`                | type-aware read                      |
//! | PUT    | `/api/file`                | write a text file (whitelisted ext)  |
//! | GET    | `/api/file/raw`            | byte stream w/ Range + ETag          |
//! | POST   | `/api/fs/upload`           | multipart upload (200 MB cap, buffered) |
//! | POST   | `/api/fs/uploads`          | init a CHUNKED, RESUMABLE upload (≤ 10 GB) |
//! | GET    | `/api/fs/uploads/{id}`     | bytes received so far (the resume point) |
//! | PATCH  | `/api/fs/uploads/{id}`     | append one streamed chunk            |
//! | POST   | `/api/fs/uploads/{id}/complete` | verify + atomic rename into place |
//! | DELETE | `/api/fs/uploads/{id}`     | cancel + cleanup                     |
//! | DELETE | `/api/fs/delete`           | delete a file or directory           |
//! | POST   | `/api/fs/mkdir`            | create a directory (parents incl.)   |
//! | POST   | `/api/fs/rename`           | rename === move a file or directory  |
//! | POST   | `/api/fs/copy`             | copy a single file                   |
//! | POST   | `/api/upload`              | base64 single-file upload (20 MB) — images AND arbitrary files; returns the absolute path |
//! | GET    | `/api/uploads/{filename}`  | serve a previously uploaded file     |
//! | GET    | `/api/autocomplete/dir`    | dir typeahead                        |
//!
//! Every path flows through [`path_safe::resolve_safe`] before any filesystem
//! access, and reads/writes go through the `O_NOFOLLOW` helpers in
//! [`path_safe`] (TOCTOU defense). Destructive calls (`PUT`, `DELETE`) write an
//! `audit_log` row.

pub mod path_safe;
pub mod range;
pub mod transport;
pub mod uploads;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Multipart, Query, State};
use axum::http::{header, HeaderMap, Response, StatusCode};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine;
use once_cell::sync::Lazy;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

use crate::db;
use crate::error::AppError;
use crate::state::AppState;

use transport::FileTransport;

const CACHE_HEADER: &str = "private, max-age=3600, immutable";
const TEXT_LIMIT: usize = 1024 * 1024; // 1 MB (logs and configs are the 200 KB victims)
const CSV_LIMIT: usize = 5 * 1024 * 1024; // 5 MB
const IMAGE_MAX: u64 = 5 * 1024 * 1024; // 5 MB
const PDF_MAX: u64 = 10 * 1024 * 1024; // 10 MB
/// Base64 single-file cap for `POST /api/upload` (decoded bytes). `pub(crate)`
/// so `GET /api/capabilities` reports the real value instead of a copy.
pub(crate) const UPLOAD_MAX: usize = 20 * 1024 * 1024;
const FS_UPLOAD_MAX: u64 = 200 * 1024 * 1024; // multipart cap

const IMAGE_EXTS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "ico", "heic", "heif",
];
const VIDEO_EXTS: &[&str] = &["mp4", "mov", "webm", "avi", "mkv", "m4v"];
const AUDIO_EXTS: &[&str] = &["mp3", "wav", "ogg", "m4a", "aac", "flac"];

/// Extensions accepted by `PUT /api/file`. Files with no
/// extension (`Dockerfile`, `Makefile`) are also writable — handled separately.
const WRITABLE_EXTS: &[&str] = &[
    "md", "markdown", "mdx", "txt", "json", "yml", "yaml", "toml", "ini", "cfg", "sh", "bash",
    "zsh", "py", "js", "ts", "jsx", "tsx", "mjs", "cjs", "css", "scss", "less", "html", "htm",
    "xml", "svg", "csv", "sql", "graphql", "proto", "go", "rs", "java", "rb", "php", "swift", "kt",
    "c", "cpp", "h", "cs", "r", "lua", "pl", "env", "gitignore", "dockerignore", "tf", "hcl",
    "conf", "log", "makefile",
];

/// Build the files sub-router. Returns a `Router<AppState>` (state-typed but not
/// yet provided) so it can be `.merge`d into the protected router *before* its
/// shared bearer-auth layer and single `.with_state` — the registry pattern in
/// `http.rs`. Every route here is therefore auth-protected; there is no
/// localhost/loopback bypass.
pub fn router_for() -> Router<AppState> {
    Router::new()
        .route("/api/ls", get(ls))
        .route("/api/file", get(get_file).put(put_file))
        .route("/api/file/raw", get(get_raw).layer(axum::middleware::from_fn(content_safety_mw)))
        .route(
            "/api/fs/upload",
            post(fs_upload).layer(DefaultBodyLimit::max((FS_UPLOAD_MAX + 1024 * 1024) as usize)),
        )
        .route("/api/fs/delete", delete(fs_delete))
        // The three namespace verbs. POST + JSON in/out; both paths of a
        // two-path verb ride the same `transport_for_session → jail_for →
        // safe_path_scoped` chain, with the same jail and the same transport.
        .route("/api/fs/mkdir", post(fs_mkdir))
        .route("/api/fs/rename", post(fs_rename))
        .route("/api/fs/copy", post(fs_copy))
        .route(
            "/api/upload",
            post(upload).layer(DefaultBodyLimit::max(UPLOAD_MAX * 2)),
        )
        .route(
            "/api/uploads/{filename}",
            get(serve_upload).layer(axum::middleware::from_fn(content_safety_mw)),
        )
        .route("/api/autocomplete/dir", get(autocomplete_dir))
        // List the deploy-configured project dirs' immediate subdirs with
        // git-repo metadata, so the "Where" picker can render real
        // project rows with a tiny `git` tag (or a calm warning when a folder
        // isn't a git repo — teammates each need their own git worktree per the
        // official Agent Teams doc). Hidden entries are filtered.
        .route("/api/projects/repos", get(projects_repos))
        // The chunked/resumable upload surface. Merged rather than inlined so
        // the raised body limit stays scoped to ITS `PATCH` route and cannot
        // leak onto anything here.
        .merge(uploads::routes())
}

// ──────────────────────────── query/body shapes ────────────────────────────

#[derive(Debug, Deserialize)]
struct LsQuery {
    path: String,
    #[serde(default)]
    hidden: Option<String>,
    /// When set, the named session's `host_id` (if any)
    /// picks the remote SSH transport. Absent / unknown → local FS (the
    /// legacy contract — every existing caller keeps working).
    #[serde(default)]
    session: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FileQuery {
    path: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    session: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PutBody {
    path: String,
    content: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    session: Option<String>,
    /// Unix epoch SECONDS the client believes the file was last modified, as
    /// handed to it by `GET /api/file`. Absent = the legacy blind write.
    /// `Some(0)` is the "I am creating a NEW file" assertion. See [`put_file`].
    #[serde(default)]
    if_modified: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct MkdirBody {
    path: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    session: Option<String>,
    /// Create the directory on this remote host (no session exists yet).
    #[serde(default)]
    host_id: Option<i64>,
}

/// The shared body of the two two-path verbs (`rename`, `copy`). `overwrite` is
/// a BODY field, not a query param — these are JSON POSTs and a mixed
/// convention is a footgun. Default `false`: silently clobbering is
/// unacceptable when three bots and a human share a drive.
#[derive(Debug, Deserialize)]
struct MoveBody {
    from: String,
    to: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    overwrite: bool,
}

#[derive(Debug, Deserialize)]
struct DeleteBody {
    path: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    session: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UploadBody {
    name: String,
    data: String,
}

#[derive(Debug, Deserialize)]
struct AutocompleteQuery {
    #[serde(default)]
    q: String,
    /// When `hidden=0`, dotfile subdirs (`.git`, `.cache`,
    /// `.next`, …) are filtered from the typeahead. Default is unspecified
    /// (legacy behavior, hidden included) so any existing caller's contract is
    /// preserved byte-for-byte; the new "Where" picker passes `hidden=0`.
    #[serde(default)]
    hidden: Option<String>,
    /// Complete on this remote host instead of the supermux machine (the
    /// new-session sheet has no session to name yet).
    #[serde(default)]
    host_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct ProjectsQuery {
    /// List the home directory of this remote host instead of the projects root.
    #[serde(default)]
    host_id: Option<i64>,
}

// ────────────────────────── transport resolution ──────────────────────────

/// Look up the [`FileTransport`] for an optional `session` name. Missing /
/// unknown session → local FS (the legacy behaviour, byte-for-byte). A known
/// session whose `host_id` is `NULL` is also local. Only when the session
/// row has a non-NULL `host_id` do we dispatch via `SshFileTransport`.
///
/// **P3b — the single company choke point for the files plane.** Every file
/// handler resolves its transport here, so this is where a scoped human is
/// fenced (mirroring the sessions scope layer's single-choke-point discipline):
///
///   1. **Session ownership.** A scoped human may only NAME a session in their
///      own company. A foreign-company (or nonexistent) `session` collapses to
///      the uniform `session '{name}'` 404 via
///      [`crate::scope::authorize_session_for_human`], so a member can never
///      target another company's host or session through the `session` field.
///   2. **No remote hosts for a scoped human.** The local `company_root` jail
///      ([`jail_for`]) confines paths on the LOCAL filesystem only — it cannot
///      confine a remote host's filesystem. So a scoped human is REFUSED any
///      remote transport in v1 (owner/admin keep full remote access, exactly as
///      before): a session with a non-NULL `host_id` yields the same uniform
///      404. A scoped member therefore gets LOCAL company-root files only.
async fn transport_for_session(
    state: &AppState,
    ctx: &crate::scope::OptCtx,
    session: Option<&str>,
) -> Result<Arc<dyn FileTransport>, AppError> {
    // (1) A scoped human may only name a session in their own company.
    if let Some(name) = session {
        crate::scope::authorize_session_for_human(state, ctx.0.as_ref(), name).await?;
    }
    let host_id = match session {
        None => None,
        Some(name) => match db::sessions::get(&state.pool, name).await {
            Ok(Some(s)) => s.host_id,
            // Unknown session is NOT an error — the caller may simply not have
            // a session context (the legacy contract). The endpoint operates
            // on the local FS in that case.
            Ok(None) => None,
            Err(e) => return Err(AppError::Internal(e.into())),
        },
    };
    // (2) A scoped human is refused remote transports entirely — the local
    // company_root jail cannot confine a remote host filesystem. Uniform 404,
    // so the host's existence is never revealed. Owner/admin (Scope::All) fall
    // through unchanged with full remote access.
    if host_id.is_some()
        && matches!(
            crate::scope::Scope::of(ctx.0.as_ref()),
            crate::scope::Scope::Company(_)
        )
    {
        return Err(AppError::NotFound(match session {
            Some(name) => format!("session '{name}'"),
            None => "session".to_string(),
        }));
    }
    Ok(transport::resolve(&state.host_pool, host_id))
}

/// The [`FileTransport`] for an explicit remote host (no session to name yet); a scoped
/// human is refused remote hosts with the uniform 404, as in [`transport_for_session`].
fn transport_for_host(
    state: &AppState,
    ctx: &crate::scope::OptCtx,
    host_id: i64,
) -> Result<Arc<dyn FileTransport>, AppError> {
    if matches!(crate::scope::Scope::of(ctx.0.as_ref()), crate::scope::Scope::Company(_)) {
        return Err(AppError::NotFound("host".to_string()));
    }
    Ok(transport::resolve(&state.host_pool, Some(host_id)))
}

/// Path-safety + transport in one. Local transports go through the original
/// `resolve_safe` (canonicalize, blocklist, jail). Remote transports go
/// through the text-based blocklist (`resolve_safe_remote`) — we cannot
/// canonicalize a remote path against our local FS.
///
/// **Remote symlink hop (H2).** Before applying the remote blocklist we ask
/// the transport to `readlink -f` the path over the warm ControlMaster. That
/// folds a `~/safe-link -> ~/.ssh` symlink into the real `.ssh` path so the
/// blocklist sees what `cat` would actually open. If `readlink -f` fails on
/// the remote (e.g. older BSD `readlink`, broken link, transient ssh error)
/// we log the reason and fall back to the unresolved input — the blocklist
/// still runs on SOMETHING, never silently allowed.
async fn safe_path(
    transport: &Arc<dyn FileTransport>,
    input: &str,
    jail: Option<&Path>,
) -> Result<PathBuf, AppError> {
    let is_local = is_local_transport(transport);
    if is_local {
        Ok(path_safe::resolve_safe(input, jail).await?)
    } else {
        // The jail is a LOCAL FS concept; it doesn't apply to remote paths
        // (the global browser never sets one anyway). Honor only the blocklist.
        // First-pass blocklist on the literal input — rejects obvious bad
        // paths (and validates absoluteness / NUL bytes / `..`) before we
        // spend an ssh round-trip on `readlink -f`.
        let literal = path_safe::resolve_safe_remote(input)?;
        // Now resolve symlinks remotely and re-check the resolved path.
        match transport.realpath(&literal).await {
            Ok(resolved) => {
                let resolved_s = resolved.to_string_lossy().into_owned();
                Ok(path_safe::resolve_safe_remote(&resolved_s)?)
            }
            Err(e) => {
                tracing::warn!(
                    "remote readlink -f failed for {input:?}: {e}; falling back to unresolved path (blocklist still applies)"
                );
                Ok(literal)
            }
        }
    }
}

/// True iff `transport` is the local-FS impl. Used to pick the right path
/// safety routine and to keep the local hot-path on `tokio::fs` (`O_NOFOLLOW`
/// + Range seek) rather than the trait's full-file `read()`.
fn is_local_transport(transport: &Arc<dyn FileTransport>) -> bool {
    transport.is_local()
}

/// P3b — the per-request company jail. `None` for owner/admin (the global file
/// browser, unrestricted); `Some(root_dir)` for a scoped human, confining every
/// path resolution under their company root. Errors are surfaced as a uniform
/// 404 by [`safe_path_scoped`].
async fn jail_for(state: &AppState, ctx: &crate::scope::OptCtx) -> Result<Option<PathBuf>, AppError> {
    crate::scope::company_jail(state, ctx.0.as_ref()).await
}

/// [`safe_path`] with the P3b jail applied. When a jail is set (a scoped human),
/// ANY resolution failure — outside the jail, blocked, malformed, or a genuine
/// "not found" — collapses to a single `AppError::NotFound`, so a member can
/// never distinguish "exists but not yours" from "does not exist" (and never
/// receives bytes for a path outside their company root). Owner/admin (`jail =
/// None`) keep the original, precise error mapping — behaviour-neutral.
async fn safe_path_scoped(
    transport: &Arc<dyn FileTransport>,
    input: &str,
    jail: Option<&Path>,
) -> Result<PathBuf, AppError> {
    match safe_path(transport, input, jail).await {
        Ok(p) => Ok(p),
        Err(_) if jail.is_some() => Err(AppError::NotFound("path not found".to_string())),
        Err(e) => Err(e),
    }
}

// ──────────────────────────────── handlers ─────────────────────────────────

/// `GET /api/ls` — list a directory's entries.
async fn ls(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
    Query(q): Query<LsQuery>,
) -> Result<Json<Value>, AppError> {
    let transport = transport_for_session(&state, &ctx, q.session.as_deref()).await?;
    let jail = jail_for(&state, &ctx).await?;
    let abs = safe_path_scoped(&transport, &to_abs(&q.path, None), jail.as_deref()).await?;
    let show_hidden = is_truthy(q.hidden.as_deref());

    let raw = transport.list_dir(&abs).await.map_err(map_transport)?;
    let mut entries: Vec<Value> = Vec::with_capacity(raw.len());
    for e in raw {
        if !show_hidden && e.name.starts_with('.') {
            continue;
        }
        entries.push(json!({
            "name": e.name,
            "type": if e.is_dir { "dir" } else { "file" },
            "size": e.size.unwrap_or(0),
            "modified": e.modified.unwrap_or(0),
        }));
    }
    // Directories first, then by name — a stable, predictable order.
    entries.sort_by(|a, b| {
        let ad = a["type"] == json!("dir");
        let bd = b["type"] == json!("dir");
        bd.cmp(&ad).then_with(|| {
            a["name"].as_str().unwrap_or("").cmp(b["name"].as_str().unwrap_or(""))
        })
    });

    Ok(Json(json!({
        "path": abs.to_string_lossy(),
        "parent": abs.parent().map(|p| p.to_string_lossy().into_owned()),
        "entries": entries,
    })))
}

/// `GET /api/file` — read a file with a type-aware JSON envelope.
async fn get_file(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
    Query(q): Query<FileQuery>,
) -> Result<Json<Value>, AppError> {
    let transport = transport_for_session(&state, &ctx, q.session.as_deref()).await?;
    let jail = jail_for(&state, &ctx).await?;
    let abs = safe_path_scoped(&transport, &to_abs(&q.path, q.cwd.as_deref()), jail.as_deref()).await?;
    let stat = transport.stat(&abs).await.map_err(map_transport)?;
    if stat.is_dir {
        return Err(AppError::BadRequest("path is a directory".into()));
    }
    let size = stat.size;
    let modified = stat.modified;
    let ext = extension_lower(&abs);
    let path_str = abs.to_string_lossy().into_owned();

    if IMAGE_EXTS.contains(&ext.as_str()) {
        if size > IMAGE_MAX {
            return Err(AppError::BadRequest("image exceeds 5 MB".into()));
        }
        let bytes = read_all(&transport, &abs).await?;
        let mime = mime_for(&abs);
        let data_url = format!("data:{mime};base64,{}", b64_standard().encode(&bytes));
        return Ok(Json(json!({
            "path": path_str, "is_image": true, "data_url": data_url, "mime": mime,
        })));
    }

    if ext == "pdf" {
        if size > PDF_MAX {
            return Err(AppError::BadRequest("pdf exceeds 10 MB".into()));
        }
        let bytes = read_all(&transport, &abs).await?;
        let data_url = format!("data:application/pdf;base64,{}", b64_standard().encode(&bytes));
        return Ok(Json(json!({ "path": path_str, "is_pdf": true, "data_url": data_url })));
    }

    if VIDEO_EXTS.contains(&ext.as_str()) {
        return Ok(Json(json!({
            "path": path_str, "is_video": true, "mime": mime_for(&abs),
            "size": size, "modified": modified,
        })));
    }

    if AUDIO_EXTS.contains(&ext.as_str()) {
        return Ok(Json(json!({
            "path": path_str, "is_audio": true, "mime": mime_for(&abs), "size": size,
        })));
    }

    // Binary sniff: a NUL byte in the first 8 KB.
    let head = read_head(&transport, &abs, 8192).await?;
    if head.contains(&0) {
        return Ok(Json(json!({
            "path": path_str, "is_binary": true, "size": size, "ext": ext,
        })));
    }

    // Text.
    let limit = if matches!(ext.as_str(), "csv" | "tsv") { CSV_LIMIT } else { TEXT_LIMIT };
    let (content, truncated) = read_text(&transport, &abs, limit).await?;
    Ok(Json(json!({
        "path": path_str,
        "content": content,
        "is_markdown": matches!(ext.as_str(), "md" | "markdown" | "mdx"),
        "is_csv": matches!(ext.as_str(), "csv" | "tsv"),
        "is_html": matches!(ext.as_str(), "html" | "htm"),
        "truncated": truncated,
        // The editor hands `modified` straight back as `PUT`'s `if_modified`
        // (the lost-update guard); without it the client has nothing to send.
        // The video/audio/binary branches already carry these.
        "size": size,
        "modified": modified,
    })))
}

/// `PUT /api/file` — write a whitelisted text file, creating parents as needed.
async fn put_file(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
    Json(body): Json<PutBody>,
) -> Result<Json<Value>, AppError> {
    let raw = to_abs(&body.path, body.cwd.as_deref());
    if !is_writable_target(Path::new(&raw)) {
        return Err(AppError::Forbidden("file extension is not writable".into()));
    }

    let transport = transport_for_session(&state, &ctx, body.session.as_deref()).await?;
    let jail = jail_for(&state, &ctx).await?;
    // resolve_safe canonicalizes the nearest existing ancestor, so a brand-new
    // (non-existent) target resolves without 500ing. The jail confines a scoped
    // human's writes under their company root (a write outside → uniform 404).
    let abs = safe_path_scoped(&transport, &raw, jail.as_deref()).await?;

    // D2 — the lost-update guard. With bots actively editing, a blind write is
    // silent data loss in both directions (human clobbers bot, bot clobbers
    // human). An ABSENT `if_modified` keeps the historical blind write, so
    // every existing caller is byte-for-byte unaffected.
    //
    // TWO HONEST LIMITS, both real:
    //   * `Stat.modified` is whole SECONDS (`local_mtime`), so two writes inside
    //     the same second are indistinguishable. This narrows the window; it
    //     does not close it.
    //   * `stat` → `write` is NOT atomic. A bot writing between the two still
    //     wins silently. Closing that needs an O_EXCL/rename dance the local hot
    //     path does not have.
    // Existence is probed with the DEFINITIVE `exists` (never `stat(..).is_ok()`,
    // which conflates "absent" with "could not ask"); an indeterminate answer
    // fails closed into an error rather than "assume absent".
    if let Some(want) = body.if_modified {
        let exists = transport.exists(&abs).await.map_err(map_transport)?;
        if want == 0 {
            // "I am creating a new file."
            if exists {
                return Err(AppError::Conflict("file already exists".into()));
            }
        } else if !exists {
            return Err(AppError::Conflict("file no longer exists".into()));
        } else {
            let stat = transport.stat(&abs).await.map_err(map_transport)?;
            if stat.modified != want {
                return Err(AppError::Conflict("file changed on disk".into()));
            }
        }
    }

    // For the LOCAL transport keep the old `safe_open_write` (`O_NOFOLLOW`)
    // hot path — it defends a TOCTOU symlink swap on the final component.
    // The remote transport's atomic-rename `write` provides the same property
    // at the SSH layer (a writer can't race the rename into a symlink target
    // we don't own).
    if is_local_transport(&transport) {
        if let Some(parent) = abs.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(map_io)?;
        }
        let mut f = path_safe::safe_open_write(&abs).await.map_err(map_io)?;
        f.write_all(body.content.as_bytes()).await.map_err(map_io)?;
        f.flush().await.map_err(map_io)?;
    } else {
        transport
            .write(&abs, body.content.as_bytes())
            .await
            .map_err(map_transport)?;
    }

    db::audit::log(
        &state.pool,
        "user",
        "file.put",
        &abs.to_string_lossy(),
        json!({ "bytes": body.content.len(), "if_modified": body.if_modified }),
    )
    .await
    .ok();
    emit_files_event(&state, "put", &abs, None, body.session.as_deref()).await;

    Ok(Json(json!({ "ok": true, "path": abs.to_string_lossy() })))
}

/// `GET /api/file/raw` — stream bytes with Range + ETag.
///
/// LIMITATION: native byte-range reads only work for the
/// LOCAL transport (which can `O_NOFOLLOW` + `seek`). Remote requests with a
/// `Range:` header materialise the full file in memory on the server, slice
/// the requested window, and return `206 Partial Content`. That's correct
/// (the FE only ever sends single ranges for `<video>`/`<audio>` resume) but
/// it's NOT efficient for huge remote files — a future russh-sftp swap would
/// give us native partial reads.
async fn get_raw(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
    headers: HeaderMap,
    Query(q): Query<FileQuery>,
) -> Result<Response<Body>, AppError> {
    let transport = transport_for_session(&state, &ctx, q.session.as_deref()).await?;
    let jail = jail_for(&state, &ctx).await?;
    let abs = safe_path_scoped(&transport, &to_abs(&q.path, q.cwd.as_deref()), jail.as_deref()).await?;
    let stat = transport.stat(&abs).await.map_err(map_transport)?;
    if stat.is_dir {
        return Err(AppError::BadRequest("path is a directory".into()));
    }
    let total = stat.size;
    let mime = mime_for(&abs);
    // The validator covers the type (see `range::etag`), so a type change can
    // never be answered 304.
    let etag = range::etag(stat.modified, total, &mime);

    // Conditional GET.
    if let Some(inm) = header_str(&headers, header::IF_NONE_MATCH) {
        if inm.split(',').any(|t| t.trim() == etag) {
            // Content-Type rides along so `content_safety_mw` can tell an
            // inert 304 from an active one (it is the same as the 200's).
            return build(
                StatusCode::NOT_MODIFIED,
                &[
                    (header::CONTENT_TYPE, &mime),
                    (header::ETAG, &etag),
                    (header::CACHE_CONTROL, CACHE_HEADER),
                ],
                Body::empty(),
            );
        }
    }

    // Range request.
    if let Some(rh) = header_str(&headers, header::RANGE) {
        match range::parse_range(&rh, total) {
            Some(r) => {
                let buf = if is_local_transport(&transport) {
                    // Local hot path: O_NOFOLLOW + seek, only read the window.
                    use tokio::io::{AsyncReadExt, AsyncSeekExt};
                    let mut f = path_safe::safe_open_read(&abs).await.map_err(map_io)?;
                    f.seek(std::io::SeekFrom::Start(r.start)).await.map_err(map_io)?;
                    let mut buf = vec![0u8; r.len() as usize];
                    f.read_exact(&mut buf).await.map_err(map_io)?;
                    buf
                } else {
                    // Remote: full read then slice. See doc-comment above.
                    let all = transport.read(&abs).await.map_err(map_transport)?;
                    let start = r.start as usize;
                    let end = (r.end as usize + 1).min(all.len());
                    all.get(start..end).unwrap_or(&[]).to_vec()
                };
                let content_range = format!("bytes {}-{}/{}", r.start, r.end, total);
                let len = r.len().to_string();
                return build(
                    StatusCode::PARTIAL_CONTENT,
                    &[
                        (header::CONTENT_TYPE, &mime),
                        (header::CONTENT_RANGE, &content_range),
                        (header::ACCEPT_RANGES, "bytes"),
                        (header::CONTENT_LENGTH, &len),
                        (header::ETAG, &etag),
                        (header::CACHE_CONTROL, CACHE_HEADER),
                    ],
                    Body::from(buf),
                );
            }
            None => {
                let cr = format!("bytes */{total}");
                return build(
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    &[(header::CONTENT_RANGE, &cr)],
                    Body::empty(),
                );
            }
        }
    }

    // Full body.
    let bytes = read_all(&transport, &abs).await?;
    let len = total.to_string();
    build(
        StatusCode::OK,
        &[
            (header::CONTENT_TYPE, &mime),
            (header::ACCEPT_RANGES, "bytes"),
            (header::CONTENT_LENGTH, &len),
            (header::ETAG, &etag),
            (header::CACHE_CONTROL, CACHE_HEADER),
        ],
        Body::from(bytes),
    )
}

/// `POST /api/fs/upload` — multipart upload into a chosen directory.
async fn fs_upload(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
    mut mp: Multipart,
) -> Result<Json<Value>, AppError> {
    let mut dir: Option<String> = None;
    let mut session: Option<String> = None;
    let mut files: Vec<(String, bytes::Bytes)> = Vec::new();
    let mut total: u64 = 0;

    while let Some(field) = mp.next_field().await.map_err(|e| AppError::BadRequest(e.to_string()))? {
        match field.file_name().map(|s| s.to_string()) {
            None => match field.name() {
                Some("dir") => {
                    dir = Some(field.text().await.map_err(|e| AppError::BadRequest(e.to_string()))?);
                }
                Some("session") => {
                    session = Some(
                        field.text().await.map_err(|e| AppError::BadRequest(e.to_string()))?,
                    );
                }
                _ => {}
            },
            Some(fname) => {
                let data = field.bytes().await.map_err(|e| AppError::BadRequest(e.to_string()))?;
                total += data.len() as u64;
                if total > FS_UPLOAD_MAX {
                    return Err(AppError::BadRequest("upload exceeds 200 MB".into()));
                }
                files.push((fname, data));
            }
        }
    }

    let dir = dir.ok_or_else(|| AppError::BadRequest("missing `dir` field".into()))?;
    let transport = transport_for_session(&state, &ctx, session.as_deref()).await?;
    let jail = jail_for(&state, &ctx).await?;
    let dir_abs = safe_path_scoped(&transport, &to_abs(&dir, None), jail.as_deref()).await?;
    let dir_stat = transport.stat(&dir_abs).await.map_err(map_transport)?;
    if !dir_stat.is_dir {
        return Err(AppError::BadRequest("`dir` is not a directory".into()));
    }

    let mut saved = Vec::new();
    for (raw_name, data) in files {
        let target = if is_local_transport(&transport) {
            dedupe_path_local(&dir_abs, &sanitize_filename(&raw_name)).await
        } else {
            dedupe_path_remote(&transport, &dir_abs, &sanitize_filename(&raw_name)).await
        };
        if is_local_transport(&transport) {
            let mut f = path_safe::safe_open_write(&target).await.map_err(map_io)?;
            f.write_all(&data).await.map_err(map_io)?;
            f.flush().await.map_err(map_io)?;
        } else {
            transport.write(&target, &data).await.map_err(map_transport)?;
        }
        // The multipart upload had NO audit row until now — it is the one
        // mutating file handler that wrote nothing to the ledger.
        db::audit::log(
            &state.pool,
            "user",
            "file.upload",
            &target.to_string_lossy(),
            json!({ "bytes": data.len() }),
        )
        .await
        .ok();
        emit_files_event(&state, "upload", &target, None, session.as_deref()).await;
        saved.push(json!({
            "name": target.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            "size": data.len(),
        }));
    }

    Ok(Json(json!({ "saved": saved })))
}

/// `DELETE /api/fs/delete` — remove a file (or a directory, recursively).
///
/// LIMITATION: over the remote transport, directory deletes
/// are REFUSED (a stray `rm -rf` over the wire is too easy to misuse). The
/// remote transport returns an error which surfaces as 400 here. Local
/// deletes keep their full recursive semantics.
async fn fs_delete(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
    Json(body): Json<DeleteBody>,
) -> Result<Json<Value>, AppError> {
    let transport = transport_for_session(&state, &ctx, body.session.as_deref()).await?;
    let jail = jail_for(&state, &ctx).await?;
    let abs = safe_path_scoped(&transport, &to_abs(&body.path, body.cwd.as_deref()), jail.as_deref()).await?;

    // A company ROOT is never deletable — and this is the sharpest edge of the
    // three, because `safe_path_scoped` cannot catch it: the jail check is
    // `abs.starts_with(jail_canon)`, which the jail ROOT trivially satisfies on
    // itself. Without this guard a scoped member could name their own
    // `root_dir` (which `GET /api/companies` hands them) and `remove_dir_all`
    // the entire company Drive in one request. Same helper, same 403 as
    // `fs_rename`.
    if is_company_root(&state, &abs).await {
        return Err(AppError::Forbidden(
            "a company root cannot be deleted".into(),
        ));
    }

    if is_local_transport(&transport) {
        let meta = tokio::fs::symlink_metadata(&abs).await.map_err(map_io)?;
        if meta.is_dir() {
            tokio::fs::remove_dir_all(&abs).await.map_err(map_io)?;
        } else {
            tokio::fs::remove_file(&abs).await.map_err(map_io)?;
        }
    } else {
        transport.delete(&abs).await.map_err(map_transport)?;
    }

    db::audit::log(&state.pool, "user", "file.delete", &abs.to_string_lossy(), json!({}))
        .await
        .ok();
    emit_files_event(&state, "delete", &abs, None, body.session.as_deref()).await;

    Ok(Json(json!({ "ok": true, "deleted": abs.to_string_lossy() })))
}

/// `POST /api/fs/mkdir` — create a directory, parents included.
///
/// Parents ARE created (`create_dir_all` / `mkdir -p`), but the TARGET itself
/// must not exist — 409 otherwise. Idempotent-mkdir is a silent no-op that hides
/// a typo on a shared drive. `WRITABLE_EXTS` does not apply: a directory has no
/// extension and this is a namespace op, not a write.
async fn fs_mkdir(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
    Json(body): Json<MkdirBody>,
) -> Result<Json<Value>, AppError> {
    let transport = match body.host_id {
        Some(host_id) => transport_for_host(&state, &ctx, host_id)?,
        None => transport_for_session(&state, &ctx, body.session.as_deref()).await?,
    };
    let jail = jail_for(&state, &ctx).await?;
    let abs =
        safe_path_scoped(&transport, &to_abs(&body.path, body.cwd.as_deref()), jail.as_deref())
            .await?;

    // DEFINITIVE existence probe — `exists`, never `stat(..).is_ok()`. An
    // indeterminate answer (`Err`) fails closed through `map_transport`.
    if transport.exists(&abs).await.map_err(map_transport)? {
        return Err(AppError::Conflict("destination exists".into()));
    }
    transport.mkdir(&abs).await.map_err(map_transport)?;

    db::audit::log(&state.pool, "user", "dir.create", &abs.to_string_lossy(), json!({}))
        .await
        .ok();
    emit_files_event(&state, "mkdir", &abs, None, body.session.as_deref()).await;

    Ok(Json(json!({ "ok": true, "path": abs.to_string_lossy() })))
}

/// `POST /api/fs/rename` — rename, which is also MOVE.
///
/// Every check runs BEFORE any mutation, and `from` **and** `to` both ride the
/// full `transport_for_session → jail_for → safe_path_scoped` chain with the
/// same jail and the same transport. A destination that skipped it would be the
/// entire vulnerability class this verb could introduce.
///
/// CROSS-DEVICE CAVEAT: `rename(2)` fails with `EXDEV` across filesystems (a
/// company root on another mount makes that reachable). The transport error is
/// surfaced as-is; a copy+delete fallback is deliberately NOT here — it is
/// non-atomic and needs its own conflict story.
async fn fs_rename(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
    Json(body): Json<MoveBody>,
) -> Result<Json<Value>, AppError> {
    let transport = transport_for_session(&state, &ctx, body.session.as_deref()).await?;
    let jail = jail_for(&state, &ctx).await?;
    let from_abs =
        safe_path_scoped(&transport, &to_abs(&body.from, body.cwd.as_deref()), jail.as_deref())
            .await?;
    let to_abs =
        safe_path_scoped(&transport, &to_abs(&body.to, body.cwd.as_deref()), jail.as_deref())
            .await?;

    // A company ROOT is never renamable: it would desynchronize
    // `companies.root_dir` from disk and, for a member, silently re-point the
    // jail itself. (`fs_delete` has the same hole today — pre-existing, and a
    // one-line reuse of this helper away from being closed.)
    if is_company_root(&state, &from_abs).await {
        return Err(AppError::Forbidden(
            "a company root cannot be renamed or moved".into(),
        ));
    }

    // `to` inside `from` — `/`-delimited prefix compare on the canonicalized
    // paths, so `…/acme-corp` is never read as inside `…/acme`.
    if is_inside(&from_abs, &to_abs) {
        return Err(AppError::BadRequest(
            "cannot move a directory into itself".into(),
        ));
    }

    if !body.overwrite && transport.exists(&to_abs).await.map_err(map_transport)? {
        return Err(AppError::Conflict("destination exists".into()));
    }

    transport.rename(&from_abs, &to_abs).await.map_err(map_transport)?;

    db::audit::log(
        &state.pool,
        "user",
        "file.rename",
        &from_abs.to_string_lossy(),
        json!({ "to": to_abs.to_string_lossy() }),
    )
    .await
    .ok();
    emit_files_event(&state, "rename", &to_abs, Some(&from_abs), body.session.as_deref()).await;

    Ok(Json(json!({
        "ok": true,
        "from": from_abs.to_string_lossy(),
        "to": to_abs.to_string_lossy(),
    })))
}

/// `POST /api/fs/copy` — copy a SINGLE file.
///
/// Recursive directory copy is v2 and gated on a security review (an unbounded
/// walk needs depth + byte caps and a symlink policy), so a directory source is
/// a 400. No size cap is imposed: the local arm is a kernel-side
/// `tokio::fs::copy` and the remote arm is `cp` on the far side — the bytes
/// never materialise in this process.
///
/// The "Duplicate" row action is this verb plus a client-proposed
/// `name (copy).ext` that retries `name (copy 2).ext` on 409. The upload path's
/// `dedupe_path_local` is deliberately NOT reused: silently renaming an
/// explicitly named copy target is the clobber-adjacent surprise the 409 exists
/// to prevent.
async fn fs_copy(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
    Json(body): Json<MoveBody>,
) -> Result<Json<Value>, AppError> {
    let transport = transport_for_session(&state, &ctx, body.session.as_deref()).await?;
    let jail = jail_for(&state, &ctx).await?;
    let from_abs =
        safe_path_scoped(&transport, &to_abs(&body.from, body.cwd.as_deref()), jail.as_deref())
            .await?;
    let to_abs =
        safe_path_scoped(&transport, &to_abs(&body.to, body.cwd.as_deref()), jail.as_deref())
            .await?;

    let stat = transport.stat(&from_abs).await.map_err(map_transport)?;
    if stat.is_dir {
        return Err(AppError::BadRequest(
            "copying a directory is not supported yet".into(),
        ));
    }
    // No company-root refusal here: copying OUT of a company root is a read the
    // caller already has, and the root itself is a directory (refused above).
    if is_inside(&from_abs, &to_abs) {
        return Err(AppError::BadRequest("cannot copy a path onto itself".into()));
    }
    if !body.overwrite && transport.exists(&to_abs).await.map_err(map_transport)? {
        return Err(AppError::Conflict("destination exists".into()));
    }

    transport.copy(&from_abs, &to_abs).await.map_err(map_transport)?;

    db::audit::log(
        &state.pool,
        "user",
        "file.copy",
        &from_abs.to_string_lossy(),
        json!({ "to": to_abs.to_string_lossy() }),
    )
    .await
    .ok();
    emit_files_event(&state, "copy", &to_abs, Some(&from_abs), body.session.as_deref()).await;

    Ok(Json(json!({
        "ok": true,
        "from": from_abs.to_string_lossy(),
        "to": to_abs.to_string_lossy(),
    })))
}

/// Is `to` the same path as `from`, or nested INSIDE it? The compare is
/// `/`-delimited on purpose: a plain `starts_with` on the string would read
/// `/srv/acme-corp` as inside `/srv/acme` and refuse a legitimate rename (the
/// same boundary discipline `confineToCompanyRoot` applies on the FE).
///
/// `to == from` is refused for a FILE too — it is a no-op the caller did not
/// mean, and with `overwrite: true` it would otherwise reach `rename(2)`.
fn is_inside(from: &Path, to: &Path) -> bool {
    let f = from.to_string_lossy();
    let f = f.trim_end_matches('/');
    let t = to.to_string_lossy();
    t == f || t.starts_with(&format!("{f}/"))
}

/// Publish one `files` SSE frame, stamped with the company that OWNS the path.
///
/// ```jsonc
/// // event: files
/// { "op": "write"|"mkdir"|"rename"|"copy"|"put"|"delete"|"upload",
///   "path": "/abs/path",        // the DESTINATION for rename/copy
///   "dir":  "/abs/parent",      // server-computed: the FE must never dirname()
///   "from": "/abs/old"|null,    // rename only
///   "session": "researcher"|null }
/// ```
///
/// There is exactly ONE stamping rule and it lives here (§3.2): the company is
/// derived from the PATH via [`company_for_path`], never from the emitting
/// session. A path under no company root stays unstamped → `Scope::sees(None)`
/// is fail-closed, so the frame reaches owner/admin only. That asymmetry is
/// deliberate: a MISSING update is safe, a WRONGLY stamped one leaks another
/// company's filenames to a member and nothing downstream would catch it.
///
/// `dir` is computed server-side on purpose — the FE would otherwise
/// re-implement `dirname` for two transports and get remote paths wrong.
pub(crate) async fn emit_files_event(
    state: &AppState,
    op: &str,
    path: &Path,
    from: Option<&Path>,
    session: Option<&str>,
) {
    let company = company_for_path(state, path).await;
    // The frame is stamped by its DESTINATION, but it also carries `from`. An
    // OWNER can rename/copy ACROSS company roots (jail `None`), and that frame
    // reaches the DESTINATION company's members — so a foreign `from` would ride
    // company A's absolute path into company B's stream. Drop the source
    // whenever it belongs to a different company than the one being notified;
    // the destination is what the recipients are entitled to see. (A member
    // cannot produce this shape at all: their jail fences both paths into one
    // root.)
    let from = match from {
        Some(f) if company_for_path(state, f).await == company => Some(f),
        _ => None,
    };
    let _ = state.sse_tx.send(crate::state::SseEvent::for_company(
        "files",
        json!({
            "op": op,
            "path": path.to_string_lossy(),
            "dir": path.parent().map(|p| p.to_string_lossy().into_owned()),
            "from": from.map(|p| p.to_string_lossy().into_owned()),
            "session": session,
        }),
        company,
    ));
}

/// The company that OWNS this path, by longest `/`-delimited `root_dir` prefix
/// over ALL companies (archived included — an archived company still has
/// members and a live root on disk). `None` = the path is under no company root
/// (HQ), which for an SSE frame means unstamped, i.e. owner/admin only.
///
/// PATH-derived, never session-derived: an owner-run HQ bot can write into ANY
/// company's folder, so the emitting session's `company_id` does not bound the
/// path. Stamping by session would hand a member of company A a filename from
/// company B; stamping by path cannot — the frame reaches exactly the members
/// whose jail already permits that path.
///
/// Roots are canonicalized best-effort so a symlinked root (`/tmp` on some
/// hosts) still matches the canonicalized path `safe_path` produced; a root that
/// cannot be canonicalized falls back to its literal DB value.
pub(crate) async fn company_for_path(state: &AppState, abs: &Path) -> Option<i64> {
    let companies = db::companies::list(&state.pool, true).await.ok()?;
    let p = abs.to_string_lossy();
    let mut best: Option<(usize, i64)> = None;
    for c in companies {
        if c.root_dir.is_empty() {
            continue;
        }
        let root = match tokio::fs::canonicalize(&c.root_dir).await {
            Ok(r) => r.to_string_lossy().into_owned(),
            Err(_) => c.root_dir.clone(),
        };
        let root = root.trim_end_matches('/').to_string();
        if root.is_empty() {
            continue;
        }
        if *p == *root || p.starts_with(&format!("{root}/")) {
            if best.map_or(true, |(len, _)| root.len() > len) {
                best = Some((root.len(), c.id));
            }
        }
    }
    best.map(|(_, id)| id)
}

/// Is `abs` EXACTLY some company's root directory (not merely inside one)?
async fn is_company_root(state: &AppState, abs: &Path) -> bool {
    let Ok(companies) = db::companies::list(&state.pool, true).await else {
        // Fail closed: if we cannot tell, we do not authorize moving a root.
        return true;
    };
    let p = abs.to_string_lossy();
    for c in companies {
        if c.root_dir.is_empty() {
            continue;
        }
        let root = match tokio::fs::canonicalize(&c.root_dir).await {
            Ok(r) => r.to_string_lossy().into_owned(),
            Err(_) => c.root_dir.clone(),
        };
        if *p == *root.trim_end_matches('/') {
            return true;
        }
    }
    false
}

/// `POST /api/upload` — base64 single-file upload to `<data_dir>/uploads/`.
///
/// Accepts BOTH images (screenshots) AND arbitrary files: when the filename
/// claims an image extension the bytes are magic-byte validated (a `.png` must
/// really be a PNG); any other extension is written as-is. The dedicated
/// "send a file/screenshot into the Claude Code session" flow uses this — the
/// returned absolute `path` is injected (quoted) into the terminal prompt so
/// Claude's Read/vision tool picks it up. Files land in the DATA DIR's
/// `uploads/` (never the session cwd), are purged after 24h, and are capped at
/// 20 MB; the client additionally guards images at ~5 MB (Claude's image cap).
async fn upload(
    State(state): State<AppState>,
    Json(body): Json<UploadBody>,
) -> Result<Json<Value>, AppError> {
    // Accept either a bare base64 payload or a `data:…;base64,<payload>` URL.
    let payload = match body.data.strip_prefix("data:") {
        Some(rest) => rest.split_once(',').map(|(_, b)| b).unwrap_or(rest),
        None => body.data.as_str(),
    };
    let bytes = b64_standard()
        .decode(payload.trim())
        .map_err(|_| AppError::BadRequest("invalid base64 payload".into()))?;
    if bytes.len() > UPLOAD_MAX {
        return Err(AppError::BadRequest("upload exceeds 20 MB".into()));
    }

    let safe_name = sanitize_filename(&body.name);
    let ext = extension_lower(Path::new(&safe_name));
    // Magic-byte validation rejects fake images (a .png that is not a PNG) but
    // ONLY when the filename claims an image type — arbitrary files (logs, PDFs,
    // archives, …) are accepted as-is.
    if IMAGE_EXTS.contains(&ext.as_str()) && !looks_like_image(&bytes) {
        return Err(AppError::BadRequest("file is not a valid image".into()));
    }

    let uploads = state.config.data_dir.join("uploads");
    tokio::fs::create_dir_all(&uploads).await.map_err(map_io)?;
    purge_old_uploads(&uploads).await; // best-effort housekeeping (>24h)

    let filename = format!("{}-{}", uuid::Uuid::new_v4().simple(), safe_name);
    let dest = uploads.join(&filename);
    tokio::fs::write(&dest, &bytes).await.map_err(map_io)?;

    Ok(Json(json!({
        "path": dest.to_string_lossy(),
        "name": safe_name,
        "url": format!("/api/uploads/{filename}"),
    })))
}

/// `GET /api/uploads/{filename}` — serve a previously uploaded file.
///
/// Hardening: we serve same-origin bytes any authed bearer can upload, so a
/// `.svg`/`.html` would otherwise render as active content in the app origin
/// (stored XSS). We mitigate by (a) sending `X-Content-Type-Options: nosniff`
/// so the browser never UA-sniffs HTML out of a `text/plain` body, and (b)
/// forcing `Content-Disposition: attachment` for everything EXCEPT a tiny
/// allowlist of types that are safe inline (raster images, mp4 video, mpeg
/// audio, PDF). Notably `image/svg+xml` and `text/html` are NOT allowlisted —
/// they download instead of rendering inline.
async fn serve_upload(
    State(state): State<AppState>,
    axum::extract::Path(filename): axum::extract::Path<String>,
) -> Result<Response<Body>, AppError> {
    // The filename is a single path component — reject any traversal attempt.
    if filename.is_empty()
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
    {
        return Err(AppError::BadRequest("invalid filename".into()));
    }
    let path = state.config.data_dir.join("uploads").join(&filename);
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| AppError::NotFound("upload not found".into()))?;
    let mime = mime_for(&path);
    let disposition = upload_disposition(&mime);
    // nosniff + the sandbox come from `content_safety_mw` on this route.
    build(
        StatusCode::OK,
        &[
            (header::CONTENT_TYPE, &mime),
            (header::CACHE_CONTROL, "private, max-age=3600"),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        Body::from(bytes),
    )
}

/// Small allowlist of MIME types that are safe to render inline from
/// `/api/uploads/*`. Everything else gets `attachment` so a malicious upload
/// (`.svg`, `.html`, `.xhtml`, …) downloads instead of executing in-origin.
fn upload_disposition(mime: &str) -> &'static str {
    matches!(
        mime,
        "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "image/x-icon"
            | "video/mp4"
            | "audio/mpeg"
            | "application/pdf"
    )
    .then_some("inline")
    .unwrap_or("attachment")
}

/// `GET /api/autocomplete/dir` — directory typeahead, capped at 10 results.
///
/// When `hidden=0` is passed, dotfile subdirs (`.git`, `.cache`) are filtered
/// out so the "Where" picker's free-text autocomplete never surfaces
/// noise the user has to scroll past. The default (no query param) preserves the
/// legacy "include everything" contract so existing consumers are byte-for-byte
/// unaffected.
async fn autocomplete_dir(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
    Query(q): Query<AutocompleteQuery>,
) -> Json<Vec<String>> {
    if let Some(host_id) = q.host_id {
        let filter_hidden = matches!(q.hidden.as_deref(), Some("0") | Some("false") | Some("no") | Some("off"));
        return match transport_for_host(&state, &ctx, host_id) {
            Ok(transport) => Json(remote_dir_completions(&transport, &q.q, filter_hidden).await),
            Err(_) => Json(Vec::new()),
        };
    }
    let expanded = shellexpand::tilde(&q.q).into_owned();
    let p = Path::new(&expanded);
    let (dir, prefix) = if expanded.ends_with('/') {
        (p.to_path_buf(), String::new())
    } else {
        (
            p.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/")),
            p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        )
    };
    // P3b — this endpoint reads a raw directory with no `safe_path`, so a scoped
    // human could enumerate directory names anywhere. Confine it: if a jail is
    // set and the target dir does not resolve UNDER the company root, return no
    // completions (never a listing outside the company).
    if let Ok(Some(jail)) = jail_for(&state, &ctx).await {
        if path_safe::resolve_safe(&dir.to_string_lossy(), Some(&jail))
            .await
            .is_err()
        {
            return Json(Vec::new());
        }
    }
    // `hidden=0` / `false` / `no` opt-in to dotfile filtering. Anything else
    // (including the default `None`) leaves legacy behaviour intact.
    let filter_hidden = matches!(
        q.hidden.as_deref(),
        Some("0") | Some("false") | Some("no") | Some("off")
    );

    let mut out = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(&dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            if entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                let name = entry.file_name().to_string_lossy().into_owned();
                // Skip dotfiles when filtering is on AND the user isn't already
                // typing a leading dot (a typed `.gi` still surfaces `.gitignore`-
                // like results — the filter is about default noise, not about
                // hiding what the user is explicitly searching for).
                if filter_hidden && name.starts_with('.') && !prefix.starts_with('.') {
                    continue;
                }
                if name.starts_with(&prefix) {
                    out.push(entry.path().to_string_lossy().into_owned());
                }
            }
        }
    }
    out.sort();
    out.truncate(10);
    Json(out)
}

// ── project repos endpoint ────────────────────────────────────────────────────
//
// The "Where" picker (web/src/components/session-tile/where-picker.tsx) renders
// the deploy-configured project subdirs as primary candidates. Each row needs:
//   - the absolute path (what becomes `dir` on session/team create),
//   - a short display name (the basename),
//   - whether the folder is a git repo — Agent Teams teammates each get their
//     own git worktree (per https://code.claude.com/docs/en/agent-teams), so
//     a non-repo folder would FAIL on `start-a-team`. The UI surfaces this as
//     a calm amber hint, not a blocker.
//
// Source: the FIRST entry in `SUPERMUX_PROJECT_DIRS` (matches the existing
// `_SUPERMUX_PROJECT_DIR` runtime config the frontend already reads — one source
// of truth, no schema drift). Hidden subdirs are filtered. Capped at 200 to
// keep payloads sane on huge project roots.

const PROJECTS_CAP: usize = 200;

#[derive(Debug, serde::Serialize)]
struct ProjectRepo {
    /// Absolute path to the subdir — what the picker stores in the dir field.
    path: String,
    /// Last path component (the basename) — what the row shows prominently.
    name: String,
    /// True when `<path>/.git` exists, either as a DIRECTORY (regular repo) or
    /// as a FILE (git worktree pointer — the `gitdir:` redirect file). Both
    /// satisfy "this folder is inside a git work tree", which is what the
    /// Agent Teams teammate-worktree path requires.
    is_git_repo: bool,
}

#[derive(Debug, serde::Serialize)]
struct ProjectRepos {
    /// The root scanned (the first `SUPERMUX_PROJECT_DIRS` entry). Empty when
    /// the env var is unset — the picker then hides the Projects section and
    /// nudges the user to "Use another folder".
    root: String,
    /// Truncated repo entries (alphabetical), capped at [`PROJECTS_CAP`].
    entries: Vec<ProjectRepo>,
}

/// How many of a host's folders are probed for a `.git`, each one an ssh round
/// trip; the rest are listed without the git chip.
const REMOTE_GIT_PROBES: usize = 40;

/// Directory completions on a remote host with the local rules, over its file transport;
/// `~` is the SSH user's home and a path the file browser would refuse lists nothing.
async fn remote_dir_completions(
    transport: &Arc<dyn FileTransport>,
    q: &str,
    filter_hidden: bool,
) -> Vec<String> {
    let mut input = q.to_string();
    if input == "~" || input.starts_with("~/") {
        if let Ok(home) = transport.realpath(Path::new(".")).await {
            input = format!("{}{}", home.to_string_lossy().trim_end_matches('/'), &input[1..]);
        }
    }
    if !input.starts_with('/') {
        return Vec::new();
    }
    let p = Path::new(&input);
    let (dir, prefix) = if input.ends_with('/') {
        (p.to_path_buf(), String::new())
    } else {
        (
            p.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/")),
            p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        )
    };
    // The file browser's check: the blocklist, then the same path with symlinks folded on the host.
    if safe_path(transport, &dir.to_string_lossy(), None).await.is_err() {
        return Vec::new();
    }
    let Ok(entries) = transport.list_dir(&dir).await else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .into_iter()
        .filter(|e| e.is_dir)
        .filter(|e| !(filter_hidden && e.name.starts_with('.') && !prefix.starts_with('.')))
        .filter(|e| e.name.starts_with(&prefix))
        .map(|e| dir.join(&e.name).to_string_lossy().into_owned())
        .collect();
    out.sort();
    out.truncate(10);
    out
}

/// The picker's project list for a remote host: the subdirectories of the SSH user's home
/// (the root), git chip probed for the first [`REMOTE_GIT_PROBES`]; empty when unreadable.
async fn remote_project_repos(transport: &Arc<dyn FileTransport>) -> ProjectRepos {
    let empty = ProjectRepos { root: String::new(), entries: Vec::new() };
    let Ok(home) = transport.realpath(Path::new(".")).await else {
        return empty;
    };
    let Ok(listing) = transport.list_dir(&home).await else {
        return empty;
    };
    let mut dirs: Vec<(String, PathBuf)> = listing
        .into_iter()
        .filter(|e| e.is_dir && !e.name.starts_with('.'))
        .map(|e| (e.name.clone(), home.join(&e.name)))
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    dirs.truncate(PROJECTS_CAP);
    let probes = dirs.iter().take(REMOTE_GIT_PROBES).map(|(_, path)| {
        let git = path.join(".git");
        async move { transport.exists(&git).await }
    });
    let found = futures_util::future::join_all(probes).await;
    let entries = dirs
        .iter()
        .enumerate()
        .map(|(i, (name, path))| ProjectRepo {
            path: path.to_string_lossy().into_owned(),
            name: name.clone(),
            is_git_repo: matches!(found.get(i), Some(Ok(true))),
        })
        .collect();
    ProjectRepos { root: home.to_string_lossy().into_owned(), entries }
}

/// `GET /api/projects/repos` — list immediate subdirs of the first
/// `SUPERMUX_PROJECT_DIRS` entry with git-repo metadata. Hidden entries
/// filtered; alphabetical; capped at [`PROJECTS_CAP`].
async fn projects_repos(
    State(state): State<AppState>,
    ctx: crate::scope::OptCtx,
    Query(query): Query<ProjectsQuery>,
) -> Json<ProjectRepos> {
    // P3b — the project-dirs root is a GLOBAL config value, not company-scoped,
    // so a scoped human gets no listing (members are chat-only by default and
    // never create sessions against the global project root). Owner/admin see
    // the full list, unchanged.
    if matches!(
        crate::scope::Scope::of(ctx.0.as_ref()),
        crate::scope::Scope::Company(_)
    ) {
        return Json(ProjectRepos {
            root: String::new(),
            entries: Vec::new(),
        });
    }
    // A remote host has no SUPERMUX_PROJECT_DIRS: its starting point is the home
    // directory of the SSH user.
    if let Some(host_id) = query.host_id {
        return match transport_for_host(&state, &ctx, host_id) {
            Ok(transport) => Json(remote_project_repos(&transport).await),
            Err(_) => Json(ProjectRepos { root: String::new(), entries: Vec::new() }),
        };
    }
    let root = std::env::var("SUPERMUX_PROJECT_DIRS")
        .ok()
        .and_then(|s| s.split(':').next().map(str::to_string))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_default();

    if root.is_empty() {
        return Json(ProjectRepos {
            root: String::new(),
            entries: Vec::new(),
        });
    }

    let expanded = shellexpand::tilde(&root).into_owned();
    let root_path = Path::new(&expanded);

    let mut entries: Vec<ProjectRepo> = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(root_path).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let ft = entry.file_type().await.ok();
            if !ft.map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let git_marker = path.join(".git");
            // Git worktrees use a `.git` FILE (containing `gitdir: …`), not a
            // directory. `try_exists` is true for both, which is what we want —
            // we just need to know the folder is inside a git work tree.
            let is_git_repo = tokio::fs::try_exists(&git_marker).await.unwrap_or(false);
            entries.push(ProjectRepo {
                path: path.to_string_lossy().into_owned(),
                name,
                is_git_repo,
            });
        }
    }

    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries.truncate(PROJECTS_CAP);

    Json(ProjectRepos {
        root: root_path.to_string_lossy().into_owned(),
        entries,
    })
}

// ──────────────────────────────── helpers ──────────────────────────────────

/// Make an absolute path string from a possibly-relative input + optional cwd.
fn to_abs(path: &str, cwd: Option<&str>) -> String {
    let expanded = shellexpand::tilde(path).into_owned();
    let p = Path::new(&expanded);
    if p.is_absolute() {
        return expanded;
    }
    let base = match cwd {
        Some(c) => shellexpand::tilde(c).into_owned(),
        None => dirs::home_dir().map(|h| h.to_string_lossy().into_owned()).unwrap_or_default(),
    };
    Path::new(&base).join(&expanded).to_string_lossy().into_owned()
}

fn is_truthy(v: Option<&str>) -> bool {
    matches!(v, Some("1") | Some("true") | Some("yes"))
}

fn extension_lower(p: &Path) -> String {
    p.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase()
}

/// `PUT` is allowed for a whitelisted extension or an extension-less file
/// (`Dockerfile`, `Makefile`). Dotfiles like `.gitignore` have no `extension()`
/// per `std::path`, so they pass via the extension-less branch.
fn is_writable_target(p: &Path) -> bool {
    match p.extension().and_then(|e| e.to_str()) {
        None => true,
        Some(ext) => WRITABLE_EXTS.contains(&ext.to_lowercase().as_str()),
    }
}

fn mime_for(p: &Path) -> String {
    mime_guess::from_path(p).first_or_octet_stream().to_string()
}

/// The CSP that turns a served file into an INERT document: an opaque origin
/// with no scripts, forms, popups or plugins (no `allow-*` tokens at all). It
/// only matters when the file is opened as a top-level document ("Open raw");
/// as an `<img>` / `<video>` subresource a response CSP is ignored. It replaces
/// the baseline policy, so it repeats the baseline's `frame-ancestors 'none'`:
/// nobody may frame the inert document either.
pub(crate) const SANDBOX_CSP: &str = "sandbox; frame-ancestors 'none'";

/// Types that are inert when the browser opens them as a document and so keep
/// rendering exactly as before: raster images, audio, video, plain text and
/// PDF (Chrome's PDF viewer breaks under a sandbox CSP). Everything else (HTML,
/// XHTML, SVG, any XML, JavaScript, unknown and octet-stream bytes) gets
/// [`SANDBOX_CSP`]: an allowlist, so a type nobody thought of fails closed.
pub(crate) fn is_inert_inline(mime: &str) -> bool {
    let m = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    matches!(
        m.as_str(),
        "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "image/avif"
            | "image/bmp"
            | "image/x-icon"
            | "image/vnd.microsoft.icon"
            | "text/plain"
            | "application/pdf"
    ) || m.starts_with("video/")
        || m.starts_with("audio/")
}

/// Route layer for every route that serves user/agent-controlled bytes
/// (`/api/file/raw`, `/api/uploads/{f}`, the catalog icon). It runs on EVERY
/// response the handler (or an extractor rejection) produces, whatever the
/// status or method, so a new branch cannot forget it:
///   * always `X-Content-Type-Options: nosniff`;
///   * `CSP: sandbox` unless the response is a 2xx or a 304 whose
///     Content-Type is [inert](is_inert_inline).
///
/// The 304 rule is why this is a layer: a browser MERGES a 304's headers into
/// its cached copy, so a 304 without the sandbox let the outer baseline CSP
/// replace it and a reload ran the cached file's script. A 304 counts as inert
/// only when it states an inert Content-Type (`get_raw` sends the same one as
/// the 200 it revalidates); one without a Content-Type is sandboxed. Keeping an
/// inert 304 unsandboxed matters for PDF, whose viewer breaks under a sandbox.
pub(crate) async fn content_safety_mw(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut resp = next.run(req).await;
    let status = resp.status();
    let inert = (status.is_success() || status == StatusCode::NOT_MODIFIED)
        && resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(is_inert_inline);
    let h = resp.headers_mut();
    h.insert(header::X_CONTENT_TYPE_OPTIONS, header::HeaderValue::from_static("nosniff"));
    if inert {
        h.remove(header::CONTENT_SECURITY_POLICY);
    } else {
        h.insert(header::CONTENT_SECURITY_POLICY, header::HeaderValue::from_static(SANDBOX_CSP));
    }
    resp
}

fn b64_standard() -> base64::engine::general_purpose::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

fn header_str(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string)
}

/// Build a response from a status, header pairs, and body.
fn build(
    status: StatusCode,
    headers: &[(header::HeaderName, &str)],
    body: Body,
) -> Result<Response<Body>, AppError> {
    let mut b = Response::builder().status(status);
    for (name, value) in headers {
        b = b.header(name, *value);
    }
    b.body(body).map_err(|e| AppError::Internal(anyhow::Error::new(e)))
}

/// Full-file read. The LOCAL transport uses `safe_open_read` (`O_NOFOLLOW`)
/// for TOCTOU symlink defense; the remote transport delegates to the trait's
/// `read()` (a `cat` shell-out — no symlink-swap window because the open and
/// read happen on the remote in one syscall pair).
async fn read_all(transport: &Arc<dyn FileTransport>, path: &Path) -> Result<Vec<u8>, AppError> {
    if is_local_transport(transport) {
        use tokio::io::AsyncReadExt;
        let mut f = path_safe::safe_open_read(path).await.map_err(map_io)?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).await.map_err(map_io)?;
        Ok(buf)
    } else {
        transport.read(path).await.map_err(map_transport)
    }
}

/// Read up to `n` bytes (no Vec pre-allocation past what we read). Used for
/// the 8 KB binary-sniff in `get_file`. Remote transports do a full read and
/// slice the head — small remote files are common, and we'd `cat` the file
/// anyway for the text body that usually follows the sniff.
async fn read_head(
    transport: &Arc<dyn FileTransport>,
    path: &Path,
    n: usize,
) -> Result<Vec<u8>, AppError> {
    if is_local_transport(transport) {
        use tokio::io::AsyncReadExt;
        let mut f = path_safe::safe_open_read(path).await.map_err(map_io)?;
        let mut buf = vec![0u8; n];
        let read = f.read(&mut buf).await.map_err(map_io)?;
        buf.truncate(read);
        Ok(buf)
    } else {
        let all = transport.read(path).await.map_err(map_transport)?;
        let take = all.len().min(n);
        Ok(all[..take].to_vec())
    }
}

/// Read up to `limit` bytes as lossy UTF-8; the second tuple element is `true`
/// when the file was longer than `limit` (and thus truncated).
async fn read_text(
    transport: &Arc<dyn FileTransport>,
    path: &Path,
    limit: usize,
) -> Result<(String, bool), AppError> {
    if is_local_transport(transport) {
        use tokio::io::AsyncReadExt;
        let mut f = path_safe::safe_open_read(path).await.map_err(map_io)?;
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let n = f.read(&mut chunk).await.map_err(map_io)?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > limit {
                break;
            }
        }
        let truncated = buf.len() > limit;
        if truncated {
            buf.truncate(limit);
        }
        Ok((String::from_utf8_lossy(&buf).into_owned(), truncated))
    } else {
        let mut buf = transport.read(path).await.map_err(map_transport)?;
        let truncated = buf.len() > limit;
        if truncated {
            buf.truncate(limit);
        }
        Ok((String::from_utf8_lossy(&buf).into_owned(), truncated))
    }
}

/// Replace any character outside `[\w.\- ]` with `_`.
fn sanitize_filename(name: &str) -> String {
    static RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"[^\w.\- ]").unwrap());
    // Defend against a path component sneaking in via the filename.
    let base = Path::new(name)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| name.to_string());
    let cleaned = RE.replace_all(base.trim(), "_").into_owned();
    if cleaned.is_empty() {
        "file".to_string()
    } else {
        cleaned
    }
}

/// Pick a non-colliding path in `dir`, appending `_N` before the extension.
/// Local-FS variant — uses `tokio::fs::try_exists` directly.
async fn dedupe_path_local(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !tokio::fs::try_exists(&candidate).await.unwrap_or(false) {
        return candidate;
    }
    let p = Path::new(name);
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = p.extension().map(|s| s.to_string_lossy().into_owned());
    for i in 1..10_000 {
        let trial = match &ext {
            Some(e) => format!("{stem}_{i}.{e}"),
            None => format!("{stem}_{i}"),
        };
        let path = dir.join(&trial);
        if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return path;
        }
    }
    dir.join(format!("{}-{}", uuid::Uuid::new_v4().simple(), name))
}

/// Remote-transport variant of [`dedupe_path_local`]. Probes existence via
/// `transport.stat(...).is_ok()` — one ssh round-trip per probe, so a busy
/// dir is more expensive than the local case, but a fresh upload typically
/// finds an uncontended name on the first try.
async fn dedupe_path_remote(
    transport: &Arc<dyn FileTransport>,
    dir: &Path,
    name: &str,
) -> PathBuf {
    let candidate = dir.join(name);
    if transport.stat(&candidate).await.is_err() {
        return candidate;
    }
    let p = Path::new(name);
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = p.extension().map(|s| s.to_string_lossy().into_owned());
    for i in 1..10_000 {
        let trial = match &ext {
            Some(e) => format!("{stem}_{i}.{e}"),
            None => format!("{stem}_{i}"),
        };
        let path = dir.join(&trial);
        if transport.stat(&path).await.is_err() {
            return path;
        }
    }
    dir.join(format!("{}-{}", uuid::Uuid::new_v4().simple(), name))
}

/// Magic-byte sniff for the common image formats.
fn looks_like_image(b: &[u8]) -> bool {
    b.starts_with(&[0x89, 0x50, 0x4E, 0x47]) // PNG
        || b.starts_with(&[0xFF, 0xD8, 0xFF]) // JPEG
        || b.starts_with(b"GIF87a")
        || b.starts_with(b"GIF89a")
        || (b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP") // WebP
        || b.starts_with(b"BM") // BMP
        || b.starts_with(&[0x00, 0x00, 0x01, 0x00]) // ICO
        || b.starts_with(b"<svg")
        || b.starts_with(b"<?xml") // SVG
        || looks_like_heif(b) // HEIC/HEIF (iOS camera/library)
}

/// HEIC/HEIF magic-byte sniff. These are ISO-BMFF (MP4-family) files whose first
/// box is an `ftyp` box: a 4-byte big-endian box size, then the literal `ftyp`
/// at bytes 4..8, then a 4-byte major brand. iOS photos use a `heic`/`heix`/
/// `mif1`/`msf1`/`heif` brand. We accept the file if the major brand OR any of
/// the listed compatible brands (which follow, 4 bytes each, from offset 16) is
/// a known HEIF brand — so a `.heic` Apple photo is treated as image content and
/// passes validation instead of slipping through as a generic file.
fn looks_like_heif(b: &[u8]) -> bool {
    if b.len() < 12 || &b[4..8] != b"ftyp" {
        return false;
    }
    const HEIF_BRANDS: &[&[u8; 4]] = &[
        b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"heif", b"mif1", b"msf1",
    ];
    let is_brand = |brand: &[u8]| HEIF_BRANDS.iter().any(|wanted| brand == &wanted[..]);
    // Major brand at 8..12, then compatible-brand list from 16 onward (within the
    // ftyp box). Checking a bounded prefix is enough to recognise Apple's photos.
    if is_brand(&b[8..12]) {
        return true;
    }
    let mut off = 16;
    while off + 4 <= b.len() && off < 64 {
        if is_brand(&b[off..off + 4]) {
            return true;
        }
        off += 4;
    }
    false
}

/// Best-effort: remove uploaded files older than 24h.
async fn purge_old_uploads(dir: &Path) {
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else {
        return;
    };
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(24 * 3600);
    while let Ok(Some(entry)) = rd.next_entry().await {
        if let Ok(meta) = entry.metadata().await {
            if meta.is_file() {
                if let Ok(modified) = meta.modified() {
                    if modified < cutoff {
                        let _ = tokio::fs::remove_file(entry.path()).await;
                    }
                }
            }
        }
    }
}

/// Map a transport-layer (`anyhow::Error`) failure to an HTTP error. We use a
/// best-effort string-sniff to pick between 404 / 403 / 500 — the underlying
/// SSH layer doesn't always preserve a `std::io::ErrorKind` through the
/// shell-out, so we fall back to inspecting the stderr we captured.
fn map_transport(e: anyhow::Error) -> AppError {
    let msg = format!("{e:#}");
    let lower = msg.to_lowercase();
    if lower.contains("no such file or directory") || lower.contains("not found") {
        AppError::NotFound(msg)
    } else if lower.contains("permission denied")
        || lower.contains("operation not permitted")
        || lower.contains("refusing to")
    {
        AppError::Forbidden(msg)
    } else {
        AppError::Internal(e)
    }
}

/// Map an IO error to the right HTTP status. An `O_NOFOLLOW` refusal (`ELOOP`)
/// is a 403 — a symlink was in the final position at open time.
fn map_io(e: std::io::Error) -> AppError {
    #[cfg(unix)]
    if e.raw_os_error() == Some(nix::libc::ELOOP) {
        return AppError::Forbidden("refusing to follow symlink".into());
    }
    match e.kind() {
        std::io::ErrorKind::NotFound => AppError::NotFound("path not found".into()),
        std::io::ErrorKind::PermissionDenied => AppError::Forbidden("permission denied".into()),
        _ => AppError::Internal(e.into()),
    }
}

#[cfg(test)]
mod tests {
    //! Stored-XSS hardening for `/api/uploads/*`. An authed bearer can upload
    //! arbitrary bytes; we must NOT render them as active content in the app
    //! origin. The serve path therefore: (a) sends `X-Content-Type-Options:
    //! nosniff` and (b) forces `Content-Disposition: attachment` for anything
    //! outside a tiny inline allowlist (raster image / mp4 / mpeg / pdf).
    use super::*;
    use crate::config::Config;

    async fn test_state() -> (AppState, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("supermux-files-test-{}", uuid::Uuid::new_v4()));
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
    async fn html_upload_serves_as_attachment_with_nosniff() {
        let (state, dir) = test_state().await;

        // Drive the same POST path the FE uses: a base64 payload of an HTML
        // doc with a script — the kind a stored-XSS attack would smuggle in.
        let html = b"<html><body><script>alert(1)</script></body></html>";
        let body = UploadBody {
            name: "evil.html".to_string(),
            data: b64_standard().encode(html),
        };
        let posted = upload(State(state.clone()), Json(body))
            .await
            .expect("upload accepts arbitrary files");
        let url = posted.0["url"].as_str().expect("url field").to_string();
        // url is `/api/uploads/<uuid>-evil.html` — extract the filename.
        let filename = url.rsplit('/').next().unwrap().to_string();

        // Through the route, so its `content_safety_mw` layer is included
        // (nosniff and the sandbox live there now, not in the handler).
        use tower::ServiceExt;
        let resp = router_for()
            .with_state(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/api/uploads/{filename}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("serve_upload");
        let headers = resp.headers();
        assert_eq!(
            headers.get(header::CONTENT_SECURITY_POLICY).and_then(|v| v.to_str().ok()),
            Some(SANDBOX_CSP),
            "uploaded HTML must be sandboxed",
        );
        assert_eq!(
            headers.get(header::X_CONTENT_TYPE_OPTIONS).and_then(|v| v.to_str().ok()),
            Some("nosniff"),
            "X-Content-Type-Options must be nosniff for uploaded HTML",
        );
        assert_eq!(
            headers.get(header::CONTENT_DISPOSITION).and_then(|v| v.to_str().ok()),
            Some("attachment"),
            "HTML uploads must download, not render inline (stored-XSS defense)",
        );
        // The disposition helper's positive case stays honest: a PNG is inline.
        assert_eq!(upload_disposition("image/png"), "inline");
        // And SVG / HTML must NEVER be inline — they're the XSS vectors.
        assert_eq!(upload_disposition("image/svg+xml"), "attachment");
        assert_eq!(upload_disposition("text/html"), "attachment");

        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }
}
