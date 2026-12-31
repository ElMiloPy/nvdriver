//! Open-loop GP104 (GTX 1080 Mobile) P0 core-clock boost and thermal guard.
//!
//! Reuses the shared AVFS NAFLL and `VID0_PWM` register addresses from
//! [`super::gv100_p0_boost`] and the VBIOS v5.0 PWM decode table from
//! [`crate::rmapi::nvml_ctrl::VbiosVoltPwmV50`].
//!
//! Unlike GV100 (`7.5 MHz` per NDIV), Pascal GP10x NAFLL domains (`GPC`, `XBAR`,
//! `SYS`) step at `405 MHz / 32 = 12.65625 MHz` per NDIV. `NAFLL_NVD`
//! (`0x136658`) reads `0xbadf_5040` on GP104M and is never touched.
//!
//! stock divergence SD-4963: steps GP104 `XBAR`, `SYS`, and `GPC` NAFLL domains
//! in open-loop `SW_OVERRIDE_NDIV` mode with a host-side thermal guard instead
//! of running closed-loop Boost 3.0 inside the LS PMU falcon.

use super::bar0_poll::is_pri_fault_word;
use super::gv100_p0_boost::{
    NAFLL_GPC, NAFLL_NDIV_MASK, NAFLL_OFF_SW_FREQ_REQ, NAFLL_SW_OVERRIDE_NDIV, NAFLL_SYS,
    NAFLL_XBAR, THERM_TEMP_C, VID0_PWM_0, VID0_PWM_1, VID_PWM_TRIGGER,
};
use super::registers::RegisterIo;
use crate::rmapi::nvml_ctrl::VbiosVoltPwmV50;

/// Minimum/maximum plausible Pascal NAFLL NDIV accepted from boot state.
const MIN_VALID_NDIV: u16 = 16;
const MAX_VALID_NDIV: u16 = 200;

/// Raised-voltage (`>= 0.925 V`) P0 NAFLL targets (`12.65625 MHz` per NDIV).
/// Keep `XBAR` and `SYS` at `116` (~1468.1 MHz): higher values (`136` / 1721 MHz)
/// broke PMU I2C telemetry on GP104M (`50490002`).
pub const P0_RAISED_GPC_NDIV: u16 = 140; // ~1771.9 MHz
pub const P0_RAISED_XBAR_NDIV: u16 = 116; // ~1468.1 MHz
pub const P0_RAISED_SYS_NDIV: u16 = 116; // ~1468.1 MHz

/// PRIV-locked boot-voltage (`~830 mV`) conservative P0 NAFLL targets.
pub const P0_BOOT_VOLT_GPC_NDIV: u16 = 116; // ~1468.1 MHz
pub const P0_BOOT_VOLT_XBAR_NDIV: u16 = 112; // ~1417.5 MHz
pub const P0_BOOT_VOLT_SYS_NDIV: u16 = 112; // ~1417.5 MHz

/// Thermal step-down floor NDIV (`>= 84 C`).
pub const THERMAL_HOT_GPC_NDIV: u16 = 96; // ~1215.0 MHz

/// Thermal guard thresholds (deg C) with hysteresis.
pub const TEMP_WARM_ENTER_C: u32 = 78;
pub const TEMP_WARM_EXIT_C: u32 = 72;
pub const TEMP_HOT_ENTER_C: u32 = 84;

const TARGET_VOLT_UV: u32 = 1_025_000;
const MAX_VOLT_UV: u32 = 1_050_000;
const MIN_RAISED_VOLT_UV: u32 = 925_000;
const RAMP_STEP_NDIV: u16 = 8;
const RAMP_DELAY_US: u32 = 500;
const VR_SETTLE_US: u32 = 2_000;

/// Pascal NAFLL `NDIV` -> 1x frequency in kHz (`405 MHz / 32` per step).
#[inline]
pub const fn ndiv_to_khz(ndiv: u16) -> u32 {
    (ndiv as u32).saturating_mul(405_000) / 32
}

