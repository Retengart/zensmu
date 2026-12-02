use super::cmd::{ensure_command_available, make_temp_dir, require_root, run_cmd};
use super::dkms::{
    installed_build_id, installed_version_for_kernel, previous_for_replacement, running_build_id,
    RYZEN_SMU_MODULE_SYSFS,
};
use super::status::inspect_driver_status;
use super::{
    append_secure_boot_hint_if_blocked, ensure_modules_load_step, DistroFamily, DriverActionOutput,
    DriverInstallOptions, DriverStatus, MODPROBE_RYZEN_SMU_CMD, RYZEN_SMU_CHECKSUMS_ASSET,
    RYZEN_SMU_GITHUB_REPO,
};
use crate::error::{Error, Result};
use std::fs;
use std::path::Path;

pub(super) fn install_via_release_package(
    sysfs_path: &Path,
    before: &DriverStatus,
    opts: &DriverInstallOptions,
) -> Result<DriverActionOutput> {
    let ext = before.distro_family.package_extension().ok_or_else(|| {
        Error::InvalidInput(format!(
            "distro '{}' does not use .deb or .rpm packages",
            before.distro_name
        ))
    })?;
    let api_url = match &opts.release_tag {
        Some(tag) => {
            format!("https://api.github.com/repos/{RYZEN_SMU_GITHUB_REPO}/releases/tags/{tag}")
        }
        None => format!("https://api.github.com/repos/{RYZEN_SMU_GITHUB_REPO}/releases/latest"),
    };

    let mut steps = vec![
        format!("Query GitHub Release metadata: {api_url}"),
        format!("Download matching ryzen-smu-dkms*{ext} and verify SHA256 against {RYZEN_SMU_CHECKSUMS_ASSET}"),
    ];
    match before.distro_family {
        DistroFamily::Debian => {
            steps.push(format!(
                "apt-get install -y linux-headers-{} <downloaded.deb>",
                before.kernel_release
            ));
        }
        DistroFamily::Fedora => {
            steps.push(format!(
                "dnf install -y kernel-devel-{} <downloaded.rpm>",
                before.kernel_release
            ));
        }
        DistroFamily::OpenSuse => {
            steps.push(
                "zypper --non-interactive install --allow-unsigned-rpm <downloaded.rpm>"
                    .to_string(),
            );
        }
        DistroFamily::Arch | DistroFamily::Other => {}
    }
    if opts.configure_autoload {
        steps.push(ensure_modules_load_step());
    }
    steps.push(MODPROBE_RYZEN_SMU_CMD.to_string());

    if opts.dry_run {
        let mut dry_notes = vec![
            "Dry-run only: no network download, package install, or module load executed."
                .to_string(),
        ];
        append_secure_boot_hint_if_blocked(before, &mut dry_notes);
        return Ok(DriverActionOutput {
            action: "install".to_string(),
            dry_run: true,
            method: "package".to_string(),
            changed: true,
            loaded: before.loaded,
            autoload_configured: before.autoload_configured,
            steps,
            notes: dry_notes,
            status: before.clone(),
        });
    }

    require_root("installing ryzen-smu-dkms package")?;
    ensure_command_available("curl", "install `curl` or use `--method source`")?;

    let meta_out = run_cmd(
        "curl",
        &[
            "-fsSL",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: zensmu",
            &api_url,
        ],
        &[],
    )?;
    if !meta_out.status.success() {
        return Err(Error::InvalidInput(format!(
            "failed to fetch GitHub release metadata from {api_url}: {}",
            String::from_utf8_lossy(&meta_out.stderr).trim()
        )));
    }
    let meta_json = String::from_utf8_lossy(&meta_out.stdout);
    let (pkg_url, sums_url) = select_release_assets(&meta_json, ext)?;
    let filename = pkg_url
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("ryzen-smu-dkms.pkg");
    let version = package_dkms_version(filename).ok_or_else(|| {
        Error::InvalidInput(format!(
            "cannot identify the DKMS release version from {filename}"
        ))
    })?;

    let workdir = make_temp_dir("zensmu-driver-pkg")?;
    let pkg_path = workdir.join(filename);
    let pkg_path_str = pkg_path.display().to_string();

    let mut notes = vec![format!("Downloaded {pkg_url}")];

    let result = (|| -> Result<()> {
        let dl_out = run_cmd("curl", &["-fsSL", "-o", &pkg_path_str, &pkg_url], &[])?;
        if !dl_out.status.success() {
            return Err(Error::InvalidInput(format!(
                "failed to download {pkg_url}: {}",
                String::from_utf8_lossy(&dl_out.stderr).trim()
            )));
        }

        let sums_out = run_cmd("curl", &["-fsSL", &sums_url], &[])?;
        if !sums_out.status.success() {
            return Err(Error::InvalidInput(format!(
                "failed to download checksums {sums_url}: {}",
                String::from_utf8_lossy(&sums_out.stderr).trim()
            )));
        }
        let sums_txt = String::from_utf8_lossy(&sums_out.stdout);
        let expected = parse_sha256_for_filename(&sums_txt, filename).ok_or_else(|| {
            Error::InvalidInput(format!(
                "checksum file {RYZEN_SMU_CHECKSUMS_ASSET} does not contain an entry for {filename}"
            ))
        })?;
        let actual = compute_sha256_via_tool(&pkg_path)?;
        if actual != expected {
            return Err(Error::InvalidInput(format!(
                "SHA256 mismatch for {filename}: expected {expected}, got {actual}"
            )));
        }
        notes.push(format!("Verified SHA256 ({expected})"));

        let mut had_live_module = before.loaded;
        // Package scripts may reload the module. Inspect again after download
        // and immediately before each package manager invocation.
        let mut install_package = |bin: &str, args: &[&str], envs: &[(&str, &str)]| {
            let current = inspect_driver_status(sysfs_path);
            if current.loaded || Path::new(RYZEN_SMU_MODULE_SYSFS).is_dir() {
                verify_package_fallback(
                    current.dkms_status.as_deref(),
                    &current.kernel_release,
                    running_build_id().as_deref(),
                    |version| {
                        installed_build_id(
                            version,
                            &current.kernel_release,
                            current.module_path.as_deref().map(Path::new),
                        )
                    },
                )?;
                had_live_module = true;
            }
            run_cmd(bin, args, envs)
        };
        match before.distro_family {
            DistroFamily::Debian => {
                let hdr_pkg = format!("linux-headers-{}", before.kernel_release);
                let out = install_package(
                    "apt-get",
                    &["install", "-y", &hdr_pkg, &pkg_path_str],
                    &[("DEBIAN_FRONTEND", "noninteractive")],
                )?;
                if !out.status.success() {
                    // Retry without exact kernel header package in case distro uses generic headers
                    let retry = install_package(
                        "apt-get",
                        &["install", "-y", &pkg_path_str],
                        &[("DEBIAN_FRONTEND", "noninteractive")],
                    )?;
                    if !retry.status.success() {
                        return Err(Error::InvalidInput(format!(
                            "apt-get install failed: {}",
                            String::from_utf8_lossy(&retry.stderr).trim()
                        )));
                    }
                    notes.push(format!(
                        "Note: {hdr_pkg} was unavailable; installed package directly — ensure matching kernel headers are installed if DKMS build was skipped"
                    ));
                }
            }
            DistroFamily::Fedora => {
                let hdr_pkg = format!("kernel-devel-{}", before.kernel_release);
                let out = install_package("dnf", &["install", "-y", &hdr_pkg, &pkg_path_str], &[])?;
                if !out.status.success() {
                    let retry = install_package("dnf", &["install", "-y", &pkg_path_str], &[])?;
                    if !retry.status.success() {
                        return Err(Error::InvalidInput(format!(
                            "dnf install failed: {}",
                            String::from_utf8_lossy(&retry.stderr).trim()
                        )));
                    }
                }
            }
            DistroFamily::OpenSuse => {
                let out = install_package(
                    "zypper",
                    &[
                        "--non-interactive",
                        "install",
                        "--allow-unsigned-rpm",
                        &pkg_path_str,
                    ],
                    &[],
                )?;
                if !out.status.success() {
                    return Err(Error::InvalidInput(format!(
                        "zypper install failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    )));
                }
            }
            DistroFamily::Arch | DistroFamily::Other => {}
        }

        // A package manager can report a completed transaction despite a failed
        // package hook. Verify the resolved driver before reporting success.
        let installed = inspect_driver_status(sysfs_path);
        let disk_id = installed_build_id(
            version,
            &installed.kernel_release,
            installed.module_path.as_deref().map(Path::new),
        );
        if installed
            .dkms_status
            .as_deref()
            .and_then(|status| installed_version_for_kernel(status, &installed.kernel_release))
            != Some(version)
            || disk_id.is_none()
            || (had_live_module && running_build_id() != disk_id)
        {
            return Err(Error::InvalidInput(format!(
                "release package did not install a verified ryzen_smu/{version} for {}; inspect the DKMS package hook output",
                installed.kernel_release
            )));
        }

        super::configure_autoload_and_modprobe(
            sysfs_path,
            opts,
            before,
            "package installed",
            "check Secure Boot / kernel headers / dkms status",
        )?;
        Ok(())
    })();

    let _ = fs::remove_dir_all(&workdir);
    result?;

    let after = inspect_driver_status(sysfs_path);
    append_secure_boot_hint_if_blocked(&after, &mut notes);
    Ok(DriverActionOutput {
        action: "install".to_string(),
        dry_run: false,
        method: "package".to_string(),
        changed: true,
        loaded: after.loaded,
        autoload_configured: after.autoload_configured,
        steps,
        notes,
        status: after,
    })
}

pub(super) fn verify_package_fallback(
    status: Option<&str>,
    kernel: &str,
    running_id: Option<&str>,
    installed_id: impl FnOnce(&str) -> Option<String>,
) -> Result<()> {
    let previous = previous_for_replacement(true, status, kernel)?;
    let disk_id = previous.and_then(installed_id);
    if disk_id.is_none() || running_id != disk_id.as_deref() {
        return Err(Error::InvalidInput(format!(
            "cannot safely install the driver package for {kernel}: the running module does not match the retained DKMS build"
        )));
    }
    Ok(())
}

pub(super) fn package_dkms_version(filename: &str) -> Option<&str> {
    let version = if let Some(deb) = filename.strip_prefix("ryzen-smu-dkms_") {
        deb.strip_suffix("_all.deb")?
    } else {
        let rpm = filename
            .strip_prefix("ryzen-smu-dkms-")?
            .strip_suffix(".noarch.rpm")?;
        rpm.rsplit_once('-')?.0
    };
    (!version.is_empty()).then_some(version)
}

/// Extract the package and required SHA-256 manifest URLs from GitHub Release JSON.
pub fn select_release_assets(release_json: &str, ext: &str) -> Result<(String, String)> {
    let parsed: serde_json::Value = serde_json::from_str(release_json)
        .map_err(|e| Error::Serde(format!("invalid GitHub release JSON: {e}")))?;

    let assets = parsed
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            Error::InvalidInput("GitHub release metadata does not contain an `assets` array".into())
        })?;

    let mut pkg_url: Option<String> = None;
    let mut sums_url: Option<String> = None;

    for asset in assets {
        let Some(name) = asset.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(url) = asset.get("browser_download_url").and_then(|v| v.as_str()) else {
            continue;
        };
        if name.starts_with("ryzen-smu-dkms") && name.ends_with(ext) {
            pkg_url = Some(url.to_string());
        } else if name == RYZEN_SMU_CHECKSUMS_ASSET {
            sums_url = Some(url.to_string());
        }
    }

    let pkg_url = pkg_url.ok_or_else(|| {
        Error::InvalidInput(format!(
            "no `ryzen-smu-dkms*{ext}` asset found in GitHub Release (use `--method source` to build from upstream DKMS)"
        ))
    })?;

    let sums_url = sums_url.ok_or_else(|| {
        Error::InvalidInput(format!(
            "GitHub release is missing {RYZEN_SMU_CHECKSUMS_ASSET}; the package cannot be verified"
        ))
    })?;
    Ok((pkg_url, sums_url))
}

/// Parse a standard `sha256sum` output text and return the lowercase hex digest for `filename`.
pub fn parse_sha256_for_filename(sums_txt: &str, filename: &str) -> Option<String> {
    for line in sums_txt.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        if name == filename && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn compute_sha256_via_tool(path: &Path) -> Result<String> {
    let out = run_cmd("sha256sum", &[&path.display().to_string()], &[])?;
    if !out.status.success() {
        return Err(Error::InvalidInput(format!(
            "sha256sum failed on {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .split_whitespace()
        .next()
        .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
        .map(|h| h.to_ascii_lowercase())
        .ok_or_else(|| Error::InvalidInput("unexpected sha256sum output".to_string()))
}
