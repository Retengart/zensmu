//! Background Core-Cycler (`zensmu test`) and Undervolt Sweep (`zensmu sweep`) runner for `zensmu top`.

use super::app::App;
use super::types::{ConfirmAction, ConfirmModal, FlashKind};
use crossterm::event::KeyCode;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use zensmu_core::bench::sweep::{
    self, format_sweep_markdown, SweepConfig, SweepProgress, SweepReport, SweepWorkload,
    DEFAULT_SWEEP_COOLDOWN_SECS, DEFAULT_SWEEP_DURATION_SECS, DEFAULT_SWEEP_INTERVAL_MS,
};
use zensmu_core::bench::{run_core_cycler, BenchConfig, BenchProgress, BenchReport, BenchWorkload};
use zensmu_core::hw::identity::HardwareContext;
use zensmu_core::session;
use zensmu_core::transport::SmuTransport;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TuiTestMode {
    CoreCycler,
    UndervoltSweep,
}

impl TuiTestMode {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::CoreCycler => "Core-Cycler",
            Self::UndervoltSweep => "Undervolt Sweep",
        }
    }

    pub(super) fn toggled(self) -> Self {
        match self {
            Self::CoreCycler => Self::UndervoltSweep,
            Self::UndervoltSweep => Self::CoreCycler,
        }
    }
}

pub(super) enum TuiBenchMsg {
    CoreProgress(BenchProgress),
    CoreFinished(Result<BenchReport, String>),
    SweepProgress(SweepProgress),
    SweepFinished(Result<SweepReport, String>),
    SweepRecoveryFailed(SweepReport, Arc<session::ConfirmationRollback>),
}

pub(super) struct TuiBenchState {
    worker: Option<thread::JoinHandle<()>>,
    pub(super) mode: TuiTestMode,
    pub(super) running: bool,
    pub(super) workload: BenchWorkload,
    // Core-Cycler settings
    pub(super) core_duration_secs: u64,
    pub(super) passes: u32,
    pub(super) stop_on_error: bool,
    // Undervolt Sweep settings
    pub(super) sweep_preset_idx: usize,
    pub(super) sweep_duration_secs: u64,
    pub(super) sweep_cooldown_secs: u64,
    pub(super) keep_last_passed: bool,
    // Live progress & last reports
    pub(super) core_progress: Option<BenchProgress>,
    pub(super) core_report: Option<BenchReport>,
    pub(super) sweep_progress: Option<SweepProgress>,
    pub(super) sweep_report: Option<SweepReport>,
    pub(super) error: Option<String>,
    sweep_exit_error: Option<String>,
    pending_rollback: Option<Arc<session::ConfirmationRollback>>,
    pub(super) stop_flag: Arc<AtomicBool>,
    pub(super) rx: Option<Receiver<TuiBenchMsg>>,
    #[cfg(test)]
    pub(super) markdown_export_path_override: Option<PathBuf>,
}

impl Default for TuiBenchState {
    fn default() -> Self {
        Self {
            mode: TuiTestMode::CoreCycler,
            running: false,
            workload: BenchWorkload::Mixed,
            core_duration_secs: 15,
            passes: 1,
            stop_on_error: true,
            sweep_preset_idx: 0,
            sweep_duration_secs: DEFAULT_SWEEP_DURATION_SECS,
            sweep_cooldown_secs: DEFAULT_SWEEP_COOLDOWN_SECS,
            keep_last_passed: false,
            core_progress: None,
            worker: None,
            core_report: None,
            sweep_progress: None,
            sweep_report: None,
            error: None,
            sweep_exit_error: None,
            pending_rollback: None,
            stop_flag: Arc::new(AtomicBool::new(false)),
            rx: None,
            #[cfg(test)]
            markdown_export_path_override: None,
        }
    }
}

