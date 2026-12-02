use super::*;
use crate::Error;
use std::fs;

fn target(kernel: &str) -> dkms::DkmsTarget<'_> {
    dkms::DkmsTarget {
        kernel,
        arch: "x86_64",
    }
}

fn dkms_output(ok: bool, stdout: &str) -> std::process::Output {
    use std::os::unix::process::ExitStatusExt;
    std::process::Output {
        status: std::process::ExitStatus::from_raw(if ok { 0 } else { 1 << 8 }),
        stdout: stdout.as_bytes().to_vec(),
        stderr: if ok {
            Vec::new()
        } else {
            b"mock failure".to_vec()
        },
    }
}

#[test]
fn dkms_build_failure_does_not_replace_or_unload_the_previous_module() {
    let mut commands = Vec::new();
    let result = dkms::replace_dkms_version(
        "new",
        None,
        target("kernel-new"),
        |bin, args| {
            commands.push(format!("{bin} {}", args.join(" ")));
            Ok(dkms_output(false, ""))
        },
        |_| panic!("a failed build must never reach fallback verification"),
        || panic!("a failed build must never reach activation"),
    );
    assert!(result.unwrap_err().to_string().contains("dkms build"));
    assert_eq!(
        commands,
        ["dkms build -m ryzen_smu -v new -k kernel-new -a x86_64"]
    );
}

#[test]
fn replacing_an_untracked_working_module_requires_a_known_fallback() {
    let status = "ryzen_smu/old, kernel-old, x86_64: installed\n";
    assert!(dkms::previous_for_replacement(true, Some(status), target("kernel-new")).is_err());
    assert_eq!(
        dkms::previous_for_replacement(true, Some(status), target("kernel-old")).unwrap(),
        Some("old"),
    );
    assert_eq!(
        dkms::previous_for_replacement(false, None, target("kernel-new")).unwrap(),
        None
    );
}

#[test]
fn cleanup_never_removes_candidates_installed_on_another_kernel() {
    let fixture = tempfile::tempdir().unwrap();
    let candidate = fixture.path().join("candidate");
    fs::create_dir(&candidate).unwrap();
    let result = dkms::discard_unused_candidate("candidate", &candidate, |_, args| {
        assert_eq!(args[0], "status");
        Ok(dkms_output(
            true,
            "ryzen_smu/candidate, other-kernel, x86_64: installed\n",
        ))
    });
    assert!(result.unwrap_err().to_string().contains("still installed"));
    assert!(candidate.is_dir());
}

#[test]
fn driver_staging_directory_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let parent = cmd::trusted_temp_parent().unwrap();
    let path = cmd::make_temp_dir("zensmu-test").unwrap();
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    fs::remove_dir(&path).unwrap();
    assert_eq!(path.parent(), Some(parent.as_path()));
    assert_eq!(mode & 0o777, 0o700);
}

#[test]
fn temporary_parent_rejects_rewritable_ancestors_and_symlinks() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let fixture = tempfile::tempdir_in(cmd::trusted_temp_parent().unwrap()).unwrap();
    let uid = unsafe { libc::geteuid() };
    let ancestor = fixture.path().join("ancestor");
    let parent = ancestor.join("private tmp");
    fs::create_dir_all(&parent).unwrap();
    assert!(cmd::check_temp_parent(&parent, uid).is_ok());
    fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(cmd::check_temp_parent(&parent, uid).is_err());
    fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o1777)).unwrap();
    assert!(cmd::check_temp_parent(&parent, uid).is_ok());
    let alias = fixture.path().join("alias");
    symlink(&parent, &alias).unwrap();
    assert!(cmd::check_temp_parent(&alias, uid).is_err());
}

#[test]
fn unsafe_temp_override_uses_only_a_validated_fallback() {
    let fixture = tempfile::tempdir_in(cmd::trusted_temp_parent().unwrap()).unwrap();
    let uid = unsafe { libc::geteuid() };
    let invalid = fixture.path().join("missing");
    assert_eq!(
        cmd::select_temp_parent(&invalid, fixture.path(), uid).unwrap(),
        fixture.path()
    );
    assert_eq!(
        cmd::select_temp_parent(fixture.path(), &invalid, uid).unwrap(),
        fixture.path()
    );
    assert!(cmd::select_temp_parent(&invalid, &invalid, uid).is_err());
}

#[test]
fn retry_removes_sources_only_after_confirming_registration_is_absent() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let tree = fixture.path().join("registry");
    fs::create_dir(&tree).unwrap();
    let registration = tree.join("ryzen_smu/old");
    fs::create_dir_all(&registration).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(source.join(ZENSMU_MANAGED_MARKER), "old").unwrap();
    let attempt = |status_ok| {
        dkms::remove_dkms_tree_with_registry(
            "old",
            &source,
            true,
            || Ok(tree.clone()),
            &mut |_, args| Ok(dkms_output(args[0] == "status" && status_ok, "")),
        )
    };
    assert!(
        attempt(true).is_err(),
        "empty status cannot disown a broken registration"
    );
    fs::remove_dir(registration).unwrap();
    assert!(attempt(false).is_err());
    assert!(source.is_dir());
    fs::remove_file(source.join(ZENSMU_MANAGED_MARKER)).unwrap();
    assert!(
        attempt(true).is_err(),
        "an unregistered external tree must be preserved"
    );
    fs::write(source.join(ZENSMU_MANAGED_MARKER), "old").unwrap();
    attempt(true).unwrap();
    assert!(!source.exists());
}

