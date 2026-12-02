use super::super::app::App;
use super::super::render::draw_ui;
use super::super::types::{FlashKind, MailboxState, ViewTab};
use super::super::UNPRIV_MAILBOX_NOTE;
use super::{buffer_text, mock_9700x};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use zensmu_core::recorder::{self, RecordFormat};

#[test]
fn renders_all_tabs_and_help_without_tty() {
    let (transport, hw) = mock_9700x();
    let mut app = App::new(500);
    app.poll_telemetry(&transport, &hw);
    app.refresh_mailbox(&transport, &hw);

    assert!(app.telemetry.is_some());
    assert!(app.co_state.as_loaded().is_some());
    assert!(app.shaper_state.as_loaded().is_some());
    assert!(app.pbo_state.as_loaded().is_some());

    for (w, h) in [(120u16, 36u16), (80, 24)] {
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();

        for tab in [
            ViewTab::Overview,
            ViewTab::ClocksVolts,
            ViewTab::CoShaper,
            ViewTab::Tune,
            ViewTab::TestSweep,
        ] {
            app.active_tab = tab;
            app.show_help = false;
            terminal.draw(|f| draw_ui(f, &app, &hw)).unwrap();
        }

        // Render Help overlay
        app.show_help = true;
        terminal.draw(|f| draw_ui(f, &app, &hw)).unwrap();
    }
}

#[test]
fn handles_unprivileged_mailbox_gracefully() {
    let (transport, hw) = mock_9700x();
    let mut app = App::new(1000);
    app.poll_telemetry(&transport, &hw);

    // Simulate unprivileged PermissionDenied state on all mailbox queries
    app.co_state = MailboxState::PermissionDenied;
    app.shaper_state = MailboxState::PermissionDenied;
    app.pbo_state = MailboxState::PermissionDenied;
    app.mailbox_note = Some(UNPRIV_MAILBOX_NOTE.to_string());

    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).unwrap();
    for tab in [
        ViewTab::Overview,
        ViewTab::ClocksVolts,
        ViewTab::CoShaper,
        ViewTab::Tune,
        ViewTab::TestSweep,
    ] {
        app.active_tab = tab;
        terminal.draw(|f| draw_ui(f, &app, &hw)).unwrap();
    }
}

#[test]
fn keybindings_navigate_pause_interval_help_and_quit() {
    let (transport, hw) = mock_9700x();
    let mut app = App::new(500);
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);

    assert_eq!(app.active_tab, ViewTab::Overview);
    assert!(!app.handle_key(press(KeyCode::Tab), &transport, &hw));
    assert_eq!(app.active_tab, ViewTab::ClocksVolts);
    assert!(!app.handle_key(press(KeyCode::Char('3')), &transport, &hw));
    assert_eq!(app.active_tab, ViewTab::CoShaper);
    assert!(!app.handle_key(press(KeyCode::BackTab), &transport, &hw));
    assert_eq!(app.active_tab, ViewTab::ClocksVolts);
    assert!(!app.handle_key(press(KeyCode::Char('1')), &transport, &hw));
    assert_eq!(app.active_tab, ViewTab::Overview);
    assert!(!app.handle_key(press(KeyCode::Char('t')), &transport, &hw));
    assert_eq!(app.active_tab, ViewTab::Tune);
    assert!(!app.handle_key(press(KeyCode::Char('1')), &transport, &hw));
    assert_eq!(app.active_tab, ViewTab::Overview);

    assert!(!app.paused);
    assert!(!app.handle_key(press(KeyCode::Char('p')), &transport, &hw));
    assert!(app.paused);

    assert!(!app.handle_key(press(KeyCode::Char('+')), &transport, &hw));
    assert_eq!(app.interval_ms, 600);
    assert!(!app.handle_key(press(KeyCode::Char('-')), &transport, &hw));
    assert_eq!(app.interval_ms, 500);

    assert!(!app.handle_key(press(KeyCode::Char('?')), &transport, &hw));
    assert!(app.show_help);
    assert!(!app.handle_key(press(KeyCode::Esc), &transport, &hw));
    assert!(!app.show_help);

    assert!(!app.handle_key(press(KeyCode::Char('r')), &transport, &hw));
    assert!(app.telemetry.is_some());
    assert!(app.co_state.as_loaded().is_some());

    assert!(app.handle_key(press(KeyCode::Char('q')), &transport, &hw));
    assert!(app.handle_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        &transport,
        &hw
    ));
}

