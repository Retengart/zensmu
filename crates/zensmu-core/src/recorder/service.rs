use super::paths::default_daemon_recording_path;
use crate::error::Result;
use crate::safety::persist::{inspect_user_service, set_user_service_enabled};
use serde::{Deserialize, Serialize};

/// User-level systemd unit name for background telemetry recording.
pub const USER_RECORD_SERVICE_NAME: &str = "zensmu-record.service";

/// Read-only status of the unprivileged user-level `zensmu-record.service` unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordServiceStatus {
    pub service_name: String,
    pub installed: bool,
    pub enabled: bool,
    pub active: bool,
    pub state: String,
    pub default_output_path: String,
}

/// Inspect the unprivileged user-level `zensmu-record.service` unit status.
pub fn read_record_service_status() -> RecordServiceStatus {
    let info = inspect_user_service(USER_RECORD_SERVICE_NAME);
    RecordServiceStatus {
        service_name: USER_RECORD_SERVICE_NAME.to_string(),
        installed: info.installed,
        enabled: info.enabled,
        active: info.active,
        state: info.state,
        default_output_path: default_daemon_recording_path().display().to_string(),
    }
}

/// Enable (`enable --now`) or disable (`disable --now`) the unprivileged user-level
/// `zensmu-record.service` unit and return its refreshed status.
pub fn set_record_service_enabled(enable: bool) -> Result<RecordServiceStatus> {
    set_user_service_enabled(USER_RECORD_SERVICE_NAME, enable)?;
    Ok(read_record_service_status())
}