#[test]
fn failed_dkms_removal_keeps_sources() {
    let source = tempfile::tempdir().unwrap();
    let marker = source.path().join(ZENSMU_MANAGED_MARKER);
    fs::write(&marker, "old").unwrap();
    let registry = tempfile::tempdir().unwrap();
    let result = dkms::remove_dkms_tree_with_registry(
        "old",
        source.path(),
        false,
        || Ok(registry.path().to_owned()),
        &mut |command, args| {
            assert_eq!(command, "dkms");
            assert!(matches!(args[0], "remove" | "status"));
            Ok(dkms_output(false, ""))
        },
    );
    assert!(result.unwrap_err().to_string().contains("mock failure"));
    assert!(marker.is_file());
}

#[test]
fn successful_dkms_remove_requires_the_exact_registration_to_disappear() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("external-source");
    let tree = fixture.path().join("configured registry");
    let registration = tree.join("ryzen_smu/old");
    let unrelated = tree.join("ryzen_smu/other");
    fs::create_dir(&source).unwrap();
    fs::create_dir_all(&registration).unwrap();
    fs::create_dir_all(&unrelated).unwrap();
    for remove_registration in [false, true] {
        let result = dkms::remove_dkms_tree_with_registry(
            "old",
            &source,
            true,
            || Ok(tree.clone()),
            &mut |_, args| {
                assert_eq!(args[0], "remove");
                assert!(args
                    .windows(2)
                    .any(|arg| arg == ["--dkmstree", tree.to_str().unwrap()]));
                if remove_registration {
                    fs::remove_dir(&registration).unwrap();
                }
                Ok(dkms_output(true, ""))
            },
        );
        if remove_registration {
            result.unwrap();
            assert!(
                !source.exists(),
                "explicit removal can clean registered external sources"
            );
        } else {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("could not confirm deregistration"));
            assert!(source.is_dir());
        }
        assert!(unrelated.is_dir());
    }
}

#[test]
fn source_replacement_during_deregistration_is_kept_even_with_force() {
    for (force, has_marker) in [(false, true), (true, false)] {
        let fixture = tempfile::tempdir().unwrap();
        let original = fixture.path().join("old-sources");
        let source = fixture.path().join("source");
        let tree = fixture.path().join("registry");
        let registration = tree.join("ryzen_smu/old");
        fs::create_dir_all(&registration).unwrap();
        fs::create_dir(&source).unwrap();
        if has_marker {
            fs::write(source.join(ZENSMU_MANAGED_MARKER), "old").unwrap();
        }
        fs::write(source.join("drv.c"), "original payload").unwrap();
        let result = dkms::remove_dkms_tree_with_registry(
            "old",
            &source,
            force,
            || Ok(tree.clone()),
            &mut |_, args| {
                assert_eq!(args[0], "remove");
                fs::remove_dir(&registration).unwrap();
                fs::rename(&source, &original).unwrap();
                fs::create_dir(&source).unwrap();
                if has_marker {
                    fs::write(source.join(ZENSMU_MANAGED_MARKER), "old").unwrap();
                }
                fs::write(source.join("drv.c"), "replacement payload").unwrap();
                Ok(dkms_output(true, ""))
            },
        );
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("sources changed during removal"));
        assert_eq!(
            fs::read_to_string(source.join("drv.c")).unwrap(),
            "replacement payload"
        );
        assert_eq!(
            fs::read_to_string(original.join("drv.c")).unwrap(),
            "original payload"
        );
        assert!(!registration.exists());
        assert_eq!(fs::read_dir(fixture.path()).unwrap().count(), 3);
    }
}

#[test]
fn source_file_rewritten_in_place_is_kept() {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let tree = fixture.path().join("registry");
    let registration = tree.join("ryzen_smu/old");
    fs::create_dir_all(&registration).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(source.join(ZENSMU_MANAGED_MARKER), "old").unwrap();
    let contents = source.join("drv.c");
    fs::write(&contents, "original payload").unwrap();
    let result = dkms::remove_dkms_tree_with_registry(
        "old",
        &source,
        false,
        || Ok(tree.clone()),
        &mut |_, _| {
            fs::remove_dir(&registration).unwrap();
            fs::write(&contents, "payload from newer installation").unwrap();
            Ok(dkms_output(true, ""))
        },
    );
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("sources changed during removal"));
    assert_eq!(
        fs::read_to_string(contents).unwrap(),
        "payload from newer installation"
    );
}

#[test]
fn managed_removal_refuses_a_source_that_lost_ownership_before_dkms_runs() {
    let fixture = tempfile::tempdir().unwrap();
    let result = dkms::remove_dkms_tree_with_registry(
        "old",
        fixture.path(),
        false,
        || panic!("do not touch the registry for an unmanaged source"),
        &mut |_, _| panic!("do not issue a DKMS command for an unmanaged source"),
    );
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("kept external DKMS sources"));
    assert!(fixture.path().is_dir());
}

