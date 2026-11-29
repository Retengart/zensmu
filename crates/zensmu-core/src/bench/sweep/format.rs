use super::SweepReport;
use std::fmt::Write as _;

fn fmt_peak_avg(peak: Option<f32>, avg: Option<f32>, unit: &str) -> String {
    match (peak, avg) {
        (Some(p), Some(a)) => format!("{p:.1} / {a:.1} {unit}"),
        (Some(p), None) => format!("{p:.1} {unit}"),
        (None, Some(a)) => format!("{a:.1} {unit}"),
        (None, None) => "n/a".into(),
    }
}

fn fmt_mhz(mhz: Option<f32>) -> String {
    match mhz {
        Some(m) => format!("{m:.0} MHz"),
        None => "n/a".into(),
    }
}

fn fmt_co(co: i32) -> String {
    if co == 0 {
        "0 (stock)".into()
    } else if co > 0 {
        format!("+{co}")
    } else {
        co.to_string()
    }
}

fn fmt_mce(ce: u64, ue: u64, log_lines: usize) -> String {
    if ce == 0 && ue == 0 && log_lines == 0 {
        "0".into()
    } else if log_lines > 0 && ce == 0 && ue == 0 {
        format!("{log_lines} log")
    } else {
        format!("+{ce} CE / +{ue} UE")
    }
}

/// Render a GitHub-Flavored Markdown comparison table for an undervolt sweep report.
pub fn format_sweep_markdown(report: &SweepReport) -> String {
    let mut out = String::new();
    let title = match report.cpu_brand.as_deref() {
        Some(brand) if !brand.is_empty() => format!("{brand} ({})", report.codename),
        _ => report.codename.clone(),
    };

    let _ = writeln!(out, "### Undervolt Sweep — {title}");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "- **Workload:** `{}`",
        report.workload_label.replace('`', "'")
    );
    let _ = writeln!(
        out,
        "- **Total duration:** {:.1}s | **Kernel MCE log:** {}",
        report.total_duration_secs,
        if report.dmesg_readable {
            "readable"
        } else {
            "unreadable"
        }
    );
    if let Some(best) = report.last_passed_co {
        let _ = writeln!(out, "- **Deepest passing CO:** `{best}`");
    }
    if let Some(ref restored) = report.restored_state {
        let _ = writeln!(out, "- **Post-sweep state:** {restored}");
    }

    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "| CO (all-core) | Status | Tctl peak / avg | Avg all-core clock | PPT peak / avg | Duration | MCEs |"
    );
    let _ = writeln!(out, "| --- | --- | --- | --- | --- | --- | --- |");

    for r in &report.results {
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {:.1}s | {} |",
            fmt_co(r.co_margin),
            r.status.table_label(r.exit_code),
            fmt_peak_avg(r.peak_temp_c, r.avg_temp_c, "°C"),
            fmt_mhz(r.avg_all_core_mhz),
            fmt_peak_avg(r.peak_power_w, r.avg_power_w, "W"),
            r.duration_secs,
            fmt_mce(
                r.mce_delta_corrected,
                r.mce_delta_uncorrected,
                r.new_mce_lines.len()
            ),
        );
    }

    let failures: Vec<_> = report
        .results
        .iter()
        .filter(|r| r.error.is_some() || !r.new_mce_lines.is_empty())
        .collect();
    if !failures.is_empty() {
        let _ = writeln!(out);
        let _ = writeln!(out, "**Notes / Failures:**");
        for r in failures {
            if let Some(ref err) = r.error {
                let _ = writeln!(out, "- CO `{}`: {err}", r.co_margin);
            }
            for line in &r.new_mce_lines {
                let _ = writeln!(out, "  - MCE: `{line}`");
            }
        }
    }

    out
}
