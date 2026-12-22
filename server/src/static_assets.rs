//! Embedded frontend assets + SPA serving.
//!
//! The built web app (`web/dist`, copied to `server/static` by `scripts/build.sh`
//! and `build.rs`) is embedded into the binary at compile time via `rust-embed`,
//! so the single `supermux-server` binary serves the *whole* product — not just
//! `/api` + `/ws`. Without this layer the deployed binary 404s on `GET /`.
//!
//! **Routes (PUBLIC, no bearer layer).** Mounted on the public router in
//! `http::router` AFTER the protected `.layer(...)` so no auth middleware wraps
//! them. Anything that can reach the port can read the shell, so the shell
//! carries NO credential of any kind.
//!
//! **The owner bearer is never in the page.** It used to be spliced in as
//! `window._SUPERMUX_AUTH_TOKEN` for "trusted owner transports", decided by the
//! `Host` header alone (and for every request when no human-auth surface was
//! configured). A reverse proxy in front of the server (Caddy, `tailscale
//! serve`) makes every request arrive from loopback, and any local process can
//! send any `Host`, so that splice handed the owner bearer to every local
//! process, company agent sessions included. The owner now proves themselves
//! with what they hold: the access key pasted into the web app's login gate
//! (verified against `/auth/me`, then kept in the browser), or the human-auth
//! session cookie where that is configured.
//!
//!   * `GET /`                — `index.html` with the runtime config injected.
//!   * `GET /{*path}` fallback — a hashed asset if it exists, else `index.html`
//!     (SPA client-side routing). `/api/*` and `/ws/*` are denylisted so a
//!     missing API route still 404s as JSON instead of silently serving HTML.
//!
//! **Runtime config injection.** `index.html` carries no placeholder; the served
//! HTML has an inline
//! `<script>window._SUPERMUX_VERSION=…;window._SUPERMUX_HOME_DIR=…;window._SUPERMUX_PROJECT_DIR=…</script>`
//! spliced in immediately before `<div id="root">`, which is where the SPA
//! (`web/src/env.ts`) reads them. `_SUPERMUX_HOME_DIR` lets the New-session form
//! pre-fill its working-directory field so a session boots in one click.
//!
//! **No `_SUPERMUX_BASE_URL` injection.** The server-served SPA is *always*
//! same-origin with its own API — whatever host/scheme the user reached the
//! page on (localhost, or the https Tailscale hostname via `tailscale serve`)
//! IS the API origin. The server's `bind` address (e.g. `127.0.0.1:8823`) is an
//! internal detail and is NEVER a correct client base URL: injecting it makes
//! the SPA fire all HTTP + SSE requests cross-origin, which the browser
//! CORS-blocks (the connection banner then sticks on "Reconnecting…"). So we do
//! NOT set `window._SUPERMUX_BASE_URL`; the SPA (`env.ts` `baseUrl()`) falls back to
//! `import.meta.env.BASE_URL` → relative, same-origin requests. `_SUPERMUX_BASE_URL`
//! is reserved for the future Capacitor native-wrap case (a WebView with no
//! same-origin server), where the native bootstrap script sets it explicitly.

use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use rust_embed::RustEmbed;
use tower_http::compression::predicate::{DefaultPredicate, NotForContentType, Predicate};
use tower_http::compression::{CompressionLayer, CompressionLevel};

use crate::state::AppState;

/// The embedded frontend bundle. `scripts/build.sh` / `build.rs` copy
/// `web/dist` → `server/static` before `cargo build`, and `rust-embed` reads
/// that directory at compile time (the dir is gitignored — that is fine, the
/// embed is a compile-time read, not a runtime one).
#[derive(RustEmbed)]
#[folder = "static/"]
struct Assets;

// Keep the tracked extension independent of web/static refreshes. Both debug
// and deployed binaries contain the ZIP; no filesystem lookup is needed.
const BROWSER_EXTENSION_ZIP: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"), "/../extension/releases/supermux-browser-extension.zip"
));

/// The git sha of the EMBEDDED frontend bundle, read at runtime from the
/// `version.json` that `web/vite.config.ts` stamps into `web/dist` (the SAME sha
/// baked into the bundle's `__APP_BUILD_SHA__`). This is the client-reload
/// freshness signal the version-guard reads via `/api/version` `data.frontend_sha`:
/// it is byte-identical across a backend-only deploy (the embedded dist is
/// unchanged, so no false reload bar) and changes only when the frontend is
/// genuinely rebuilt. `None` when the asset is absent (a build produced without
/// the stamp) or unparseable — the guard then surfaces no bar (safe).
pub fn embedded_frontend_sha() -> Option<String> {
    Assets::get("version.json").and_then(|f| parse_frontend_sha(&f.data))
}

