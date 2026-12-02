use super::{
    validate_sweep_config, SweepConfig, SweepPhase, SweepProgress, SweepReport, SweepStepResult,
    SweepStepStatus, SweepWorkload,
};
use crate::bench::mce::{diff_mce_lines, read_live_mce_sysfs_counts, read_mce_counters};
use crate::bench::system::{pin_current_thread_to_cpu, read_cpu_freq_mhz, update_max};
use crate::bench::workload::{run_workload_batch, CACHE_BUFFER_WORDS};
use crate::bench::BenchWorkload;
use crate::error::Result;
use crate::hw::identity::HardwareContext;
use crate::ops::{co, pm_table};
use crate::transport::SmuTransport;
use std::hint::black_box;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const POLL_SLICE_MS: u64 = 25;
const WORKER_READY_POLL_MS: u64 = 5;
/// Skip initial ramp-up when averaging clocks/temps so idle startup doesn't skew averages.
const AVERAGE_WARMUP_MS: u64 = 150;
/// Maximum bytes retained from a failing external command's combined stdout/stderr tail.
const MAX_CAPTURED_OUTPUT_BYTES: usize = 2048;

#[derive(Default)]
struct TelemetryAccumulator {
    peak_temp_c: Option<f32>,
    temp_sum: f64,
    temp_count: u64,
    peak_all_core_mhz: Option<f32>,
    clock_sum: f64,
    clock_count: u64,
    peak_power_w: Option<f32>,
    power_sum: f64,
    power_count: u64,
}

impl TelemetryAccumulator {
    fn sample(
        &mut self,
        transport: &dyn SmuTransport,
        hw: &HardwareContext,
        include_in_avg: bool,
    ) -> (Option<f32>, Option<f32>, Option<f32>) {
        let all_core_mhz = read_all_core_avg_mhz(hw);
        if let Some(mhz) = all_core_mhz {
            update_max(&mut self.peak_all_core_mhz, mhz);
            if include_in_avg {
                self.clock_sum += mhz as f64;
                self.clock_count += 1;
            }
        }

        let mut temp_c = None;
        let mut power_w = None;
        if let Ok(snap) = pm_table::read_telemetry(transport, hw) {
            if let Some(tctl) = snap.tctl_value_c.filter(|v| v.is_finite()) {
                temp_c = Some(tctl);
                update_max(&mut self.peak_temp_c, tctl);
                if include_in_avg {
                    self.temp_sum += tctl as f64;
                    self.temp_count += 1;
                }
            }
            if let Some(pwr) = snap
                .ppt_value_w
                .or(snap.stapm_value_w)
                .filter(|v| v.is_finite())
            {
                power_w = Some(pwr);
                update_max(&mut self.peak_power_w, pwr);
                if include_in_avg {
                    self.power_sum += pwr as f64;
                    self.power_count += 1;
                }
            }
        }

        (all_core_mhz, temp_c, power_w)
    }

    fn avg_temp_c(&self) -> Option<f32> {
        if self.temp_count > 0 {
            Some((self.temp_sum / self.temp_count as f64) as f32)
        } else {
            self.peak_temp_c
        }
    }

    fn avg_all_core_mhz(&self) -> Option<f32> {
        if self.clock_count > 0 {
            Some((self.clock_sum / self.clock_count as f64) as f32)
        } else {
            self.peak_all_core_mhz
        }
    }

    fn avg_power_w(&self) -> Option<f32> {
        if self.power_count > 0 {
            Some((self.power_sum / self.power_count as f64) as f32)
        } else {
            self.peak_power_w
        }
    }
}

/// Compute instantaneous average frequency across all physical cores.
///
/// For each physical core, uses the highest `cpufreq` reading among its SMT siblings
/// so single-thread-per-core workloads aren't dragged down by an idle sibling.
fn read_all_core_avg_mhz(hw: &HardwareContext) -> Option<f32> {
    let mut sum = 0.0f64;
    let mut count = 0u64;

    for core in &hw.topology.cores {
        let mut core_mhz: Option<f32> = None;
        for &cpu in &core.linux_cpus {
            if let Some(mhz) = read_cpu_freq_mhz(cpu) {
                update_max(&mut core_mhz, mhz);
            }
        }
        if let Some(mhz) = core_mhz {
            sum += mhz as f64;
            count += 1;
        }
    }

    if count > 0 {
        Some((sum / count as f64) as f32)
    } else {
        None
    }
}