#[test]
fn removal_checks_the_loaded_build_and_the_exact_registered_target() {
    let targets = vec![("managed".to_string(), "/fixture/src".into())];
    let status = "ryzen_smu/managed, kernel-new, x86_64: installed\n";
    let installed = |_: &str| Some("known-build".to_string());
    assert!(dkms::owns_running_dkms_module(
        Some(status),
        target("kernel-new"),
        &targets,
        Some("known-build"),
        installed
    ));
    assert!(!dkms::owns_running_dkms_module(
        Some(status),
        target("kernel-new"),
        &targets,
        Some("external-build"),
        installed
    ));
    assert!(!dkms::owns_running_dkms_module(
        Some(status),
        target("kernel-new"),
        &[],
        Some("known-build"),
        |_| panic!("an unrelated registration cannot own the running module")
    ));
}

#[test]
fn dkms_rollback_reconciles_live_and_disk_state_even_when_the_dkms_hook_loaded_first() {
    use dkms::{BuildProbe, PreviousDkmsBuild};
    use std::cell::{Cell, RefCell};

    for (failure, initial_live) in [
        ("activate", Some("old")),
        ("fallback-without-sysfs", Some("old")),
        ("hook-then-depmod", Some("old")),
        ("hook-then-depmod", None),
        ("foreign", Some("old")),
    ] {
        let disk = Cell::new(Some("old"));
        let live = Cell::new(initial_live);
        let previous = PreviousDkmsBuild {
            version: "old",
            id: "old".into(),
            was_loaded: initial_live.is_some(),
            had_interface: initial_live.is_some(),
        };
        let unloads = RefCell::new(Vec::new());
        let result = dkms::replace_dkms_version(
            "candidate",
            Some(&previous),
            target("kernel-new"),
            |bin, args| {
                if bin == "dkms" {
                    assert!(args.windows(2).any(|arg| arg == ["-k", "kernel-new"]));
                    assert!(args.windows(2).any(|arg| arg == ["-a", "x86_64"]));
                }
                match (bin, args[0]) {
                    ("dkms", "build") => {}
                    ("dkms", "status") => {
                        let status = disk.get().map_or_else(String::new, |version| format!(
                            "ryzen_smu/other, kernel-new, i686: installed\nryzen_smu/{version}, kernel-new, x86_64: installed\n"
                        ));
                        return Ok(dkms_output(true, &status));
                    }
                    ("dkms", "install") if args[4] == "candidate" => {
                        disk.set(Some("candidate"));
                        if matches!(failure, "hook-then-depmod" | "fallback-without-sysfs") {
                            live.set(Some("candidate"));
                            disk.set(None);
                            return Ok(dkms_output(false, ""));
                        }
                        if failure == "foreign" {
                            live.set(Some("foreign"));
                        }
                    }
                    ("dkms", "install") => {
                        assert_eq!(args[4], "old");
                        assert_ne!(
                            live.get(),
                            Some("candidate"),
                            "unload the failed candidate using its retained ID"
                        );
                        disk.set(Some("old"));
                        if failure == "fallback-without-sysfs" {
                            live.set(Some("old"));
                        }
                    }
                    ("modprobe", "-r") => {
                        unloads
                            .borrow_mut()
                            .push(live.get().expect("only a present module can be unloaded"));
                        live.set(None);
                    }
                    _ => panic!("unexpected command {bin} {args:?}"),
                }
                Ok(dkms_output(true, ""))
            },
            |probe| {
                Ok(match probe {
                    BuildProbe::Retained("candidate") => Some("candidate"),
                    BuildProbe::Resolved => disk.get(),
                    BuildProbe::Running => live.get(),
                    _ => panic!("unexpected probe {probe:?}"),
                }
                .map(str::to_owned))
            },
            || {
                let expected = disk.get().expect("verified disk before activation");
                if failure == "fallback-without-sysfs" && expected == "old" {
                    assert_eq!(live.get(), Some("old"));
                    return Err(Error::DriverNotLoaded {
                        path: "mock missing sysfs".into(),
                    });
                }
                assert!(live.get().is_none() || live.get() == Some(expected));
                live.set(Some(expected));
                if expected == "candidate" {
                    Err(Error::InvalidInput("candidate did not start".into()))
                } else {
                    Ok(())
                }
            },
        );
        let message = result.unwrap_err().to_string();
        assert_eq!(disk.get(), Some("old"), "{failure}: {message}");
        if failure == "fallback-without-sysfs" {
            assert_eq!(live.get(), Some("old"));
            assert!(
                message.contains("live recovery did not complete"),
                "{message}"
            );
            assert!(message.contains("mock missing sysfs"), "{message}");
        } else if failure == "foreign" {
            assert_eq!(live.get(), Some("foreign"));
            assert!(unloads.borrow().is_empty());
            assert!(
                message.contains("live recovery did not complete"),
                "{message}"
            );
            assert!(!message.contains("preserved previous"), "{message}");
        } else {
            assert_eq!(live.get(), initial_live, "{failure}: {message}");
            assert!(unloads.borrow().contains(&"candidate"));
            assert!(
                message.contains("preserved previous ryzen_smu/old"),
                "{message}"
            );
        }
    }
}

