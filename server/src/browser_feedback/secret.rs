//! "Field to file": an agent saves the value of one element of a controlled
//! tab (a client secret Google shows once, an API key) straight to a file on
//! this machine, without the value ever entering its context, a log or a
//! terminal. The server reads the value through one internal `evaluate` step,
//! writes the file (0600, new folders 0700) and answers with the length and a
//! 4-character fingerprint only.
//!
//! Afterwards the element carries `data-supermux-secret`: snapshots leave it
//! out and it is blurred on screen, so a later snapshot or screenshot does not
//! show it either. `evaluate` can still read the page; that is the agent's own
//! choice and not something this masks.
//!
//! Paths: under the server user's home, never inside `.maxmax` (MaxMax's own
//! folder) or `.supermux` (this server's data), no `..`, no symlinked
//! folders; an existing file is refused unless `overwrite`.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};

use crate::{error::AppError, state::AppState};

const FORBIDDEN: [&str; 2] = [".maxmax", ".supermux"];

fn bad(message: &str) -> AppError {
    AppError::BadRequest(message.into())
}

/// The file to write, checked before anything is read from the page.
pub(crate) fn destination(raw: &str, home: &Path) -> Result<PathBuf, AppError> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 1024 {
        return Err(bad("`to` must be a file path on this machine"));
    }
    if raw.contains(':') && !raw.starts_with('/') && !raw.starts_with('~') {
        return Err(bad("`to` is a path on this machine; copy the file elsewhere afterwards (scp keeps the value out of your context)"));
    }
    let path = match raw.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if raw == "~" => home.to_path_buf(),
        None => PathBuf::from(raw),
    };
    if !path.is_absolute() {
        return Err(bad("`to` must be absolute or start with ~/"));
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(bad("`to` may not contain . or .."));
    }
    let inside = path
        .strip_prefix(home)
        .map_err(|_| bad("`to` must be inside the home folder"))?;
    if inside.as_os_str().is_empty() || path.file_name().is_none() {
        return Err(bad("`to` must name a file"));
    }
    forbidden(inside)?;
    Ok(path)
}

fn forbidden(inside: &Path) -> Result<(), AppError> {
    for c in inside.components() {
        if let Component::Normal(name) = c {
            let name = name.to_string_lossy();
            if FORBIDDEN.iter().any(|f| name == *f || name.starts_with(&format!("{f}."))) {
                return Err(bad(&format!("`to` may not be inside {name}")));
            }
        }
    }
    Ok(())
}

/// Check the deepest folder that already exists (its real path, after any
/// symlinks) is inside home and outside the forbidden folders, and only then
/// create the missing ones (0700). New folders cannot be symlinks.
fn prepare_parent(path: &Path, home: &Path) -> Result<PathBuf, AppError> {
    let parent = path.parent().ok_or_else(|| bad("`to` must name a file"))?;
    let real_home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    let mut existing = parent;
    while !existing.exists() {
        existing = existing.parent().ok_or_else(|| bad("`to` must be inside the home folder"))?;
    }
    let real = existing
        .canonicalize()
        .map_err(|e| bad(&format!("could not open the folder: {e}")))?;
    let inside = real
        .strip_prefix(&real_home)
        .map_err(|_| bad("`to` leads outside the home folder"))?;
    forbidden(inside)?;
    let rest = parent.strip_prefix(existing).unwrap_or(Path::new(""));
    let target = real.join(rest);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&target)
        .map_err(|e| bad(&format!("could not create the folder: {e}")))?;
    Ok(target.join(path.file_name().unwrap()))
}

fn write_secret(path: &Path, value: &[u8], overwrite: bool) -> Result<(), AppError> {
    let nofollow = libc::O_NOFOLLOW;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(bad("`to` exists and is not a plain file"));
        }
        Ok(_) if !overwrite => {
            return Err(AppError::Conflict(
                "the file already exists; pass overwrite to replace it".into(),
            ));
        }
        _ => {}
    }
    let write = |target: &Path| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(nofollow)
            .open(target)?;
        f.write_all(value)?;
        f.sync_all()
    };
    if overwrite && path.exists() {
        let tmp = path.with_file_name(format!(
            ".{}.tmp-{}",
            path.file_name().unwrap().to_string_lossy(),
            uuid::Uuid::new_v4().simple()
        ));
        if let Err(e) = write(&tmp).and_then(|_| std::fs::rename(&tmp, path)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(bad(&format!("could not write the file: {e}")));
        }
        return Ok(());
    }
    write(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => {
            AppError::Conflict("the file already exists; pass overwrite to replace it".into())
        }
        _ => bad(&format!("could not write the file: {e}")),
    })
}

