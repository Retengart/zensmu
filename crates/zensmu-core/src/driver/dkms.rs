use super::cmd::{
    command_exists, command_output, ensure_command_available, make_temp_dir, require_root, run_cmd,
    trusted_temp_parent,
};
use super::lifecycle::load_driver;
use super::status::inspect_driver_status;
use super::{
    append_secure_boot_hint_if_blocked, ensure_modules_load_step, pinned_driver_release,
    DistroFamily, DriverActionOutput, DriverInstallMethod, DriverInstallOptions, DriverStatus,
    BUNDLED_DKMS_SRC_DIR, MODPROBE_RYZEN_SMU_CMD, RYZEN_SMU_UPSTREAM_GIT, RYZEN_SMU_UPSTREAM_REPO,
    ZENSMU_MANAGED_MARKER, ZENSMU_MODULES_LOAD_MARKER,
};
use crate::error::{Error, Result};
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

/// Render the canonical `dkms.conf` for `ryzen_smu` at a given DKMS version.
///
/// Delegates to `ryzen_smu`'s own `Makefile` (`TARGET=${kernelver}`) so
/// Clang/LLVM-built kernels (e.g. CachyOS/Bazzite) auto-detect `LLVM=1`.
pub fn render_dkms_conf(version: &str) -> String {
    format!(
        "PACKAGE_NAME=\"ryzen_smu\"\n\
         PACKAGE_VERSION=\"{version}\"\n\
         MAKE[0]=\"make TARGET=${{kernelver}}\"\n\
         CLEAN=\"make clean\"\n\
         BUILT_MODULE_NAME[0]=\"ryzen_smu\"\n\
         DEST_MODULE_LOCATION[0]=\"/kernel/drivers/ryzen_smu\"\n\
         AUTOINSTALL=\"yes\"\n"
    )
}

/// Check whether kernel build headers exist for `kernel_release`.
pub fn kernel_headers_exist(kernel_release: &str) -> bool {
    let build_dir = Path::new("/lib/modules").join(kernel_release).join("build");
    build_dir.join("Makefile").is_file() || build_dir.is_dir()
}

/// Read Arch/CachyOS kernel `pkgbase` (e.g. `linux`, `linux-zen`, `linux-cachyos-bore`)
/// so the matching `<pkgbase>-headers` package can be installed accurately.
pub fn read_arch_kernel_pkgbase(kernel_release: &str) -> Option<String> {
    let path = Path::new("/usr/lib/modules")
        .join(kernel_release)
        .join("pkgbase");
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Build the distro package-manager command needed to install DKMS build prerequisites
/// (`dkms`, `make`, `gcc`, kernel headers, and optionally `git` when cloning upstream).
pub fn dkms_prereq_command(
    family: DistroFamily,
    kernel_release: &str,
    arch_pkgbase: Option<&str>,
    need_git: bool,
) -> Option<(&'static str, Vec<String>)> {
    match family {
        DistroFamily::Debian => {
            let mut args = vec![
                "install".to_string(),
                "-y".to_string(),
                "dkms".to_string(),
                "build-essential".to_string(),
                format!("linux-headers-{kernel_release}"),
            ];
            if need_git {
                args.push("git".to_string());
            }
            Some(("apt-get", args))
        }
        DistroFamily::Fedora => {
            let mut args = vec![
                "install".to_string(),
                "-y".to_string(),
                "dkms".to_string(),
                "gcc".to_string(),
                "make".to_string(),
                format!("kernel-devel-{kernel_release}"),
            ];
            if need_git {
                args.push("git".to_string());
            }
            Some(("dnf", args))
        }
        DistroFamily::OpenSuse => {
            let mut args = vec![
                "--non-interactive".to_string(),
                "install".to_string(),
                "dkms".to_string(),
                "gcc".to_string(),
                "make".to_string(),
                "kernel-default-devel".to_string(),
            ];
            if need_git {
                args.push("git".to_string());
            }
            Some(("zypper", args))
        }
        DistroFamily::Arch => {
            let headers = format!("{}-headers", arch_pkgbase.unwrap_or("linux"));
            let mut args = vec![
                "-S".to_string(),
                "--needed".to_string(),
                "--noconfirm".to_string(),
                "dkms".to_string(),
                "base-devel".to_string(),
                headers,
            ];
            if need_git {
                args.push("git".to_string());
            }
            Some(("pacman", args))
        }
        DistroFamily::Other => None,
    }
}

/// Find `zensmu`-managed `/usr/src/ryzen_smu-<ver>` directories containing `.zensmu-managed`.
pub fn find_managed_dkms_versions(usr_src: &Path) -> Vec<(String, PathBuf)> {
    find_ryzen_smu_dkms_versions(usr_src, true)
}

/// Find all `/usr/src/ryzen_smu-<ver>` directories regardless of manager.
pub fn find_all_ryzen_smu_dkms_versions(usr_src: &Path) -> Vec<(String, PathBuf)> {
    find_ryzen_smu_dkms_versions(usr_src, false)
}

fn find_ryzen_smu_dkms_versions(usr_src: &Path, managed_only: bool) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(usr_src) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(ver) = name.strip_prefix("ryzen_smu-") else {
            continue;
        };
        if ver.is_empty() {
            continue;
        }
        if managed_only && !path.join(ZENSMU_MANAGED_MARKER).is_file() {
            continue;
        }
        found.push((ver.to_string(), path));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

pub(super) fn is_zensmu_managed_modules_load(path: &Path) -> bool {
    fs::read_to_string(path)
        .map(|s| {
            s.contains(ZENSMU_MODULES_LOAD_MARKER)
                || s.contains("# Autoload AMD Ryzen SMU driver for zensmu")
        })
        .unwrap_or(false)
}

fn ensure_dkms_prerequisites(
    before: &DriverStatus,
    need_git: bool,
    notes: &mut Vec<String>,
) -> Result<()> {
    let missing_tools = !command_exists("dkms")
        || !command_exists("make")
        || !command_exists("gcc")
        || (need_git && !command_exists("git"));
    let missing_headers = !before.kernel_headers_installed;

    if !missing_tools && !missing_headers {
        return Ok(());
    }

    let arch_pkgbase = if before.distro_family == DistroFamily::Arch {
        read_arch_kernel_pkgbase(&before.kernel_release)
    } else {
        None
    };

    let Some((bin, args)) = dkms_prereq_command(
        before.distro_family,
        &before.kernel_release,
        arch_pkgbase.as_deref(),
        need_git,
    ) else {
        return Ok(());
    };

    if !command_exists(bin) {
        return Ok(());
    }

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let envs: &[(&str, &str)] = if bin == "apt-get" {
        &[("DEBIAN_FRONTEND", "noninteractive")]
    } else {
        &[]
    };

    let out = run_cmd(bin, &arg_refs, envs)?;
    if out.status.success() {
        notes.push(format!(
            "Installed DKMS build prerequisites via `{bin} {}`",
            args.join(" ")
        ));
        return Ok(());
    }

    // Fallback when an exact kernel-version headers package isn't in the repo (e.g. rolling / generic meta)
    match before.distro_family {
        DistroFamily::Debian => {
            let mut fallback = vec![
                "install",
                "-y",
                "dkms",
                "build-essential",
                "linux-headers-generic",
            ];
            if need_git {
                fallback.push("git");
            }
            let retry = run_cmd("apt-get", &fallback, envs)?;
            if !retry.status.success() {
                let mut fallback_amd64 = vec![
                    "install",
                    "-y",
                    "dkms",
                    "build-essential",
                    "linux-headers-amd64",
                ];
                if need_git {
                    fallback_amd64.push("git");
                }
                let _ = run_cmd("apt-get", &fallback_amd64, envs);
            }
        }
        DistroFamily::Fedora => {
            let mut fallback = vec!["install", "-y", "dkms", "gcc", "make", "kernel-devel"];
            if need_git {
                fallback.push("git");
            }
            let _ = run_cmd("dnf", &fallback, &[]);
        }
        _ => {}
    }

    Ok(())
}

/// Check whether any externally managed (non-`zensmu`) `/usr/src/ryzen_smu-*`
/// DKMS source directory exists under `usr_src`.
pub fn has_external_dkms_tree(usr_src: &Path) -> bool {
    find_all_ryzen_smu_dkms_versions(usr_src)
        .into_iter()
        .any(|(_, dir)| !dir.join(ZENSMU_MANAGED_MARKER).is_file())
}

/// Return `true` when `modinfo -n ryzen_smu` points to a kernel-shipped module
/// rather than a DKMS or `extra/` out-of-tree build.
pub fn is_native_kernel_module(module_path: Option<&str>) -> bool {
    match module_path {
        Some(path) if !path.is_empty() => !path.contains("/dkms/") && !path.contains("/extra/"),
        _ => false,
    }
}

/// Top-level files copied when staging a `ryzen_smu` DKMS source tree.
/// Matches all `*.c` / `*.h` sources plus `Makefile`, `LICENSE`, and `VERSION`
/// so new upstream headers (e.g. `ryzen_smu_ioctl.h`) never need code edits.
fn is_dkms_source_file(name: &str) -> bool {
    name.ends_with(".c")
        || name.ends_with(".h")
        || matches!(name, "Makefile" | "LICENSE" | "VERSION")
}

fn parse_makefile_version(src_dir: &Path) -> Option<String> {
    let contents = fs::read_to_string(src_dir.join("Makefile")).ok()?;
    for line in contents.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("VERSION") {
            if let Some(val) = rest.trim_start().strip_prefix(":=") {
                let ver = val.trim();
                if !ver.is_empty() {
                    return Some(ver.to_string());
                }
            }
        }
    }
    None
}

