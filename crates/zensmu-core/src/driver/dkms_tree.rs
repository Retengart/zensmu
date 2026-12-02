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
    framework_tree(Path::new("/"), version, &mut Command::new("/bin/bash"))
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

fn framework_tree(root: &Path, version: (u32, u32, u32), bash: &mut Command) -> Result<PathBuf> {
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
    // Distro initialization changed within the 3.0 series. 3.1+ retains the 3.0.13 rules.
    let distro_level = match version {
        (2, _, _) => 0,
        (3, 0, patch) => patch.min(13),
        _ => 13,
    };
    let etc = root.join("etc");
    let output = bash
        .args(["-p", "-O", "extglob", "-c", READ_FRAMEWORK, "zensmu-dkms"])
        .arg(&etc)
        .arg(root.join("usr/lib/os-release"))
        .arg(mode)
        .arg(distro_level.to_string())
        .args(keep)
        .output()
        .map_err(|error| map_io_err(&etc, error))?;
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
readonly _zensmu_etc=$1 _zensmu_vendor_os=$2 _zensmu_mode=$3 _zensmu_distro_level=$4
shift 4
readonly -a _zensmu_keep=("$@")
dkms_tree=/var/lib/dkms source_tree=/usr/src install_tree=/lib/modules
tmp_location=${TMPDIR:-/tmp} verbose='' symlink_modules=''
current_kernel=$(uname -r) && current_os=$(uname -s) || exit 1
_zensmu_check() { [[ -r $1 && -f $1 ]] && /bin/bash -p -O extglob -n -- "$1"; }
_zensmu_distro() {
    local file="$_zensmu_etc/os-release" DISTRIB_ID
    if (( _zensmu_distro_level >= 13 )) && [[ ! -e $file ]]; then file=$_zensmu_vendor_os; fi
    if [[ -r $file ]]; then
        _zensmu_check "$file" || return 1
        source "$file" 3>&- >/dev/null
        if (( _zensmu_distro_level >= 7 )) && [[ $ID == ubuntu ]]; then
            printf '%s' "$ID"
        elif (( _zensmu_distro_level < 2 || ${#ID_LIKE[@]} > 0 )); then
            printf '%s' "${ID_LIKE[0]}"
        else
            printf '%s' "$ID"
        fi
        return
    fi
    (( _zensmu_distro_level < 12 )) || return 1
    if [[ -r $_zensmu_etc/lsb-release ]]; then
        _zensmu_check "$_zensmu_etc/lsb-release" || return 1
        source "$_zensmu_etc/lsb-release" 3>&- >/dev/null
    elif command -v lsb_release >/dev/null; then
        DISTRIB_ID=$(lsb_release -i -s)
    fi
    case $DISTRIB_ID in
        Fedora) printf fedora ;;
        RedHatEnterprise*|CentOS|ScientificSL) printf rhel ;;
        SUSE*) printf sles ;;
        *) printf '%s' "${DISTRIB_ID:-unknown}" ;;
    esac
}
if (( _zensmu_distro_level >= 11 )); then
    running_distribution=$(_zensmu_distro) || (( _zensmu_distro_level == 12 )) || exit 1
fi
if [[ ! ${ADDON_MODULES_DIR:-} && -e $_zensmu_etc/sysconfig/module-init-tools ]]; then
    _zensmu_check "$_zensmu_etc/sysconfig/module-init-tools" || exit 1
    source "$_zensmu_etc/sysconfig/module-init-tools" 3>&- >/dev/null
fi
addon_modules_dir=${ADDON_MODULES_DIR:-}
weak_modules=${WEAK_MODULES_BIN:-}
if (( _zensmu_distro_level < 11 )) && [[ ! $addon_modules_dir ]]; then
    running_distribution=$(_zensmu_distro) || exit 1
fi
_zensmu_emit_scoped_settings() {
    local to_source_file=$1
    shift
    # DKMS safe_source reads and exports within a function, so local
    # variables in the configuration stay visible through the export.
    source "$to_source_file" 3>&- >/dev/null
    compgen -A variable DKMS_DIRECTIVE >/dev/null && return 1
    local _name _index
    for _name in "${_zensmu_keep[@]}"; do
        local -n _ref="$_name"
        for _index in "${!_ref[@]}"; do
            printf '%s\0%s\0%s\0' "$_name" "$_index" "${_ref[$_index]%$'\r'}"
        done
    done
    printf '.\0'
}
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
    done < <(_zensmu_emit_scoped_settings "$_zensmu_file" "${_zensmu_keep[@]}")
    [[ $_zensmu_done ]] || exit 1