impl TuiBenchState {
    fn record_sweep_exit(&mut self, event: &TuiBenchMsg) {
        match event {
            TuiBenchMsg::SweepRecoveryFailed(report, rollback)
                if self.pending_rollback.is_none() =>
            {
                self.pending_rollback = Some(rollback.clone());
                self.sweep_exit_error = Some(
                    report
                        .restored_state
                        .clone()
                        .unwrap_or_else(|| "Sweep recovery failed".into()),
                );
            }
            TuiBenchMsg::SweepFinished(Err(error)) if self.pending_rollback.is_none() => {
                self.sweep_exit_error = Some(error.clone())
            }
            TuiBenchMsg::SweepFinished(Ok(_)) if self.pending_rollback.is_none() => {
                self.sweep_exit_error = None
            }
            _ => {}
        }
    }

    pub(super) fn stop_and_join(&mut self) -> zensmu_core::Result<()> {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|_| {
                zensmu_core::Error::InvalidInput(
                    "test worker panicked; could not confirm recovery".into(),
                )
            })?;
        }
        if let Some(rx) = self.rx.take() {
            for event in rx.try_iter() {
                self.record_sweep_exit(&event);
            }
        }
        if let Some(error) = &self.sweep_exit_error {
            return Err(zensmu_core::Error::InvalidInput(error.clone()));
        }
        Ok(())
    }

    /// Return `(preset_name, co_steps)` for the currently selected sweep preset.
    pub(super) fn sweep_preset(&self, hw: &HardwareContext) -> (&'static str, Vec<i32>) {
        match self.sweep_preset_idx % 4 {
            0 => ("Safe default", sweep::default_co_steps(hw)),
            1 => ("Conservative", vec![0, -10, -15, -20]),
            2 => {
                let soft_min = hw.capabilities.co_bounds.map(|b| b.soft_min).unwrap_or(-25);
                let steps = [0, -5, -10, -15, -20, -25, -30]
                    .into_iter()
                    .filter(|&v| v >= soft_min)
                    .collect();
                ("Fine 5-step", steps)
            }
            _ => ("Deep (extreme)", vec![0, -15, -25, -30, -35, -40]),
        }
    }
}

impl Drop for TuiBenchState {
    fn drop(&mut self) {
        let _ = self.stop_and_join();
    }
}

fn cycle_workload(current: BenchWorkload) -> BenchWorkload {
    match current {
        BenchWorkload::Mixed => BenchWorkload::Integer,
        BenchWorkload::Integer => BenchWorkload::FloatingPoint,
        BenchWorkload::FloatingPoint => BenchWorkload::Cache,
        BenchWorkload::Cache => BenchWorkload::Mixed,
    }
}

fn cycle_u64(current: u64, options: &[u64]) -> u64 {
    let idx = options.iter().position(|&v| v == current).unwrap_or(0);
    options[(idx + 1) % options.len()]
}