fn rebuild_version(version: &str) -> String {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{version}.rebuild.{stamp}.{}", std::process::id())
}

fn same_source_files(staged: &Path, existing: &Path) -> io::Result<bool> {
    let mut matched = 0;
    for entry in fs::read_dir(existing)? {
        let entry = entry?;
        let source = staged.join(entry.file_name());
        if !entry.file_type()?.is_file()
            || !source.is_file()
            || fs::read(source)? != fs::read(entry.path())?
        {
            return Ok(false);
        }
        matched += 1;
    }
    Ok(fs::read_dir(staged)?.collect::<io::Result<Vec<_>>>()?.len() == matched)
}

pub(super) fn active_bundle_matches(
    usr_src: &Path,
    bundle: &Path,
    base: &str,
    installed: &str,
) -> io::Result<bool> {
    let numeric = |value: &str| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
    if installed != base
        && !installed
            .strip_prefix(base)
            .and_then(|suffix| suffix.strip_prefix(".rebuild."))
            .and_then(|suffix| suffix.split_once('.'))
            .is_some_and(|(stamp, pid)| numeric(stamp) && numeric(pid))
    {
        return Ok(false);
    }
    if !valid_path_component(installed) {
        return Ok(false);
    }
    let existing = usr_src.join(format!("ryzen_smu-{installed}"));
    let has_file = |path: &Path| path.symlink_metadata().is_ok_and(|entry| entry.is_file());
    let marker = existing.join(ZENSMU_MANAGED_MARKER);
    let config = existing.join("dkms.conf");
    if !existing
        .symlink_metadata()
        .is_ok_and(|entry| entry.is_dir())
        || !has_file(&marker)
        || !has_file(&config)
        || fs::read(&marker)? != format!("{installed}\n").as_bytes()
        || fs::read(&config)? != render_dkms_conf(installed).as_bytes()
    {
        return Ok(false);
    }
    let mut matched = 2;
    for entry in fs::read_dir(bundle)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name.to_str().is_some_and(is_dkms_source_file) || !entry.file_type()?.is_file() {
            continue;
        }
        let path = existing.join(name);
        if !has_file(&path) || fs::read(path)? != fs::read(entry.path())? {
            return Ok(false);
        }
        matched += 1;
    }
    Ok(fs::read_dir(existing)?
        .collect::<io::Result<Vec<_>>>()?
        .len()
        == matched)
}