/// Reads the element, marks it, and returns `{value}` or `{error}`. The
/// selector is passed as JSON, never spliced in as code.
fn expression(selector: &str) -> String {
    format!(
        r#"(()=>{{const l=document.querySelectorAll({sel});if(l.length!==1)return {{error:l.length?'the selector matches '+l.length+' elements; make it match one':'no element matches the selector'}};const e=l[0];if(e instanceof HTMLInputElement&&e.type==='password')return {{error:'password fields are not saved this way'}};const v=(e instanceof HTMLInputElement||e instanceof HTMLTextAreaElement||e instanceof HTMLSelectElement)?e.value:(e.innerText||e.textContent||'');e.setAttribute('data-supermux-secret','');e.style.setProperty('filter','blur(6px)','important');return {{value:String(v).trim()}};}})()"#,
        sel = serde_json::to_string(selector).unwrap()
    )
}

/// Hook tool `field_to_file`: `{target, selector, to, overwrite?, frame?}`.
pub async fn field_to_file(state: &AppState, session: &str, args: &Value) -> Result<Value, AppError> {
    let target = args["target"]
        .as_str()
        .ok_or_else(|| bad("use a target from browser_connected_tabs"))?;
    let selector = args["selector"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= 1024)
        .ok_or_else(|| bad("`selector`: a CSS selector that matches exactly one element"))?;
    let overwrite = args["overwrite"].as_bool().unwrap_or(false);
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("HOME is not set")))?;
    let wanted = destination(args["to"].as_str().unwrap_or_default(), &home)?;
    if !overwrite && wanted.exists() {
        return Err(AppError::Conflict(
            "the file already exists; pass overwrite to replace it".into(),
        ));
    }
    let mut step = json!({"action":"evaluate","expression":expression(selector)});
    if let Some(frame) = args["frame"].as_str() {
        step["frame"] = json!(frame);
    }
    let batch = json!({"target":target,"steps":[step],"timeout_ms":15000});
    let result = super::control::actions(state, session, &batch).await?;
    if result["ok"] == false {
        // The batch's own error (stale tab, blocked site, …): never a value.
        let error = result["error"].clone();
        return Err(AppError::Conflict(format!(
            "could not read the element: {}",
            error["message"].as_str().unwrap_or("browser action failed")
        )));
    }
    let read = &result["results"][0];
    if let Some(e) = read["error"].as_str() {
        return Err(bad(e));
    }
    let value = read["value"]
        .as_str()
        .ok_or_else(|| bad("the element has no text or value"))?;
    if value.is_empty() {
        return Err(bad("the element is empty"));
    }
    let path = prepare_parent(&wanted, &home)?;
    write_secret(&path, value.as_bytes(), overwrite)?;
    let length = value.chars().count();
    let fingerprint = crate::auth_human::sha256_hex(value)[..4].to_string();
    let host = result["origin"]
        .as_str()
        .and_then(|o| url::Url::parse(o).ok())
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default();
    tracing::info!(%host, path = %path.display(), length, "browser field saved to a file");
    crate::db::audit::log(
        &state.pool,
        "browser_control",
        "browser.field_to_file",
        session,
        json!({"host":host,"path":path,"length":length}),
    )
    .await?;
    Ok(json!({"saved":path,"length":length,"fingerprint":fingerprint}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_in_home_and_out_of_private_folders() {
        let home = Path::new("/Users/me");
        assert_eq!(destination("~/secrets/google.json", home).unwrap(), home.join("secrets/google.json"));
        assert_eq!(destination("/Users/me/x/y.txt", home).unwrap(), home.join("x/y.txt"));
        for bad in [
            "~/.maxmax/keys/x",
            "~/.maxmax",
            "~/a/.maxmax.bak/x",
            "~/.supermux/data.db",
            "/etc/passwd",
            "~/../other/x",
            "relative/x",
            "strato:/root/x",
            "",
            "~",
        ] {
            assert!(destination(bad, home).is_err(), "{bad} must be refused");
        }
    }

    #[test]
    fn files_are_private_and_never_silently_replaced() {
        let dir = std::env::temp_dir().join(format!("smx-secret-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let home = dir.canonicalize().unwrap();
        let wanted = destination("~/new/deep/secret.txt", &home).unwrap();
        let path = prepare_parent(&wanted, &home).unwrap();
        write_secret(&path, b"s3cr3t", false).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(matches!(write_secret(&path, b"other", false), Err(AppError::Conflict(_))));
        write_secret(&path, b"other", true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"other");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        // A symlinked folder that leads into a forbidden place is refused.
        std::fs::create_dir_all(home.join(".maxmax")).unwrap();
        std::os::unix::fs::symlink(home.join(".maxmax"), home.join("link")).unwrap();
        let sneaky = destination("~/link/new/x.txt", &home).unwrap();
        assert!(prepare_parent(&sneaky, &home).is_err());
        assert!(!home.join(".maxmax/new").exists(), "nothing created through the link");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_selector_is_data_not_code() {
        let e = expression("a'),alert(1),('");
        assert!(e.contains(r#"querySelectorAll("a'),alert(1),('")"#), "{e}");
    }
}
