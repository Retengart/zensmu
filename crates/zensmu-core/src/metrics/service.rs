use super::DEFAULT_METRICS_LISTEN;
use crate::error::Result;
use crate::safety::persist::{inspect_user_service, set_user_service_enabled};
use serde::{Deserialize, Serialize};

/// User-level systemd unit name for the background Prometheus / OpenMetrics exporter.
pub const USER_EXPORTER_SERVICE_NAME: &str = "zensmu-exporter.service";

/// Read-only status of the unprivileged user-level `zensmu-exporter.service` unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExporterServiceStatus {
    pub service_name: String,
    pub installed: bool,
    pub enabled: bool,
    pub active: bool,
    pub state: String,
    pub endpoint: String,
}

/// Inspect the unprivileged user-level `zensmu-exporter.service` unit status.
pub fn read_exporter_service_status() -> ExporterServiceStatus {
    let info = inspect_user_service(USER_EXPORTER_SERVICE_NAME);
    ExporterServiceStatus {
        service_name: USER_EXPORTER_SERVICE_NAME.to_string(),
        installed: info.installed,
        enabled: info.enabled,
        active: info.active,
        state: info.state,
        endpoint: format!("http://{DEFAULT_METRICS_LISTEN}/metrics"),
    }
}

/// Enable (`enable --now`) or disable (`disable --now`) the unprivileged user-level
/// `zensmu-exporter.service` unit and return its refreshed status.
pub fn set_exporter_service_enabled(enable: bool) -> Result<ExporterServiceStatus> {
    set_user_service_enabled(USER_EXPORTER_SERVICE_NAME, enable)?;
    Ok(read_exporter_service_status())
}