fn publish_sources(staged: &Path, destination: &Path) -> io::Result<()> {
    let from = CString::new(staged.as_os_str().as_bytes())?;
    let to = CString::new(destination.as_os_str().as_bytes())?;
    // SAFETY: both paths are NUL-terminated and valid for the duration of the call.
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Reuse identical managed sources or publish a complete tree at a new path.
/// An occupied directory is never exchanged or taken into our temporary directory.
pub(super) fn stage_dkms_tree_in(
    usr_src: &Path,
    src_dir: &Path,
    version: &str,
) -> Result<(String, PathBuf)> {
    if !valid_path_component(version) {
        return Err(Error::InvalidInput(format!(
            "invalid DKMS source version {version:?}"
        )));
    }
    let io_error = |path: &Path, source| Error::Io {
        path: path.display().to_string(),
        source,
    };
    let staged = tempfile::Builder::new()
        .prefix(".zensmu-dkms-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(usr_src)
        .map_err(|source| io_error(usr_src, source))?;

    for entry in fs::read_dir(src_dir).map_err(|source| io_error(src_dir, source))? {
        let entry = entry.map_err(|source| io_error(src_dir, source))?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if is_dkms_source_file(name)
            && entry
                .file_type()
                .map_err(|source| io_error(&path, source))?
                .is_file()
        {
            fs::copy(&path, staged.path().join(name)).map_err(|source| io_error(&path, source))?;
        }
    }
    for required in ["drv.c", "smu.c", "smu.h", "Makefile", "LICENSE"] {
        if !staged.path().join(required).is_file() {
            return Err(Error::InvalidInput(format!(
                "missing DKMS source {}",
                src_dir.join(required).display()
            )));
        }
    }
    fs::set_permissions(staged.path(), fs::Permissions::from_mode(0o755))
        .map_err(|source| io_error(staged.path(), source))?;
    let mut candidate = version.to_owned();
    loop {
        let config = staged.path().join("dkms.conf");
        fs::write(&config, render_dkms_conf(&candidate)).map_err(|e| io_error(&config, e))?;
        let marker = staged.path().join(ZENSMU_MANAGED_MARKER);
        fs::write(&marker, format!("{candidate}\n")).map_err(|e| io_error(&marker, e))?;
        let destination = usr_src.join(format!("ryzen_smu-{candidate}"));
        match publish_sources(staged.path(), &destination) {
            Ok(()) => {
                let _ = staged.keep();
                return Ok((candidate, destination));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && candidate == version => {
                if !destination.symlink_metadata().is_ok_and(|s| s.is_dir())
                    || !destination
                        .join(ZENSMU_MANAGED_MARKER)
                        .symlink_metadata()
                        .is_ok_and(|s| s.is_file())
                {
                    return Err(Error::InvalidInput(format!(
                        "DKMS sources at {} are managed outside zensmu",
                        destination.display()
                    )));
                }
                if same_source_files(staged.path(), &destination)
                    .map_err(|e| io_error(&destination, e))?
                {
                    return Ok((candidate, destination));
                }
                candidate = rebuild_version(version);
            }
            Err(e) => return Err(io_error(&destination, e)),
        }
    }
}

fn stage_dkms_tree(src_dir: &Path, version: &str) -> Result<(String, PathBuf)> {
    stage_dkms_tree_in(Path::new("/usr/src"), src_dir, version)
}

#[derive(Clone, Copy)]
pub(super) struct DkmsTarget<'a> {
    pub kernel: &'a str,
    pub arch: &'a str,
}

pub(super) fn read_dkms_arch() -> Result<String> {
    let output = run_cmd("uname", &["-m"], &[])?;
    let arch = std::str::from_utf8(&output.stdout)
        .ok()
        .map(str::trim)
        .filter(|arch| valid_path_component(arch));
    if let (true, Some(arch)) = (output.status.success(), arch) {
        Ok(arch.to_owned())
    } else {
        Err(Error::InvalidInput(
            "could not determine the DKMS architecture".into(),
        ))
    }
}

fn installed_entry(line: &str) -> Option<(&str, DkmsTarget<'_>)> {
    let (entry, state) = line.split_once(':')?;
    if state.split_whitespace().next() != Some("installed") {
        return None;
    }
    let mut fields = entry.split(',').map(str::trim);
    let first = fields.next()?;
    let (version, kernel) = if let Some(version) = first.strip_prefix("ryzen_smu/") {
        // DKMS 3.x: "ryzen_smu/<ver>, <kernel>, <arch>: installed"
        (version, fields.next()?)
    } else if first == "ryzen_smu" {
        // DKMS 2.8: "ryzen_smu, <ver>, <kernel>, <arch>: installed"
        (fields.next()?, fields.next()?)
    } else {
        return None;
    };
    let arch = fields.next()?;
    if version.is_empty() || kernel.is_empty() || arch.is_empty() {
        return None;
    }
    Some((version, DkmsTarget { kernel, arch }))
}

pub(super) fn installed_version_for_target<'a>(
    status: &'a str,
    target: DkmsTarget<'_>,
) -> Option<&'a str> {
    one_installed_version(status, target).ok().flatten()
}

fn one_installed_version<'a>(status: &'a str, target: DkmsTarget<'_>) -> Result<Option<&'a str>> {
    let mut versions = status
        .lines()
        .filter_map(installed_entry)
        .filter_map(|(version, entry)| {
            (entry.kernel == target.kernel && entry.arch == target.arch).then_some(version)
        });
    let first = versions.next();
    if versions.any(|version| Some(version) != first) {
        return Err(Error::InvalidInput(format!(
            "DKMS reported multiple installed ryzen_smu versions for {} ({})",
            target.kernel, target.arch,
        )));
    }
    Ok(first)
}

pub(super) fn previous_for_replacement<'a>(
    module_present: bool,
    status: Option<&'a str>,
    target: DkmsTarget<'_>,
) -> Result<Option<&'a str>> {
    let previous = status
        .map(|status| one_installed_version(status, target))
        .transpose()?
        .flatten();
    if module_present && previous.is_none() {
        return Err(Error::InvalidInput(format!(
            "cannot safely replace the existing ryzen_smu module for {} ({}): no unambiguous installed DKMS version available for rollback",
            target.kernel, target.arch,
        )));
    }
    Ok(previous)
}

pub(super) const RYZEN_SMU_MODULE_SYSFS: &str = "/sys/module/ryzen_smu";