#[test]
fn tui_recording_toggle_writes_and_saves_valid_csv() {
    let dir = tempfile::tempdir().unwrap();
    let (transport, hw) = mock_9700x();
    let mut app = App::new(500);
    // Explicitly unprivileged: telemetry recording must work without root!
    app.is_root = false;
    app.test_allow_writes = false;
    app.record_dir_override = Some(dir.path().to_path_buf());

    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);

    // Press 'w' to start recording in default CSV format
    assert!(!app.handle_key(press(KeyCode::Char('w')), &transport, &hw));
    assert!(app.recorder.is_some());
    assert!(app.record_started.is_some());
    let rec_path = app.recorder.as_ref().unwrap().path().to_path_buf();
    let (start_flash, start_kind) = app.active_flash().expect("recording start flash");
    assert_eq!(start_kind, FlashKind::Success);
    assert!(
        start_flash.contains("Recording telemetry (CSV) ->"),
        "unexpected start flash: {start_flash}"
    );

    // Pressing Shift+W while recording must not change format
    assert!(!app.handle_key(press(KeyCode::Char('W')), &transport, &hw));
    assert_eq!(app.record_format, RecordFormat::Csv);

    // Poll 3 telemetry samples while recording
    app.poll_telemetry(&transport, &hw);
    app.poll_telemetry(&transport, &hw);
    app.poll_telemetry(&transport, &hw);
    assert_eq!(app.recorder.as_ref().unwrap().stats().samples_written, 3);

    // Render UI and verify red REC badge and w:Rec keycap appear
    let backend = TestBackend::new(120, 36);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| draw_ui(f, &app, &hw)).unwrap();
    let rendered = buffer_text(&terminal);
    assert!(
        rendered.contains("● REC") && rendered.contains("(3)"),
        "expected REC badge with sample count in top bar:\n{rendered}"
    );
    assert!(
        rendered.contains("w:Rec"),
        "expected w:Rec keycap in footer:\n{rendered}"
    );

    // Press 'w' again (even from another tab!) to stop, flush, and save
    app.active_tab = ViewTab::Tune;
    assert!(!app.handle_key(press(KeyCode::Char('w')), &transport, &hw));
    assert!(app.recorder.is_none());
    assert!(app.record_started.is_none());
    let (stop_flash, stop_kind) = app.active_flash().expect("recording stop flash");
    assert_eq!(stop_kind, FlashKind::Success);
    assert!(
        stop_flash.contains("Saved 3 samples ->"),
        "unexpected stop flash: {stop_flash}"
    );

    // Verify saved CSV file contains header + 3 valid rows
    let content = std::fs::read_to_string(&rec_path).unwrap();
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 4, "expected CSV header + 3 rows:\n{content}");
    assert_eq!(lines[0], recorder::CSV_HEADER);
    let expected_cols = recorder::CSV_HEADER.split(',').count();
    for row in &lines[1..] {
        assert_eq!(row.split(',').count(), expected_cols);
        assert!(row.contains("granite-ridge"), "row missing codename: {row}");
    }

    // When idle, Shift+W cycles CSV -> JSONL -> PTS -> CSV
    assert!(!app.handle_key(press(KeyCode::Char('W')), &transport, &hw));
    assert_eq!(app.record_format, RecordFormat::Jsonl);
    assert!(!app.handle_key(press(KeyCode::Char('W')), &transport, &hw));
    assert_eq!(app.record_format, RecordFormat::Pts);
    assert!(!app.handle_key(press(KeyCode::Char('W')), &transport, &hw));
    assert_eq!(app.record_format, RecordFormat::Csv);
}