#[test]
fn fresh_dkms_install_verifies_running_identity_and_preserves_a_real_load_error() {
    use dkms::BuildProbe;
    use std::cell::Cell;

    for outcome in ["candidate", "foreign", "MOK"] {
        let installed = Cell::new(false);
        let live = Cell::new(None);
        let result = dkms::replace_dkms_version(
            "candidate",
            None,
            target("kernel-new"),
            |bin, args| {
                assert_eq!(bin, "dkms", "must never unload a foreign or absent module");
                match args[0] {
                    "build" => {}
                    "install" => installed.set(true),
                    "status" if installed.get() => {
                        return Ok(dkms_output(
                            true,
                            "ryzen_smu/candidate, kernel-new, x86_64: installed\n",
                        ));
                    }
                    "status" => {}
                    _ => panic!("unexpected command {args:?}"),
                }
                Ok(dkms_output(true, ""))
            },
            |probe| {
                Ok(match probe {
                    BuildProbe::Retained("candidate") => Some("candidate"),
                    BuildProbe::Resolved => installed.get().then_some("candidate"),
                    BuildProbe::Running => live.get(),
                    _ => panic!("unexpected probe {probe:?}"),
                }
                .map(str::to_owned))
            },
            || {
                if outcome == "MOK" {
                    return Err(Error::DriverNotLoaded {
                        path: "test MOK hint".into(),
                    });
                }
                live.set(Some(outcome));
                Ok(())
            },
        );
        assert!(installed.get());
        match outcome {
            "candidate" => result.unwrap(),
            "foreign" => assert!(result
                .unwrap_err()
                .to_string()
                .contains("loaded module does not match")),
            _ => assert!(
                matches!(result, Err(Error::DriverNotLoaded { path }) if path == "test MOK hint")
            ),
        }
    }
}

#[test]
fn release_install_requires_the_dkms_checksum_asset() {
    let json = r#"{"assets":[
        {"name":"ryzen-smu-dkms_0.2.1_all.deb","browser_download_url":"https://example.invalid/driver.deb"},
        {"name":"SHA256SUMS.txt","browser_download_url":"https://example.invalid/other-sums"}
    ]}"#;
    let error = select_release_assets(json, ".deb").unwrap_err();
    assert!(error.to_string().contains(RYZEN_SMU_CHECKSUMS_ASSET));
}

#[test]
fn release_package_version_uses_the_official_driver_asset_names() {
    assert_eq!(
        package::package_dkms_version("ryzen-smu-dkms_0.3.0_all.deb"),
        Some("0.3.0")
    );
    assert_eq!(
        package::package_dkms_version("ryzen-smu-dkms-0.3.0-1.noarch.rpm"),
        Some("0.3.0")
    );
    assert_eq!(package::package_dkms_version("ryzen-smu-dkms.deb"), None);
}

#[test]
fn release_package_requires_the_running_build_to_match_the_retained_dkms_build() {
    let status = "ryzen_smu/old, kernel-new, x86_64: installed\n";
    let installed_build = |version: &str| {
        assert_eq!(version, "old");
        Some("old-build".into())
    };
    for running in [None, Some("external-build")] {
        let error = package::verify_package_fallback(
            Some(status),
            target("kernel-new"),
            running,
            installed_build,
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("does not match the retained DKMS build"));
    }
    assert!(package::verify_package_fallback(
        Some(status),
        target("kernel-new"),
        Some("old-build"),
        installed_build,
    )
    .is_ok());
    assert!(package::verify_package_fallback(
        Some(status),
        target("kernel-new"),
        Some("old-build"),
        |_| None,
    )
    .is_err());
}

#[test]
fn parses_major_linux_distros_from_os_release() {
    let (fam, name) = parse_os_release(
        "NAME=\"CachyOS Linux\"\nID=cachyos\nID_LIKE=arch\nPRETTY_NAME=\"CachyOS\"\n",
    );
    assert_eq!(fam, DistroFamily::Arch);
    assert_eq!(name, "CachyOS");

    let (fam, name) =
        parse_os_release("ID=ubuntu\nID_LIKE=debian\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\n");
    assert_eq!(fam, DistroFamily::Debian);
    assert_eq!(name, "Ubuntu 24.04.1 LTS");

    let (fam, _) = parse_os_release("ID=fedora\nPRETTY_NAME=\"Fedora Linux 41\"\n");
    assert_eq!(fam, DistroFamily::Fedora);

    let (fam, _) = parse_os_release(
        "ID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\"\nPRETTY_NAME=\"openSUSE Tumbleweed\"\n",
    );
    assert_eq!(fam, DistroFamily::OpenSuse);

    let (fam, _) = parse_os_release("ID=nixos\nPRETTY_NAME=\"NixOS 25.05\"\n");
    assert_eq!(fam, DistroFamily::Other);
}