fn valid_path_component(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

fn loaded_build_id(note: &[u8]) -> Option<String> {
    let word = |start| {
        Some(u32::from_ne_bytes(
            note.get(start..start + 4)?.try_into().ok()?,
        ))
    };
    if word(0)? != 4 || word(8)? != 3 || note.get(12..16)? != b"GNU\0" {
        return None;
    }
    let size = usize::try_from(word(4)?).ok()?;
    let bytes = note.get(16..16_usize.checked_add(size)?)?;
    (!bytes.is_empty()).then(|| bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn module_build_id(path: &Path) -> Option<String> {
    let decompressor = match path.extension()?.to_str()? {
        "ko" => None,
        "gz" => Some("gzip"),
        "xz" => Some("xz"),
        "zst" => Some("zstd"),
        _ => return None,
    };
    let temp;
    let raw_file = if let Some(program) = decompressor {
        let output = command_output(Command::new(program).args(["-dc", "--"]).arg(path)).ok()?;
        if !output.status.success() {
            return None;
        }
        temp = tempfile::NamedTempFile::new_in(trusted_temp_parent().ok()?).ok()?;
        fs::write(temp.path(), output.stdout).ok()?;
        temp.path()
    } else {
        path
    };
    let notes = command_output(
        Command::new("readelf")
            .arg("--notes")
            .arg(raw_file)
            .env("LC_ALL", "C"),
    )
    .ok()?;
    if !notes.status.success() {
        return None;
    }
    let notes = std::str::from_utf8(&notes.stdout).ok()?;
    let id = notes
        .lines()
        .find_map(|line| line.trim().strip_prefix("Build ID: "))?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.to_ascii_lowercase())
}

fn retained_build_id(version: &str, target: DkmsTarget<'_>) -> Option<String> {
    if ![version, target.kernel, target.arch]
        .into_iter()
        .all(valid_path_component)
    {
        return None;
    }
    let artifacts = super::dkms_tree::effective_dkms_tree()
        .ok()?
        .join("ryzen_smu")
        .join(version)
        .join(target.kernel)
        .join(target.arch)
        .join("module");
    let artifact = [
        "ryzen_smu.ko",
        "ryzen_smu.ko.zst",
        "ryzen_smu.ko.xz",
        "ryzen_smu.ko.gz",
    ]
    .into_iter()
    .map(|name| artifacts.join(name))
    .find(|path| path.is_file())?;
    module_build_id(&artifact)
}

pub(super) fn installed_build_id(
    version: &str,
    target: DkmsTarget<'_>,
    module_path: Option<&Path>,
) -> Option<String> {
    let disk = module_build_id(module_path?)?;
    (retained_build_id(version, target)? == disk).then_some(disk)
}

pub(super) fn running_build_id() -> Option<String> {
    let note = Path::new(RYZEN_SMU_MODULE_SYSFS).join("notes/.note.gnu.build-id");
    loaded_build_id(&fs::read(note).ok()?)
}

pub(super) fn owns_running_dkms_module(
    status: Option<&str>,
    target: DkmsTarget<'_>,
    targets: &[(String, PathBuf)],
    running_id: Option<&str>,
    installed_id: impl FnOnce(&str) -> Option<String>,
) -> bool {
    let Some(running_id) = running_id else {
        return false;
    };
    status
        .and_then(|status| installed_version_for_target(status, target))
        .filter(|version| targets.iter().any(|(target, _)| target == version))
        .and_then(installed_id)
        .as_deref()
        == Some(running_id)
}

fn checked_command<F>(run: &mut F, command: &str, args: &[&str]) -> Result<()>
where
    F: FnMut(&str, &[&str]) -> Result<Output>,
{
    let output = run(command, args)?;
    if output.status.success() {
        return Ok(());
    }
    Err(Error::InvalidInput(format!(
        "{command} {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim(),
    )))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BuildProbe<'a> {
    Retained(&'a str),
    Resolved,
    Running,
}

pub(super) struct PreviousDkmsBuild<'a> {
    pub version: &'a str,
    pub id: String,
    pub was_loaded: bool,
    pub had_interface: bool,
}

fn registered_version<F>(run: &mut F, target: DkmsTarget<'_>) -> Result<Option<String>>
where
    F: FnMut(&str, &[&str]) -> Result<Output>,
{
    let status = run(
        "dkms",
        &[
            "status",
            "-m",
            "ryzen_smu",
            "-k",
            target.kernel,
            "-a",
            target.arch,
        ],
    )?;
    if !status.status.success() {
        return Err(Error::InvalidInput(format!(
            "could not read DKMS status for {} ({}): {}",
            target.kernel,
            target.arch,
            String::from_utf8_lossy(&status.stderr).trim(),
        )));
    }
    Ok(one_installed_version(&String::from_utf8_lossy(&status.stdout), target)?.map(str::to_owned))
}

fn install_dkms_build<F>(run: &mut F, version: &str, target: DkmsTarget<'_>) -> Result<()>
where
    F: FnMut(&str, &[&str]) -> Result<Output>,
{
    checked_command(
        run,
        "dkms",
        &[
            "install",
            "-m",
            "ryzen_smu",
            "-v",
            version,
            "-k",
            target.kernel,
            "-a",
            target.arch,
            "--force",
        ],
    )
}

/// Capture the candidate's ID before promotion. DKMS install hooks can load it
/// before the command succeeds or depmod rolls back its copy on disk.
pub(super) fn replace_dkms_version<F, G, P>(
    candidate: &str,
    previous: Option<&PreviousDkmsBuild<'_>>,
    target: DkmsTarget<'_>,
    mut run: F,
    mut probe: P,
    mut activate: G,
) -> Result<()>
where
    F: FnMut(&str, &[&str]) -> Result<Output>,
    G: FnMut() -> Result<()>,
    P: FnMut(BuildProbe<'_>) -> Result<Option<String>>,
{
    checked_command(
        &mut run,
        "dkms",
        &[
            "build",
            "-m",
            "ryzen_smu",
            "-v",
            candidate,
            "-k",
            target.kernel,
            "-a",
            target.arch,
        ],
    )?;
    let candidate_id = probe(BuildProbe::Retained(candidate))?.ok_or_else(|| {
        Error::InvalidInput(format!(
            "could not verify the retained DKMS build ryzen_smu/{candidate}"
        ))
    })?;
    let previous_version = previous.map(|build| build.version);
    let previous_disk = previous.map(|build| build.id.as_str());
    let previous_live = previous
        .filter(|build| build.was_loaded)
        .map(|build| build.id.as_str());
    if registered_version(&mut run, target)?.as_deref() != previous_version
        || probe(BuildProbe::Resolved)?.as_deref() != previous_disk
        || probe(BuildProbe::Running)?.as_deref() != previous_live
    {
        return Err(Error::InvalidInput(
            "the installed or running driver changed before DKMS promotion".into(),
        ));
    }

    let result = (|| {
        install_dkms_build(&mut run, candidate, target)?;
        if registered_version(&mut run, target)?.as_deref() != Some(candidate)
            || probe(BuildProbe::Resolved)?.as_deref() != Some(candidate_id.as_str())
        {
            return Err(Error::InvalidInput(format!(
                "could not verify installed ryzen_smu/{candidate} before activation"
            )));
        }
        if let Some(id) = probe(BuildProbe::Running)? {
            if id != candidate_id {
                if previous_live != Some(id.as_str()) {
                    return Err(Error::InvalidInput(
                        "the running module changed while installing the DKMS candidate".into(),
                    ));
                }
                checked_command(&mut run, "modprobe", &["-r", "ryzen_smu"])?;
            }
        }
        activate()?;
        if probe(BuildProbe::Running)?.as_deref() != Some(candidate_id.as_str())
            || probe(BuildProbe::Resolved)?.as_deref() != Some(candidate_id.as_str())
        {
            return Err(Error::InvalidInput(format!(
                "the loaded module does not match expected ryzen_smu/{candidate}"
            )));
        }
        Ok(())
    })();
    let Err(error) = result else {
        return Ok(());
    };

    // Verify the live state even if the package hook loaded a module before our
    // activation code was reached. Unknown or foreign builds are left alone.
    let unload = match probe(BuildProbe::Running) {
        Ok(Some(id)) if id == candidate_id && previous_live != Some(id.as_str()) => {
            checked_command(&mut run, "modprobe", &["-r", "ryzen_smu"])
        }
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    };
    if let Some(previous) = previous {
        let disk_matches = |run: &mut F, probe: &mut P| {
            registered_version(run, target)
                .is_ok_and(|version| version.as_deref() == Some(previous.version))
                && probe(BuildProbe::Resolved)
                    .is_ok_and(|disk| disk.as_deref() == Some(previous.id.as_str()))
        };
        if !disk_matches(&mut run, &mut probe) {
            let restore = install_dkms_build(&mut run, previous.version, target);
            if !disk_matches(&mut run, &mut probe) {
                let detail = restore
                    .err()
                    .map_or_else(String::new, |error| format!(": {error}"));
                return Err(Error::InvalidInput(format!(
                    "{error}; could not verify restoration of ryzen_smu/{} on disk{detail}",
                    previous.version,
                )));
            }
        }
    }
    let live_matches = (|| -> Result<bool> {
        let running = probe(BuildProbe::Running)?;
        let Some(expected) = previous_live else {
            return Ok(running.is_none());
        };
        if let Some(id) = running.as_deref() {
            if id != expected {
                return Ok(false);
            }
            if !previous.is_some_and(|build| build.had_interface) {
                return Ok(true);
            }
        }
        // A DKMS hook can reload the old binary without a successful probe.
        // load_driver also checks the interface when the module is already loaded.
        activate()?;
        Ok(probe(BuildProbe::Running)?.as_deref() == Some(expected))
    })();
    if let Some(previous) = previous {
        if !probe(BuildProbe::Resolved).is_ok_and(|id| id.as_deref() == Some(previous.id.as_str()))
        {
            return Err(Error::InvalidInput(format!(
                "{error}; could not verify ryzen_smu/{} on disk after live recovery",
                previous.version,
            )));
        }
    }
    if matches!(live_matches, Ok(true)) {
        return match previous {
            Some(previous) => Err(Error::InvalidInput(format!(
                "{error}; preserved previous ryzen_smu/{} for {}",
                previous.version, target.kernel,
            ))),
            None => Err(error),
        };
    }
    let detail = unload
        .err()
        .or_else(|| live_matches.err())
        .map_or_else(String::new, |error| format!(": {error}"));
    let disk = previous.map_or_else(String::new, |old| {
        format!("previous ryzen_smu/{} verified on disk, but ", old.version)
    });
    Err(Error::InvalidInput(format!(
        "{error}; {disk}live recovery did not complete{detail}"
    )))
}

/// Remove a newly added failed candidate only if it is unused by every kernel.
pub(super) fn discard_unused_candidate<F>(
    candidate: &str,
    source_dir: &Path,
    mut run: F,
) -> Result<()>
where
    F: FnMut(&str, &[&str]) -> Result<Output>,
{
    discard_unused_candidate_with_registry(
        candidate,
        source_dir,
        super::dkms_tree::effective_dkms_tree,
        &mut run,
    )
}

fn discard_unused_candidate_with_registry<F>(
    candidate: &str,
    source_dir: &Path,
    registry: impl FnOnce() -> Result<PathBuf>,
    run: &mut F,
) -> Result<()>
where
    F: FnMut(&str, &[&str]) -> Result<Output>,
{
    let status = run("dkms", &["status", "-m", "ryzen_smu", "-v", candidate])?;
    if !status.status.success() {
        return Err(Error::InvalidInput(
            "could not check candidate registration".into(),
        ));
    }
    if String::from_utf8_lossy(&status.stdout)
        .lines()
        .filter_map(installed_entry)
        .any(|(version, _)| version == candidate)
    {
        return Err(Error::InvalidInput(
            "candidate is still installed on a kernel".into(),
        ));
    }
    remove_dkms_tree_with_registry(candidate, source_dir, false, registry, run)
}

pub(super) fn remove_dkms_tree<F>(
    version: &str,
    source_dir: &Path,
    force: bool,
    mut run: F,
) -> Result<()>
where
    F: FnMut(&str, &[&str]) -> Result<Output>,
{
    remove_dkms_tree_with_registry(
        version,
        source_dir,
        force,
        super::dkms_tree::effective_dkms_tree,
        &mut run,
    )
}

struct SourceEntry {
    // Keep the inode open so it cannot be recycled while DKMS runs.
    file: fs::File,
    identity: (u64, u64, i64, i64),
}

impl SourceEntry {
    fn identity(metadata: &fs::Metadata) -> (u64, u64, i64, i64) {
        (
            metadata.dev(),
            metadata.ino(),
            metadata.mtime(),
            metadata.mtime_nsec(),
        )
    }

    fn new(file: fs::File, metadata: &fs::Metadata) -> Self {
        Self {
            file,
            identity: Self::identity(metadata),
        }
    }
}

struct SourceSnapshot {
    directory: SourceEntry,
    marker: Option<SourceEntry>,
    contents: Vec<(PathBuf, SourceFileMetadata)>,
}

// Directory timestamps do not detect a file rewritten in place.
type SourceFileMetadata = (u64, u64, u32, u64, i64, i64, i64, i64);

fn snapshot_source_contents(
    directory: &Path,
    prefix: &Path,
    contents: &mut Vec<(PathBuf, SourceFileMetadata)>,
) -> io::Result<()> {
    for entry in fs::read_dir(directory.join(prefix))? {
        let entry = entry?;
        let meta = entry.path().symlink_metadata()?;
        let path = prefix.join(entry.file_name());
        contents.push((
            path.clone(),
            (
                meta.dev(),
                meta.ino(),
                meta.mode(),
                meta.len(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
            ),
        ));
        if meta.is_dir() {
            snapshot_source_contents(directory, &path, contents)?;
        }
    }
    Ok(())
}

impl SourceSnapshot {
    fn open(path: &Path) -> io::Result<Option<Self>> {
        let open = |path: &Path, flags| {
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | flags)
                .open(path)
        };
        let directory = match open(path, libc::O_DIRECTORY) {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = directory.metadata()?;
        let open_directory = Path::new("/proc/self/fd").join(directory.as_raw_fd().to_string());
        let marker_path = open_directory.join(ZENSMU_MANAGED_MARKER);
        let marker = match open(&marker_path, 0) {
            Ok(marker) => {
                let metadata = marker.metadata()?;
                metadata
                    .is_file()
                    .then(|| SourceEntry::new(marker, &metadata))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let mut contents = Vec::new();
        snapshot_source_contents(&open_directory, Path::new(""), &mut contents)?;
        contents.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(Some(Self {
            directory: SourceEntry::new(directory, &metadata),
            marker,
            contents,
        }))
    }

    fn matches(&self, moved: &Self) -> bool {
        self.directory.identity == moved.directory.identity
            && self.marker.as_ref().map(|marker| marker.identity)
                == moved.marker.as_ref().map(|marker| marker.identity)
            && self.contents == moved.contents
    }

    fn restore_marker(&self, moved: &Path) -> io::Result<()> {
        let Some(marker) = self.marker.as_ref() else {
            return Ok(());
        };
        let path = moved.join(ZENSMU_MANAGED_MARKER);
        match path.symlink_metadata() {
            Ok(metadata) if SourceEntry::identity(&metadata) == marker.identity => return Ok(()),
            Ok(_) => return Err(io::Error::other("ownership marker changed during cleanup")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut original =
            fs::File::open(Path::new("/proc/self/fd").join(marker.file.as_raw_fd().to_string()))?;
        let metadata = original.metadata()?;
        if SourceEntry::identity(&metadata) != marker.identity {
            return Err(io::Error::other("ownership marker changed during cleanup"));
        }
        let mut restored = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        io::copy(&mut original, &mut restored)?;
        restored.set_permissions(metadata.permissions())
    }
}

fn restore_source_path<'a>(moved: &'a Path, original: &'a Path, recovery: &Path) -> &'a Path {
    if publish_sources(moved, original).is_ok() {
        let _ = fs::remove_dir(recovery);
        original
    } else {
        moved
    }
}

fn remove_verified_sources(
    path: &Path,
    previous: SourceSnapshot,
    cleanup: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<()> {
    let io_error = |path: &Path, source| Error::Io {
        path: path.display().to_string(),
        source,
    };
    let parent = path
        .parent()
        .ok_or_else(|| Error::InvalidInput("invalid DKMS source path".into()))?;
    let staging = tempfile::Builder::new()
        .prefix(".zensmu-dkms-remove-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .map_err(|error| io_error(parent, error))?;
    // Never let TempDir recursively clean a tree before we know what was moved.
    let recovery = staging.keep();
    let moved = recovery.join("sources");
    if let Err(error) = publish_sources(path, &moved) {
        let _ = fs::remove_dir(&recovery);
        return if error.kind() == io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(io_error(path, error))
        };
    }
    if !SourceSnapshot::open(&moved)
        .is_ok_and(|snapshot| snapshot.is_some_and(|snapshot| previous.matches(&snapshot)))
    {
        let preserved = restore_source_path(&moved, path, &recovery);
        return Err(Error::InvalidInput(format!(
            "DKMS sources changed during removal; kept {}",
            preserved.display(),
        )));
    }

    if let Err(error) = cleanup(&moved) {
        let preserved = if previous.restore_marker(&moved).is_ok() {
            restore_source_path(&moved, path, &recovery)
        } else {
            &moved
        };
        return Err(io_error(preserved, error));
    }
    fs::remove_dir(&recovery).map_err(|error| io_error(&recovery, error))
}

pub(super) fn remove_dkms_tree_with_registry<F>(
    version: &str,
    source_dir: &Path,
    force: bool,
    registry: impl FnOnce() -> Result<PathBuf>,
    run: &mut F,
) -> Result<()>
where
    F: FnMut(&str, &[&str]) -> Result<Output>,
{
    if !valid_path_component(version) {
        return Err(Error::InvalidInput(format!(
            "invalid DKMS version {version:?}"
        )));
    }
    let snapshot = SourceSnapshot::open(source_dir).map_err(|source| Error::Io {
        path: source_dir.display().to_string(),
        source,
    })?;
    if !force
        && snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.marker.is_none())
    {
        return Err(Error::InvalidInput(format!(
            "kept external DKMS sources at {}",
            source_dir.display(),
        )));
    }
    let root = registry()?;
    if !root.is_dir() {
        return Err(Error::InvalidInput(format!(
            "could not verify the DKMS tree {}",
            root.display()
        )));
    }
    let root_arg = root
        .to_str()
        .ok_or_else(|| Error::InvalidInput("invalid DKMS tree path".into()))?;
    let module_dir = root.join("ryzen_smu");
    let registration = module_dir.join(version);
    let previously_registered = registration.symlink_metadata().is_ok();
    let removal = checked_command(
        run,
        "dkms",
        &[
            "remove",
            "-m",
            "ryzen_smu",
            "-v",
            version,
            "--all",
            "--dkmstree",
            root_arg,
        ],
    );
    let absent = match module_dir.symlink_metadata() {
        Ok(meta) if meta.is_dir() => matches!(registration.symlink_metadata(),
            Err(ref error) if error.kind() == io::ErrorKind::NotFound),
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        _ => false,
    };
    if !absent {
        return removal.and_then(|()| {
            Err(Error::InvalidInput(format!(
                "could not confirm deregistration of ryzen_smu/{version}; kept {}",
                source_dir.display(),
            )))
        });
    }
    let removal_failed = removal.is_err();
    if removal_failed {
        // A previous attempt may have deregistered the module before source cleanup failed.
        // Empty status alone is not proof of absence on older DKMS releases.
        let status = run(
            "dkms",
            &[
                "status",
                "-m",
                "ryzen_smu",
                "-v",
                version,
                "--dkmstree",
                root_arg,
            ],
        )?;
        if !status.status.success()
            || !status.stdout.trim_ascii().is_empty()
            || !status.stderr.trim_ascii().is_empty()
        {
            return removal;
        }
    }
    let Some(snapshot) = snapshot else {
        return Ok(());
    };
    // A skipped or failed command does not authorize removal of an untracked external tree.
    if snapshot.marker.is_none() && (removal_failed || !previously_registered) {
        return removal.and_then(|()| {
            Err(Error::InvalidInput(format!(
                "kept unregistered external sources at {}",
                source_dir.display(),
            )))
        });
    }
    remove_verified_sources(source_dir, snapshot, |path| fs::remove_dir_all(path))
}

/// Remove older `zensmu`-managed DKMS registrations once `active_version` is
/// live, keeping any version still `: installed` on another kernel.
pub(super) fn prune_unused_managed_versions<F>(
    usr_src: &Path,
    registry: &Path,
    active_version: &str,
    mut run: F,
) -> Vec<String>
where
    F: FnMut(&str, &[&str]) -> Result<Output>,
{
    let mut pruned = Vec::new();
    for (old_ver, old_dir) in find_managed_dkms_versions(usr_src) {
        if old_ver == active_version {
            continue;
        }
        if discard_unused_candidate_with_registry(
            &old_ver,
            &old_dir,
            || Ok(registry.to_owned()),
            &mut run,
        )
        .is_ok()
        {
            pruned.push(old_ver);
        }
    }
    pruned
}

fn no_op_sync_output(
    before: &DriverStatus,
    dry_run: bool,
    note: impl Into<String>,
) -> DriverActionOutput {
    DriverActionOutput {
        action: "sync".to_string(),
        dry_run,
        method: "dkms".to_string(),
        changed: false,
        loaded: before.loaded,
        autoload_configured: before.autoload_configured,
        steps: Vec::new(),
        notes: vec![note.into()],
        status: before.clone(),
    }
}

fn best_effort_modprobe(sysfs_path: &Path, before: &DriverStatus, dry_run: bool) {
    if !dry_run && !before.loaded && command_exists("modprobe") {
        let _ = run_cmd("modprobe", &["ryzen_smu"], &[]);
        let _ = sysfs_path.exists();
    }
}

/// Synchronize bundled `/usr/share/zensmu/ryzen_smu-dkms` sources with DKMS for
/// the running kernel without interfering with external DKMS packages, native
/// kernel modules, or active distro package-manager locks.
pub(super) fn sync_bundled_dkms(
    sysfs_path: &Path,
    before: &DriverStatus,
    dry_run: bool,
) -> Result<DriverActionOutput> {
    let bundled_dir = Path::new(BUNDLED_DKMS_SRC_DIR);
    let version_path = bundled_dir.join("VERSION");
    if !bundled_dir.join("dkms.conf").is_file() || !version_path.is_file() {
        return Ok(no_op_sync_output(
            before,
            dry_run,
            format!("No bundled DKMS sources found in {BUNDLED_DKMS_SRC_DIR}."),
        ));
    }
    let smu_ver = fs::read_to_string(&version_path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(smu_ver) = smu_ver else {
        return Ok(no_op_sync_output(
            before,
            dry_run,
            format!("Bundled VERSION file in {BUNDLED_DKMS_SRC_DIR} is empty."),
        ));
    };

    let usr_src = Path::new("/usr/src");
    if has_external_dkms_tree(usr_src) {
        best_effort_modprobe(sysfs_path, before, dry_run);
        return Ok(no_op_sync_output(
            before,
            dry_run,
            "External ryzen_smu DKMS package detected; leaving it untouched.",
        ));
    }

    if is_native_kernel_module(before.module_path.as_deref()) {
        best_effort_modprobe(sysfs_path, before, dry_run);
        return Ok(no_op_sync_output(
            before,
            dry_run,
            "Running kernel ships ryzen_smu natively outside DKMS; leaving it untouched.",
        ));
    }

    if !command_exists("dkms") {
        return Ok(no_op_sync_output(
            before,
            dry_run,
            "'dkms' not found; install dkms + kernel headers and run 'sudo zensmu driver install' to build ryzen_smu.",
        ));
    }

    let arch = read_dkms_arch()?;
    let target = DkmsTarget {
        kernel: &before.kernel_release,
        arch: &arch,
    };
    let previous = match previous_for_replacement(
        before.loaded || before.module_installed,
        before.dkms_status.as_deref(),
        target,
    ) {
        Ok(prev) => prev,
        Err(_) => {
            return Ok(no_op_sync_output(
                before,
                dry_run,
                format!(
                    "keeping the existing module for {}; no installed DKMS version available for rollback.",
                    before.kernel_release
                ),
            ));
        }
    };

    if let Some(active) = previous.filter(|active| {
        active_bundle_matches(usr_src, bundled_dir, &smu_ver, active).unwrap_or(false)
    }) {
        best_effort_modprobe(sysfs_path, before, dry_run);
        let after = if dry_run {
            before.clone()
        } else {
            inspect_driver_status(sysfs_path)
        };
        return Ok(no_op_sync_output(
            &after,
            dry_run,
            format!(
                "Bundled ryzen_smu/{active} is already installed for kernel {}.",
                before.kernel_release
            ),
        ));
    }

    let opts = DriverInstallOptions {
        method: DriverInstallMethod::Dkms,
        release_tag: None,
        configure_autoload: true,
        force: false,
        dry_run,
    };
    let mut out = install_via_dkms(sysfs_path, before, &opts, false, false)?;
    out.action = "sync".to_string();
    Ok(out)
}

pub(super) fn install_via_dkms(
    sysfs_path: &Path,
    before: &DriverStatus,
    opts: &DriverInstallOptions,
    force_upstream: bool,
    install_prereqs: bool,
) -> Result<DriverActionOutput> {
    let bundled_dir = Path::new(BUNDLED_DKMS_SRC_DIR);
    let use_bundled = !force_upstream && bundled_dir.join("dkms.conf").is_file();
    let method_label = if use_bundled { "dkms" } else { "source" };
    let pinned = pinned_driver_release();
    let arch = read_dkms_arch()?;
    let target = DkmsTarget {
        kernel: &before.kernel_release,
        arch: &arch,
    };
    previous_for_replacement(
        before.loaded || before.module_installed,
        before.dkms_status.as_deref(),
        target,
    )?;

    let mut steps = Vec::new();
    let need_git = !use_bundled;
    let missing_prereqs = !command_exists("dkms")
        || !command_exists("make")
        || !command_exists("gcc")
        || (need_git && !command_exists("git"))
        || !before.kernel_headers_installed;

    if install_prereqs && missing_prereqs {
        let arch_pkgbase = if before.distro_family == DistroFamily::Arch {
            read_arch_kernel_pkgbase(&before.kernel_release)
        } else {
            None
        };
        if let Some((bin, args)) = dkms_prereq_command(
            before.distro_family,
            &before.kernel_release,
            arch_pkgbase.as_deref(),
            need_git,
        ) {
            steps.push(format!("{bin} {}", args.join(" ")));
        }
    }

    if use_bundled {
        steps.push(format!(
            "Stage bundled DKMS sources from {BUNDLED_DKMS_SRC_DIR} into /usr/src/ryzen_smu-<ver>"
        ));
    } else if !force_upstream {
        steps.push(format!(
            "git clone --depth 1 --branch {} {RYZEN_SMU_UPSTREAM_GIT} <tmpdir>",
            pinned.tag
        ));
        steps.push("Stage DKMS sources + dkms.conf into /usr/src/ryzen_smu-<ver>".to_string());
    } else {
        steps.push(format!(
            "git clone --depth 1 {RYZEN_SMU_UPSTREAM_GIT} <tmpdir>"
        ));
        steps.push("Stage DKMS sources + dkms.conf into /usr/src/ryzen_smu-<ver>".to_string());
    }
    steps.push("dkms add / build / install -m ryzen_smu -v <ver> --force".to_string());
    if opts.configure_autoload {
        steps.push(ensure_modules_load_step());
    }
    steps.push(MODPROBE_RYZEN_SMU_CMD.to_string());

    if opts.dry_run {
        let mut dry_notes = vec![if use_bundled {
            format!(
                "Dry-run only: will build via DKMS from bundled sources in {BUNDLED_DKMS_SRC_DIR}."
            )
        } else if !force_upstream {
            format!(
                "Dry-run only: will clone {RYZEN_SMU_UPSTREAM_REPO} ({}) and build via DKMS.",
                pinned.tag
            )
        } else {
            format!("Dry-run only: will clone {RYZEN_SMU_UPSTREAM_REPO} and build via DKMS.")
        }];
        append_secure_boot_hint_if_blocked(before, &mut dry_notes);
        return Ok(DriverActionOutput {
            action: "install".to_string(),
            dry_run: true,
            method: method_label.to_string(),
            changed: true,
            loaded: before.loaded,
            autoload_configured: before.autoload_configured,
            steps,
            notes: dry_notes,
            status: before.clone(),
        });
    }

    require_root("building and installing ryzen_smu via DKMS")?;

    let mut notes = Vec::new();
    if install_prereqs {
        ensure_dkms_prerequisites(before, need_git, &mut notes)?;
    }

    if need_git {
        ensure_command_available("git", "install `git` first")?;
    }
    ensure_command_available("make", "install `make` / build tools first")?;
    ensure_command_available("gcc", "install `gcc` / C compiler first")?;
    ensure_command_available("dkms", "install `dkms` and kernel headers first")?;

    let before = inspect_driver_status(sysfs_path);
    let target = DkmsTarget {
        kernel: &before.kernel_release,
        arch: &arch,
    };
    let probe = |check: BuildProbe<'_>| -> Result<Option<String>> {
        match check {
            BuildProbe::Retained(version) => Ok(retained_build_id(version, target)),
            BuildProbe::Resolved => {
                let output = run_cmd("modinfo", &["-n", "ryzen_smu"], &[])?;
                if !output.status.success() {
                    return Ok(None);
                }
                let path = String::from_utf8_lossy(&output.stdout);
                module_build_id(Path::new(path.trim()))
                    .map(Some)
                    .ok_or_else(|| {
                        Error::InvalidInput(
                            "could not identify the resolved ryzen_smu module".into(),
                        )
                    })
            }
            BuildProbe::Running => {
                if !sysfs_path.exists() && !Path::new(RYZEN_SMU_MODULE_SYSFS).is_dir() {
                    return Ok(None);
                }
                running_build_id().map(Some).ok_or_else(|| {
                    Error::InvalidInput("could not identify the running ryzen_smu module".into())
                })
            }
        }
    };
    let running = probe(BuildProbe::Running)?;
    let previous = previous_for_replacement(
        running.is_some() || before.module_installed,
        before.dkms_status.as_deref(),
        target,
    )?;
    let fallback = previous.map(|version| {
        let id = installed_build_id(version, target, before.module_path.as_deref().map(Path::new))
            .filter(|id| running.as_ref().is_none_or(|running| running == id))
            .ok_or_else(|| Error::InvalidInput(format!(
                "cannot safely replace ryzen_smu for {}: the installed or running module does not match the retained DKMS build",
                target.kernel,
            )))?;
        Ok::<_, Error>(PreviousDkmsBuild { version, id, was_loaded: running.is_some(), had_interface: sysfs_path.is_dir() })
    }).transpose()?;

    let mut temp_dir: Option<PathBuf> = None;

    let result = (|| -> Result<String> {
        let (src_dir, smu_ver) = if use_bundled {
            let ver = fs::read_to_string(bundled_dir.join("VERSION"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| pinned.version.to_string());
            (bundled_dir.to_path_buf(), ver)
        } else {
            let workdir = make_temp_dir("zensmu-driver-src")?;
            let clone_dir = workdir.join("ryzen_smu");
            temp_dir = Some(workdir);
            let mut clone = Command::new("git");
            clone.arg("clone");
            if !force_upstream {
                clone.args(["--depth", "1", "--branch", pinned.tag]);
            }
            let clone_out = command_output(clone.arg(RYZEN_SMU_UPSTREAM_GIT).arg(&clone_dir))?;
            if !clone_out.status.success() {
                return Err(Error::InvalidInput(format!(
                    "git clone failed: {}",
                    String::from_utf8_lossy(&clone_out.stderr).trim()
                )));
            }
            let base_ver =
                parse_makefile_version(&clone_dir).unwrap_or_else(|| pinned.version.to_string());
            let ver = if !force_upstream {
                base_ver
            } else {
                let rev = command_output(
                    Command::new("git")
                        .current_dir(&clone_dir)
                        .args(["rev-list", "--count", "HEAD"]),
                )
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty());
                let sha = command_output(Command::new("git").current_dir(&clone_dir).args([
                    "rev-parse",
                    "--short=7",
                    "HEAD",
                ]))
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty());

                match (rev, sha) {
                    (Some(r), Some(s)) => format!("{base_ver}.r{r}.g{s}"),
                    _ => base_ver,
                }
            };
            (clone_dir, ver)
        };

        // DKMS build --force can unbuild an installed version before compiling.
        // Use a separate registration for a rebuild so the active one survives.
        let smu_ver = if opts.force || previous == Some(smu_ver.as_str()) {
            rebuild_version(&smu_ver)
        } else {
            smu_ver
        };

        let (smu_ver, candidate_sources) = stage_dkms_tree(&src_dir, &smu_ver)?;

        let status_out = run_cmd("dkms", &["status", "-m", "ryzen_smu", "-v", &smu_ver], &[])?;
        let already_added = status_out.status.success()
            && String::from_utf8_lossy(&status_out.stdout).contains("ryzen_smu");
        if !already_added {
            let add_out = run_cmd("dkms", &["add", "-m", "ryzen_smu", "-v", &smu_ver], &[])?;
            if !add_out.status.success() {
                return Err(Error::InvalidInput(format!(
                    "dkms add failed: {}",
                    String::from_utf8_lossy(&add_out.stderr).trim()
                )));
            }
        }

        if let Err(error) = replace_dkms_version(
            &smu_ver,
            fallback.as_ref(),
            target,
            |command, args| run_cmd(command, args, &[]),
            probe,
            || load_driver(sysfs_path, false, false).map(|_| ()),
        ) {
            // On a fresh install where `dkms install` succeeded and only `modprobe`
            // failed (e.g. UEFI Secure Boot / un-enrolled MOK), keep the installed
            // module and configure autoload for the post-enrollment reboot without
            // mangling the `DriverNotLoaded` error and its Secure Boot hint.
            if previous.is_none() && matches!(error, Error::DriverNotLoaded { .. }) {
                if opts.configure_autoload {
                    let _ = crate::safety::persist::ensure_modules_load_conf(Path::new(
                        crate::safety::persist::DEFAULT_MODULES_LOAD_PATH,
                    ));
                }
                return Err(error);
            }
            if !already_added {
                if let Err(cleanup) =
                    discard_unused_candidate(&smu_ver, &candidate_sources, |command, args| {
                        run_cmd(command, args, &[])
                    })
                {
                    return Err(Error::InvalidInput(format!(
                        "{error}; failed candidate was retained: {cleanup}"
                    )));
                }
            }
            return Err(error);
        }
        if opts.configure_autoload {
            crate::safety::persist::ensure_modules_load_conf(Path::new(
                crate::safety::persist::DEFAULT_MODULES_LOAD_PATH,
            ))?;
        }
        let pruned = match super::dkms_tree::effective_dkms_tree() {
            Ok(registry) => prune_unused_managed_versions(
                Path::new("/usr/src"),
                &registry,
                &smu_ver,
                |command, args| run_cmd(command, args, &[]),
            ),
            Err(error) => {
                notes.push(format!(
                    "Could not inspect previous DKMS registrations for cleanup: {error}"
                ));
                Vec::new()
            }
        };
        if !pruned.is_empty() {
            notes.push(format!(
                "Pruned unused previous zensmu-managed DKMS version(s): {}",
                pruned.join(", ")
            ));
        }
        Ok(smu_ver)
    })();

    if let Some(dir) = temp_dir {
        let _ = fs::remove_dir_all(&dir);
    }
    let smu_ver = result?;

    let after = inspect_driver_status(sysfs_path);
    notes.push(if use_bundled {
        format!(
            "Built & installed ryzen_smu/{smu_ver} via DKMS from bundled {BUNDLED_DKMS_SRC_DIR}"
        )
    } else {
        format!("Built & installed ryzen_smu/{smu_ver} via DKMS from {RYZEN_SMU_UPSTREAM_REPO}")
    });
    append_secure_boot_hint_if_blocked(&after, &mut notes);
    Ok(DriverActionOutput {
        action: "install".to_string(),
        dry_run: false,
        method: method_label.to_string(),
        changed: true,
        loaded: after.loaded,
        autoload_configured: after.autoload_configured,
        steps,
        notes,
        status: after,
    })
}

#[cfg(test)]
mod source_cleanup_tests {
    use super::*;

    #[test]
    fn interrupted_source_cleanup_restores_the_marker_without_overwriting_a_new_tree() {
        for occupied in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let original = fixture.path().join("source");
            fs::create_dir(&original).unwrap();
            fs::write(original.join(ZENSMU_MANAGED_MARKER), "old\n").unwrap();
            fs::write(original.join("drv.c"), "remaining source").unwrap();
            let snapshot = SourceSnapshot::open(&original).unwrap().unwrap();
            let result = remove_verified_sources(&original, snapshot, |moved| {
                fs::remove_file(moved.join(ZENSMU_MANAGED_MARKER))?;
                if occupied {
                    fs::create_dir(&original)?;
                    fs::write(original.join("drv.c"), "new source")?;
                }
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            });
            let preserved = if occupied {
                assert_eq!(
                    fs::read_to_string(original.join("drv.c")).unwrap(),
                    "new source"
                );
                fs::read_dir(fixture.path())
                    .unwrap()
                    .map(|entry| entry.unwrap())
                    .find(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with(".zensmu-dkms-remove-")
                    })
                    .unwrap()
                    .path()
                    .join("sources")
            } else {
                original
            };
            assert!(result
                .unwrap_err()
                .to_string()
                .contains(&*preserved.to_string_lossy()));
            assert_eq!(
                fs::read_to_string(preserved.join("drv.c")).unwrap(),
                "remaining source"
            );
            assert_eq!(
                fs::read_to_string(preserved.join(ZENSMU_MANAGED_MARKER)).unwrap(),
                "old\n"
            );
            if !occupied {
                let retry = SourceSnapshot::open(&preserved).unwrap().unwrap();
                remove_verified_sources(&preserved, retry, |path| fs::remove_dir_all(path))
                    .unwrap();
                assert!(!preserved.exists());
            }
        }
    }
}