struct WorkloadRunResult {
    status: SweepStepStatus,
    exit_code: Option<i32>,
    duration_secs: f64,
    iterations: Option<u64>,
    telemetry: TelemetryAccumulator,
    error: Option<String>,
}

fn resolve_worker_cpus(hw: &HardwareContext, requested_threads: Option<usize>) -> Vec<u32> {
    let mut all_cpus: Vec<u32> = Vec::new();
    // Interleave primary SMT threads first, then secondary siblings so partial
    // thread counts spread across distinct physical cores before doubling up.
    let max_siblings = hw
        .topology
        .cores
        .iter()
        .map(|c| c.linux_cpus.len())
        .max()
        .unwrap_or(0);
    for sib in 0..max_siblings {
        for core in &hw.topology.cores {
            if let Some(&cpu) = core.linux_cpus.get(sib) {
                all_cpus.push(cpu);
            }
        }
    }

    if all_cpus.is_empty() {
        let n = requested_threads.unwrap_or(1).max(1);
        return (0..n as u32).collect();
    }

    match requested_threads {
        None => all_cpus,
        Some(n) => (0..n).map(|i| all_cpus[i % all_cpus.len()]).collect(),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_builtin_all_core<F>(
    transport: &dyn SmuTransport,
    hw: &HardwareContext,
    workload: BenchWorkload,
    duration_secs: u64,
    threads: Option<usize>,
    sample_interval: Duration,
    step_index: usize,
    total_steps: usize,
    co_margin: i32,
    mce_baseline: (u64, u64),
    stop_flag: &Arc<AtomicBool>,
    on_progress: &mut F,
) -> WorkloadRunResult
where
    F: FnMut(&SweepProgress),
{
    let worker_cpus = resolve_worker_cpus(hw, threads);
    let total_workers = worker_cpus.len();
    let step_stop = Arc::new(AtomicBool::new(false));
    let iterations = Arc::new(AtomicU64::new(0));
    let ready_count = Arc::new(AtomicU64::new(0));
    let compute_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let mut worker_error = None;
    let mut handles = Vec::with_capacity(total_workers);
    for (idx, logical_cpu) in worker_cpus.into_iter().enumerate() {
        let w_step_stop = Arc::clone(&step_stop);
        let w_global_stop = Arc::clone(stop_flag);
        let w_iters = Arc::clone(&iterations);
        let w_ready = Arc::clone(&ready_count);
        let w_err = Arc::clone(&compute_error);

        let spawned = thread::Builder::new()
            .name(format!("zensmu-sweep-w{idx}"))
            .spawn(move || {
                // Best-effort affinity pinning: succeeds on normal Linux systems,
                // degrades gracefully inside constrained cgroup/taskset runners.
                let _ = pin_current_thread_to_cpu(logical_cpu);

                let mut cache_buf = match workload {
                    BenchWorkload::Cache | BenchWorkload::Mixed => vec![0u64; CACHE_BUFFER_WORDS],
                    BenchWorkload::Integer | BenchWorkload::FloatingPoint => Vec::new(),
                };

                w_ready.fetch_add(1, Ordering::Release);

                let mut batch_idx = (idx as u64).wrapping_mul(1_000_003);
                while !w_step_stop.load(Ordering::Relaxed) && !w_global_stop.load(Ordering::Relaxed)
                {
                    match run_workload_batch(workload, &mut cache_buf, batch_idx) {
                        Ok(digest) => {
                            black_box(digest);
                            batch_idx = batch_idx.wrapping_add(1);
                            w_iters.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(msg) => {
                            if let Ok(mut guard) = w_err.lock() {
                                if guard.is_none() {
                                    *guard =
                                        Some(format!("worker {idx} (cpu {logical_cpu}): {msg}"));
                                }
                            }
                            w_step_stop.store(true, Ordering::Release);
                            break;
                        }
                    }
                }
            });

        match spawned {
            Ok(worker) => handles.push(worker),
            Err(error) => {
                worker_error = Some(format!("could not start sweep worker {idx}: {error}"));
                step_stop.store(true, Ordering::Release);
                break;
            }
        }
    }

    let ready_poll = Duration::from_millis(WORKER_READY_POLL_MS);
    let ready_deadline = Instant::now() + Duration::from_millis(500);
    while (ready_count.load(Ordering::Acquire) as usize) < total_workers
        && Instant::now() < ready_deadline
        && !stop_flag.load(Ordering::Relaxed)
        && !step_stop.load(Ordering::Relaxed)
    {
        thread::sleep(ready_poll);
    }

    let start = Instant::now();
    let target = Duration::from_secs(duration_secs);
    let poll_slice = Duration::from_millis(POLL_SLICE_MS);
    let warmup = Duration::from_millis(AVERAGE_WARMUP_MS)
        .min(sample_interval)
        .min(target);
    let mut telemetry = TelemetryAccumulator::default();

    // Brief warmup before the first sample so amd-pstate ramps out of C6 idle.
    while start.elapsed() < warmup
        && !stop_flag.load(Ordering::Relaxed)
        && !step_stop.load(Ordering::Relaxed)
    {
        let left = warmup.saturating_sub(start.elapsed());
        if left.is_zero() {
            break;
        }
        thread::sleep(left.min(poll_slice));
    }

    let mut cancelled = false;
    loop {
        let elapsed = start.elapsed();
        let warm = elapsed >= warmup;
        let (mhz, temp, pwr) = telemetry.sample(transport, hw, warm);

        on_progress(&SweepProgress {
            step_index,
            total_steps,
            co_margin,
            phase: SweepPhase::Running,
            elapsed_secs: elapsed.as_secs_f64(),
            target_secs: Some(duration_secs),
            latest_all_core_mhz: mhz,
            latest_temp_c: temp,
            latest_power_w: pwr,
        });

        if stop_flag.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        let (live_ce, live_ue) = read_live_mce_sysfs_counts();
        if live_ce > mce_baseline.0 || live_ue > mce_baseline.1 {
            break;
        }
        if step_stop.load(Ordering::Acquire) || elapsed >= target {
            break;
        }

        let remaining = target.saturating_sub(elapsed);
        let sleep_budget = remaining.min(sample_interval);
        let sleep_start = Instant::now();
        while sleep_start.elapsed() < sleep_budget {
            if stop_flag.load(Ordering::Relaxed) || step_stop.load(Ordering::Acquire) {
                break;
            }
            let left = sleep_budget.saturating_sub(sleep_start.elapsed());
            if left.is_zero() {
                break;
            }
            thread::sleep(left.min(poll_slice));
        }
    }

    step_stop.store(true, Ordering::Release);
    for h in handles {
        if h.join().is_err() {
            worker_error.get_or_insert_with(|| "sweep worker panicked".into());
        }
    }

    let iterations = iterations.load(Ordering::Acquire);
    let mut err_msg = worker_error.or_else(|| compute_error.lock().ok().and_then(|g| g.clone()));
    if iterations == 0 && !cancelled && !stop_flag.load(Ordering::Acquire) {
        err_msg.get_or_insert_with(|| "sweep ran zero workload iterations".into());
    }
    let status = if err_msg.is_some() {
        SweepStepStatus::FailedCompute
    } else if cancelled || stop_flag.load(Ordering::Relaxed) {
        SweepStepStatus::Cancelled
    } else {
        SweepStepStatus::Passed
    };

    WorkloadRunResult {
        status,
        exit_code: None,
        duration_secs: start.elapsed().as_secs_f64(),
        iterations: Some(iterations),
        telemetry,
        error: err_msg,
    }
}

/// A workload runs in its own process group. Its writes to a controlling
/// terminal with TOSTOP enabled would suspend it until the sweep is cancelled.
pub(super) fn check_inherited_terminal(fd: std::os::fd::RawFd) -> Result<()> {
    // SAFETY: tcgetpgrp checks whether this descriptor is a controlling terminal.
    if unsafe { libc::tcgetpgrp(fd) } < 0 {
        return Ok(());
    }
    let mut modes = std::mem::MaybeUninit::uninit();
    // SAFETY: tcgetattr initializes modes on success.
    if unsafe { libc::tcgetattr(fd, modes.as_mut_ptr()) } != 0 {
        return Err(crate::Error::Io {
            path: "inherited workload terminal".into(),
            source: io::Error::last_os_error(),
        });
    }
    if unsafe { modes.assume_init() }.c_lflag & libc::TOSTOP != 0 {
        return Err(crate::Error::InvalidInput(
            "the terminal uses TOSTOP; omit --show-cmd-output to run the sweep with captured output".into(),
        ));
    }
    Ok(())
}

fn spawn_pipe_drain<R: Read + AsRawFd + Send + 'static>(
    mut reader: R,
    done: Arc<AtomicBool>,
) -> io::Result<thread::JoinHandle<String>> {
    thread::Builder::new()
        .name("sweep-output".into())
        .spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 1024];
            let mut fd = libc::pollfd {
                fd: reader.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let mut finishing_bytes = 0;
            loop {
                let finishing = done.load(Ordering::Acquire);
                // Bound the final drain even if a daemonized process inherited the pipe.
                if finishing && finishing_bytes >= 1024 * 1024 {
                    break;
                }
                // SAFETY: fd is a valid pollfd for the reader owned by this thread.
                let ready = unsafe { libc::poll(&mut fd, 1, if finishing { 0 } else { 50 }) };
                if ready == 0 && !finishing {
                    continue;
                }
                if ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if ready <= 0 {
                    break;
                }
                let Ok(n) = reader.read(&mut chunk) else {
                    break;
                };
                if finishing {
                    finishing_bytes += n;
                }
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > MAX_CAPTURED_OUTPUT_BYTES * 2 {
                    let keep_from = buf.len() - MAX_CAPTURED_OUTPUT_BYTES;
                    buf.drain(..keep_from);
                }
            }
            if buf.len() > MAX_CAPTURED_OUTPUT_BYTES {
                let keep_from = buf.len() - MAX_CAPTURED_OUTPUT_BYTES;
                buf.drain(..keep_from);
            }
            String::from_utf8_lossy(&buf).trim().to_string()
        })
}