#[inline]
fn req_ndiv(raw: u32) -> u16 {
    ((raw & NAFLL_NDIV_MASK) >> 4) as u16
}

#[inline]
fn encode_req(base_word: u32, ndiv: u16) -> u32 {
    (base_word & !NAFLL_NDIV_MASK) | NAFLL_SW_OVERRIDE_NDIV | ((ndiv as u32) << 4)
}

/// Captured pre-boost voltage and NAFLL request words for clean teardown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp104P0Baseline {
    pub pwm_0: u32,
    pub pwm_1: u32,
    pub gpc_req: u32,
    pub xbar_req: u32,
    pub sys_req: u32,
}

/// Resulting boost state after applying [`apply_gp104_p0_boost`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gp104P0Outcome {
    pub volt_raised: bool,
    pub gpc_ndiv: u16,
    pub xbar_ndiv: u16,
    pub sys_ndiv: u16,
}

fn ramp_domain<R: RegisterIo>(
    io: &mut R,
    base: u32,
    base_word: u32,
    from: u16,
    to: u16,
    delay_us: &mut impl FnMut(u32),
) {
    let mut cur = from;
    if to > cur {
        while cur < to {
            cur = cur.saturating_add(RAMP_STEP_NDIV).min(to);
            let _ = io.write32(base + NAFLL_OFF_SW_FREQ_REQ, encode_req(base_word, cur));
            delay_us(RAMP_DELAY_US);
        }
    } else if to < cur {
        while cur > to {
            cur = cur.saturating_sub(RAMP_STEP_NDIV).max(to);
            let _ = io.write32(base + NAFLL_OFF_SW_FREQ_REQ, encode_req(base_word, cur));
            delay_us(RAMP_DELAY_US);
        }
    }
}

/// Snapshots GP104 boot voltage/NAFLL registers, optionally raises `VID0_PWM_1`
/// up to ~1.025 V when `vbios_pwm` is present and writable, and smoothly ramps
/// `XBAR`, `SYS`, and `GPC` to P0 targets.
pub fn apply_gp104_p0_boost<R: RegisterIo>(
    io: &mut R,
    vbios_pwm: Option<VbiosVoltPwmV50>,
    delay_us: impl FnMut(u32),
) -> Option<(Gp104P0Baseline, Gp104P0Outcome)> {
    apply_gp104_p0_boost_with_volt_raised(io, vbios_pwm, false, delay_us)
}

