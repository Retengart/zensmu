//! Partial-apply rollback for PBO and APU power/thermal limits.

use crate::config::profile::{ApuProfile, PboProfile, Profile};
use crate::error::Error;
use crate::hw::identity::HardwareContext;
use crate::ops::{apu::ApuSetRequest, pbo::PboSetRequest, pm_table};
use crate::safety::snapshot::SmuStateSnapshot;
use crate::session;
use crate::transport::SmuTransport;
use std::time::Duration;

fn pbo_profile_from_request(req: &PboSetRequest) -> PboProfile {
    PboProfile {
        ppt_w: req.ppt_w,
        tdc_a: req.tdc_a,
        edc_a: req.edc_a,
        tctl_c: req.tctl_c,
        scalar: req.scalar,
        fmax_mhz: req.fmax_mhz,
    }
}

fn apu_profile_from_request(req: &ApuSetRequest) -> ApuProfile {
    ApuProfile {
        stapm_w: req.stapm_w,
        stapm_time_s: req.stapm_time_s,
        fast_w: req.fast_w,
        slow_w: req.slow_w,
        slow_time_s: req.slow_time_s,
        apu_slow_w: req.apu_slow_w,
        tdc_soc_a: req.tdc_soc_a,
        edc_soc_a: req.edc_soc_a,
        apu_skin_temp_c: req.apu_skin_temp_c,
        dgpu_skin_temp_c: req.dgpu_skin_temp_c,
        power_mode: req.power_mode,
    }
}

/// Set of requested PBO/APU limit changes eligible for partial-apply rollback.
#[derive(Debug, Default, Clone)]
pub struct LimitScope {
    pbo: PboProfile,
    apu: ApuProfile,
    other_settings: bool,
}

impl LimitScope {
    /// Scope covering a single PBO limit request.
    pub fn pbo(req: &PboSetRequest) -> Self {
        Self {
            pbo: pbo_profile_from_request(req),
            ..Self::default()
        }
    }

    /// Scope covering a single APU DPTC limit request.
    pub fn apu(req: &ApuSetRequest) -> Self {
        Self {
            apu: apu_profile_from_request(req),
            ..Self::default()
        }
    }

    /// Scope covering a declarative profile apply.
    pub fn profile(profile: &Profile) -> Self {
        Self {
            pbo: profile.pbo.clone().unwrap_or_default(),
            apu: profile.apu.clone().unwrap_or_default(),
            other_settings: profile.curve_optimizer.is_some() || profile.curve_shaper.is_some(),
        }
    }

    /// Record that a PBO limit request reached execution.
    pub fn record_pbo(&mut self, req: Option<&PboSetRequest>) {
        if let Some(req) = req {
            self.pbo = pbo_profile_from_request(req);
        }
    }

    /// Record that an APU DPTC limit request reached execution.
    pub fn record_apu(&mut self, req: Option<&ApuSetRequest>) {
        if let Some(req) = req {
            self.apu = apu_profile_from_request(req);
        }
    }

    /// Record whether non-limit curve settings were already applied before limits.
    pub fn record_curve_settings(&mut self, other_settings: bool) {
        self.other_settings = other_settings;
    }

    /// Returns true if no PBO or APU limit changes are tracked in this scope.
    pub fn is_empty(&self) -> bool {
        self.pbo == PboProfile::default() && self.apu == ApuProfile::default()
    }

    /// Compare `before` against settled live readback, restore any requested limits
    /// known to have changed, and wrap `source` in [`Error::LimitApplyFailed`].
    pub fn recover(
        &self,
        transport: &dyn SmuTransport,
        hw: &HardwareContext,
        before: &SmuStateSnapshot,
        source: Error,
    ) -> Error {
        if self.is_empty() {
            return source;
        }

        let recovery = self.restore(transport, hw, before);
        Error::LimitApplyFailed {
            source: Box::new(source),
            recovery,
        }
    }