enum CommandState {
    Running,
    Exited { success: bool },
    Stopped(i32),
}

// Keep the leader waitable until cleanup, so its process-group ID cannot be reused.
fn command_state(pid: u32) -> io::Result<CommandState> {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: waitid initializes info for our child; WNOWAIT keeps it unreaped.
    if unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WSTOPPED | libc::WNOHANG | libc::WNOWAIT,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    if unsafe { info.si_pid() } == 0 {
        Ok(CommandState::Running)
    } else if matches!(info.si_code, libc::CLD_STOPPED | libc::CLD_TRAPPED) {
        Ok(CommandState::Stopped(unsafe { info.si_status() }))
    } else {
        Ok(CommandState::Exited {
            success: info.si_code == libc::CLD_EXITED && unsafe { info.si_status() } == 0,
        })
    }
}

fn group_member_exited(stat_path: &std::path::Path, group: &str) -> io::Result<Option<bool>> {
    let stat = std::fs::read(stat_path)?;
    // comm can contain spaces, ')' and non-UTF-8 bytes. Get the group and
    // state from one record in case a PID was reused during the scan.
    let malformed = || io::Error::new(io::ErrorKind::InvalidData, "invalid process stat");
    let end = stat
        .iter()
        .rposition(|&b| b == b')')
        .ok_or_else(malformed)?;
    let mut fields = stat[end + 1..]
        .split(|b| b.is_ascii_whitespace())
        .filter(|f| !f.is_empty());
    let state = fields
        .next()
        .and_then(|f| f.first())
        .copied()
        .ok_or_else(malformed)?;
    let pgrp = fields.nth(1).ok_or_else(malformed)?;
    if pgrp != group.as_bytes() {
        return Ok(None);
    }
    // /proc reports the initial thread's state. It may have exited via
    // pthread_exit while other threads in this process still run.
    // num_threads is field 20, fifteen fields after pgrp.
    let threads = fields.nth(14).ok_or_else(malformed)?;
    Ok(Some(matches!(state, b'Z' | b'X') && threads == b"1"))
}