done
printf '%s\0' "$dkms_tree" >&3
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("etc/dkms")).unwrap();
        fs::write(root.path().join("etc/os-release"), "ID=fixture\n").unwrap();
        root
    }

    fn resolve(root: &Path, version: (u32, u32, u32)) -> Result<PathBuf> {
        let mut shell = Command::new("/bin/bash");
        for key in ["ADDON_MODULES_DIR", "running_distribution", "ID", "ID_LIKE"] {
            shell.env_remove(key);
        }
        framework_tree(root, version, &mut shell)
    }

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
        let temp = fixture();
        let base = temp.path().join("etc/dkms");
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
            assert_eq!(resolve(temp.path(), version).unwrap(), Path::new(expected));
        }
    }

    #[test]
    fn interrupted_invalid_and_relative_config_fail_closed() {
        let temp = fixture();
        let base = temp.path().join("etc/dkms");
        for config in [
            "dkms_tree=../wrong",
            "dkms_tree=/",
            "if true;",
            "echo /wrong; exit 0",
        ] {
            fs::write(base.join("framework.conf"), config).unwrap();
            for v in [(2, 8, 8), (3, 0, 4), (3, 4, 5)] {
                assert!(resolve(temp.path(), v).is_err(), "{config}: {v:?}");
            }
        }
    }

    #[test]
    fn framework_syntax_check_and_execution_both_support_extglob() {
        let temp = fixture();
        fs::write(
            temp.path().join("etc/dkms/framework.conf"),
            "case 6.12 in +([0-9]).*) dkms_tree=/srv/numbered ;; esac",
        )
        .unwrap();
        for version in [(2, 8, 8), (3, 0, 4), (3, 0, 10), (3, 4, 5)] {
            assert_eq!(
                resolve(temp.path(), version).unwrap(),
                Path::new("/srv/numbered")
            );
        }
    }

    #[test]
    fn scoped_file_can_export_a_local_framework_setting_derived_from_private_locals() {
        let temp = fixture();
        let conf = temp.path().join("etc/dkms");
        fs::write(conf.join("framework.conf"),
            "local site_tree='/srv/site path'\nlocal install_tree=$site_tree\ndkms_tree=${site_tree:-/wrong}").unwrap();
        assert_eq!(
            resolve(temp.path(), (3, 0, 10)).unwrap(),
            Path::new("/srv/site path")
        );
        fs::create_dir(conf.join("framework.conf.d")).unwrap();
        fs::write(
            conf.join("framework.conf.d/10-site.conf"),
            "dkms_tree=\"$install_tree/${site_tree:-private-gone}\"",
        )
        .unwrap();
        assert_eq!(
            resolve(temp.path(), (3, 0, 10)).unwrap(),
            Path::new("/srv/site path/private-gone")
        );
    }

    #[test]
    fn distribution_and_module_init_order_follow_the_installed_version() {
        let temp = fixture();
        let etc = temp.path().join("etc");
        fs::write(etc.join("os-release"), "ID=ubuntu\nID_LIKE=debian\n").unwrap();
        fs::write(
            etc.join("dkms/framework.conf"),
            "dkms_tree=/srv/${running_distribution:-unset}/${addon_modules_dir:-none}",
        )
        .unwrap();
        for (v, tree) in [
            ((3, 0, 6), "/srv/debian/none"),
            ((3, 0, 7), "/srv/ubuntu/none"),
            ((3, 4, 5), "/srv/ubuntu/none"),
        ] {
            assert_eq!(resolve(temp.path(), v).unwrap(), Path::new(tree));
        }
        fs::create_dir(etc.join("sysconfig")).unwrap();
        fs::write(etc.join("sysconfig/module-init-tools"),
            "ADDON_MODULES_DIR=site\nif [[ $running_distribution == ubuntu ]]; then running_distribution=seen; fi").unwrap();
        assert_eq!(
            resolve(temp.path(), (3, 0, 10)).unwrap(),
            Path::new("/srv/unset/site")
        );
        assert_eq!(
            resolve(temp.path(), (3, 0, 11)).unwrap(),
            Path::new("/srv/seen/site")
        );
    }

    #[test]
    fn distribution_uses_legacy_lsb_or_vendor_os_release_as_appropriate() {
        let temp = fixture();
        let root = temp.path();
        fs::remove_file(root.join("etc/os-release")).unwrap();
        fs::write(root.join("etc/lsb-release"), "DISTRIB_ID=CentOS").unwrap();
        fs::create_dir_all(root.join("usr/lib")).unwrap();
        fs::write(root.join("usr/lib/os-release"), "ID=fixture\nID_LIKE=arch").unwrap();
        fs::write(
            root.join("etc/dkms/framework.conf"),
            "dkms_tree=/srv/${running_distribution:-unset}",
        )
        .unwrap();
        for (v, tree) in [
            ((3, 0, 10), "/srv/rhel"),
            ((3, 0, 12), "/srv/unset"),
            ((3, 0, 13), "/srv/arch"),
        ] {
            assert_eq!(resolve(root, v).unwrap(), Path::new(tree));
        }
        fs::remove_file(root.join("usr/lib/os-release")).unwrap();
        assert!(resolve(root, (3, 4, 5)).is_err());
    }
}