/// Pure JSON parse of a `version.json` body → its `sha` (trimmed, non-empty).
/// Unit-testable without the embed. `None` on malformed JSON, a missing `sha`,
/// a non-string `sha`, or an empty/whitespace `sha`.
fn parse_frontend_sha(bytes: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let sha = v.get("sha")?.as_str()?.trim();
    (!sha.is_empty()).then(|| sha.to_string())
}

/// Build the public (no-auth) static-asset sub-router: the SPA shell at `/` and
/// a catch-all fallback that serves hashed assets or falls back to the shell.
pub fn router_for(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/downloads/supermux-browser-extension.zip", get(download_browser_extension))
        .fallback(get(asset_or_index))
        .layer(compression())
        .with_state(state)
}

/// The version in the embedded extension's `manifest.json`, read from the ZIP
/// itself so the download name can never disagree with what is inside.
static BROWSER_EXTENSION_VERSION: std::sync::LazyLock<Option<String>> =
    std::sync::LazyLock::new(|| zip_manifest_version(BROWSER_EXTENSION_ZIP));

/// `version` from `manifest.json` in a ZIP whose entries are stored
/// uncompressed (how `extension/scripts/package.mjs` writes it). `None` when the
/// entry is missing, compressed, or not a plain version string.
fn zip_manifest_version(zip: &[u8]) -> Option<String> {
    let le16 = |at: usize| zip.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize);
    let le32 = |at: usize| zip.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    let mut at = 0;
    while le32(at)? == 0x0403_4b50 {
        let (method, size) = (le16(at + 8)?, le32(at + 18)?);
        let (name_len, extra_len) = (le16(at + 26)?, le16(at + 28)?);
        let name = zip.get(at + 30..at + 30 + name_len)?;
        let data = at + 30 + name_len + extra_len;
        if name == b"manifest.json" {
            if method != 0 {
                return None;
            }
            let v: serde_json::Value = serde_json::from_slice(zip.get(data..data + size)?).ok()?;
            let version = v.get("version")?.as_str()?;
            let plain = !version.is_empty()
                && version.len() <= 32
                && version.bytes().all(|c| c.is_ascii_digit() || c == b'.');
            return plain.then(|| version.to_string());
        }
        at = data + size;
    }
    None
}

/// `supermux-chrome-<version>.zip`, so the owner can see which build a
/// downloaded file is; the old fixed name if the version cannot be read.
fn browser_extension_filename() -> String {
    match BROWSER_EXTENSION_VERSION.as_deref() {
        Some(v) => format!("supermux-chrome-{v}.zip"),
        None => "supermux-browser-extension.zip".to_string(),
    }
}

async fn download_browser_extension() -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{}\"", browser_extension_filename()))
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONTENT_LENGTH, BROWSER_EXTENSION_ZIP.len().to_string())
        .body(Body::from(BROWSER_EXTENSION_ZIP))
        .unwrap()
}

/// Wire compression for the embedded bundle.
///
/// The frontend size budget (`web/scripts/size-budget.mjs`) is stated in
/// GZIPPED bytes, but until this layer existed the binary sent no
/// `Content-Encoding` at all: the entry chunk went out at ~551 KB and the
/// stylesheet at ~121 KB, i.e. the gate policed ~147 KB while a real visitor
/// downloaded 551 KB. A reverse proxy in front of the binary would have fixed
/// it, but `deploy.sh` only *suggests* one — the shipped default is the binary
/// on its own, so the binary has to do it.
///
/// Notes on the knobs:
///
///   * **br + gzip.** `CompressionLayer` negotiates from `Accept-Encoding`
///     (q-values included) and sets `Vary: accept-encoding`, so a client that
///     asks for neither still gets the identity bytes.
///   * **Quality 4, not the default.** async-compression's default brotli
///     quality is 11, which spends on the order of a second on a 550 KB chunk
///     — on this class of host that is a request-time stall, not a saving.
///     q4 lands within a few percent of q11 on minified JS at a fraction of
///     the CPU.
///   * **Never fonts.** `/fonts/*.woff2` is already Brotli-compressed inside
///     the container format; re-compressing it burns CPU to add bytes. The
///     `DefaultPredicate` already excludes images, gRPC, `text/event-stream`
///     (the SSE plane) and bodies under 32 bytes.
/// Shared with `http::protected_router` — the `/api` plane wants the exact same
/// negotiation, quality and predicate (notably `DefaultPredicate`'s
/// `text/event-stream` exclusion, which keeps the SSE stream un-buffered).
pub fn compression() -> CompressionLayer<impl Predicate + Clone> {
    CompressionLayer::new()
        .gzip(true)
        .br(true)
        .quality(CompressionLevel::Precise(4))
        .compress_when(DefaultPredicate::new().and(NotForContentType::const_new("font/")))
}