impl App {
    pub(super) fn handle_bench_key(
        &mut self,
        code: KeyCode,
        transport: &dyn SmuTransport,
        hw: &HardwareContext,
    ) {
        if self.bench.running {
            match code {
                KeyCode::Char('s') | KeyCode::Char('S') | KeyCode::Esc => {
                    self.stop_active_bench();
                }
                _ => {}
            }
            return;
        }

        match code {
            KeyCode::Char('m') | KeyCode::Char('M') => {
                self.bench.mode = self.bench.mode.toggled();
                self.set_flash(format!("Test mode: {}", self.bench.mode.label()));
            }
            KeyCode::Char('c') => {
                self.bench.workload = cycle_workload(self.bench.workload);
                self.set_flash(format!("Workload: {}", self.bench.workload));
            }
            KeyCode::Char('d') => match self.bench.mode {
                TuiTestMode::CoreCycler => {
                    self.bench.core_duration_secs =
                        cycle_u64(self.bench.core_duration_secs, &[5, 15, 30, 60]);
                    self.set_flash(format!(
                        "Core-Cycler duration: {}s/core",
                        self.bench.core_duration_secs
                    ));
                }
                TuiTestMode::UndervoltSweep => {
                    self.bench.sweep_duration_secs =
                        cycle_u64(self.bench.sweep_duration_secs, &[10, 30, 60, 120]);
                    self.set_flash(format!(
                        "Sweep duration: {}s/step",
                        self.bench.sweep_duration_secs
                    ));
                }
            },
            KeyCode::Char('n') => match self.bench.mode {
                TuiTestMode::CoreCycler => {
                    self.bench.passes = match self.bench.passes {
                        1 => 2,
                        2 => 3,
                        _ => 1,
                    };
                    self.set_flash(format!("Core-Cycler passes: {}", self.bench.passes));
                }
                TuiTestMode::UndervoltSweep => {
                    self.bench.sweep_cooldown_secs =
                        cycle_u64(self.bench.sweep_cooldown_secs, &[0, 3, 5, 10]);
                    self.set_flash(format!(
                        "Sweep cooldown: {}s",
                        self.bench.sweep_cooldown_secs
                    ));
                }
            },
            KeyCode::Char('v') => match self.bench.mode {
                TuiTestMode::CoreCycler => {
                    self.bench.stop_on_error = !self.bench.stop_on_error;
                    self.set_flash(format!(
                        "Core-Cycler stop-on-error: {}",
                        if self.bench.stop_on_error {
                            "ON"
                        } else {
                            "OFF"
                        }
                    ));
                }
                TuiTestMode::UndervoltSweep => {
                    self.bench.sweep_preset_idx = (self.bench.sweep_preset_idx + 1) % 4;
                    let (name, steps) = self.bench.sweep_preset(hw);
                    let list = steps
                        .iter()
                        .map(|s| s.to_string())
                        .collect::<Vec<_>>()
                        .join(",");
                    self.set_flash(format!("Sweep preset: {name} [{list}]"));
                }
            },
            KeyCode::Char('k') if self.bench.mode == TuiTestMode::UndervoltSweep => {
                self.bench.keep_last_passed = !self.bench.keep_last_passed;
                self.set_flash(if self.bench.keep_last_passed {
                    "Post-sweep: keep deepest passing CO"
                } else {
                    "Post-sweep: restore pre-sweep snapshot"
                });
            }
            KeyCode::Char('x') => {
                self.allow_extreme = !self.allow_extreme;
                self.set_flash_kind(
                    if self.allow_extreme {
                        "Allow Extreme ON (hard bounds still enforced)"
                    } else {
                        "Allow Extreme OFF (soft floor enforced)"
                    },
                    if self.allow_extreme {
                        FlashKind::Warn
                    } else {
                        FlashKind::Info
                    },
                );
            }
            KeyCode::Char('e') => {
                self.save_sweep_markdown();
            }
            KeyCode::Char('g') | KeyCode::Enter => match self.bench.mode {
                TuiTestMode::CoreCycler => self.start_core_cycler(hw),
                TuiTestMode::UndervoltSweep => self.open_sweep_confirm_modal(transport, hw),
            },
            _ => {}
        }
    }

    pub(super) fn stop_active_bench(&mut self) {
        if self.bench.running {
            self.bench.stop_flag.store(true, Ordering::Relaxed);
            self.set_flash_kind("Stopping active test / sweep…", FlashKind::Warn);
        }
    }