#[test]
fn selects_deb_and_rpm_assets_from_release_json() {
    let json = r#"{
        "tag_name": "v0.2.1",
        "assets": [
            {"name": "zensmu_0.2.1_amd64.deb", "browser_download_url": "https://example.invalid/zensmu.deb"},
            {"name": "ryzen-smu-dkms_0.1.7.r191.gd298366_all.deb", "browser_download_url": "https://example.invalid/ryzen-smu-dkms.deb"},
            {"name": "ryzen-smu-dkms-0.1.7.r191.gd298366-1.noarch.rpm", "browser_download_url": "https://example.invalid/ryzen-smu-dkms.rpm"},
            {"name": "ryzen-smu-dkms.SHA256SUMS.txt", "browser_download_url": "https://example.invalid/sums.txt"}
        ]
    }"#;

    let (deb, sums) = select_release_assets(json, ".deb").unwrap();
    assert_eq!(deb, "https://example.invalid/ryzen-smu-dkms.deb");
    assert_eq!(sums, "https://example.invalid/sums.txt");

    let (rpm, sums) = select_release_assets(json, ".rpm").unwrap();
    assert_eq!(rpm, "https://example.invalid/ryzen-smu-dkms.rpm");
    assert_eq!(sums, "https://example.invalid/sums.txt");
}

#[test]
fn parses_sha256sum_entries_accurately() {
    let h1 = "a".repeat(64);
    let h2 = "b".repeat(64);
    let txt =
        format!("{h1}  ryzen-smu-dkms_0.1.7_all.deb\n{h2} *ryzen-smu-dkms-0.1.7-1.noarch.rpm\n");
    assert_eq!(
        parse_sha256_for_filename(&txt, "ryzen-smu-dkms_0.1.7_all.deb").as_deref(),
        Some(h1.as_str())
    );
    assert_eq!(
        parse_sha256_for_filename(&txt, "ryzen-smu-dkms-0.1.7-1.noarch.rpm").as_deref(),
        Some(h2.as_str())
    );
    assert!(parse_sha256_for_filename(&txt, "other.deb").is_none());
}

#[test]
fn recommended_command_adapts_to_driver_state_and_distro() {
    assert_eq!(
        recommended_driver_command(true, true, DistroFamily::Debian),
        "zensmu doctor"
    );
    assert_eq!(
        recommended_driver_command(false, true, DistroFamily::Debian),
        "sudo zensmu driver load"
    );
    for fam in [
        DistroFamily::Arch,
        DistroFamily::Debian,
        DistroFamily::Fedora,
        DistroFamily::OpenSuse,
        DistroFamily::Other,
    ] {
        assert_eq!(
            recommended_driver_command(false, false, fam),
            "sudo zensmu driver install"
        );
    }
}

#[test]
fn dkms_prereq_command_targets_distro_headers_and_pkgbase() {
    let (bin, args) =
        dkms_prereq_command(DistroFamily::Debian, "6.8.0-45-generic", None, false).unwrap();
    assert_eq!(bin, "apt-get");
    assert!(args.contains(&"dkms".to_string()));
    assert!(args.contains(&"linux-headers-6.8.0-45-generic".to_string()));
    assert!(!args.contains(&"git".to_string()));

    let (bin, args) =
        dkms_prereq_command(DistroFamily::Fedora, "6.12.5-200.fc41.x86_64", None, true).unwrap();
    assert_eq!(bin, "dnf");
    assert!(args.contains(&"kernel-devel-6.12.5-200.fc41.x86_64".to_string()));
    assert!(args.contains(&"git".to_string()));

    let (bin, args) = dkms_prereq_command(
        DistroFamily::Arch,
        "7.3.6-1-cachyos-bore",
        Some("linux-cachyos-bore"),
        false,
    )
    .unwrap();
    assert_eq!(bin, "pacman");
    assert!(args.contains(&"linux-cachyos-bore-headers".to_string()));
    assert!(args.contains(&"dkms".to_string()));

    let (bin, args) =
        dkms_prereq_command(DistroFamily::OpenSuse, "6.12.0-default", None, false).unwrap();
    assert_eq!(bin, "zypper");
    assert!(args.contains(&"kernel-default-devel".to_string()));

    assert!(dkms_prereq_command(DistroFamily::Other, "6.12.0", None, true).is_none());
}

#[test]
fn finds_only_zensmu_managed_dkms_trees_unless_all_requested() {
    let dir = tempfile::tempdir().unwrap();
    let ext = dir.path().join("ryzen_smu-191.d298366");
    let managed = dir.path().join("ryzen_smu-0.1.7.r191.gd298366");
    let other = dir.path().join("other_mod-1.0");
    fs::create_dir_all(&ext).unwrap();
    fs::create_dir_all(&managed).unwrap();
    fs::create_dir_all(&other).unwrap();
    fs::write(managed.join(ZENSMU_MANAGED_MARKER), "0.1.7.r191.gd298366\n").unwrap();

    let only_managed = find_managed_dkms_versions(dir.path());
    assert_eq!(only_managed.len(), 1);
    assert_eq!(only_managed[0].0, "0.1.7.r191.gd298366");

    let all = find_all_ryzen_smu_dkms_versions(dir.path());
    assert_eq!(all.len(), 2);
}