/// Same as [`apply_gp104_p0_boost`], but when `pmu_volt_raised` is true the caller has
/// already raised and verified both `LOGIC` and `SRAM` rails through the PMU, so direct
/// `VID0_PWM_1` programming is skipped and raised P0 targets are unlocked immediately.
pub fn apply_gp104_p0_boost_with_volt_raised<R: RegisterIo>(
    io: &mut R,
    vbios_pwm: Option<VbiosVoltPwmV50>,
    pmu_volt_raised: bool,
    mut delay_us: impl FnMut(u32),
) -> Option<(Gp104P0Baseline, Gp104P0Outcome)> {
    let pwm_0 = io.read32(VID0_PWM_0).ok()?;
    let pwm_1 = io.read32(VID0_PWM_1).ok()?;
    let gpc_req = io.read32(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ).ok()?;
    let xbar_req = io.read32(NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ).ok()?;
    let sys_req = io.read32(NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ).ok()?;

    if [pwm_0, pwm_1, gpc_req, xbar_req, sys_req]
        .into_iter()
        .any(is_pri_fault_word)
    {
        return None;
    }

    let gpc_from = req_ndiv(gpc_req);
    let xbar_from = req_ndiv(xbar_req);
    let sys_from = req_ndiv(sys_req);
    if [gpc_from, xbar_from, sys_from]
        .into_iter()
        .any(|n| !(MIN_VALID_NDIV..=MAX_VALID_NDIV).contains(&n))
    {
        return None;
    }

    let baseline = Gp104P0Baseline {
        pwm_0,
        pwm_1,
        gpc_req,
        xbar_req,
        sys_req,
    };

    let mut volt_raised = pmu_volt_raised;
    let period = pwm_0 & 0xfff;
    let cur_duty = pwm_1 & 0xfff;
    if !pmu_volt_raised
        && let Some(vp) = vbios_pwm
        && period >= 32
        && vp.offset_scale_uv != 0
        && vp.base_uv >= 0
    {
        let ceiling_uv = vp.max_uv.min(MAX_VOLT_UV);
        let target_uv = TARGET_VOLT_UV.clamp(vp.min_uv, ceiling_uv);
        let duty = if vp.offset_scale_uv > 0 {
            let eff = (i64::from(target_uv) - i64::from(vp.base_uv)).max(0) * i64::from(period)
                / i64::from(vp.offset_scale_uv);
            (eff as u32).min(period)
        } else {
            // Negative offset_scale_uv inverts raw duty: uv = base + (period - raw) * scale / period.
            let mag = i64::from(vp.offset_scale_uv.unsigned_abs());
            let eff = (i64::from(vp.base_uv) - i64::from(target_uv)).max(0) * i64::from(period)
                / mag.max(1);
            period.saturating_sub((eff as u32).min(period))
        };
        if duty > cur_duty {
            let _ = io.write32(VID0_PWM_1, duty | VID_PWM_TRIGGER);
            delay_us(VR_SETTLE_US);
            if vp
                .live_volt_uv(|off| io.read32(off as u32).unwrap_or(0xbadf_5040))
                .is_some_and(|uv| uv >= MIN_RAISED_VOLT_UV)
            {
                volt_raised = true;
            }
        }
    }

    let (gpc_to, xbar_to, sys_to) = if volt_raised {
        (P0_RAISED_GPC_NDIV, P0_RAISED_XBAR_NDIV, P0_RAISED_SYS_NDIV)
    } else {
        (
            P0_BOOT_VOLT_GPC_NDIV,
            P0_BOOT_VOLT_XBAR_NDIV,
            P0_BOOT_VOLT_SYS_NDIV,
        )
    };

    ramp_domain(
        io,
        NAFLL_XBAR,
        xbar_req,
        xbar_from,
        xbar_to.max(xbar_from),
        &mut delay_us,
    );
    ramp_domain(
        io,
        NAFLL_SYS,
        sys_req,
        sys_from,
        sys_to.max(sys_from),
        &mut delay_us,
    );
    ramp_domain(
        io,
        NAFLL_GPC,
        gpc_req,
        gpc_from,
        gpc_to.max(gpc_from),
        &mut delay_us,
    );

    Some((
        baseline,
        Gp104P0Outcome {
            volt_raised,
            gpc_ndiv: gpc_to.max(gpc_from),
            xbar_ndiv: xbar_to.max(xbar_from),
            sys_ndiv: sys_to.max(sys_from),
        },
    ))
}

/// 1 Hz on-die thermal guard with hysteresis for GP104 open-loop P0 boost.
pub fn step_gp104_thermal_guard<R: RegisterIo>(
    io: &mut R,
    current_gpc: u16,
    max_gpc: u16,
    mut delay_us: impl FnMut(u32),
) -> u16 {
    let Ok(raw_temp) = io.read32(THERM_TEMP_C) else {
        return current_gpc;
    };
    if is_pri_fault_word(raw_temp) {
        return current_gpc;
    }
    let temp_c = raw_temp & 0x1ff;
    let target = if temp_c >= TEMP_HOT_ENTER_C {
        THERMAL_HOT_GPC_NDIV.min(max_gpc)
    } else if temp_c >= TEMP_WARM_ENTER_C {
        P0_BOOT_VOLT_GPC_NDIV.min(max_gpc)
    } else if temp_c <= TEMP_WARM_EXIT_C {
        max_gpc
    } else {
        current_gpc
    };
    if target != current_gpc
        && let Ok(cur_word) = io.read32(NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ)
        && !is_pri_fault_word(cur_word)
    {
        ramp_domain(io, NAFLL_GPC, cur_word, current_gpc, target, &mut delay_us);
    }
    target
}

