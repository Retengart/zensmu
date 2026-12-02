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
    command_output(Command::new(bin).args(args).envs(envs.iter().copied()))
}

pub(super) fn command_output(command: &mut Command) -> Result<std::process::Output> {
    command.output().map_err(|source| Error::Io {
        path: command.get_program().to_string_lossy().into_owned(),
        source,
    })
}

pub(super) fn make_temp_dir(prefix: &str) -> Result<PathBuf> {
    let parent = trusted_temp_parent()?;
    tempfile::Builder::new()
        .prefix(prefix)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(&parent)
        .map(tempfile::TempDir::keep)
        .map_err(|source| Error::Io {
            path: parent.display().to_string(),
            source,
        })
}

pub(super) fn trusted_temp_parent() -> Result<PathBuf> {
    select_temp_parent(&std::env::temp_dir(), Path::new("/tmp"), unsafe {
        libc::geteuid()
    })
}

pub(super) fn select_temp_parent(preferred: &Path, fallback: &Path, uid: u32) -> Result<PathBuf> {
    match check_temp_parent(preferred, uid) {
        Ok(()) => Ok(preferred.to_path_buf()),
        Err(error) if preferred == fallback => Err(error),
        Err(_) => {
            check_temp_parent(fallback, uid)?;
            Ok(fallback.to_path_buf())
        }
    }
}

pub(super) fn check_temp_parent(parent: &Path, uid: u32) -> Result<()> {
    let invalid = |path: &Path| {
        Error::InvalidInput(format!(
            "temporary directory {} must use trusted, nonsymlink directories",
            path.display()
        ))
    };
    if !parent.is_absolute()
        || parent
            .components()
            .any(|entry| entry == Component::ParentDir)
    {
        return Err(invalid(parent));
    }

    // Validate from the root down so any checked entry stays in a directory
    // where an untrusted process cannot replace it.
    let mut path = PathBuf::new();
    for component in parent.components() {
        path.push(component);
        let metadata = fs::symlink_metadata(&path).map_err(|source| Error::Io {
            path: path.display().to_string(),
            source,
        })?;
        if !metadata.is_dir()
            || (metadata.uid() != 0 && metadata.uid() != uid)
            || (metadata.mode() & 0o022 != 0 && metadata.mode() & libc::S_ISVTX == 0)
        {
            return Err(invalid(&path));
        }
    }
    Ok(())
}
