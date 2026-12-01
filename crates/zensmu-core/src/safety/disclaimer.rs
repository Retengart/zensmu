//! Shared first-write hardware-tuning risk disclaimer text and per-user acknowledgment state.

use crate::error::Result;
use crate::safety::write_atomic;
use std::env;
use std::path::{Path, PathBuf};

/// Modal title shown before a user's first interactive tuning/write action.
pub const DISCLAIMER_TITLE: &str = "Hardware Tuning Risk Disclaimer";

/// Primary risk summary displayed in TUI and GUI modals.
pub const DISCLAIMER_SUMMARY: &str = "Modifying CPU voltage, power, and thermal limits via the AMD SMU carries inherent risk of system instability, crashes, data loss, voided warranty, or hardware damage.";

/// Secondary note clarifying what built-in guardrails do (and cannot) guarantee.
pub const DISCLAIMER_GUARDRAILS_NOTE: &str = "Built-in bounds checking, read-after-write verification, rollback snapshots, and the boot-loop crash guard reduce risk but cannot eliminate it. Proceed at your own risk.";

/// Concise disclaimer appended to `zensmu --help` and the generated man page.
pub const CLI_HELP_DISCLAIMER: &str = "DISCLAIMER: Modifying CPU voltage, power, and thermal limits via the AMD SMU carries inherent risk of system instability, crashes, data loss, voided warranty, or hardware damage. Built-in bounds, verification, and rollback reduce risk but cannot eliminate it — use at your own risk.";

const ACK_FILE_NAME: &str = "disclaimer.ack";
const ACK_FILE_CONTENT: &[u8] = b"acknowledged=1\n";

/// Default per-user acknowledgment marker path (`$XDG_CONFIG_HOME/zensmu/disclaimer.ack` or
/// `~/.config/zensmu/disclaimer.ack`).
pub fn default_ack_path() -> Option<PathBuf> {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("zensmu").join(ACK_FILE_NAME));
        }
    }
    env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|h| {
            PathBuf::from(h)
                .join(".config")
                .join("zensmu")
                .join(ACK_FILE_NAME)
        })
}

/// Returns `true` if the disclaimer acknowledgment file exists at `path`.
pub fn is_acknowledged_at(path: &Path) -> bool {
    path.is_file()
}

/// Returns `true` if the current user has already acknowledged the first-write disclaimer.
pub fn is_acknowledged() -> bool {
    default_ack_path().is_some_and(|p| is_acknowledged_at(&p))
}

/// Atomically persist the user's disclaimer acknowledgment at `path`.
pub fn record_acknowledgment_at(path: &Path) -> Result<()> {
    write_atomic(path, ACK_FILE_CONTENT)
}

/// Atomically persist the user's disclaimer acknowledgment at [`default_ack_path`].
pub fn record_acknowledgment() -> Result<()> {
    if let Some(path) = default_ack_path() {
        record_acknowledgment_at(&path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn acknowledgment_roundtrip_creates_marker_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("zensmu").join(ACK_FILE_NAME);

        assert!(!is_acknowledged_at(&path));
        record_acknowledgment_at(&path).unwrap();
        assert!(is_acknowledged_at(&path));
        assert_eq!(std::fs::read(&path).unwrap(), ACK_FILE_CONTENT);
    }
}