    fn restore(
        &self,
        transport: &dyn SmuTransport,
        hw: &HardwareContext,
        before: &SmuStateSnapshot,
    ) -> String {
        let current = match settled_snapshot(transport, hw) {
            Ok(snapshot) => snapshot,
            Err(error) => return format!("could not read limits for rollback: {error}"),
        };
        let empty = Profile {
            pbo: None,
            apu: None,
            curve_optimizer: None,
            curve_shaper: None,
            ..Profile::from_snapshot(before)
        };
        let mut changes = Vec::new();
        let mut unknown = Vec::new();
        macro_rules! limit {
            ($requested:expr, $section:ident, $ty:ident, $field:ident, $name:expr, $original:expr, $current:expr) => {
                if $requested {
                    match ($original, $current) {
                        (Some(original), Some(current)) if original != current => {
                            changes.push((
                                $name,
                                Profile {
                                    $section: Some($ty {
                                        $field: Some(original),
                                        ..$ty::default()
                                    }),
                                    ..empty.clone()
                                },
                            ));
                        }
                        (Some(_), Some(_)) => {}
                        _ => unknown.push($name),
                    }
                }
            };
        }

        let scalar = |value: Option<f32>| {
            value
                .filter(|value| value.is_finite() && *value >= 1.0)
                .map(|value| value.round() as u32)
        };
        // APU Fast PPT and PBO PPT are the same limit on an APU. Restore it once.
        let ppt_requested = self.pbo.ppt_w.is_some() || self.apu.fast_w.is_some();
        let ppt_name = if self.apu.fast_w.is_some() {
            "Fast PPT"
        } else {
            "PPT"
        };
        let (_, fast_w) = Profile::snapshot_ppt_fields(hw.codename, before.ppt_w);
        if fast_w.is_some() {
            limit!(
                ppt_requested,
                apu,
                ApuProfile,
                fast_w,
                ppt_name,
                before.ppt_w,
                current.ppt_w
            );
        } else {
            limit!(
                ppt_requested,
                pbo,
                PboProfile,
                ppt_w,
                ppt_name,
                before.ppt_w,
                current.ppt_w
            );
        }
        limit!(
            self.pbo.scalar.is_some(),
            pbo,
            PboProfile,
            scalar,
            "scalar",
            scalar(before.pbo_scalar),
            scalar(current.pbo_scalar)
        );
        macro_rules! fields {
            ($section:ident, $ty:ident; $( $field:ident / $snapshot:ident : $label:literal ),+ $(,)?) => {
                $(limit!(self.$section.$field.is_some(), $section, $ty, $field, $label, before.$snapshot, current.$snapshot);)+
            };
        }
        fields!(pbo, PboProfile;
            tdc_a / tdc_a: "TDC",
            edc_a / edc_a: "EDC",
            tctl_c / tctl_c: "Tctl",
            fmax_mhz / fmax_mhz: "Fmax",
        );
        fields!(apu, ApuProfile;
            stapm_w / stapm_w: "STAPM",
            slow_w / slow_w: "Slow PPT",
            apu_slow_w / apu_slow_w: "APU Slow PPT",
            tdc_soc_a / tdc_soc_a: "SoC TDC",
            edc_soc_a / edc_soc_a: "SoC EDC",
            apu_skin_temp_c / apu_skin_temp_c: "APU skin temperature",
            dgpu_skin_temp_c / dgpu_skin_temp_c: "dGPU skin temperature",
        );
        if self.pbo.scalar.is_some() && hw.capabilities.set_pbo_en.is_some() {
            unknown.push("PBO scalar override state");
        }
        if self.apu.stapm_time_s.is_some() {
            unknown.push("STAPM time");
        }
        if self.apu.slow_time_s.is_some() {
            unknown.push("Slow PPT time");
        }
        if self.apu.power_mode.is_some() {
            unknown.push("APU power mode");
        }

        let mut failures = Vec::new();
        let mut failed_names = Vec::new();
        for (name, profile) in &changes {
            if let Err(error) = session::apply_profile(transport, hw, profile, true, false) {
                let reason = match error {
                    Error::HardwareClamped { clamped, .. } => {
                        let caps: Vec<_> =
                            clamped.iter().map(|limit| limit.actual.as_str()).collect();
                        format!("firmware capped the restored value at {}", caps.join(", "))
                    }
                    other => other.to_string(),
                };
                failures.push(format!("{name}: {reason}"));
                failed_names.push(*name);
            }
        }
        let mut result = if changes.is_empty() {
            "no observed limit changes to restore".into()
        } else {
            let to_verify: Vec<_> = changes
                .iter()
                .filter(|(name, _)| !failed_names.contains(name))
                .collect();
            if !to_verify.is_empty() {
                match settled_snapshot(transport, hw) {
                    Ok(after) => {
                        let unresolved: Vec<_> = to_verify
                            .into_iter()
                            .filter(|(_, profile)| !profile.diff_against(&after).is_empty())
                            .map(|(name, _)| *name)
                            .collect();
                        if !unresolved.is_empty() {
                            failures.push(format!("could not verify {}", unresolved.join(", ")));
                        }
                    }
                    Err(error) => {
                        failures.push(format!("could not verify restored limits: {error}"))
                    }
                }
            }
            if failures.is_empty() {
                "restored previous limits".into()
            } else {
                format!("limit rollback incomplete: {}", failures.join("; "))
            }
        };
        if !unknown.is_empty() {
            result.push_str("; rollback could not verify: ");
            result.push_str(&unknown.join(", "));
        }
        if self.other_settings {
            result.push_str("; not rolled back: curve settings");
        }
        result
    }
}

pub(super) fn settled_snapshot(
    transport: &dyn SmuTransport,
    hw: &HardwareContext,
) -> crate::Result<SmuStateSnapshot> {
    if hw.driver.has_pm_table {
        // Trigger a refresh and leave time for the firmware to publish the update.
        // On chunked tables the driver can hold a snapshot for a second.
        let _ = pm_table::read_telemetry(transport, hw);
        let chunked = hw
            .driver
            .pm_table_size
            .is_some_and(|size| size > pm_table::MAX_SAFE_PM_TABLE_SIZE);
        std::thread::sleep(Duration::from_millis(if chunked { 1_050 } else { 100 }));
    }
    session::capture_snapshot(transport, hw)
}