/// Smoothly lowers `GPC`, `SYS`, and `XBAR` back to baseline NDIVs before
/// restoring `VID0_PWM_1` so voltage never drops under an elevated clock.
pub fn restore_gp104_p0_baseline<R: RegisterIo>(
    io: &mut R,
    baseline: &Gp104P0Baseline,
    mut delay_us: impl FnMut(u32),
) {
    for (base, orig_word) in [
        (NAFLL_GPC, baseline.gpc_req),
        (NAFLL_SYS, baseline.sys_req),
        (NAFLL_XBAR, baseline.xbar_req),
    ] {
        if let Ok(cur) = io.read32(base + NAFLL_OFF_SW_FREQ_REQ)
            && !is_pri_fault_word(cur)
        {
            ramp_domain(
                io,
                base,
                orig_word,
                req_ndiv(cur),
                req_ndiv(orig_word),
                &mut delay_us,
            );
        }
    }
    let _ = io.write32(VID0_PWM_1, (baseline.pwm_1 & 0xfff) | VID_PWM_TRIGGER);
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use nv_rs_abi::NvStatus;
    use std::vec::Vec;

    struct MockRegs {
        pwm_0: u32,
        pwm_1: u32,
        pwm_locked: bool,
        gpc: u32,
        xbar: u32,
        sys: u32,
        temp_c: u32,
        writes: Vec<(u32, u32)>,
    }

    impl MockRegs {
        fn gp104m_boot(pwm_locked: bool) -> Self {
            Self {
                pwm_0: 0x0000_00a0,
                pwm_1: 0x0000_0041,
                pwm_locked,
                gpc: 0x3020_030c,
                xbar: 0x3020_030c,
                sys: 0x3020_030c,
                temp_c: 52,
                writes: Vec::new(),
            }
        }
    }

    impl RegisterIo for MockRegs {
        fn read32(&mut self, offset: u32) -> Result<u32, NvStatus> {
            match offset {
                VID0_PWM_0 => Ok(self.pwm_0),
                VID0_PWM_1 => Ok(self.pwm_1),
                THERM_TEMP_C => Ok(self.temp_c),
                x if x == NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ => Ok(self.gpc),
                x if x == NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ => Ok(self.xbar),
                x if x == NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ => Ok(self.sys),
                _ => Ok(0xbadf_5040),
            }
        }

        fn write32(&mut self, offset: u32, value: u32) -> Result<(), NvStatus> {
            self.writes.push((offset, value));
            match offset {
                VID0_PWM_1 => {
                    if !self.pwm_locked {
                        self.pwm_1 = value & 0xfff;
                    }
                }
                x if x == NAFLL_GPC + NAFLL_OFF_SW_FREQ_REQ => self.gpc = value,
                x if x == NAFLL_XBAR + NAFLL_OFF_SW_FREQ_REQ => self.xbar = value,
                x if x == NAFLL_SYS + NAFLL_OFF_SW_FREQ_REQ => self.sys = value,
                _ => {}
            }
            Ok(())
        }
    }

    fn test_pwm() -> VbiosVoltPwmV50 {
        VbiosVoltPwmV50 {
            min_uv: 600_000,
            max_uv: 1_200_000,
            base_uv: 600_000,
            offset_scale_uv: 600_000,
        }
    }

    #[test]
    fn raised_voltage_ramps_to_1771_mhz_and_restores_clocks_before_voltage() {
        let mut regs = MockRegs::gp104m_boot(false);
        let (baseline, out) =
            apply_gp104_p0_boost(&mut regs, Some(test_pwm()), |_| {}).expect("boost succeeds");
        assert!(out.volt_raised);
        assert_eq!(out.gpc_ndiv, P0_RAISED_GPC_NDIV);
        assert_eq!(req_ndiv(regs.gpc), P0_RAISED_GPC_NDIV);
        assert_eq!(req_ndiv(regs.xbar), P0_RAISED_XBAR_NDIV);
        assert_eq!(req_ndiv(regs.sys), P0_RAISED_SYS_NDIV);
        assert_eq!(regs.writes[0].0, VID0_PWM_1);

        regs.writes.clear();
        restore_gp104_p0_baseline(&mut regs, &baseline, |_| {});
        assert_eq!(req_ndiv(regs.gpc), 48);
        assert_eq!(req_ndiv(regs.xbar), 48);
        assert_eq!(req_ndiv(regs.sys), 48);
        assert_eq!(regs.pwm_1, 0x41);
        assert_eq!(regs.writes.last().unwrap().0, VID0_PWM_1);
    }

    #[test]
    fn priv_locked_pwm_clamps_to_boot_voltage_target() {
        let mut regs = MockRegs::gp104m_boot(true);
        let (_, out) =
            apply_gp104_p0_boost(&mut regs, Some(test_pwm()), |_| {}).expect("boost succeeds");
        assert!(!out.volt_raised);
        assert_eq!(out.gpc_ndiv, P0_BOOT_VOLT_GPC_NDIV);
        assert_eq!(req_ndiv(regs.gpc), P0_BOOT_VOLT_GPC_NDIV);
        assert_eq!(req_ndiv(regs.xbar), P0_BOOT_VOLT_XBAR_NDIV);
        assert_eq!(req_ndiv(regs.sys), P0_BOOT_VOLT_SYS_NDIV);
    }

    #[test]
    fn thermal_guard_steps_down_and_recovers_with_hysteresis() {
        let mut regs = MockRegs::gp104m_boot(false);
        let (_, out) = apply_gp104_p0_boost(&mut regs, Some(test_pwm()), |_| {}).unwrap();
        regs.temp_c = 80;
        let g1 = step_gp104_thermal_guard(&mut regs, out.gpc_ndiv, out.gpc_ndiv, |_| {});
        assert_eq!(g1, P0_BOOT_VOLT_GPC_NDIV);
        regs.temp_c = 85;
        let g2 = step_gp104_thermal_guard(&mut regs, g1, out.gpc_ndiv, |_| {});
        assert_eq!(g2, THERMAL_HOT_GPC_NDIV);
        regs.temp_c = 75;
        let g3 = step_gp104_thermal_guard(&mut regs, g2, out.gpc_ndiv, |_| {});
        assert_eq!(g3, g2);
        regs.temp_c = 70;
        let g4 = step_gp104_thermal_guard(&mut regs, g3, out.gpc_ndiv, |_| {});
        assert_eq!(g4, out.gpc_ndiv);
    }

    #[test]
    fn negative_offset_scale_raises_duty_to_target_and_restores() {
        // Period = 160, base = 1.20 V, scale = -0.60 V:
        // uv = 1.20 - (160 - raw) * 0.60 / 160 = 0.60 + raw * 0.60 / 160.
        // raw = 60 -> 825 mV (boot); target 1025 mV -> raw = 114 (1027.5 mV).
        let mut regs = MockRegs::gp104m_boot(false);
        regs.pwm_1 = 60;
        let neg_pwm = VbiosVoltPwmV50 {
            min_uv: 600_000,
            max_uv: 1_200_000,
            base_uv: 1_200_000,
            offset_scale_uv: -600_000,
        };
        let (baseline, out) =
            apply_gp104_p0_boost(&mut regs, Some(neg_pwm), |_| {}).expect("boost succeeds");
        assert!(out.volt_raised);
        assert_eq!(out.gpc_ndiv, P0_RAISED_GPC_NDIV);
        assert_eq!(regs.pwm_1 & 0xfff, 114);
        assert_eq!(
            neg_pwm.live_volt_uv(|off| match off {
                0x2_0340 => regs.pwm_0,
                0x2_0344 => regs.pwm_1,
                _ => 0,
            }),
            Some(1_027_500)
        );
        restore_gp104_p0_baseline(&mut regs, &baseline, |_| {});
        assert_eq!(regs.pwm_1, 60);
    }
}
