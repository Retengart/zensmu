use super::cmd::{
    command_exists, ensure_command_available, make_temp_dir, require_root, run_cmd,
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
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;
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

fn installed_entry(line: &str) -> Option<(&str, &str)> {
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
    if version.is_empty() || kernel.is_empty() {
        return None;
    }
    Some((version, kernel))
}

pub(super) fn installed_version_for_kernel<'a>(status: &'a str, kernel: &str) -> Option<&'a str> {
    status
        .lines()
        .filter_map(installed_entry)
        .find_map(|(version, target)| (target == kernel).then_some(version))
}

pub(super) fn previous_for_replacement<'a>(
    module_present: bool,
    status: Option<&'a str>,
    kernel: &str,
) -> Result<Option<&'a str>> {
    let previous = status.and_then(|status| installed_version_for_kernel(status, kernel));
    if module_present && previous.is_none() {
        return Err(Error::InvalidInput(format!(
            "cannot safely replace the existing ryzen_smu module for {kernel}: no installed DKMS version available for rollback",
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
    let file = path.to_str()?;
    let decompressor = match path.extension()?.to_str()? {
        "ko" => None,
        "gz" => Some("gzip"),
        "xz" => Some("xz"),
        "zst" => Some("zstd"),
        _ => return None,
    };
    let temp;
    let raw_file = if let Some(program) = decompressor {
        let output = run_cmd(program, &["-dc", "--", file], &[]).ok()?;
        if !output.status.success() {
            return None;
        }
        temp = tempfile::NamedTempFile::new_in(trusted_temp_parent().ok()?).ok()?;
        fs::write(temp.path(), output.stdout).ok()?;
        temp.path().to_str()?
    } else {
        file
    };
    let notes = run_cmd("readelf", &["--notes", raw_file], &[("LC_ALL", "C")]).ok()?;
    if !notes.status.success() {
        return None;
    }
    let notes = std::str::from_utf8(&notes.stdout).ok()?;
    let id = notes
        .lines()
        .find_map(|line| line.trim().strip_prefix("Build ID: "))?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.to_ascii_lowercase())
}

pub(super) fn installed_build_id(
    version: &str,
    kernel: &str,
    module_path: Option<&Path>,
) -> Option<String> {
    // Both the resolver's actual file and the retained build must identify
    // the same binary before that build can serve as a rollback target.
    if !valid_path_component(version) || !valid_path_component(kernel) {
        return None;
    }
    let artifacts = super::dkms_tree::effective_dkms_tree()
        .ok()?
        .join("ryzen_smu")
        .join(version)
        .join(kernel)
        .join(std::env::consts::ARCH)
        .join("module");
    let id = module_build_id(module_path?)?;
    for file in [
        "ryzen_smu.ko",
        "ryzen_smu.ko.zst",
        "ryzen_smu.ko.xz",
        "ryzen_smu.ko.gz",
    ] {
        let artifact = artifacts.join(file);
        if artifact.is_file() {
            return (module_build_id(&artifact)? == id).then_some(id);
        }
    }
    None
}

pub(super) fn running_build_id() -> Option<String> {
    let note = Path::new(RYZEN_SMU_MODULE_SYSFS).join("notes/.note.gnu.build-id");
    loaded_build_id(&fs::read(note).ok()?)
}

pub(super) fn owns_running_dkms_module(
    status: Option<&str>,
    kernel: &str,
    targets: &[(String, PathBuf)],
    running_id: Option<&str>,
    installed_id: impl FnOnce(&str) -> Option<String>,
) -> bool {
    let Some(running_id) = running_id else {
        return false;
    };
    status
        .and_then(|status| installed_version_for_kernel(status, kernel))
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
pub(super) enum ReplacementCheck<'a> {
    BeforePromotion,
    BeforeUnload(&'a str),
    BeforeRollbackUnload(&'a str),
    PreviousOnDisk,
}

/// Build before replacing the installed module. DKMS keeps the previous build
/// registered when a different version is installed for the same kernel.
pub(super) fn replace_dkms_version<F, G, V>(
    candidate: &str,
    previous: Option<&str>,
    kernel: &str,
    was_loaded: bool,
    mut run: F,
    mut verify_fallback: V,
    mut activate: G,
) -> Result<()>
where
    F: FnMut(&str, &[&str]) -> Result<Output>,
    G: FnMut(&str) -> Result<()>,
    V: FnMut(ReplacementCheck<'_>) -> Result<()>,
{
    checked_command(
        &mut run,
        "dkms",
        &["build", "-m", "ryzen_smu", "-v", candidate, "-k", kernel],
    )?;
    if was_loaded {
        verify_fallback(ReplacementCheck::BeforePromotion)?;
    }

    let mut attempted_load = false;
    let result = (|| {
        checked_command(
            &mut run,
            "dkms",
            &[
                "install",
                "-m",
                "ryzen_smu",
                "-v",
                candidate,
                "-k",
                kernel,
                "--force",
            ],
        )?;
        if was_loaded {
            verify_fallback(ReplacementCheck::BeforeUnload(candidate))?;
            checked_command(&mut run, "modprobe", &["-r", "ryzen_smu"])?;
        }
        attempted_load = true;
        activate(candidate)
    })();

    let (Err(error), Some(previous)) = (&result, previous) else {
        return result;
    };
    let restored = (|| {
        let status = run("dkms", &["status", "-m", "ryzen_smu", "-k", kernel]);
        let still_installed = status.ok().filter(|o| o.status.success()).is_some_and(|o| {
            installed_version_for_kernel(&String::from_utf8_lossy(&o.stdout), kernel)
                == Some(previous)
        }) && (!was_loaded
            || verify_fallback(ReplacementCheck::PreviousOnDisk).is_ok());
        let unload_candidate = if attempted_load {
            // A failed probe may leave a module loaded without a usable sysfs interface.
            verify_fallback(ReplacementCheck::BeforeRollbackUnload(candidate))
                .and_then(|()| checked_command(&mut run, "modprobe", &["-r", "ryzen_smu"]))
        } else {
            Ok(())
        };
        if !still_installed {
            checked_command(
                &mut run,
                "dkms",
                &[
                    "install",
                    "-m",
                    "ryzen_smu",
                    "-v",
                    previous,
                    "-k",
                    kernel,
                    "--force",
                ],
            )?;
        }
        if was_loaded && !still_installed {
            verify_fallback(ReplacementCheck::PreviousOnDisk)?;
        }
        unload_candidate.map_err(|error| {
            Error::InvalidInput(format!(
                "previous module is installed on disk, but unloading the failed candidate could not be verified: {error}",
            ))
        })?;
        if was_loaded && attempted_load {
            activate(previous)?;
        }
        Ok::<(), Error>(())
    })();
    Err(Error::InvalidInput(match restored {
        Ok(()) => format!("{error}; preserved previous ryzen_smu/{previous} for {kernel}"),
        Err(rollback) => {
            format!("{error}; could not restore ryzen_smu/{previous} for {kernel}: {rollback}")
        }
    }))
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
    remove_dkms_tree(candidate, source_dir, &mut run)
}

pub(super) fn remove_dkms_tree<F>(version: &str, source_dir: &Path, mut run: F) -> Result<()>
where
    F: FnMut(&str, &[&str]) -> Result<Output>,
{
    remove_dkms_tree_with_registry(
        version,
        source_dir,
        super::dkms_tree::effective_dkms_tree,
        &mut run,
    )
}

pub(super) fn remove_dkms_tree_with_registry<F>(
    version: &str,
    source_dir: &Path,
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
    if let Err(error) = checked_command(
        run,
        "dkms",
        &["remove", "-m", "ryzen_smu", "-v", version, "--all"],
    ) {
        // A previous attempt may have deregistered the module before source cleanup failed.
        // Old DKMS versions omit broken registrations from status, so check the tree as well.
        let status = run("dkms", &["status", "-m", "ryzen_smu", "-v", version])?;
        if !status.status.success()
            || !status.stdout.trim_ascii().is_empty()
            || !status.stderr.trim_ascii().is_empty()
        {
            return Err(error);
        }
        let root = registry()?;
        if !root.is_dir() {
            return Err(error);
        }
        let module_dir = root.join("ryzen_smu");
        match module_dir.symlink_metadata() {
            Ok(meta) if meta.is_dir() => match module_dir.join(version).symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                _ => return Err(error),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(error),
        }
        match source_dir.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Ok(meta)
                if meta.is_dir()
                    && source_dir
                        .join(ZENSMU_MANAGED_MARKER)
                        .symlink_metadata()
                        .is_ok_and(|m| m.is_file()) => {}
            _ => return Err(error),
        }
    }
    match fs::remove_dir_all(source_dir) {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(Error::Io {
            path: source_dir.display().to_string(),
            source,
        }),
    }
}

/// Remove older `zensmu`-managed DKMS registrations once `active_version` is
/// live, keeping any version still `: installed` on another kernel.
pub(super) fn prune_unused_managed_versions<F>(
    usr_src: &Path,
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
        if discard_unused_candidate(&old_ver, &old_dir, &mut run).is_ok() {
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

    let previous = match previous_for_replacement(
        before.loaded || before.module_installed,
        before.dkms_status.as_deref(),
        &before.kernel_release,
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

    let managed_target = usr_src
        .join(format!("ryzen_smu-{smu_ver}"))
        .join(ZENSMU_MANAGED_MARKER)
        .is_file();
    if managed_target && previous == Some(smu_ver.as_str()) {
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
                "Bundled ryzen_smu/{smu_ver} is already installed for kernel {}.",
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
    previous_for_replacement(
        before.loaded || before.module_installed,
        before.dkms_status.as_deref(),
        &before.kernel_release,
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
    let was_loaded = before.loaded || Path::new(RYZEN_SMU_MODULE_SYSFS).is_dir();
    let previous = previous_for_replacement(
        was_loaded || before.module_installed,
        before.dkms_status.as_deref(),
        &before.kernel_release,
    )?;
    let resolved_build_id = |version: &str| {
        let resolved = run_cmd("modinfo", &["-n", "ryzen_smu"], &[]).ok()?;
        if !resolved.status.success() {
            return None;
        }
        let resolved = String::from_utf8_lossy(&resolved.stdout);
        installed_build_id(
            version,
            &before.kernel_release,
            Some(Path::new(resolved.trim())),
        )
    };
    let fallback = if was_loaded {
        previous.and_then(resolved_build_id)
    } else {
        None
    };
    let previous_in_memory = || fallback.is_some() && running_build_id() == fallback;
    let previous_on_disk =
        || fallback.is_some() && previous.and_then(resolved_build_id) == fallback;
    let verify_fallback = |point: ReplacementCheck<'_>| {
        let running = || Path::new(RYZEN_SMU_MODULE_SYSFS).is_dir() || sysfs_path.exists();
        let problem = match point {
            ReplacementCheck::BeforePromotion if !previous_in_memory() || !previous_on_disk() => {
                "the running module does not match the retained DKMS build"
            }
            ReplacementCheck::BeforeUnload(_) if !previous_in_memory() => {
                "the running module changed while installing the DKMS candidate"
            }
            ReplacementCheck::BeforeUnload(candidate) if resolved_build_id(candidate).is_none() => {
                "the installed DKMS candidate could not be verified before unloading the running module"
            }
            ReplacementCheck::BeforeRollbackUnload(candidate) if running() => {
                let expected = resolved_build_id(candidate);
                if expected.is_some() && running_build_id() == expected {
                    return Ok(());
                }
                "the running module is not the DKMS candidate being rolled back"
            }
            ReplacementCheck::PreviousOnDisk if !previous_on_disk() => {
                "the previous DKMS build could not be verified on disk"
            }
            _ => return Ok(()),
        };
        Err(Error::InvalidInput(format!(
            "{}: {problem}",
            before.kernel_release
        )))
    };
    if was_loaded {
        verify_fallback(ReplacementCheck::BeforePromotion)?;
    }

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
            let clone_str = clone_dir.display().to_string();
            temp_dir = Some(workdir);

            let clone_args: Vec<&str> = if force_upstream {
                vec!["clone", RYZEN_SMU_UPSTREAM_GIT, &clone_str]
            } else {
                vec![
                    "clone",
                    "--depth",
                    "1",
                    "--branch",
                    pinned.tag,
                    RYZEN_SMU_UPSTREAM_GIT,
                    &clone_str,
                ]
            };
            let clone_out = run_cmd("git", &clone_args, &[])?;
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
                let rev = run_cmd(
                    "git",
                    &["-C", &clone_str, "rev-list", "--count", "HEAD"],
                    &[],
                )
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty());
                let sha = run_cmd(
                    "git",
                    &["-C", &clone_str, "rev-parse", "--short=7", "HEAD"],
                    &[],
                )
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
            previous,
            &before.kernel_release,
            was_loaded,
            |command, args| run_cmd(command, args, &[]),
            verify_fallback,
            |expected| {
                let loaded = load_driver(sysfs_path, false, false)?;
                if was_loaded {
                    let disk = installed_build_id(
                        expected,
                        &before.kernel_release,
                        loaded.status.module_path.as_deref().map(Path::new),
                    );
                    if disk.is_none()
                        || running_build_id() != disk
                        || (previous == Some(expected) && disk != fallback)
                    {
                        return Err(Error::InvalidInput(format!(
                            "the loaded module does not match expected ryzen_smu/{expected}"
                        )));
                    }
                }
                Ok(())
            },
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
        let pruned =
            prune_unused_managed_versions(Path::new("/usr/src"), &smu_ver, |command, args| {
                run_cmd(command, args, &[])
            });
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