/// `GET /`: the SPA shell with the runtime config injected. Identical for
/// every caller: no header, Host or peer address changes what is served.
async fn index() -> Response {
    serve_index()
}

/// Is `host` (a raw `Host` header value) a **trusted owner transport**?
///
/// This grants NOTHING by itself: a Host header is chosen by the client, so it
/// can never stand in for the owner bearer. It is only used to pick which
/// address the connector-OAuth flow registers as its callback
/// (`connectors::oauth_code::redirect_base`), on a route that already requires
/// the owner/admin credential.
///
/// Trusted IFF, after lowercasing + stripping any `:port`:
///   * loopback — `127.0.0.1`, `::1` (bracketed `[::1]` in the header), or
///     `localhost`; OR
///   * a tailnet MagicDNS name ending in `.ts.net` (covers the owner's
///     `supermux-*.tailXXXX.ts.net`); OR
///   * an explicit `config.human_auth.owner_hosts` entry.
///
/// Everything else (company hosts, public hosts, unknown Hosts) is not.
pub(crate) fn is_trusted_owner_transport(cfg: &crate::config::HumanAuthConfig, host: &str) -> bool {
    let lowered = host.trim().to_ascii_lowercase();
    // Strip the port. IPv6 literals arrive bracketed (`[::1]:8824`); pull the
    // address out of the brackets, otherwise split on the single `:port`.
    let bare = if let Some(rest) = lowered.strip_prefix('[') {
        rest.split(']').next().unwrap_or(&lowered)
    } else {
        lowered.split(':').next().unwrap_or(&lowered)
    };
    if bare == "127.0.0.1" || bare == "::1" || bare == "localhost" {
        return true;
    }
    if bare.ends_with(".ts.net") {
        return true;
    }
    cfg.is_owner_host(host)
}

/// SPA fallback: serve the request path as an embedded asset if it exists,
/// otherwise the injected `index.html` (client-side routing). `/api/*` and
/// `/ws/*` are NOT served as HTML — a missing API route must 404 as itself, not
/// the SPA shell.
///
/// The path is read from the request [`Uri`], not a `Path` extractor: a
/// `.fallback` route has no path pattern, so `Path<String>` would be a
/// rejection (HTTP 500). The `Uri` always carries the literal request path.
async fn asset_or_index(uri: Uri) -> Response {
    let trimmed = uri.path().trim_start_matches('/');

    // Denylist the backend route namespaces: a request that fell through to the
    // fallback under /api or /ws is a genuine 404, not a page navigation.
    if trimmed == "api"
        || trimmed == "ws"
        || trimmed.starts_with("api/")
        || trimmed.starts_with("ws/")
    {
        return StatusCode::NOT_FOUND.into_response();
    }

    match Assets::get(trimmed) {
        Some(file) => {
            let mime = file.metadata.mimetype();
            let mut resp = Response::builder()
                .header(header::CONTENT_TYPE, mime)
                .header(header::CACHE_CONTROL, cache_control(trimmed))
                .body(Body::from(file.data.into_owned()))
                .unwrap();
            // rust-embed exposes a content hash; surface it as a weak ETag.
            if let Some(hash) = hex_etag(&file.metadata.sha256_hash()) {
                resp.headers_mut()
                    .insert(header::ETAG, HeaderValue::from_str(&hash).unwrap());
            }
            resp
        }
        // Unknown path with no file extension → an SPA client-route; serve the
        // shell so the front-end router can resolve it.
        None => serve_index(),
    }
}

/// Render `index.html` with `window._SUPERMUX_*` runtime config spliced in before
/// `<div id="root">`.
fn serve_index() -> Response {
    let Some(raw) = Assets::get("index.html") else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "frontend bundle missing from binary (build.sh did not embed web/dist)",
        )
            .into_response();
    };
    let html = String::from_utf8_lossy(&raw.data);
    let injected = inject_runtime_config(&html);

    Response::builder()
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        // The shell must never be cached: the hashed-asset references inside
        // it change per build.
        .header(header::CACHE_CONTROL, "no-cache, no-store, must-revalidate")
        .body(Body::from(injected))
        .unwrap()
}

