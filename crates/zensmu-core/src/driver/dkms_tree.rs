//! Resolve the artifact tree using the trusted system configuration of DKMS.

use super::cmd::run_cmd;
use crate::error::{Error, Result};
use crate::safety::map_io_err;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

pub(super) fn effective_dkms_tree() -> Result<PathBuf> {
    let output = run_cmd("dkms", &["--version"], &[])?;
    let version = std::str::from_utf8(&output.stdout)
        .ok()
        .filter(|_| output.status.success())
        .and_then(dkms_version)
        .ok_or_else(|| {
            Error::InvalidInput("cannot identify the installed DKMS configuration format".into())
        })?;
    framework_tree(Path::new("/etc"), version)
}

fn dkms_version(output: &str) -> Option<(u32, u32, u32)> {
    // Older releases may let a framework.conf banner precede the version.
    let version = output.trim_end().lines().last()?.strip_prefix("dkms-")?;
    if !version
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || b".-+~_".contains(&c))
    {
        return None;
    }
    let mut parts = version.split(['-', '+']).next()?.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    (matches!(major, 2 | 3) && parts.all(|part| part.parse::<u32>().is_ok()))
        .then_some((major, minor, patch))
}

fn framework_tree(etc: &Path, version: (u32, u32, u32)) -> Result<PathBuf> {
    let mode = if version < (3, 0, 4) {
        "base"
    } else if version < (3, 0, 9) {
        "direct"
    } else {
        "scoped"
    };
    // These are the non-signing framework variables exported by safe_source.
    let mut keep = vec![
        "source_tree",
        "dkms_tree",
        "install_tree",
        "tmp_location",
        "verbose",
        "symlink_modules",
        "autoinstall_all_kernels",
        "modprobe_on_install",
    ];
    if version >= (3, 1, 0) {
        keep.push("parallel_jobs");
    }
    if version >= (3, 1, 2) {
        keep.extend([
            "compress_gzip_opts",
            "compress_xz_opts",
            "compress_zstd_opts",
        ]);
    }
    if version >= (3, 2, 0) {
        keep.push("post_transaction");
    }
    if version >= (3, 3, 0) {
        keep.push("build_environment");
    }

    // Configuration is shell code, as in DKMS. Only fixed system paths are
    // sourced by production. Configuration stdout cannot become a result path.
    let output = Command::new("/bin/bash")
        .args(["-p", "-c", READ_FRAMEWORK, "zensmu-dkms"])
        .arg(etc)
        .arg(mode)
        .args(keep)
        .output()
        .map_err(|error| map_io_err(etc, error))?;
    let tree = output
        .stdout
        .strip_suffix(&[0])
        .map(OsStr::from_bytes)
        .map(Path::new)
        .filter(|p| {
            p.is_absolute()
                && p.parent().is_some()
                && !p.as_os_str().as_bytes().contains(&0)
                && p.components().all(|part| part != Component::ParentDir)
        });
    match tree {
        Some(tree) if output.status.success() => Ok(tree.to_owned()),
        _ => Err(Error::InvalidInput(
            "could not resolve an absolute DKMS tree from framework configuration".into(),
        )),
    }
}

const READ_FRAMEWORK: &str = r#"
exec 3>&1 >/dev/null
readonly _zensmu_etc=$1 _zensmu_mode=$2
shift 2
readonly -a _zensmu_keep=("$@")
dkms_tree=/var/lib/dkms source_tree=/usr/src install_tree=/lib/modules
tmp_location=${TMPDIR:-/tmp} verbose='' symlink_modules=''
current_kernel=$(uname -r) && current_os=$(uname -s) || exit 1
_zensmu_check() { [[ -r $1 && -f $1 ]] && /bin/bash -pn -- "$1"; }
if [[ ! ${ADDON_MODULES_DIR:-} && -e $_zensmu_etc/sysconfig/module-init-tools ]]; then
    _zensmu_check "$_zensmu_etc/sysconfig/module-init-tools" || exit 1
    source "$_zensmu_etc/sysconfig/module-init-tools" 3>&- >/dev/null
