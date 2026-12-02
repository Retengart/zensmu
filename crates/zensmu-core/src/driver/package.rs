use super::cmd::{command_output, ensure_command_available, make_temp_dir, require_root, run_cmd};
use super::dkms::{
    installed_build_id, installed_version_for_target, previous_for_replacement, read_dkms_arch,
    running_build_id, DkmsTarget, RYZEN_SMU_MODULE_SYSFS,
};
use super::status::inspect_driver_status;
use super::{
    append_secure_boot_hint_if_blocked, ensure_modules_load_step, DistroFamily, DriverActionOutput,
    DriverInstallOptions, DriverStatus, MODPROBE_RYZEN_SMU_CMD, RYZEN_SMU_CHECKSUMS_ASSET,
    RYZEN_SMU_GITHUB_REPO, ZENSMU_MANAGED_MARKER,
};
use crate::error::{Error, Result};
use std::fs;
use std::path::Path;
use std::process::Command;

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

    let mut notes = vec![format!("Downloaded {pkg_url}")];

    let result = (|| -> Result<()> {
        download_release_package(&pkg_url, &pkg_path)?;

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

        let arch = read_dkms_arch()?;
        let live_id = || {
            package_live_id(
                sysfs_path,
                Path::new(RYZEN_SMU_MODULE_SYSFS),
                running_build_id,
            )
        };
        // Package scripts may reload the module. Inspect again after download
        // and immediately before each package manager invocation.
        let install_package = |bin: &str, args: &[&str], envs: &[(&str, &str)]| {
            check_package_source_ownership(Path::new("/usr/src"), version)?;
            if let Some(live) = live_id()? {
                let current = inspect_driver_status(sysfs_path);
                let target = DkmsTarget {
                    kernel: &current.kernel_release,
                    arch: &arch,
                };
                verify_package_fallback(
                    current.dkms_status.as_deref(),
                    target,
                    Some(&live),
                    |version| {
                        installed_build_id(
                            version,
                            target,
                            current.module_path.as_deref().map(Path::new),
                        )
                    },
                )?;
            }
            command_output(
                Command::new(bin)
                    .args(args)
                    .arg(&pkg_path)
                    .envs(envs.iter().copied()),
            )
        };
        match before.distro_family {
            DistroFamily::Debian => {
                let hdr_pkg = format!("linux-headers-{}", before.kernel_release);
                let out = install_package(
                    "apt-get",
                    &["install", "-y", &hdr_pkg],
                    &[("DEBIAN_FRONTEND", "noninteractive")],
                )?;
                if !out.status.success() {
                    // Retry without exact kernel header package in case distro uses generic headers
                    let retry = install_package(
                        "apt-get",
                        &["install", "-y"],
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
                let out = install_package("dnf", &["install", "-y", &hdr_pkg], &[])?;
                if !out.status.success() {
                    let retry = install_package("dnf", &["install", "-y"], &[])?;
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
                    &["--non-interactive", "install", "--allow-unsigned-rpm"],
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
        let target = DkmsTarget {
            kernel: &installed.kernel_release,
            arch: &arch,
        };
        let disk_id = installed_build_id(
            version,
            target,
            installed.module_path.as_deref().map(Path::new),
        );
        activate_verified_package(
            version,
            target,
            installed.dkms_status.as_deref(),
            disk_id.as_deref(),
            live_id,
            || {
                super::configure_autoload_and_modprobe(
                    sysfs_path,
                    opts,
                    before,
                    "package installed",
                    "check Secure Boot / kernel headers / dkms status",
                )
            },
        )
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

fn check_package_source_ownership(usr_src: &Path, version: &str) -> Result<()> {
    let sources = usr_src.join(format!("ryzen_smu-{version}"));
    let marker = sources.join(ZENSMU_MANAGED_MARKER);
    if marker
        .try_exists()
        .map_err(|error| crate::safety::map_io_err(&marker, error))?
    {
        return Err(Error::InvalidInput(format!(
            "cannot install the official ryzen_smu/{version} package over ZenSMU-managed sources at {}",
            sources.display(),
        )));
    }
    Ok(())
}

fn package_live_id(
    interface: &Path,
    module: &Path,
    read_id: impl FnOnce() -> Option<String>,
) -> Result<Option<String>> {
    for path in [module, interface] {
        if path
            .try_exists()
            .map_err(|error| crate::safety::map_io_err(path, error))?
        {
            return read_id().map(Some).ok_or_else(|| {
                Error::InvalidInput(
                    "ryzen_smu is present but its running build ID could not be verified".into(),
                )
            });
        }
    }
    Ok(None)
}

fn activate_verified_package(
    version: &str,
    target: DkmsTarget<'_>,
    dkms_status: Option<&str>,
    disk_id: Option<&str>,
    mut live_id: impl FnMut() -> Result<Option<String>>,
    activate: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let kernel = target.kernel;
    let expected = disk_id
        .filter(|_| dkms_status.and_then(|s| installed_version_for_target(s, target)) == Some(version))
        .ok_or_else(|| Error::InvalidInput(format!(
            "release package did not install a verified ryzen_smu/{version} for {kernel}; inspect the DKMS package hook output"
        )))?;
    if live_id()?.is_some_and(|id| id != expected) {
        return Err(Error::InvalidInput(format!(
            "the running module does not match the installed ryzen_smu/{version} for {kernel}"
        )));
    }
    activate()?;
    if live_id()?.as_deref() != Some(expected) {
        return Err(Error::InvalidInput(format!(
            "could not verify that the installed ryzen_smu/{version} is running after modprobe for {kernel}"
        )));
    }
    Ok(())
}

pub(super) fn verify_package_fallback(
    status: Option<&str>,
    target: DkmsTarget<'_>,
    running_id: Option<&str>,
    installed_id: impl FnOnce(&str) -> Option<String>,
) -> Result<()> {
    let previous = previous_for_replacement(true, status, target)?;
    let disk_id = previous.and_then(installed_id);
    if disk_id.is_none() || running_id != disk_id.as_deref() {
        return Err(Error::InvalidInput(format!(
            "cannot safely install the driver package for {}: the running module does not match the retained DKMS build",
            target.kernel,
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

fn download_release_package(url: &str, path: &Path) -> Result<()> {
    let output = command_output(
        Command::new("curl")
            .args(["-fsSL", "-o"])
            .arg(path)
            .arg(url),
    )?;
    if !output.status.success() {
        return Err(Error::InvalidInput(format!(
            "failed to download {url}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

fn compute_sha256_via_tool(path: &Path) -> Result<String> {
    let input = fs::File::open(path).map_err(|e| crate::safety::map_io_err(path, e))?;
    let out = command_output(Command::new("sha256sum").stdin(input))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    const STATUS: &str =
        "ryzen_smu/0.2.9, kernel, i686: installed\nryzen_smu/0.3.0, kernel, x86_64: installed";
    const TARGET: DkmsTarget<'_> = DkmsTarget {
        kernel: "kernel",
        arch: "x86_64",
    };

    #[test]
    fn package_checksum_is_independent_of_filename_encoding() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let tmp = tempfile::tempdir_in(super::super::cmd::trusted_temp_parent().unwrap()).unwrap();
        for name in [
            b"archive\\copy".as_slice(),
            b"package\nname",
            b"non-utf8-\xff",
        ] {
            let path = tmp.path().join(OsStr::from_bytes(name));
            download_release_package("file:///dev/null", &path).unwrap();
            assert_eq!(
                compute_sha256_via_tool(&path).unwrap(),
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
            );
        }
    }

    #[test]
    fn official_package_rejects_its_version_when_the_source_tree_is_zensmu_managed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("ryzen_smu-0.3.0");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("dkms.conf"), "").unwrap();
        check_package_source_ownership(dir.path(), "0.3.0").unwrap();
        fs::write(target.join(ZENSMU_MANAGED_MARKER), "0.3.0").unwrap();
        assert!(check_package_source_ownership(dir.path(), "0.3.0").is_err());
        check_package_source_ownership(dir.path(), "0.3.1").unwrap();
    }

    #[test]
    fn unreadable_live_identity_is_distinct_from_an_absent_module() {
        let fixture = tempfile::tempdir().unwrap();
        let interface = fixture.path().join("driver-interface");
        let module = fixture.path().join("sys-module");
        assert!(
            package_live_id(&interface, &module, || panic!("module is absent"))
                .unwrap()
                .is_none()
        );
        for path in [&interface, &module] {
            fs::create_dir(path).unwrap();
            assert!(package_live_id(&interface, &module, || None).is_err());
            assert_eq!(
                package_live_id(&interface, &module, || Some("build".into()))
                    .unwrap()
                    .as_deref(),
                Some("build")
            );
            fs::remove_dir(path).unwrap();
        }
    }

    #[test]
    fn activation_requires_the_requested_disk_build_and_a_compatible_running_module() {
        for (version, disk) in [("0.3.1", Some("build")), ("0.3.0", None)] {
            let result = activate_verified_package(
                version,
                TARGET,
                Some(STATUS),
                disk,
                || panic!("verify the disk first"),
                || panic!("unverified disk build"),
            );
            assert!(result.is_err());
        }
        for observed in [
            Ok(Some("previous".to_string())),
            Err(Error::InvalidInput("unknown running build".into())),
        ] {
            let mut observed = Some(observed);
            assert!(activate_verified_package(
                "0.3.0",
                TARGET,
                Some(STATUS),
                Some("build"),
                || observed.take().unwrap(),
                || panic!("cannot replace an unverified running module"),
            )
            .is_err());
        }
    }

    #[test]
    fn absent_module_gets_an_activation_attempt_and_a_fresh_identity_check() {
        for after in [None, Some("wrong"), Some("build")] {
            let state = std::cell::Cell::new(None::<&str>);
            let result = activate_verified_package(
                "0.3.0",
                TARGET,
                Some(STATUS),
                Some("build"),
                || Ok(state.get().map(str::to_owned)),
                || {
                    state.set(after);
                    Ok(())
                },
            );
            assert_eq!(result.is_ok(), after == Some("build"));
        }
        let error = activate_verified_package(
            "0.3.0",
            TARGET,
            Some(STATUS),
            Some("build"),
            || Ok(None),
            || {
                Err(Error::DriverNotLoaded {
                    path: "fixture Secure Boot hint".into(),
                })
            },
        )
        .unwrap_err();
        assert!(
            matches!(error, Error::DriverNotLoaded {path} if path == "fixture Secure Boot hint")
        );
    }
}