/// Splice the runtime-config `<script>` in before `<div id="root">`. The SPA
/// (`web/src/env.ts`) reads `window._SUPERMUX_VERSION` / `_HOME_DIR` /
/// `_PROJECT_DIR`. It never carries a credential (see the module docs).
///
/// Deliberately does NOT set `window._SUPERMUX_BASE_URL`: the server-served SPA is
/// same-origin with its own API, so the SPA must use relative URLs. With the
/// global left `undefined`, `env.ts` `baseUrl()` falls back to
/// `import.meta.env.BASE_URL` → same-origin relative requests. Injecting the
/// server's `bind` address here would pin every HTTP + SSE request to a fixed
/// origin and break the app whenever the page is reached via any other host
/// (localhost, the Tailscale hostname) — a cross-origin CORS failure.
fn inject_runtime_config(html: &str) -> String {
    // `_SUPERMUX_HOME_DIR`: the server's home directory. The New-session form
    // pre-fills its working-directory field with this so a session can be
    // created in one click without typing a path. Empty string if unresolved
    // (the create handler then falls back to the home dir server-side anyway).
    let home_dir = dirs::home_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    // `_SUPERMUX_PROJECT_DIR`: the FIRST project directory from the deploy-time
    // `SUPERMUX_PROJECT_DIRS` env var (smart default `<home>/projects`;
    // multi-project deployments commonly set it to `/opt/projects`).
    // Start-a-team pre-fills its directory field with this (with a trailing
    // slash) so the autocomplete on focus immediately surfaces the project
    // repos — making "pick a repo" one click. Empty string when the var is
    // unset (the form falls back to home).
    let projects_dir = std::env::var("SUPERMUX_PROJECT_DIRS")
        .ok()
        .and_then(|s| s.split(':').next().map(str::to_string))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_default();
    let script = format!(
        "<script>window._SUPERMUX_VERSION={version};window._SUPERMUX_HOME_DIR={home};window._SUPERMUX_PROJECT_DIR={projects};</script>",
        version = json_string(env!("CARGO_PKG_VERSION")),
        home = json_string(&home_dir),
        projects = json_string(&projects_dir),
    );

    // `<div id="root">` is the documented injection anchor.
    if let Some(idx) = html.find("<div id=\"root\">") {
        let mut out = String::with_capacity(html.len() + script.len());
        out.push_str(&html[..idx]);
        out.push_str(&script);
        out.push_str(&html[idx..]);
        out
    } else if let Some(idx) = html.find("</head>") {
        // Fallback anchor if the bundler ever emits `<div id='root'>` differently.
        let mut out = String::with_capacity(html.len() + script.len());
        out.push_str(&html[..idx]);
        out.push_str(&script);
        out.push_str(&html[idx..]);
        out
    } else {
        format!("{script}{html}")
    }
}

/// JSON-encode a string so it is safe to embed inside an inline `<script>`
/// (escapes quotes, backslashes, and — critically — `<` so a `</script>` in the
/// value can never break out of the script element).
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // `<` neutralises any `</script>` / `<!--` breakout attempt.
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Cache policy: content-hashed asset filenames (Vite emits `name-<hash>.ext`)
/// are immutable. The embedded terminal fonts (`/fonts/*.woff2`) are not
/// hashed but rotate only with a server release, so they're safe to mark
/// immutable too — keeps the SW happy and skips revalidation roundtrips on
/// every navigation. Everything else stays short-lived (the HTML doc needs
/// short TTL — auth token rotation, see vite.config.ts PWA notes).
fn cache_control(path: &str) -> &'static str {
    if path.starts_with("assets/") || path.starts_with("fonts/") {
        "public, max-age=31536000, immutable"
    } else if path == "sw.js"
        || path == "registerSW.js"
        || path == "manifest.webmanifest"
        || path == "index.html"
        || path.ends_with(".html")
    {
        // The service-worker script, its registration shim, the web manifest —
        // AND every HTML document, `index.html` above all — gate every update: a
        // stale copy pinned by the HTTP cache (or a proxy / odd WebKit state)
        // can keep a freshly deployed SW from ever being seen by
        // `registration.update()`. Serve them `no-cache` so the browser always
        // revalidates the bytes that decide whether a new build is waiting.
        //
        // Why `index.html` specifically, and why this was the permanent-reload-bar
        // bug: `index.html` is the shell the service worker fetches — as the
        // navigateFallback target and as the NetworkFirst HTML copy — to decide
        // which bundle is running. It references the content-hashed chunk URLs
        // for a given build. A `max-age=3600` copy of it pins the SW (and thus
        // the WHOLE app) on the OLD chunk URLs for the TTL: the running bundle's
        // baked `__APP_BUILD_SHA__` stays behind the server's live `/api/version`
        // sha, so the version-guard shows the reload bar FOREVER, and each tap's
        // `location.reload()` is served the same stale cached `index.html` and
        // never escapes. `no-cache` makes every navigation revalidate → the
        // fresh `index.html`, the fresh chunk URLs, the current bundle. This also
        // un-wedges an ALREADY-installed bundle with no reinstall: it changes
        // what the running SW's own network fetches receive. Hashed `assets/` and
        // `fonts/` stay immutable — only the entry documents flip to `no-cache`.
        "no-cache"
    } else {
        "public, max-age=3600"
    }
}