    pub(super) fn start_core_cycler(&mut self, hw: &HardwareContext) {
        if self.bench.running {
            return;
        }
        let cfg = BenchConfig {
            cores: Vec::new(),
            duration_per_core_secs: self.bench.core_duration_secs,
            passes: self.bench.passes,
            workload: self.bench.workload,
            sample_interval_ms: 500,
            stop_on_error: self.bench.stop_on_error,
        };
        let hw_clone = hw.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let (tx, rx) = mpsc::channel();

        let worker_transport = self.worker_transport.clone();
        let spawned = thread::Builder::new()
            .name("zensmu-tui-bench".into())
            .spawn(move || {
                let transport = worker_transport.as_ref();
                let tx_prog = tx.clone();
                let res = run_core_cycler(transport, &hw_clone, &cfg, &stop_bg, |p| {
                    let _ = tx_prog.send(TuiBenchMsg::CoreProgress(p.clone()));
                })
                .map_err(|e| e.to_string());
                let _ = tx.send(TuiBenchMsg::CoreFinished(res));
            });

        match spawned {
            Ok(worker) => {
                self.bench.worker = Some(worker);
                self.bench.running = true;
                self.bench.core_progress = None;
                self.bench.core_report = None;
                self.bench.error = None;
                self.bench.stop_flag = stop_flag;
                self.bench.rx = Some(rx);
                self.set_flash_kind(
                    format!(
                        "Started unprivileged Core-Cycler ({}, {}s/core, {} pass(es))",
                        self.bench.workload, self.bench.core_duration_secs, self.bench.passes
                    ),
                    FlashKind::Info,
                );
            }
            Err(err) => {
                let msg = format!("Failed to start Core-Cycler thread: {err}");
                self.bench.error = Some(msg.clone());
                self.set_flash_kind(msg, FlashKind::Error);
            }
        }
    }

    pub(super) fn open_sweep_confirm_modal(
        &mut self,
        transport: &dyn SmuTransport,
        hw: &HardwareContext,
    ) {
        if self.bench.running {
            return;
        }
        let (preset_name, steps) = self.bench.sweep_preset(hw);
        let config = SweepConfig {
            steps: steps.clone(),
            workload: SweepWorkload::BuiltIn {
                workload: self.bench.workload,
                duration_secs: self.bench.sweep_duration_secs,
                threads: None,
            },
            sample_interval_ms: DEFAULT_SWEEP_INTERVAL_MS,
            cooldown_secs: self.bench.sweep_cooldown_secs,
            allow_extreme: self.allow_extreme,
            inherit_cmd_output: false,
        };

        match sweep::validate_sweep_config(transport, &config, hw) {
            Ok(ops) => {
                let step_list = steps
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                let post = if self.bench.keep_last_passed {
                    "keep deepest passing CO"
                } else {
                    "restore pre-sweep snapshot"
                };
                let retry = if self.bench.pending_rollback.is_some() {
                    "Retry previous sweep recovery before starting · "
                } else {
                    ""
                };
                self.confirm_modal = Some(ConfirmModal::ops_modal(
                    format!(" Dry-Run Preview — Undervolt Sweep ({preset_name}) "),
                    format!(
                        "{retry}Steps [{step_list}] · {} {}s/step · cooldown {}s · fail-fast · {post}",
                        self.bench.workload,
                        self.bench.sweep_duration_secs,
                        self.bench.sweep_cooldown_secs
                    ),
                    ConfirmAction::RunSweep {
                        config,
                        keep_last_passed: self.bench.keep_last_passed,
                    },
                    ops,
                    self.allow_extreme,
                ));
            }
            Err(err) => {
                let msg = format!("Sweep validation failed: {err}");
                self.bench.error = Some(msg.clone());
                self.set_flash_kind(msg, FlashKind::Error);
            }
        }
    }