fi
_zensmu_confs=("$_zensmu_etc/dkms/framework.conf")
if [[ $_zensmu_mode != base ]]; then
    _zensmu_confs+=("$_zensmu_etc"/dkms/framework.conf.d/*.conf)
fi
for _zensmu_file in "${_zensmu_confs[@]}"; do
    [[ -e $_zensmu_file ]] || continue
    _zensmu_check "$_zensmu_file" || exit 1
    if [[ $_zensmu_mode != scoped ]]; then
        source "$_zensmu_file" 3>&- >/dev/null
        continue
    fi
    # In 3.0.9+ local scratch variables in a file do not escape its subshell.
    # Transfer only the supported names, with NUL-framed values and numeric indices.
    _zensmu_done=
    while IFS= read -rd '' _name; do
        if [[ $_name == . ]]; then _zensmu_done=1; break; fi
        IFS= read -rd '' _index && IFS= read -rd '' _value || exit 1
        [[ " ${_zensmu_keep[*]} " == *" $_name "* && $_index =~ ^[0-9]+$ ]] || exit 1
        printf -v "$_name[$_index]" '%s' "$_value"
    done < <(
        source "$_zensmu_file" 3>&- >/dev/null
        compgen -A variable DKMS_DIRECTIVE >/dev/null && exit 1
        for _name in "${_zensmu_keep[@]}"; do
            declare -n _ref="$_name"
            for _index in "${!_ref[@]}"; do
                printf '%s\0%s\0%s\0' "$_name" "$_index" "${_ref[$_index]%$'\r'}"
            done
        done
        printf '.\0'
    )
    [[ $_zensmu_done ]] || exit 1
done
printf '%s\0' "$dkms_tree" >&3
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn version_output() {
        assert_eq!(
            dkms_version("framework banner\ndkms-3.0.10-8ubuntu1\n"),
            Some((3, 0, 10))
        );
        assert_eq!(dkms_version("dkms-2.8.8"), Some((2, 8, 8)));
        for unexpected in ["", "dkms-3.0", "dkms-3.0.10\nbroken", "dkms-4.0.0"] {
            assert_eq!(dkms_version(unexpected), None);
        }
    }

    #[test]
    fn scoped_configuration_preserves_public_variables_and_shell_evaluation() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("dkms");
        let drops = base.join("framework.conf.d");
        fs::create_dir_all(&drops).unwrap();
        fs::write(base.join("framework.conf"), "echo '/wrong path'\ninstall_tree='/srv/module files'\ndeclare private_setting=custom\nif [[ -n $install_tree ]]; then dkms_tree=/srv/base; fi\n").unwrap();
        fs::write(drops.join("10-first.conf"), "dkms_tree=/srv/first\n").unwrap();
        fs::write(
            drops.join("50-site.conf"),
            "echo noise\ndkms_tree=\"$install_tree/${private_setting:-dkms}\"\n",
        )
        .unwrap();
        fs::write(drops.join(".hidden.conf"), "dkms_tree=/wrong").unwrap();
        for (version, expected) in [
            ((2, 8, 8), "/srv/base"),
            ((3, 0, 3), "/srv/base"),
            ((3, 0, 4), "/srv/module files/custom"),
            ((3, 0, 8), "/srv/module files/custom"),
            ((3, 0, 9), "/srv/module files/dkms"),
            ((3, 4, 5), "/srv/module files/dkms"),
        ] {
            assert_eq!(
                framework_tree(temp.path(), version).unwrap(),
                Path::new(expected)
            );
        }
    }

    #[test]
    fn interrupted_invalid_and_relative_config_fail_closed() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("dkms");
        fs::create_dir(&base).unwrap();
        for config in [
            "dkms_tree=../wrong",
            "dkms_tree=/",
            "if true;",
            "echo /wrong; exit 0",
        ] {
            fs::write(base.join("framework.conf"), config).unwrap();
            for v in [(2, 8, 8), (3, 0, 4), (3, 4, 5)] {
                assert!(framework_tree(temp.path(), v).is_err(), "{config}: {v:?}");
            }
        }
    }
}