/// Check procfs describes our PID namespace before trusting an empty group scan.
pub(super) fn verify_exited_leader(procfs: &std::path::Path, leader: u32) -> io::Result<()> {
    let group = leader.to_string();
    if std::fs::read_link(procfs.join("self"))?
        != std::path::Path::new(&std::process::id().to_string())
        || group_member_exited(&procfs.join(&group).join("stat"), &group)? != Some(true)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "procfs does not show the exited workload leader in its process group",
        ));
    }
    Ok(())
}

/// A zombie leader still makes killpg(pgid, 0) succeed. Inspect the other
/// members while its PID is reserved, counting stopped workloads as live.
fn group_has_live_member(leader: u32) -> io::Result<bool> {
    let group = leader.to_string();
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        // Querying group membership needs no ownership and sends no signal.
        let actual_group = unsafe { libc::getpgid(pid) };
        if actual_group >= 0 && actual_group != leader as libc::pid_t {
            continue;
        }
        if actual_group < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            continue;
        }
        let exited = match group_member_exited(&entry.path().join("stat"), &group) {
            Ok(state) => state,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                continue
            }
            Err(error) => return Err(error),
        };
        if exited == Some(false) {
            return Ok(true);
        }
    }
    Ok(false)
}

// After reaping the leader only observe; sending a signal could hit a reused PGID.
fn group_still_live_after_wait(leader: u32) -> io::Result<bool> {
    if unsafe { libc::killpg(leader as libc::pid_t, 0) } == 0 {
        return group_has_live_member(leader);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(error)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_external_command<F>(
    transport: &dyn SmuTransport,
    hw: &HardwareContext,
    workload: &SweepWorkload,
    inherit_output: bool,
    sample_interval: Duration,
    step_index: usize,
    total_steps: usize,
    co_margin: i32,
    mce_baseline: (u64, u64),
    stop_flag: &Arc<AtomicBool>,
    on_progress: &mut F,
) -> WorkloadRunResult
where
    F: FnMut(&SweepProgress),
{
    let mut cmd = match workload {
        SweepWorkload::ShellCommand { command } => {
            let mut c = Command::new("sh");
            c.args(["-c", command]);
            c
        }
        SweepWorkload::Command { program, args } => {
            let mut c = Command::new(program);
            c.args(args);
            c
        }
        SweepWorkload::BuiltIn { .. } => unreachable!("handled by run_builtin_all_core"),
    };

    cmd.process_group(0)
        .env("ZENSMU_SWEEP_CO", co_margin.to_string())
        .env("ZENSMU_SWEEP_STEP", step_index.to_string())
        .stdin(Stdio::null());

    if inherit_output {
        cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    } else {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    }

    let start = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return WorkloadRunResult {
                status: SweepStepStatus::FailedCommand,
                exit_code: None,
                duration_secs: start.elapsed().as_secs_f64(),
                iterations: None,
                telemetry: TelemetryAccumulator::default(),
                error: Some(format!("failed to spawn command: {err}")),
            };
        }
    };

    let drain_done = Arc::new(AtomicBool::new(false));
    let stdout_drain = child
        .stdout
        .take()
        .map(|r| spawn_pipe_drain(r, drain_done.clone()))
        .transpose();
    let stderr_drain = child
        .stderr
        .take()
        .map(|r| spawn_pipe_drain(r, drain_done.clone()))
        .transpose();
    let mut command_error = stdout_drain
        .as_ref()
        .err()
        .or_else(|| stderr_drain.as_ref().err())
        .map(|error| format!("could not start command output reader: {error}"));

    let poll_slice = Duration::from_millis(POLL_SLICE_MS);
    let warmup = Duration::from_millis(AVERAGE_WARMUP_MS);
    let mut telemetry = TelemetryAccumulator::default();
    let mut last_sample = Instant::now() - sample_interval;
    let mut sampled_once = false;
    let mut cancelled = false;
    let mut terminate_group = true;
    while command_error.is_none() {
        if stop_flag.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        match command_state(child.id()) {
            Ok(CommandState::Exited { success: true }) => {
                match verify_exited_leader(std::path::Path::new("/proc"), child.id()).and_then(|()| group_has_live_member(child.id())) {
                    Ok(false) => terminate_group = false,
                    Ok(true) => command_error = Some("launcher exited with unfinished workload processes; it must wait for them and return their status".into()),
                    Err(error) => command_error = Some(format!("could not verify workload completion: {error}")),
                }
                break;
            }
            Ok(CommandState::Exited { success: false }) => break,
            Ok(CommandState::Stopped(signal)) => {
                command_error = Some(format!("workload stopped on signal {signal}"));
                break;
            }
            Ok(CommandState::Running) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                // With no waitable child this numeric PGID is no longer ours to signal.
                if error.raw_os_error() == Some(libc::ECHILD) {
                    terminate_group = false;
                }
                command_error = Some(format!("failed waiting for command: {error}"));
                break;
            }
        }

        let elapsed = start.elapsed();
        if last_sample.elapsed() >= sample_interval && (elapsed >= warmup || !sampled_once) {
            let warm = elapsed >= warmup;
            if warm {
                let (mhz, temp, pwr) = telemetry.sample(transport, hw, true);
                sampled_once = true;
                last_sample = Instant::now();
                on_progress(&SweepProgress {
                    step_index,
                    total_steps,
                    co_margin,
                    phase: SweepPhase::Running,
                    elapsed_secs: elapsed.as_secs_f64(),
                    target_secs: None,
                    latest_all_core_mhz: mhz,
                    latest_temp_c: temp,
                    latest_power_w: pwr,
                });
                let (live_ce, live_ue) = read_live_mce_sysfs_counts();
                if live_ce > mce_baseline.0 || live_ue > mce_baseline.1 {
                    break;
                }
            }
        }

        thread::sleep(poll_slice);
    }

    // Kill unfinished groups before reaping their leader. A successful step
    // must not depend on killing a benchmark it was supposed to finish.
    let pid = child.id() as libc::pid_t;
    // SAFETY: process_group(0) made this child the leader of its own group.
    if terminate_group && unsafe { libc::killpg(pid, libc::SIGKILL) } < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            command_error = Some(format!("could not stop workload process group: {error}"));
            let _ = child.kill();
        }
    }
    let exit_status = child
        .wait()
        .map_err(|error| {
            command_error = Some(format!("failed reaping command: {error}"));
        })
        .ok();
    if !terminate_group && command_error.is_none() && !cancelled {
        match group_still_live_after_wait(child.id()) {
            Ok(false) => {}
            Ok(true) => command_error = Some("workload group is still active after its launcher exited; could not verify completion".into()),
            Err(error) => command_error = Some(format!("could not verify final workload group state: {error}")),
        }
    }
    drain_done.store(true, Ordering::Release);

    // If the command finished faster than the warmup window, capture a fallback sample.
    if !sampled_once && !cancelled {
        let (mhz, temp, pwr) = telemetry.sample(transport, hw, true);
        on_progress(&SweepProgress {
            step_index,
            total_steps,
            co_margin,
            phase: SweepPhase::Running,
            elapsed_secs: start.elapsed().as_secs_f64(),
            target_secs: None,
            latest_all_core_mhz: mhz,
            latest_temp_c: temp,
            latest_power_w: pwr,
        });
    }

    let stderr_tail = stderr_drain
        .ok()
        .flatten()
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stdout_tail = stdout_drain
        .ok()
        .flatten()
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    let duration_secs = start.elapsed().as_secs_f64();
    if let Some(error) = command_error {
        return WorkloadRunResult {
            status: SweepStepStatus::FailedCommand,
            exit_code: exit_status.and_then(|s| s.code()),
            duration_secs,
            iterations: None,
            telemetry,
            error: Some(error),
        };
    }
    if cancelled {
        return WorkloadRunResult {
            status: SweepStepStatus::Cancelled,
            exit_code: exit_status.and_then(|s| s.code()),
            duration_secs,
            iterations: None,
            telemetry,
            error: None,
        };
    }

    match exit_status {
        Some(st) if st.success() => WorkloadRunResult {
            status: SweepStepStatus::Passed,
            exit_code: st.code(),
            duration_secs,
            iterations: None,
            telemetry,
            error: None,
        },
        Some(st) => {
            let code = st.code();
            let tail = if !stderr_tail.is_empty() {
                stderr_tail
            } else {
                stdout_tail
            };
            let last_line = tail.lines().rev().find(|l| !l.trim().is_empty());
            let detail = match (code, last_line) {
                (Some(c), Some(line)) => format!("command exited with status {c}: {line}"),
                (Some(c), None) => format!("command exited with status {c}"),
                (None, Some(line)) => format!("command terminated by signal: {line}"),
                (None, None) => "command terminated by signal".into(),
            };
            WorkloadRunResult {
                status: SweepStepStatus::FailedCommand,
                exit_code: code,
                duration_secs,
                iterations: None,
                telemetry,
                error: Some(detail),
            }
        }
        None => WorkloadRunResult {
            status: SweepStepStatus::FailedCommand,
            exit_code: None,
            duration_secs,
            iterations: None,
            telemetry,
            error: Some("command exit status unavailable".into()),
        },
    }
}

