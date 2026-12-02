use crate::error::{Error, Result};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

pub(super) fn require_root(action: &str) -> Result<()> {
    if unsafe { libc::geteuid() != 0 } {
        return Err(Error::PermissionDenied {
            path: format!("{action} requires root (run with sudo or pkexec)"),
        });
    }
    Ok(())
}

pub(super) fn command_exists(cmd: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {cmd} >/dev/null 2>&1")])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub(super) fn ensure_command_available(cmd: &str, hint: &str) -> Result<()> {
    if !command_exists(cmd) {
        return Err(Error::InvalidInput(format!(
            "required command `{cmd}` not found ({hint})"
        )));
    }
    Ok(())
}

pub(super) fn run_cmd(
    bin: &str,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Result<std::process::Output> {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().map_err(|e| Error::Io {
        path: bin.to_string(),
        source: e,
    })
}

pub(super) fn make_temp_dir(prefix: &str) -> Result<tempfile::TempDir> {
    let preferred = std::env::temp_dir();
    // Both installers require root before creating this directory.
    let parent = select_temp_parent(&preferred, Path::new("/tmp"), unsafe { libc::geteuid() })?;
    tempfile::Builder::new()
        .prefix(prefix)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .map_err(|source| Error::Io {
            path: parent.display().to_string(),
            source,
        })
}

pub(super) fn select_temp_parent<'a>(
    preferred: &'a Path,
    fallback: &'a Path,
    uid: u32,
) -> Result<&'a Path> {
    [preferred, fallback]
        .into_iter()
        .find(|path| trusted_temp_parent(path, uid))
        .ok_or_else(|| {
            Error::InvalidInput(format!(
                "no trusted driver staging directory in {} or {}",
                preferred.display(),
                fallback.display(),
            ))
        })
}

fn trusted_temp_parent(path: &Path, uid: u32) -> bool {
    // The download and clone commands take UTF-8 paths.
    if path.to_str().is_none() || !path.is_absolute() {
        return false;
    }

    let mut resolved = PathBuf::new();
    for component in path.components() {
        if component == Component::ParentDir {
            return false;
        }
        resolved.push(component);
        let Ok(metadata) = fs::symlink_metadata(&resolved) else {
            return false;
        };
        // A trusted owner and the sticky bit make shared parents like /tmp safe.
        if !metadata.is_dir()
            || (metadata.uid() != 0 && metadata.uid() != uid)
            || (metadata.mode() & 0o022 != 0 && metadata.mode() & libc::S_ISVTX == 0)
        {
            return false;
        }
    }
    true
}