#[test]
fn tui_test_sweep_tab_controls_dry_run_modal_results_and_markdown_export() {
    use super::super::bench::{TuiBenchMsg, TuiTestMode};
    use std::sync::mpsc;
    use zensmu_core::bench::sweep::{SweepReport, SweepStepResult, SweepStepStatus};
    use zensmu_core::bench::{BenchReport, BenchWorkload, CoreBenchResult, CoreBenchStatus};

    let dir = tempfile::tempdir().unwrap();
    let md_path = dir.path().join("sweep-report.md");
    let (transport, hw) = mock_9700x();
    let mut app = App::new(500);
    app.test_allow_writes = true;
    app.bench.markdown_export_path_override = Some(md_path.clone());
    let press = |code| KeyEvent::new(code, KeyModifiers::NONE);

    // Jump to [5:Test & Sweep]
    assert!(!app.handle_key(press(KeyCode::Char('5')), &transport, &hw));
    assert_eq!(app.active_tab, ViewTab::TestSweep);
    assert_eq!(app.bench.mode, TuiTestMode::CoreCycler);

    // Cycle workload, duration, passes, stop-on-error in Core-Cycler mode
    assert!(!app.handle_key(press(KeyCode::Char('c')), &transport, &hw));
    assert_eq!(app.bench.workload, BenchWorkload::Integer);
    assert!(!app.handle_key(press(KeyCode::Char('d')), &transport, &hw));
    assert_eq!(app.bench.core_duration_secs, 30);
    assert!(!app.handle_key(press(KeyCode::Char('n')), &transport, &hw));
    assert_eq!(app.bench.passes, 2);
    assert!(!app.handle_key(press(KeyCode::Char('v')), &transport, &hw));
    assert!(!app.bench.stop_on_error);

    // Switch to Undervolt Sweep mode and adjust preset/duration/cooldown/keep
    assert!(!app.handle_key(press(KeyCode::Char('m')), &transport, &hw));
    assert_eq!(app.bench.mode, TuiTestMode::UndervoltSweep);
    assert!(!app.handle_key(press(KeyCode::Char('v')), &transport, &hw));
    assert_eq!(app.bench.sweep_preset_idx, 1);
    assert!(!app.handle_key(press(KeyCode::Char('d')), &transport, &hw));
    assert_eq!(app.bench.sweep_duration_secs, 60);
    assert!(!app.handle_key(press(KeyCode::Char('n')), &transport, &hw));
    assert_eq!(app.bench.sweep_cooldown_secs, 5);
    assert!(!app.handle_key(press(KeyCode::Char('k')), &transport, &hw));
    assert!(app.bench.keep_last_passed);

    // Press Enter -> must open dry-run confirmation modal first (never skip preview!)
    assert!(!app.handle_key(press(KeyCode::Enter), &transport, &hw));
    let modal = app
        .confirm_modal
        .as_ref()
        .expect("sweep dry-run modal must open on Enter");
    assert!(modal.title.contains("Undervolt Sweep"));
    assert_eq!(modal.ops.len(), 4); // Conservative preset: 0, -10, -15, -20
                                    // Cancel modal cleanly
    assert!(!app.handle_key(press(KeyCode::Esc), &transport, &hw));
    assert!(app.confirm_modal.is_none());

    // Deliver a completed SweepReport via channel and verify drain + render + Markdown export
    let (tx, rx) = mpsc::channel();
    app.bench.running = true;
    app.bench.rx = Some(rx);
    tx.send(TuiBenchMsg::SweepFinished(Ok(SweepReport {
        cpu_brand: Some("AMD Ryzen 7 9700X".into()),
        codename: "granite-ridge".into(),
        workload_label: "built-in all-core integer (60s, 16 thread(s))".into(),
        total_duration_secs: 125.0,
        passed: true,
        cancelled: false,
        dmesg_readable: true,
        last_passed_co: Some(-20),
        restored_state: Some("kept deepest passing CO -20 (--keep-last-passed)".into()),
        results: vec![SweepStepResult {
            step_index: 1,
            co_margin: -20,
            status: SweepStepStatus::Passed,
            exit_code: None,
            duration_secs: 60.0,
            iterations: Some(1200),
            peak_temp_c: Some(74.2),
            avg_temp_c: Some(72.0),
            peak_all_core_mhz: Some(5320.0),
            avg_all_core_mhz: Some(5260.0),
            peak_power_w: Some(88.0),
            avg_power_w: Some(86.4),
            mce_delta_corrected: 0,
            mce_delta_uncorrected: 0,
            new_mce_lines: Vec::new(),
            error: None,
        }],
    })))
    .unwrap();
    app.drain_bench_events(&transport, &hw);
    assert!(!app.bench.running);
    assert!(app.bench.sweep_report.is_some());

    // Render Sweep results at both 120x36 and 80x24
    for (w, h) in [(120u16, 36u16), (80, 24)] {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw_ui(f, &app, &hw)).unwrap();
        let text = buffer_text(&terminal);
        assert!(
            text.contains("Undervolt Sweep"),
            "missing sweep heading at {w}x{h}"
        );
        assert!(text.contains("-20"), "missing CO step -20 at {w}x{h}");
    }

    // Export Markdown via 'e'
    assert!(!app.handle_key(press(KeyCode::Char('e')), &transport, &hw));
    let md = std::fs::read_to_string(&md_path).unwrap();
    assert!(md.contains("| CO (all-core) |"));
    assert!(md.contains("-20"));

    // Workload completion and restoration are separate outcomes.
    let successful = app.bench.sweep_report.take().unwrap();
    let mut report = successful.clone();
    report.passed = false;
    report.restored_state = Some("failed to restore the previous CPU CO".into());
    let (tx, rx) = mpsc::channel();
    app.bench.rx = Some(rx);
    let snapshot = zensmu_core::session::capture_snapshot(&transport, &hw).unwrap();
    let rollback = zensmu_core::session::ConfirmationRollback::plan(&hw, &snapshot, &[]).unwrap();
    tx.send(TuiBenchMsg::SweepRecoveryFailed(
        report,
        std::sync::Arc::new(rollback),
    ))
    .unwrap();
    app.drain_bench_events(&transport, &hw);
    let (message, kind, _) = app.status_flash.as_ref().unwrap();
    assert_eq!(*kind, FlashKind::Error);
    assert_eq!(message, "failed to restore the previous CPU CO");
    assert!(app
        .bench
        .stop_and_join()
        .unwrap_err()
        .to_string()
        .contains(message));
    let (tx, rx) = mpsc::channel();
    app.bench.rx = Some(rx);
    tx.send(TuiBenchMsg::SweepFinished(Ok(successful))).unwrap();
    app.drain_bench_events(&transport, &hw);
    assert!(
        app.bench.stop_and_join().is_err(),
        "another completion cannot clear the original recovery error"
    );

    // Also render populated Core-Cycler report
    app.bench.mode = TuiTestMode::CoreCycler;
    app.bench.core_report = Some(BenchReport {
        codename: "granite-ridge".into(),
        workload: BenchWorkload::Integer,
        passes_completed: 1,
        total_duration_secs: 15.0,
        passed: true,
        cancelled: false,
        dmesg_readable: true,
        failed_cores: Vec::new(),
        results: vec![CoreBenchResult {
            pass: 1,
            core_index: 0,
            logical_cpu: 0,
            status: CoreBenchStatus::Passed,
            duration_secs: 15.0,
            iterations: 500,
            peak_freq_mhz: Some(5450.0),
            peak_temp_c: Some(68.0),
            peak_power_w: Some(55.0),
            min_voltage_v: None,
            max_voltage_v: None,
            mce_delta_corrected: 0,
            mce_delta_uncorrected: 0,
            new_mce_lines: Vec::new(),
            error: None,
        }],
    });
    let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
    terminal.draw(|f| draw_ui(f, &app, &hw)).unwrap();
    let text = buffer_text(&terminal);
    assert!(text.contains("P1 C0"));
    assert!(text.contains("PASS"));
}

