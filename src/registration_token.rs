//! Registration and removal tokens. A token is never put on a command line: it comes from a
//! private file (which is deleted after reading), from gh, or from a hidden prompt.

use crate::sys;
use crate::target::Target;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Registration,
    Removal,
}

impl Kind {
    fn endpoint(self) -> &'static str {
        match self {
            Kind::Registration => "registration-token",
            Kind::Removal => "remove-token",
        }
    }
    fn words(self) -> &'static str {
        match self {
            Kind::Registration => {
                "registration token (Settings > Actions > Runners > New self-hosted runner)"
            }
            Kind::Removal => "removal token (Settings > Actions > Runners > the runner > Remove)",
        }
    }
}

pub fn looks_like_token(t: &str) -> bool {
    t.len() >= 20
        && t.len() <= 200
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
}

/// Read a private file written by `runyard --host` and delete it. The file must be a regular
/// file (not a link), owned by root or the sudo user, and not readable by group or others.
pub fn read_private_file(path: &Path, what: &str) -> Result<String, String> {
    let m = fs::symlink_metadata(path).map_err(|e| format!("{what} {}: {e}", path.display()))?;
    let result = (|| {
        if !m.file_type().is_file() {
            return Err(format!("{what} {} is not a regular file", path.display()));
        }
        let sudo_uid: Option<u32> = std::env::var("SUDO_UID").ok().and_then(|v| v.parse().ok());
        if m.uid() != 0 && Some(m.uid()) != sudo_uid {
            return Err(format!(
                "{what} {} is owned by uid {}, not root or the sudo user",
                path.display(),
                m.uid()
            ));
        }
        if m.mode() & 0o077 != 0 {
            return Err(format!(
                "{what} {} is accessible to group or others (mode {:o})",
                path.display(),
                m.mode() & 0o777
            ));
        }
        if m.len() > 1 << 20 {
            return Err(format!("{what} {} is too large", path.display()));
        }
        fs::read_to_string(path).map_err(|e| format!("cannot read {what}: {e}"))
    })();
    let _ = fs::remove_file(path);
    result
}

/// Read a token file written by `runyard --host` and delete it (see `read_private_file`).
pub fn read_token_file(path: &Path) -> Result<String, String> {
    let t = read_private_file(path, "token file")?.trim().to_string();
    if looks_like_token(&t) {
        Ok(t)
    } else {
        Err("token file does not contain a token".into())
    }
}

/// Ask GitHub for a token with gh. `as_user` runs gh as that user (the sudo user on the server).
pub fn from_gh(target: &Target, kind: Kind, as_user: Option<&str>) -> Result<String, String> {
    if !sys::have("gh") {
        return Err("gh is not installed".into());
    }
    let path = format!("{}/{}", target.api_base(), kind.endpoint());
    let api = ["api", "-X", "POST", path.as_str(), "--jq", ".token"];
    let cmd = match as_user {
        Some(u) => {
            let mut args = vec!["-u", u, "--", "gh"];
            args.extend_from_slice(&api);
            crate::run::Captured::program("runuser", &args)
        }
        None => crate::run::Captured::gh(&api),
    };
    let o = cmd.output()?;
    let t = String::from_utf8_lossy(&o.stdout).trim().to_string();
    if o.status.success() && looks_like_token(&t) {
        Ok(t)
    } else {
        let err = String::from_utf8_lossy(&o.stderr);
        let first = err.lines().next().unwrap_or("no output").trim();
        Err(format!("gh api POST {path} failed: {first}"))
    }
}

pub fn prompt(kind: Kind, target: &Target) -> Result<String, String> {
    let msg = format!("Paste the {} for {}: ", kind.words(), target.display());
    let t = rpassword::prompt_password(msg)
        .map_err(|e| format!("cannot read the token from the terminal: {e}"))?;
    let t = t.trim().to_string();
    if looks_like_token(&t) {
        Ok(t)
    } else {
        Err("that does not look like a runner token".into())
    }
}

/// Server side: token file, then gh as the sudo user, then a prompt.
pub fn obtain(target: &Target, kind: Kind, file: Option<&Path>) -> Result<String, String> {
    if let Some(f) = file {
        return read_token_file(f);
    }
    let sudo_user = std::env::var("SUDO_USER")
        .ok()
        .filter(|u| !u.is_empty() && u != "root");
    match from_gh(target, kind, sudo_user.as_deref()) {
        Ok(t) => {
            crate::out::error(&format!("runyard: got the {} from gh", kind.endpoint()));
            return Ok(t);
        }
        Err(e) => crate::out::error(&format!(
            "runyard: could not get the token with gh ({e}); asking instead"
        )),
    }
    prompt(kind, target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn token_shape() {
        assert!(looks_like_token("AABBCCDDEEFFGGHHIIJJKKLLMM"));
        assert!(!looks_like_token("short"));
        assert!(!looks_like_token("AABBCCDDEEFFGGHHIIJJ KK"));
    }

    #[test]
    fn token_file_is_checked_and_deleted() {
        let dir = std::env::temp_dir().join(format!("runyard-tok-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("t");
        fs::write(&f, "AABBCCDDEEFFGGHHIIJJKKLLMM\n").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
        // SAFETY of the test: SUDO_UID is only read by read_token_file.
        let uid = fs::metadata(&f).unwrap().uid();
        unsafe { std::env::set_var("SUDO_UID", uid.to_string()) };
        let e = read_token_file(&f).unwrap_err();
        assert!(e.contains("group or others"), "{e}");
        assert!(!f.exists(), "rejected token file must still be deleted");
        fs::write(&f, "AABBCCDDEEFFGGHHIIJJKKLLMM\n").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_token_file(&f).unwrap(), "AABBCCDDEEFFGGHHIIJJKKLLMM");
        assert!(!f.exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