    pub(super) fn start_undervolt_sweep(
        &mut self,
        transport: &dyn SmuTransport,
        hw: &HardwareContext,
        config: SweepConfig,
        keep_last_passed: bool,
    ) {
        if self.bench.running {
            return;
        }
        let preparation = (|| {
            let planned = sweep::validate_sweep_config(transport, &config, hw)?;
            if let Some(previous) = &self.bench.pending_rollback {
                previous.restore(transport, hw)?;
                self.bench.pending_rollback = None;
                self.bench.sweep_exit_error = None;
            }
            let snapshot = session::capture_snapshot(transport, hw)?;
            let rollback = session::ConfirmationRollback::plan(hw, &snapshot, &planned)?;
            let _ = self.snapshot_store.ensure_boot_baseline(&snapshot);
            let _ = self.snapshot_store.save_last_state(&snapshot);
            Ok::<_, zensmu_core::Error>(rollback)
        })();
        let rollback = match preparation {
            Ok(plan) => plan,
            Err(error) => {
                self.set_flash_kind(
                    format!("Sweep cannot be restored: {error}"),
                    FlashKind::Error,
                );
                return;
            }
        };

        let hw_clone = hw.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let (tx, rx) = mpsc::channel();

        let worker_transport = self.worker_transport.clone();
        let spawned = thread::Builder::new()
            .name("zensmu-tui-sweep".into())
            .spawn(move || {
                let bg_transport = worker_transport.as_ref();
                let tx_prog = tx.clone();
                let result =
                    sweep::run_undervolt_sweep(bg_transport, &hw_clone, &config, &stop_bg, |p| {
                        let _ = tx_prog.send(TuiBenchMsg::SweepProgress(p.clone()));
                    });
                let event = match result {
                    Ok(mut report) => {
                        if sweep::finish_sweep(
                            bg_transport,
                            &hw_clone,
                            &mut report,
                            keep_last_passed,
                            config.allow_extreme,
                            &rollback,
                        ) {
                            TuiBenchMsg::SweepFinished(Ok(report))
                        } else {
                            TuiBenchMsg::SweepRecoveryFailed(report, Arc::new(rollback))
                        }
                    }
                    Err(error) => TuiBenchMsg::SweepFinished(Err(error.to_string())),
                };
                let _ = tx.send(event);
            });

        match spawned {
            Ok(worker) => {
                self.bench.worker = Some(worker);
                self.bench.running = true;
                self.bench.sweep_progress = None;
                self.bench.sweep_report = None;
                self.bench.error = None;
                self.bench.stop_flag = stop_flag;
                self.bench.rx = Some(rx);
                self.set_flash_kind(
                    "Started fail-fast undervolt sweep (press 's' or Esc to stop)",
                    FlashKind::Info,
                );
            }
            Err(err) => {
                let msg = format!("Failed to start sweep thread: {err}");
                self.bench.error = Some(msg.clone());
                self.set_flash_kind(msg, FlashKind::Error);
            }
        }
    }

    pub(super) fn save_sweep_markdown(&mut self) {
        let Some(ref report) = self.bench.sweep_report else {
            self.set_flash_kind("No sweep report to export yet", FlashKind::Warn);
            return;
        };
        #[cfg(test)]
        let path = self
            .bench
            .markdown_export_path_override
            .clone()
            .unwrap_or_else(|| PathBuf::from("/tmp/zensmu-sweep.md"));
        #[cfg(not(test))]
        let path = PathBuf::from("/tmp/zensmu-sweep.md");

        let md = format_sweep_markdown(report);
        match fs::write(&path, md) {
            Ok(()) => self.set_flash_kind(
                format!("Saved Markdown report -> {}", path.display()),
                FlashKind::Success,
            ),
            Err(err) => self.set_flash_kind(
                format!("Failed to write '{}': {err}", path.display()),
                FlashKind::Error,
            ),
        }
    }