#[cfg(test)]
mod tests {
    use super::{cache_control, parse_frontend_sha};

    #[tokio::test]
    async fn browser_extension_download_is_public_zip_attachment() {
        use http_body_util::BodyExt;
        use tower::ServiceExt;
        let (state, dir) = state_with(true).await;
        let response = crate::http::router(state.clone()).oneshot(
            axum::http::Request::builder()
                .uri("/downloads/supermux-browser-extension.zip")
                .body(axum::body::Body::empty()).unwrap()
        ).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/zip");
        // The name carries the version inside the ZIP (the packaged manifest).
        let manifest: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"), "/../extension/src/manifest.json"))).unwrap();
        let version = manifest["version"].as_str().unwrap();
        assert_eq!(super::BROWSER_EXTENSION_VERSION.as_deref(), Some(version));
        assert_eq!(response.headers()["content-disposition"],
            format!("attachment; filename=\"supermux-chrome-{version}.zip\"").as_str());
        assert_eq!(response.headers()["cache-control"], "no-cache");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), super::BROWSER_EXTENSION_ZIP);
        assert!(bytes.starts_with(b"PK\x03\x04"));
        assert!(bytes.windows(13).any(|part| part == b"manifest.json"));
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn zip_manifest_version_rejects_what_it_cannot_trust() {
        // A stored entry with a plain version reads; anything else is None.
        fn zip(name: &str, method: u16, data: &[u8]) -> Vec<u8> {
            let mut z = Vec::new();
            z.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            z.extend_from_slice(&[20, 0, 0, 0]);
            z.extend_from_slice(&method.to_le_bytes());
            z.extend_from_slice(&[0; 8]);
            z.extend_from_slice(&(data.len() as u32).to_le_bytes());
            z.extend_from_slice(&(data.len() as u32).to_le_bytes());
            z.extend_from_slice(&(name.len() as u16).to_le_bytes());
            z.extend_from_slice(&0u16.to_le_bytes());
            z.extend_from_slice(name.as_bytes());
            z.extend_from_slice(data);
            z
        }
        let mut two = zip("content.js", 0, b"x");
        two.extend(zip("manifest.json", 0, br#"{"version":"1.2.3"}"#));
        assert_eq!(super::zip_manifest_version(&two).as_deref(), Some("1.2.3"));
        assert_eq!(super::zip_manifest_version(&zip("manifest.json", 8, br#"{"version":"1.2.3"}"#)), None);
        assert_eq!(super::zip_manifest_version(&zip("manifest.json", 0, br#"{"version":"1.2\"x"}"#)), None);
        assert_eq!(super::zip_manifest_version(&zip("other.json", 0, br#"{"version":"1.2.3"}"#)), None);
        assert_eq!(super::zip_manifest_version(b"not a zip"), None);
    }

    // ── frontend-sha parse (the client-reload freshness signal) ────────────────

    #[test]
    fn parse_frontend_sha_reads_a_valid_stamp() {
        let sha = "a".repeat(40);
        let body = format!("{{\"sha\":\"{sha}\"}}");
        assert_eq!(parse_frontend_sha(body.as_bytes()), Some(sha));
    }

    #[test]
    fn parse_frontend_sha_trims_surrounding_whitespace() {
        assert_eq!(
            parse_frontend_sha(b"{\"sha\":\"  abc1234  \"}"),
            Some("abc1234".to_string())
        );
    }

    #[test]
    fn parse_frontend_sha_rejects_malformed_missing_and_empty() {
        // Malformed JSON.
        assert_eq!(parse_frontend_sha(b"not json"), None);
        assert_eq!(parse_frontend_sha(b""), None);
        // Missing `sha` key.
        assert_eq!(parse_frontend_sha(b"{\"other\":\"x\"}"), None);
        // Non-string `sha`.
        assert_eq!(parse_frontend_sha(b"{\"sha\":123}"), None);
        // Empty / whitespace-only `sha`.
        assert_eq!(parse_frontend_sha(b"{\"sha\":\"\"}"), None);
        assert_eq!(parse_frontend_sha(b"{\"sha\":\"   \"}"), None);
    }

    // ── The owner bearer is never in the served shell ─────────────────────────

    use super::is_trusted_owner_transport;
    use crate::config::{CompanyHost, Config, HumanAuthConfig};
    use crate::state::AppState;
    use axum::http::header;

    const OWNER_TOKEN: &str = "made-up-owner-bearer-for-tests";
    const COMPANY_HOST: &str = "acme.supermux.example";
    /// A tailnet MagicDNS owner transport (`*.ts.net`).
    const OWNER_HOST: &str = "owner-box.taild681cb.ts.net";
    /// The real strato owner box, to prove the `*.ts.net` rule covers it.
    const TAILNET_OWNER_HOST: &str = "supermux-strato.taild681cb.ts.net";
    /// A loopback owner transport (any port).
    const LOOPBACK_HOST: &str = "127.0.0.1:8824";
    /// An explicit `owner_hosts` allowlist entry (neither loopback nor ts.net).
    const OWNER_HOST_CFG: &str = "my-owner-box.internal";
    /// A company/untrusted tunnel Host under the configured base domain.
    const COMPANY_UNTRUSTED_HOST: &str = "acme.example.com";
    /// A PUBLIC zero-config quick-tunnel Host.
    const QUICK_TUNNEL_HOST: &str = "calm-frog-1234.trycloudflare.com";
    /// A random forged/unknown Host.
    const EVIL_HOST: &str = "evil.example.com";
    /// An owner host reached through a reverse proxy and listed in `owner_hosts`.
    const PROXIED_OWNER_HOST: &str = "owner.example";

    /// Build an `AppState`; `human_auth` is enabled with a single `company_hosts`
    /// entry for `COMPANY_HOST` when `enable_human_auth` is set, otherwise inert.
    async fn state_with(enable_human_auth: bool) -> (AppState, std::path::PathBuf) {
        let dir = std::env::temp_dir()
            .join(format!("supermux-static-p3a-{}", uuid::Uuid::new_v4()));
        let human_auth = if enable_human_auth {
            HumanAuthConfig {
                google_client_id: Some("test-client-id".into()),
                google_client_secret: Some("test-client-secret".into()),
                owner_email: None,
                company_hosts: vec![CompanyHost {
                    host: COMPANY_HOST.into(),
                    company_id: 1,
                    redirect_uri: format!("https://{COMPANY_HOST}/auth/callback"),
                    ephemeral: false,
                }],
                owner_hosts: vec![OWNER_HOST_CFG.into()],
                cookie_key: b"cookie-key".to_vec(),
                csrf_key: b"csrf-key".to_vec(),
                invite_key: b"invite-key".to_vec(),
                session_ttl_secs: 0,
                base_domain: Some("example.com".into()),
            }
        } else {
            HumanAuthConfig::default()
        };
        state_from(dir, human_auth).await
    }

    /// Build an `AppState` on the ZERO-CONFIG quick-tunnel / invite path:
    /// `invite_enabled()` is true (a public `*.trycloudflare.com` host in
    /// `company_hosts` + the signing keys) but Google is UNCONFIGURED so
    /// `enabled()` is false. An older gate (`!enabled()`) spliced the owner
    /// bearer into the public host in exactly this state.
    async fn invite_only_state() -> (AppState, std::path::PathBuf) {
        let dir = std::env::temp_dir()
            .join(format!("supermux-static-quick-{}", uuid::Uuid::new_v4()));
        let human_auth = HumanAuthConfig {
            google_client_id: None,
            google_client_secret: None,
            owner_email: None,
            company_hosts: vec![CompanyHost {
                host: QUICK_TUNNEL_HOST.into(),
                company_id: 1,
                redirect_uri: format!("https://{QUICK_TUNNEL_HOST}/auth/callback"),
                ephemeral: true,
            }],
            owner_hosts: vec![],
            cookie_key: b"cookie-key".to_vec(),
            csrf_key: b"csrf-key".to_vec(),
            invite_key: b"invite-key".to_vec(),
            session_ttl_secs: 0,
            base_domain: None,
        };
        // Sanity: the very condition that makes the fix load-bearing.
        assert!(!human_auth.enabled(), "Google must be unconfigured on this path");
        assert!(human_auth.invite_enabled(), "the invite surface is live");
        assert!(human_auth.human_surface_active());
        state_from(dir, human_auth).await
    }

    /// Production's shape: NO human-auth surface (no Google, no invite keys),
    /// only an `owner_hosts` entry naming a reverse-proxied owner host.
    async fn owner_hosts_only_state() -> (AppState, std::path::PathBuf) {
        let dir = std::env::temp_dir()
            .join(format!("supermux-static-ownerhost-{}", uuid::Uuid::new_v4()));
        let human_auth = HumanAuthConfig {
            owner_hosts: vec![PROXIED_OWNER_HOST.into()],
            ..Default::default()
        };
        assert!(!human_auth.human_surface_active());
        state_from(dir, human_auth).await
    }

    async fn state_from(
        dir: std::path::PathBuf,
        human_auth: HumanAuthConfig,
    ) -> (AppState, std::path::PathBuf) {
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config {
            swarm_reaper: Default::default(),
            data_dir: dir.clone(),
            bind: "127.0.0.1:0".parse().unwrap(),
            extra_binds: vec![],
            tls: Default::default(),
            auth_token: OWNER_TOKEN.to_string(),
            provider_defaults: Default::default(),
            ws: Default::default(),
            remote_callback_url: None,
            push_sub: None,
            github_token: None,
            statusline_tap: false,
            isolation_mode: crate::isolation::IsolationMode::BestEffort,
            company_isolation: Vec::new(),
            human_auth,
            extra_origins: Vec::new(),
        };
        let pool = crate::db::init(&config).await.expect("init pool");
        (AppState::new(pool, config), dir)
    }

    async fn body_of(resp: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Drive the REAL public router (`router_for`), so the Host header and the
    /// path go through axum exactly as a socket request would.
    async fn get_via_router(state: &AppState, path: &str, host: Option<&str>) -> String {
        use tower::ServiceExt;
        let mut req = axum::http::Request::builder().uri(path);
        if let Some(h) = host {
            req = req.header(header::HOST, h);
        }
        let resp = super::router_for(state.clone())
            .oneshot(req.body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        body_of(resp).await
    }

    // THE REPRODUCER. Human auth OFF (a common self-hosted config: no Google, no
    // invite surface) and a plain loopback request: any local process could
    // read the owner bearer out of the page. It must not be there.
    #[tokio::test]
    async fn loopback_request_with_human_auth_off_gets_no_owner_token() {
        let (state, dir) = state_with(false).await;
        let html = get_via_router(&state, "/", Some("127.0.0.1:8824")).await;
        assert!(html.contains("_SUPERMUX_VERSION"), "the shell itself is served");
        assert!(
            !html.contains(OWNER_TOKEN) && !html.contains("_SUPERMUX_AUTH_TOKEN"),
            "GET / on loopback must not carry the owner bearer"
        );
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Every Host a local process might send, trusted-looking or not, plus a
    /// missing Host (`None`).
    const ALL_HOSTS: &[Option<&str>] = &[
        Some(LOOPBACK_HOST),
        Some("127.0.0.1"),
        Some("localhost"),
        Some("localhost:8824"),
        Some("[::1]:8824"),
        Some(PROXIED_OWNER_HOST),
        Some(OWNER_HOST),
        Some(TAILNET_OWNER_HOST),
        Some(OWNER_HOST_CFG),
        Some(COMPANY_HOST),
        Some(COMPANY_UNTRUSTED_HOST),
        Some(QUICK_TUNNEL_HOST),
        Some(EVIL_HOST),
        None,
    ];

    /// `GET /` and an SPA client route (served by the `asset_or_index` fallback).
    const SHELL_PATHS: &[&str] = &["/", "/some/spa/route"];

    /// The whole contract, for one configuration: no Host, path or header ever
    /// gets the owner bearer, and the shell is the same bytes for everyone (so
    /// nothing about the request can steer what it contains).
    async fn assert_no_host_gets_the_token(state: &AppState, label: &str) {
        let reference = get_via_router(state, "/", Some(LOOPBACK_HOST)).await;
        assert!(reference.contains("_SUPERMUX_VERSION"), "{label}: runtime config still injected");
        assert!(reference.contains("_SUPERMUX_HOME_DIR"), "{label}: home dir still injected");
        assert!(reference.contains("_SUPERMUX_PROJECT_DIR"), "{label}: project dir still injected");
        for path in SHELL_PATHS {
            for host in ALL_HOSTS {
                let html = get_via_router(state, path, *host).await;
                assert!(
                    !html.contains(OWNER_TOKEN) && !html.contains("_SUPERMUX_AUTH_TOKEN"),
                    "{label}: {path} with Host {host:?} leaked the owner bearer"
                );
                assert_eq!(html, reference, "{label}: {path} with Host {host:?} served a different shell");
            }
        }
    }

    // Human auth OFF, nothing configured (the old "always splice" branch).
    #[tokio::test]
    async fn human_auth_off_no_host_gets_the_token_via_index_or_fallback() {
        let (state, dir) = state_with(false).await;
        assert_no_host_gets_the_token(&state, "human auth off").await;
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    // Human auth OFF with an `owner_hosts` entry: a common self-hosted shape.
    #[tokio::test]
    async fn owner_hosts_only_config_no_host_gets_the_token_via_index_or_fallback() {
        let (state, dir) = owner_hosts_only_state().await;
        assert_no_host_gets_the_token(&state, "owner-hosts-only").await;
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    // Human auth ON (Google + a company host + an owner_hosts entry). Before
    // this change loopback, `*.ts.net` and owner_hosts still got the token here.
    #[tokio::test]
    async fn human_auth_on_no_host_gets_the_token_via_index_or_fallback() {
        let (state, dir) = state_with(true).await;
        assert_no_host_gets_the_token(&state, "human auth on").await;
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    // The zero-config quick-tunnel / invite path (Google unconfigured, a
    // public trycloudflare host live). Before this change loopback still got
    // the token here.
    #[tokio::test]
    async fn quick_tunnel_no_host_gets_the_token_via_index_or_fallback() {
        let (state, dir) = invite_only_state().await;
        assert_no_host_gets_the_token(&state, "quick tunnel").await;
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    // Headers that used to matter (Cloudflare edge markers) and a request that
    // already presents the owner bearer: none of them put a token in the page.
    #[tokio::test]
    async fn no_request_header_puts_the_token_in_the_page() {
        use tower::ServiceExt;
        let (state, dir) = state_with(false).await;
        for (name, value) in [
            ("cf-ray", "x".to_string()),
            ("cf-connecting-ip", "127.0.0.1".to_string()),
            ("x-forwarded-host", PROXIED_OWNER_HOST.to_string()),
            ("authorization", format!("Bearer {OWNER_TOKEN}")),
        ] {
            let req = axum::http::Request::builder()
                .uri("/")
                .header(header::HOST, LOOPBACK_HOST)
                .header(name, value)
                .body(axum::body::Body::empty())
                .unwrap();
            let html = body_of(super::router_for(state.clone()).oneshot(req).await.unwrap()).await;
            assert!(!html.contains("_SUPERMUX_AUTH_TOKEN"), "{name} must not splice a token");
        }
        state.pool.close().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    // The owner bearer is never accepted FROM the quick host as an owner transport
    // (a trycloudflare host is neither loopback, `*.ts.net`, nor an owner_hosts
    // entry) — the direct `is_trusted_owner_transport` unit assertion.
    #[test]
    fn quick_tunnel_host_is_not_a_trusted_owner_transport() {
        let cfg = HumanAuthConfig {
            company_hosts: vec![CompanyHost {
                host: QUICK_TUNNEL_HOST.into(),
                company_id: 1,
                redirect_uri: format!("https://{QUICK_TUNNEL_HOST}/auth/callback"),
                ephemeral: true,
            }],
            cookie_key: b"c".to_vec(),
            csrf_key: b"s".to_vec(),
            invite_key: b"i".to_vec(),
            ..Default::default()
        };
        assert!(!is_trusted_owner_transport(&cfg, QUICK_TUNNEL_HOST));
        // Loopback / tailnet remain trusted.
        assert!(is_trusted_owner_transport(&cfg, "127.0.0.1:8824"));
        assert!(is_trusted_owner_transport(&cfg, "box.taild681cb.ts.net"));
    }

    #[test]
    fn index_html_is_no_cache_so_the_sw_is_never_pinned_on_a_stale_bundle() {
        // The permanent-reload-bar regression: a max-age copy of the shell pins
        // the SW on the old hashed chunks. index.html (and any *.html) must
        // revalidate on every navigation.
        assert_eq!(cache_control("index.html"), "no-cache");
        assert_eq!(cache_control("offline.html"), "no-cache");
    }

    #[test]
    fn update_gating_files_stay_no_cache() {
        assert_eq!(cache_control("sw.js"), "no-cache");
        assert_eq!(cache_control("registerSW.js"), "no-cache");
        assert_eq!(cache_control("manifest.webmanifest"), "no-cache");
    }

    #[test]
    fn hashed_assets_and_fonts_stay_immutable() {
        assert_eq!(
            cache_control("assets/index-abc123.js"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            cache_control("assets/style-def456.css"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            cache_control("fonts/JetBrainsMono.woff2"),
            "public, max-age=31536000, immutable"
        );
    }
}

/// Format the rust-embed sha256 content hash as a quoted hex ETag.
///
/// **Weak** (`W/"…"`) on purpose. The hash identifies the *resource*, not the
/// *representation*: with `compression()` in front of this handler the same
/// URL is served as identity, gzip or brotli bytes depending on
/// `Accept-Encoding`, and a strong validator promises byte-for-byte identity
/// across all of them — which would be a lie the moment a cache holds one
/// encoding and revalidates for another.
fn hex_etag(hash: &[u8]) -> Option<String> {
    if hash.is_empty() {
        return None;
    }
    let mut s = String::with_capacity(hash.len() * 2 + 4);
    s.push_str("W/\"");
    for b in hash {
        s.push_str(&format!("{b:02x}"));
    }
    s.push('"');
    Some(s)
}