#[test]
fn renders_valid_dkms_conf() {
    let conf = render_dkms_conf("0.1.7.r191.gd298366");
    assert!(conf.contains("PACKAGE_NAME=\"ryzen_smu\""));
    assert!(conf.contains("PACKAGE_VERSION=\"0.1.7.r191.gd298366\""));
    assert!(conf.contains("BUILT_MODULE_NAME[0]=\"ryzen_smu\""));
    assert!(conf.contains("AUTOINSTALL=\"yes\""));
}

#[test]
fn parses_secure_boot_efivar_and_mokutil_output() {
    // 4-byte EFI attribute header + payload byte
    assert_eq!(
        parse_secure_boot_efivar(&[0x06, 0x00, 0x00, 0x00, 0x01]),
        Some(true)
    );
    assert_eq!(
        parse_secure_boot_efivar(&[0x06, 0x00, 0x00, 0x00, 0x00]),
        Some(false)
    );
    assert_eq!(
        parse_secure_boot_efivar(&[0x06, 0x00, 0x00, 0x00, 0x02]),
        None
    );
    assert_eq!(parse_secure_boot_efivar(&[0x06, 0x00, 0x00, 0x00]), None);
    assert_eq!(parse_secure_boot_efivar(&[]), None);

    assert_eq!(parse_mokutil_sb_state("SecureBoot enabled\n"), Some(true));
    assert_eq!(
        parse_mokutil_sb_state("SecureBoot disabled\nPlatform is in Setup Mode\n"),
        Some(false)
    );
    assert_eq!(
        parse_mokutil_sb_state("EFI variables are not supported on this system\n"),
        None
    );
}

#[test]
fn parses_kernel_lockdown_modes() {
    assert_eq!(
        parse_lockdown_mode("[none] integrity confidentiality\n").as_deref(),
        Some("none")
    );
    assert_eq!(
        parse_lockdown_mode("none [integrity] confidentiality\n").as_deref(),
        Some("integrity")
    );
    assert_eq!(
        parse_lockdown_mode("none integrity [confidentiality]").as_deref(),
        Some("confidentiality")
    );
    assert_eq!(parse_lockdown_mode("none integrity confidentiality"), None);
    assert_eq!(parse_lockdown_mode("[]"), None);
    assert_eq!(parse_lockdown_mode("[unclosed"), None);
    assert_eq!(parse_lockdown_mode(""), None);
}

#[test]
fn computes_blocks_unsigned_modules_and_remediation_hint() {
    let disabled = secure_boot_status_from(Some(false), Some("none".into()));
    assert!(!disabled.blocks_unsigned_modules);
    assert!(disabled.hint.is_none());

    let unknown = secure_boot_status_from(None, None);
    assert!(!unknown.blocks_unsigned_modules);
    assert!(unknown.hint.is_none());

    let sb_only = secure_boot_status_from(Some(true), Some("none".into()));
    assert!(sb_only.blocks_unsigned_modules);
    assert!(sb_only
        .hint
        .as_deref()
        .unwrap()
        .contains("mokutil --import"));

    let integrity_only = secure_boot_status_from(Some(false), Some("integrity".into()));
    assert!(integrity_only.blocks_unsigned_modules);
    assert!(integrity_only
        .hint
        .as_deref()
        .unwrap()
        .contains("integrity"));

    let confidentiality = secure_boot_status_from(None, Some("confidentiality".into()));
    assert!(confidentiality.blocks_unsigned_modules);
    assert!(confidentiality
        .hint
        .as_deref()
        .unwrap()
        .contains("confidentiality"));

    let both = secure_boot_status_from(Some(true), Some("integrity".into()));
    assert!(both.blocks_unsigned_modules);
    let hint = both.hint.as_deref().unwrap();
    assert!(hint.contains("Secure Boot"));
    assert!(hint.contains("integrity"));
    assert!(hint.contains("mokutil --import"));

    // Verify DriverStatus JSON backwards compatibility when `secure_boot` is omitted
    let legacy_json = r#"{
        "sysfs_path": "/sys/kernel/ryzen_smu_drv",
        "loaded": false,
        "module_installed": true,
        "dkms_installed": true,
        "autoload_configured": false,
        "kernel_release": "6.12.0",
        "distro_family": "fedora",
        "distro_name": "Fedora Linux 41",
        "summary": "not loaded",
        "recommended_command": "sudo zensmu driver load",
        "manual_commands": []
    }"#;
    let mut parsed: DriverStatus = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(parsed.secure_boot, SecureBootStatus::default());
    assert!(!format_driver_remediation_hint(&parsed).contains("mokutil"));

    parsed.secure_boot = both;
    let rem = format_driver_remediation_hint(&parsed);
    assert!(rem.contains("Secure Boot"));
    assert!(rem.contains("mokutil --import"));
}