    /// Drain background Core-Cycler / Undervolt Sweep progress and completion events.
    pub(super) fn drain_bench_events(
        &mut self,
        transport: &dyn SmuTransport,
        hw: &HardwareContext,
    ) {
        let mut drained = Vec::new();
        let mut disconnected = false;
        if let Some(ref rx) = self.bench.rx {
            loop {
                match rx.try_recv() {
                    Ok(msg) => drained.push(msg),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        let mut refresh_after_sweep = false;
        for msg in drained {
            self.bench.record_sweep_exit(&msg);
            match msg {
                TuiBenchMsg::CoreProgress(p) => {
                    self.bench.core_progress = Some(p);
                }
                TuiBenchMsg::CoreFinished(Ok(report)) => {
                    self.bench.running = false;
                    self.bench.core_progress = None;
                    self.bench.rx = None;
                    self.bench.error = None;
                    let (kind, msg) = if report.cancelled {
                        (
                            FlashKind::Warn,
                            format!(
                                "Core-Cycler cancelled ({} core result(s))",
                                report.results.len()
                            ),
                        )
                    } else if report.passed {
                        (
                            FlashKind::Success,
                            format!(
                                "Core-Cycler PASSED ({} pass(es), {:.1}s)",
                                report.passes_completed, report.total_duration_secs
                            ),
                        )
                    } else {
                        let failed = report
                            .failed_cores
                            .iter()
                            .map(|c| format!("C{c}"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        (FlashKind::Error, format!("Core-Cycler FAILED on {failed}"))
                    };
                    self.bench.core_report = Some(report);
                    self.set_flash_kind(msg, kind);
                }
                TuiBenchMsg::CoreFinished(Err(err)) => {
                    self.bench.running = false;
                    self.bench.core_progress = None;
                    self.bench.rx = None;
                    self.bench.error = Some(err.clone());
                    self.set_flash_kind(format!("Core-Cycler error: {err}"), FlashKind::Error);
                }
                TuiBenchMsg::SweepProgress(p) => {
                    self.bench.sweep_progress = Some(p);
                }
                TuiBenchMsg::SweepFinished(Ok(report)) => {
                    self.bench.running = false;
                    self.bench.sweep_progress = None;
                    self.bench.rx = None;
                    self.bench.error = None;
                    refresh_after_sweep = true;
                    let (kind, msg) = if report.cancelled {
                        (
                            FlashKind::Warn,
                            format!(
                                "Sweep cancelled ({} step(s) recorded)",
                                report.results.len()
                            ),
                        )
                    } else if report.passed {
                        let deepest = report
                            .last_passed_co
                            .map(|c| format!("deepest CO {c:+}"))
                            .unwrap_or_else(|| "all steps passed".into());
                        (
                            FlashKind::Success,
                            format!("Undervolt sweep PASSED ({deepest}) — press 'e' for Markdown"),
                        )
                    } else {
                        let deepest = report
                            .last_passed_co
                            .map(|c| format!("last pass CO {c:+}"))
                            .unwrap_or_else(|| "no passing step".into());
                        (
                            FlashKind::Warn,
                            format!(
                                "Sweep stopped on first issue ({deepest}) — press 'e' for Markdown"
                            ),
                        )
                    };
                    self.bench.sweep_report = Some(report);
                    self.set_flash_kind(msg, kind);
                }
                TuiBenchMsg::SweepRecoveryFailed(report, _) => {
                    let error = report
                        .restored_state
                        .clone()
                        .unwrap_or_else(|| "Sweep recovery failed".into());
                    self.bench.running = false;
                    self.bench.sweep_progress = None;
                    self.bench.rx = None;
                    self.bench.error = Some(error.clone());
                    self.bench.sweep_report = Some(report);
                    refresh_after_sweep = true;
                    self.set_flash_kind(error, FlashKind::Error);
                }
                TuiBenchMsg::SweepFinished(Err(err)) => {
                    self.bench.running = false;
                    self.bench.sweep_progress = None;
                    self.bench.rx = None;
                    self.bench.error = Some(err.clone());
                    refresh_after_sweep = true;
                    self.set_flash_kind(format!("Sweep error: {err}"), FlashKind::Error);
                }
            }
        }

        if disconnected && self.bench.running {
            self.bench.running = false;
            self.bench.core_progress = None;
            self.bench.sweep_progress = None;
            self.bench.rx = None;
            let msg = "Background test worker exited unexpectedly".to_string();
            self.bench.error = Some(msg.clone());
            self.set_flash_kind(msg, FlashKind::Error);
        }

        if refresh_after_sweep {
            self.refresh_mailbox(transport, hw);
            self.poll_telemetry(transport, hw);
        }
    }
}