/// Execute an automated Curve Optimizer undervolt sweep across `config.steps`.
///
/// Validates the full step list upfront, then for each CO offset:
/// 1. Applies `co::set_co_all` (with readback verification).
/// 2. Snapshots kernel MCE/EDAC counters.
/// 3. Runs either the built-in all-core stress workload or the external user command while
///    sampling PM table telemetry (Tctl, PPT) and all-core clocks.
/// 4. Diffs MCE counters and records the step result.
/// 5. Optionally waits `config.cooldown_secs` before the next step.
///
/// Note: Restoring the caller's pre-sweep SMU snapshot (or keeping the deepest passing offset)
/// is the responsibility of the caller so snapshot persistence and dry-run/keep policies stay
/// cleanly separated from sweep execution.
pub fn run_undervolt_sweep<F>(
    transport: &dyn SmuTransport,
    hw: &HardwareContext,
    config: &SweepConfig,
    stop_flag: &Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<SweepReport>
where
    F: FnMut(&SweepProgress),
{
    validate_sweep_config(transport, config, hw)?;

    let suite_start = Instant::now();
    let total_steps = config.steps.len();
    let sample_interval = Duration::from_millis(config.sample_interval_ms);
    let cooldown = Duration::from_secs(config.cooldown_secs);
    let poll_slice = Duration::from_millis(POLL_SLICE_MS);

    let mut results = Vec::with_capacity(total_steps);
    let mut last_passed_co: Option<i32> = None;
    let mut cancelled = false;
    let mut any_failed = false;
    let mut any_dmesg_readable = false;

    for (idx, &co_margin) in config.steps.iter().enumerate() {
        let step_index = idx + 1;
        if stop_flag.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }

        on_progress(&SweepProgress {
            step_index,
            total_steps,
            co_margin,
            phase: SweepPhase::Applying,
            elapsed_secs: 0.0,
            target_secs: config.workload.target_duration_secs(),
            latest_all_core_mhz: None,
            latest_temp_c: None,
            latest_power_w: None,
        });

        if let Err(err) = co::set_co_all(transport, hw, co_margin, config.allow_extreme, false) {
            any_failed = true;
            results.push(SweepStepResult {
                step_index,
                co_margin,
                status: SweepStepStatus::FailedApply,
                exit_code: None,
                duration_secs: 0.0,
                iterations: None,
                peak_temp_c: None,
                avg_temp_c: None,
                peak_all_core_mhz: None,
                avg_all_core_mhz: None,
                peak_power_w: None,
                avg_power_w: None,
                mce_delta_corrected: 0,
                mce_delta_uncorrected: 0,
                new_mce_lines: Vec::new(),
                error: Some(err.to_string()),
            });
            break;
        }

        let mce_before = read_mce_counters();
        let mce_baseline = (mce_before.corrected_errors, mce_before.uncorrected_errors);
        any_dmesg_readable |= mce_before.dmesg_readable;

        let run = match &config.workload {
            SweepWorkload::BuiltIn {
                workload,
                duration_secs,
                threads,
            } => run_builtin_all_core(
                transport,
                hw,
                *workload,
                *duration_secs,
                *threads,
                sample_interval,
                step_index,
                total_steps,
                co_margin,
                mce_baseline,
                stop_flag,
                &mut on_progress,
            ),
            SweepWorkload::ShellCommand { .. } | SweepWorkload::Command { .. } => {
                run_external_command(
                    transport,
                    hw,
                    &config.workload,
                    config.inherit_cmd_output,
                    sample_interval,
                    step_index,
                    total_steps,
                    co_margin,
                    mce_baseline,
                    stop_flag,
                    &mut on_progress,
                )
            }
        };

        let mce_after = read_mce_counters();
        any_dmesg_readable |= mce_after.dmesg_readable;

        let mce_delta_corrected = mce_after
            .corrected_errors
            .saturating_sub(mce_before.corrected_errors);
        let mce_delta_uncorrected = mce_after
            .uncorrected_errors
            .saturating_sub(mce_before.uncorrected_errors);
        let new_mce_lines = diff_mce_lines(&mce_before.dmesg_mce_lines, &mce_after.dmesg_mce_lines);
        let mce_failed =
            mce_delta_uncorrected > 0 || mce_delta_corrected > 0 || !new_mce_lines.is_empty();

        let (status, error) = if mce_failed {
            let mut detail = format!(
                "hardware MCE detected at CO {co_margin} (CE +{mce_delta_corrected}, UE +{mce_delta_uncorrected}, {} new kernel log line(s))",
                new_mce_lines.len()
            );
            if let Some(ref inner) = run.error {
                detail.push_str("; ");
                detail.push_str(inner);
            }
            (SweepStepStatus::FailedMce, Some(detail))
        } else {
            (run.status, run.error)
        };

        match status {
            SweepStepStatus::Passed => {
                last_passed_co = Some(co_margin);
            }
            SweepStepStatus::Cancelled => {
                cancelled = true;
            }
            SweepStepStatus::FailedMce
            | SweepStepStatus::FailedCompute
            | SweepStepStatus::FailedCommand
            | SweepStepStatus::FailedApply => {
                any_failed = true;
            }
        }

        results.push(SweepStepResult {
            step_index,
            co_margin,
            status,
            exit_code: run.exit_code,
            duration_secs: run.duration_secs,
            iterations: run.iterations,
            peak_temp_c: run.telemetry.peak_temp_c,
            avg_temp_c: run.telemetry.avg_temp_c(),
            peak_all_core_mhz: run.telemetry.peak_all_core_mhz,
            avg_all_core_mhz: run.telemetry.avg_all_core_mhz(),
            peak_power_w: run.telemetry.peak_power_w,
            avg_power_w: run.telemetry.avg_power_w(),
            mce_delta_corrected,
            mce_delta_uncorrected,
            new_mce_lines,
            error,
        });

        if cancelled || status != SweepStepStatus::Passed {
            break;
        }

        // Cooldown between consecutive steps (skip after the final step).
        if step_index < total_steps && !cooldown.is_zero() {
            let cd_start = Instant::now();
            while cd_start.elapsed() < cooldown {
                if stop_flag.load(Ordering::Relaxed) {
                    cancelled = true;
                    break;
                }
                let tctl = pm_table::read_telemetry(transport, hw)
                    .ok()
                    .and_then(|s| s.tctl_value_c);
                on_progress(&SweepProgress {
                    step_index,
                    total_steps,
                    co_margin,
                    phase: SweepPhase::Cooldown,
                    elapsed_secs: cd_start.elapsed().as_secs_f64(),
                    target_secs: Some(config.cooldown_secs),
                    latest_all_core_mhz: None,
                    latest_temp_c: tctl,
                    latest_power_w: None,
                });
                let left = cooldown.saturating_sub(cd_start.elapsed());
                if left.is_zero() {
                    break;
                }
                thread::sleep(left.min(sample_interval).min(poll_slice * 4));
            }
            if cancelled {
                break;
            }
        }
    }

    let passed = !cancelled && !any_failed && !results.is_empty();

    Ok(SweepReport {
        cpu_brand: hw.cpuid.as_ref().map(|c| c.brand.clone()),
        codename: hw.codename.display_name().to_string(),
        workload_label: config.workload.label(hw.topology.logical_cpus),
        total_duration_secs: suite_start.elapsed().as_secs_f64(),
        passed,
        cancelled,
        dmesg_readable: any_dmesg_readable,
        last_passed_co,
        restored_state: None,
        results,
    })
}