#[test]
fn dkms_installed_version_parses_dkms_2_8_and_3_x_formats() {
    let dkms_2_8 = concat!(
        "ryzen_smu, 0.2.0, 5.15.0-112-generic, i686: installed\n",
        "ryzen_smu, 0.2.1, 5.15.0-112-generic, x86_64: built\n",
        "ryzen_smu, 0.2.2, 5.15.0-112-generic, x86_64: installed\n",
    );
    assert_eq!(
        dkms::installed_version_for_target(dkms_2_8, target("5.15.0-112-generic")),
        Some("0.2.2")
    );
    assert_eq!(
        dkms::previous_for_replacement(true, Some(dkms_2_8), target("5.15.0-112-generic")).unwrap(),
        Some("0.2.2")
    );

    let dkms_3_x = concat!(
        "ryzen_smu/0.2.0, 6.12.0-arch1, i686: installed\n",
        "ryzen_smu/0.2.2, 6.12.0-arch1, x86_64: installed (Original modules exist)\n",
    );
    assert_eq!(
        dkms::installed_version_for_target(dkms_3_x, target("6.12.0-arch1")),
        Some("0.2.2")
    );
}

#[test]
fn prune_unused_managed_versions_removes_stale_but_keeps_multi_kernel_and_external() {
    let fixture = tempfile::tempdir().unwrap();
    let usr_src = fixture.path();

    let active = usr_src.join("ryzen_smu-0.2.3");
    let stale = usr_src.join("ryzen_smu-0.2.1");
    let other_kernel = usr_src.join("ryzen_smu-0.2.2");
    let external = usr_src.join("ryzen_smu-external");
    for (dir, managed) in [
        (&active, true),
        (&stale, true),
        (&other_kernel, true),
        (&external, false),
    ] {
        fs::create_dir_all(dir).unwrap();
        if managed {
            fs::write(dir.join(ZENSMU_MANAGED_MARKER), "managed\n").unwrap();
        }
    }

    let mut commands = Vec::new();
    let registry = tempfile::tempdir().unwrap();
    let pruned =
        dkms::prune_unused_managed_versions(usr_src, registry.path(), "0.2.3", |bin, args| {
            commands.push(format!("{bin} {}", args.join(" ")));
            if args[0] == "status" {
                let ver = args[4];
                let stdout = match ver {
                    "0.2.1" => "ryzen_smu/0.2.1, 6.12.0, x86_64: built\n",
                    "0.2.2" => "ryzen_smu, 0.2.2, 6.6.0-lts, x86_64: installed\n",
                    _ => "",
                };
                Ok(dkms_output(true, stdout))
            } else {
                Ok(dkms_output(true, ""))
            }
        });

    assert_eq!(pruned, vec!["0.2.1".to_string()]);
    assert!(!stale.exists(), "stale managed version should be removed");
    assert!(active.is_dir(), "active version must remain");
    assert!(
        other_kernel.is_dir(),
        "version installed on another kernel must remain"
    );
    assert!(external.is_dir(), "unmanaged external version must remain");
    assert!(
        commands
            .iter()
            .any(|c| c.starts_with("dkms remove -m ryzen_smu -v 0.2.1 --all --dkmstree ")),
        "{commands:?}"
    );
    assert!(
        !commands
            .iter()
            .any(|c| c.contains("0.2.2") && c.contains("remove")),
        "{commands:?}"
    );
}