#[test]
fn tui_responsive_across_ultra_narrow_standard_and_wide_terminals() {
    use super::super::bench::TuiTestMode;
    use zensmu_core::bench::sweep::{SweepReport, SweepStepResult, SweepStepStatus};

    let (transport, hw) = mock_9700x();
    let mut app = App::new(500);
    app.test_allow_writes = true;
    app.poll_telemetry(&transport, &hw);
    app.refresh_mailbox(&transport, &hw);
    app.bench.mode = TuiTestMode::UndervoltSweep;
    app.bench.sweep_report = Some(SweepReport {
        cpu_brand: Some("AMD Ryzen 7 9700X".into()),
        codename: "granite-ridge".into(),
        workload_label: "built-in all-core mixed (30s, 16 thread(s))".into(),
        total_duration_secs: 63.0,
        passed: true,
        cancelled: false,
        dmesg_readable: true,
        last_passed_co: Some(-20),
        restored_state: Some("restored pre-sweep SMU snapshot (1 op(s))".into()),
        results: vec![SweepStepResult {
            step_index: 1,
            co_margin: -20,
            status: SweepStepStatus::Passed,
            exit_code: None,
            duration_secs: 30.0,
            iterations: Some(900),
            peak_temp_c: Some(74.2),
            avg_temp_c: Some(72.0),
            peak_all_core_mhz: Some(5320.0),
            avg_all_core_mhz: Some(5260.0),
            peak_power_w: Some(88.0),
            avg_power_w: Some(86.4),
            mce_delta_corrected: 0,
            mce_delta_uncorrected: 0,
            new_mce_lines: Vec::new(),
            error: None,
        }],
    });

    for (w, h) in [(60u16, 18u16), (80, 24), (100, 30), (120, 36), (180, 48)] {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();

        for tab in [
            ViewTab::Overview,
            ViewTab::ClocksVolts,
            ViewTab::CoShaper,
            ViewTab::Tune,
            ViewTab::TestSweep,
        ] {
            app.active_tab = tab;
            app.show_help = false;
            terminal.draw(|f| draw_ui(f, &app, &hw)).unwrap();
            let text = buffer_text(&terminal);

            // Header must always show Tab 5 without clipping off the right edge.
            assert!(
                text.contains("[5:Tst]")
                    || text.contains("[5:Test]")
                    || text.contains("[5:Test & Sweep]"),
                "Tab 5 clipped from header at {w}x{h} on {tab:?}:\n{text}"
            );

            match tab {
                ViewTab::Overview => {
                    assert!(text.contains("PPT"), "missing PPT gauge at {w}x{h}");
                    assert!(text.contains("Tctl"), "missing Tctl gauge at {w}x{h}");
                    assert!(text.contains("FCLK"), "missing FCLK summary at {w}x{h}");
                }
                ViewTab::CoShaper => {
                    assert!(
                        text.contains("Rank"),
                        "CO table Rank column clipped at {w}x{h}:\n{text}"
                    );
                    assert!(
                        text.contains("Fused PPT"),
                        "Fused PBO table missing at {w}x{h}:\n{text}"
                    );
                }
                ViewTab::TestSweep => {
                    assert!(
                        text.contains("Post[k]:"),
                        "Sweep controls clipped Post[k] at {w}x{h}:\n{text}"
                    );
                    assert!(
                        text.contains("CE/UE") || text.contains("MCE Delta"),
                        "Sweep results MCE column clipped at {w}x{h}:\n{text}"
                    );
                }
                _ => {}
            }
        }

        // Help overlay must render cleanly at every size.
        app.show_help = true;
        terminal.draw(|f| draw_ui(f, &app, &hw)).unwrap();
    }
}