#[test]
fn pinned_driver_lockfile_is_well_formed() {
    let pinned = pinned_driver_release();
    assert_eq!(pinned.repo, RYZEN_SMU_GITHUB_REPO);
    assert!(!pinned.version.is_empty());
    assert_eq!(pinned.tag, format!("v{}", pinned.version));
    assert_eq!(pinned.commit.len(), 40);
    assert!(pinned.commit.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(pinned.src_sha256.len(), 64);
    assert!(pinned.src_sha256.chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn stage_dkms_tree_copies_all_headers_atomically_and_protects_external_trees() {
    let fixture = tempfile::tempdir().unwrap();
    let src = fixture.path().join("src_in");
    let usr_src = fixture.path().join("usr_src");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&usr_src).unwrap();

    // Include a new header (ryzen_smu_ioctl.h) and an unrelated file that should be skipped.
    fs::write(src.join("drv.c"), "int drv(void) { return 0; }\n").unwrap();
    fs::write(src.join("smu.c"), "int smu(void) { return 0; }\n").unwrap();
    fs::write(src.join("smu.h"), "#pragma once\n").unwrap();
    fs::write(src.join("ryzen_smu_ioctl.h"), "#pragma once\n").unwrap();
    fs::write(src.join("Makefile"), "VERSION := 0.3.0\n").unwrap();
    fs::write(src.join("LICENSE"), "GPL-2.0\n").unwrap();
    fs::write(src.join("README.md"), "ignored\n").unwrap();

    let (version, staged) = dkms::stage_dkms_tree_in(&usr_src, &src, "0.3.0").unwrap();
    assert_eq!(version, "0.3.0");
    assert_eq!(staged, usr_src.join("ryzen_smu-0.3.0"));
    for expected in [
        "drv.c",
        "smu.c",
        "smu.h",
        "ryzen_smu_ioctl.h",
        "Makefile",
        "LICENSE",
        "dkms.conf",
        ZENSMU_MANAGED_MARKER,
    ] {
        assert!(staged.join(expected).is_file(), "missing {expected}");
    }
    assert!(!staged.join("README.md").exists());
    let dkms_conf = fs::read_to_string(staged.join("dkms.conf")).unwrap();
    assert!(dkms_conf.contains("MAKE[0]=\"make TARGET=${kernelver}\""));

    let identical = dkms::stage_dkms_tree_in(&usr_src, &src, "0.3.0").unwrap();
    assert_eq!(identical, (version, staged.clone()));

    // Existing registrations may still be needed by another kernel.
    fs::write(src.join("extra_header.h"), "#pragma once\n").unwrap();
    let (rebuilt_version, restaged) = dkms::stage_dkms_tree_in(&usr_src, &src, "0.3.0").unwrap();
    assert!(rebuilt_version.starts_with("0.3.0.rebuild."));
    assert_eq!(
        restaged,
        usr_src.join(format!("ryzen_smu-{rebuilt_version}"))
    );
    assert!(!staged.join("extra_header.h").exists());
    assert!(restaged.join("extra_header.h").is_file());
    assert_eq!(
        fs::read_to_string(restaged.join("dkms.conf")).unwrap(),
        render_dkms_conf(&rebuilt_version)
    );
    assert!(!dkms::active_bundle_matches(&usr_src, &src, "0.3.0", "0.3.0").unwrap());
    assert!(dkms::active_bundle_matches(&usr_src, &src, "0.3.0", &rebuilt_version).unwrap());
    assert!(!dkms::active_bundle_matches(&usr_src, &src, "0.2.9", &rebuilt_version).unwrap());
    fs::write(restaged.join("extra_header.h"), "stale\n").unwrap();
    assert!(!dkms::active_bundle_matches(&usr_src, &src, "0.3.0", &rebuilt_version).unwrap());

    // External (unmanaged) directory must never be overwritten.
    let external = usr_src.join("ryzen_smu-0.3.0-ext");
    fs::create_dir_all(&external).unwrap();
    fs::write(external.join("drv.c"), "external\n").unwrap();
    assert!(has_external_dkms_tree(&usr_src));
    let err = dkms::stage_dkms_tree_in(&usr_src, &src, "0.3.0-ext").unwrap_err();
    assert!(err.to_string().contains("managed outside zensmu"), "{err}");
    assert_eq!(
        fs::read_to_string(external.join("drv.c")).unwrap(),
        "external\n"
    );

    fs::remove_file(src.join("smu.c")).unwrap();
    assert!(dkms::stage_dkms_tree_in(&usr_src, &src, "0.3.0").is_err());
    assert!(
        restaged.join("smu.c").is_file(),
        "the last complete tree must survive"
    );
    let incomplete = usr_src.join("ryzen_smu-0.3.0-incomplete");
    assert!(dkms::stage_dkms_tree_in(&usr_src, &src, "0.3.0-incomplete").is_err());
    assert!(
        !incomplete.exists(),
        "incomplete sources must never be published"
    );
}

#[test]
fn detects_native_vs_dkms_kernel_module_paths() {
    assert!(!is_native_kernel_module(None));
    assert!(!is_native_kernel_module(Some("")));
    assert!(!is_native_kernel_module(Some(
        "/lib/modules/6.12.0/updates/dkms/ryzen_smu.ko.zst"
    )));
    assert!(!is_native_kernel_module(Some(
        "/lib/modules/6.12.0/extra/ryzen_smu.ko"
    )));
    assert!(is_native_kernel_module(Some(
        "/lib/modules/7.3.6-cachyos/kernel/drivers/platform/x86/amd/ryzen_smu.ko.zst"
    )));
}

#[test]
fn thin_packaging_hooks_are_consistent_valid_shell_and_delegate_to_zensmu() {
    use std::process::Command;

    let arch_git = include_str!("../../../../packaging/arch/zensmu.install");
    let arch_bin = include_str!("../../../../packaging/arch/zensmu-bin/zensmu.install");
    let nfpm_post = include_str!("../../../../packaging/nfpm/postinstall.sh");
    let nfpm_pre = include_str!("../../../../packaging/nfpm/preremove.sh");
    let copr_spec = include_str!("../../../../packaging/copr/zensmu.spec");

    // Arch source and binary install hooks must stay identical (DRY).
    assert_eq!(arch_git, arch_bin);

    // All hooks delegate to `zensmu driver sync --hook` / `uninstall --hook`.
    for hook in [arch_git, nfpm_post, copr_spec] {
        assert!(hook.contains("driver sync --hook"));
    }
    for hook in [arch_git, nfpm_pre, copr_spec] {
        assert!(hook.contains("driver uninstall --hook"));
    }

    // Validate shell syntax for sh/bash hooks.
    let fixture = tempfile::Builder::new()
        .prefix("zensmu hook ")
        .tempdir()
        .unwrap();
    for (name, shell, content) in [
        ("postinstall.sh", "/bin/sh", nfpm_post),
        ("preremove.sh", "/bin/sh", nfpm_pre),
        ("zensmu.install", "/bin/bash", arch_git),
    ] {
        let p = fixture.path().join(name);
        fs::write(&p, content).unwrap();
        let out = Command::new(shell).arg("-n").arg(&p).output().unwrap();
        assert!(
            out.status.success(),
            "{name} syntax error: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
