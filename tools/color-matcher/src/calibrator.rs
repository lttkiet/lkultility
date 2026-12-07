use crate::debug_log::{log_line, reset_log};
use crate::fiducial::DetectedMonitorSample;
use crate::icc::GammaLut;
use crate::monitor::{
    MonitorManager, VCP_BLUE_GAIN, VCP_BRIGHTNESS, VCP_CONTRAST, VCP_GREEN_GAIN, VCP_RED_GAIN,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const GRAY_STEPS: [u8; 6] = [38, 76, 128, 178, 217, 245];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CalibrationPhase {
    Idle,
    WhitePointDdc { iteration: usize },
    ContrastDdc { iteration: usize, measuring_low: bool },
    GrayscaleRamp { step_idx: usize },
    Verify,
    Done,
    Error(String),
}

#[derive(Clone, Debug)]
pub struct CalibrationResult {
    pub monitor_index: usize,
    pub icc_path: Option<PathBuf>,
    pub final_delta_rgb: f32,
}

pub struct Calibrator {
    pub phase: CalibrationPhase,
    pub reference_monitor: usize,
    pub patch_color: [u8; 3],
    pub status_message: String,
    pub results: Vec<CalibrationResult>,

    last_change: Instant,
    sample_buffer: HashMap<usize, Vec<[f32; 3]>>,
    /// Per monitor: list of (input_level_0_255, measured_target_rgb, measured_ref_rgb)
    ramp_measurements: HashMap<usize, Vec<(u8, [f32; 3], [f32; 3])>>,
    /// Accumulated LUTs per monitor
    luts: HashMap<usize, GammaLut>,
    low_err_streak: usize,
    contrast_high_luma: HashMap<usize, f32>,
    /// Unclipped patch level (auto-lowered if camera sensor clips >= 235)
    safe_high_level: u8,
    gray_steps: Vec<u8>,
}

impl Default for Calibrator {
    fn default() -> Self {
        Self::new()
    }
}

impl Calibrator {
    pub fn new() -> Self {
        Self {
            phase: CalibrationPhase::Idle,
            reference_monitor: 0,
            patch_color: [220, 220, 220],
            status_message: "Ready. Frame all monitors in the phone camera.".to_string(),
            results: Vec::new(),
            last_change: Instant::now(),
            sample_buffer: HashMap::new(),
            ramp_measurements: HashMap::new(),
            luts: HashMap::new(),
            low_err_streak: 0,
            contrast_high_luma: HashMap::new(),
            safe_high_level: 200,
            gray_steps: GRAY_STEPS.to_vec(),
        }
    }

    pub fn start(&mut self, reference_monitor: usize, manager: &mut MonitorManager) {
        reset_log();
        log_line(&format!(
            "=== Calibration started (ref=Mon #{}, brightness locked at 100%) ===",
            reference_monitor
        ));
        manager.reset_all_luts();

        // Lock DDC brightness at full (100%) on all DDC-capable monitors
        let ddc_ids: Vec<(usize, u16)> = manager
            .monitors
            .iter()
            .filter(|m| m.ddc_supported)
            .map(|m| (m.index, m.max_brightness))
            .collect();
        for (idx, max_b) in ddc_ids {
            let _ = manager.set_vcp(idx, VCP_BRIGHTNESS, max_b);
        }

        for m in &manager.monitors {
            log_line(&format!(
                "  Mon #{}: '{}' ddc={} bri={:?} con={:?} rgb=({:?},{:?},{:?})",
                m.index, m.friendly_name, m.ddc_supported, m.brightness, m.contrast, m.red_gain, m.green_gain, m.blue_gain
            ));
        }
        self.reference_monitor = reference_monitor;
        self.results.clear();
        self.sample_buffer.clear();
        self.ramp_measurements.clear();
        self.luts.clear();
        self.low_err_streak = 0;
        self.contrast_high_luma.clear();
        self.safe_high_level = 200;
        self.gray_steps = GRAY_STEPS.to_vec();

        self.patch_color = [self.safe_high_level; 3];
        self.phase = CalibrationPhase::WhitePointDdc { iteration: 0 };
        self.last_change = Instant::now();
        self.status_message = "Phase 1/4: Finding unclipped level & tuning RGB gain...".to_string();
    }

    pub fn stop(&mut self) {
        self.phase = CalibrationPhase::Idle;
        self.patch_color = [220, 220, 220];
        self.sample_buffer.clear();
        self.status_message = "Calibration stopped.".to_string();
    }

    pub fn update(&mut self, samples: &[DetectedMonitorSample], manager: &mut MonitorManager) {
        match self.phase.clone() {
            CalibrationPhase::Idle | CalibrationPhase::Done | CalibrationPhase::Error(_) => return,
            CalibrationPhase::WhitePointDdc { iteration } => {
                // Allow 600ms for monitor DDC/CI OSD & backlight to settle
                if self.last_change.elapsed() < Duration::from_millis(600) {
                    return;
                }
                self.collect_samples(samples);

                let ref_buf_len = self
                    .sample_buffer
                    .get(&self.reference_monitor)
                    .map(|v| v.len())
                    .unwrap_or(0);
                if ref_buf_len < 3 {
                    return;
                }

                let Some(ref_rgb) = self.mean_buffered(self.reference_monitor) else {
                    return;
                };

                let mon_indices: Vec<usize> = self
                    .sample_buffer
                    .keys()
                    .copied()
                    .filter(|&id| id != self.reference_monitor)
                    .collect();

                if mon_indices.is_empty() {
                    self.status_message =
                        "Waiting to detect at least 2 monitors in the camera view...".to_string();
                    self.sample_buffer.clear();
                    return;
                }

                // Check for camera sensor clipping (>= 235) on any monitor
                let mut peak_ch = ref_rgb[0].max(ref_rgb[1]).max(ref_rgb[2]);
                for &mon_id in &mon_indices {
                    if let Some(rgb) = self.mean_buffered(mon_id) {
                        peak_ch = peak_ch.max(rgb[0]).max(rgb[1]).max(rgb[2]);
                    }
                }
                if peak_ch >= 235.0 && self.safe_high_level > 80 {
                    self.safe_high_level = ((self.safe_high_level as f32) * 0.78).round().max(75.0) as u8;
                    self.patch_color = [self.safe_high_level; 3];
                    self.sample_buffer.clear();
                    self.last_change = Instant::now();
                    log_line(&format!(
                        "Phase1 clipping detected (peak={:.1}), lowering patch_level to {}",
                        peak_ch, self.safe_high_level
                    ));
                    self.status_message = format!(
                        "Phase 1/4: Avoiding camera clipping (patch={})...",
                        self.safe_high_level
                    );
                    return;
                }

                let mut max_err = 0.0f32;
                let mut any_ddc_changed = false;

                for mon_id in mon_indices {
                    let Some(rgb) = self.mean_buffered(mon_id) else {
                        continue;
                    };
                    // Measure normalized chroma/tint error (brightness stays locked at 100%)
                    let err = chroma_distance(rgb, ref_rgb) * 255.0;
                    max_err = max_err.max(err);
                    log_line(&format!(
                        "Phase1 iter={} ref=({:.1},{:.1},{:.1}) Mon #{} = ({:.1},{:.1},{:.1}) chroma_err={:.2}",
                        iteration, ref_rgb[0], ref_rgb[1], ref_rgb[2], mon_id, rgb[0], rgb[1], rgb[2], err
                    ));

                    if let Some(mon) = manager.monitors.get(mon_id).cloned() {
                        if mon.ddc_supported && err > 3.5 {
                            // Adjust R/G/B gain relative to reference channel ratios while
                            // keeping the highest gain channel pinned near its full level.
                            let avg_target = (rgb[0] + rgb[1] + rgb[2]) / 3.0;
                            let avg_ref = (ref_rgb[0] + ref_rgb[1] + ref_rgb[2]) / 3.0;
                            if avg_target > 1.0 && avg_ref > 1.0 {
                                let gains = [
                                    (VCP_RED_GAIN, mon.red_gain, rgb[0] / avg_target, ref_rgb[0] / avg_ref),
                                    (VCP_GREEN_GAIN, mon.green_gain, rgb[1] / avg_target, ref_rgb[1] / avg_ref),
                                    (VCP_BLUE_GAIN, mon.blue_gain, rgb[2] / avg_target, ref_rgb[2] / avg_ref),
                                ];
                                let mut next_gains = [0u16; 3];
                                let mut valid = true;
                                for (i, &(_vcp, cur_opt, cur_ratio, ref_ratio)) in gains.iter().enumerate() {
                                    if let Some(cur_g) = cur_opt {
                                        let ratio_err = ref_ratio - cur_ratio;
                                        let step = (ratio_err * mon.max_gain as f32 * 0.5).round() as i32;
                                        next_gains[i] = (cur_g as i32 + step).clamp(25, mon.max_gain as i32) as u16;
                                    } else {
                                        valid = false;
                                    }
                                }
                                if valid {
                                    // Normalize so the highest gain channel stays at max(init_gains) or >= 50
                                    let peak_target = mon
                                        .init_red_gain
                                        .into_iter()
                                        .chain(mon.init_green_gain)
                                        .chain(mon.init_blue_gain)
                                        .max()
                                        .unwrap_or(mon.max_gain / 2)
                                        .max(mon.max_gain / 2);
                                    let cur_peak = *next_gains.iter().max().unwrap_or(&1);
                                    if cur_peak > 0 && cur_peak < peak_target {
                                        let scale = peak_target as f32 / cur_peak as f32;
                                        for g in &mut next_gains {
                                            *g = ((*g as f32 * scale).round() as u16).clamp(25, mon.max_gain);
                                        }
                                    }
                                    for (i, &(vcp, cur_opt, _, _)) in gains.iter().enumerate() {
                                        if let Some(cur_g) = cur_opt {
                                            if next_gains[i] != cur_g {
                                                let _ = manager.set_vcp(mon_id, vcp, next_gains[i]);
                                                any_ddc_changed = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                self.sample_buffer.clear();
                self.last_change = Instant::now();

                if max_err <= 4.0 {
                    self.low_err_streak += 1;
                } else {
                    self.low_err_streak = 0;
                }

                if (!any_ddc_changed && self.low_err_streak >= 2)
                    || self.low_err_streak >= 2
                    || iteration >= 8
                {
                    // Move to Contrast tuning using proven-unclipped high level
                    self.contrast_high_luma.clear();
                    self.patch_color = [self.safe_high_level; 3];
                    self.phase = CalibrationPhase::ContrastDdc {
                        iteration: 0,
                        measuring_low: false,
                    };
                    self.status_message = "Phase 2/4: Tuning DDC contrast...".to_string();
                } else {
                    self.phase = CalibrationPhase::WhitePointDdc {
                        iteration: iteration + 1,
                    };
                    self.status_message = format!(
                        "Phase 1/4: Tuning RGB gain (iter {}, chroma_err={:.1})...",
                        iteration + 1,
                        max_err
                    );
                }
            }
            CalibrationPhase::ContrastDdc {
                iteration,
                measuring_low,
            } => {
                if self.last_change.elapsed() < Duration::from_millis(500) {
                    return;
                }
                self.collect_samples(samples);

                let ref_len = self
                    .sample_buffer
                    .get(&self.reference_monitor)
                    .map(|v| v.len())
                    .unwrap_or(0);
                if ref_len < 3 {
                    return;
                }

                let Some(ref_rgb) = self.mean_buffered(self.reference_monitor) else {
                    return;
                };
                let mon_indices: Vec<usize> = self
                    .sample_buffer
                    .keys()
                    .copied()
                    .filter(|&id| id != self.reference_monitor)
                    .collect();
                if mon_indices.is_empty() {
                    self.sample_buffer.clear();
                    return;
                }

                if !measuring_low {
                    self.contrast_high_luma
                        .insert(self.reference_monitor, luma_rgb(ref_rgb));
                    for mon_id in mon_indices {
                        if let Some(rgb) = self.mean_buffered(mon_id) {
                            self.contrast_high_luma.insert(mon_id, luma_rgb(rgb));
                        }
                    }
                    self.sample_buffer.clear();
                    let low_lvl = (self.safe_high_level / 3).max(32);
                    self.patch_color = [low_lvl; 3];
                    self.last_change = Instant::now();
                    self.phase = CalibrationPhase::ContrastDdc {
                        iteration,
                        measuring_low: true,
                    };
                } else {
                    let ref_hi = self
                        .contrast_high_luma
                        .get(&self.reference_monitor)
                        .copied()
                        .unwrap_or(100.0);
                    let ref_lo = luma_rgb(ref_rgb).max(1.0);
                    let ref_ratio = ref_hi / ref_lo;

                    let mut any_changed = false;
                    for mon_id in mon_indices {
                        let Some(rgb) = self.mean_buffered(mon_id) else {
                            continue;
                        };
                        let tgt_hi = self
                            .contrast_high_luma
                            .get(&mon_id)
                            .copied()
                            .unwrap_or(100.0);
                        let tgt_lo = luma_rgb(rgb).max(1.0);
                        let tgt_ratio = tgt_hi / tgt_lo;

                        let ratio_err = ref_ratio - tgt_ratio;
                        log_line(&format!(
                            "Phase2 Contrast iter={} ref_ratio={:.2} Mon #{} ratio={:.2}",
                            iteration, ref_ratio, mon_id, tgt_ratio
                        ));

                        if let Some(mon) = manager.monitors.get(mon_id).cloned() {
                            if mon.ddc_supported && ratio_err.abs() > 0.25 {
                                if let Some(cur_c) = mon.contrast {
                                    let step = (ratio_err * 5.0).round() as i32;
                                    let max_c = mon.max_contrast.min(75) as i32;
                                    let next_c = (cur_c as i32 + step).clamp(35, max_c) as u16;
                                    if next_c != cur_c {
                                        let _ = manager.set_vcp(mon_id, VCP_CONTRAST, next_c);
                                        any_changed = true;
                                    }
                                }
                            }
                        }
                    }

                    self.sample_buffer.clear();
                    self.last_change = Instant::now();

                    if !any_changed || iteration >= 3 {
                        // Build 6 unclipped gray steps from 32 up to safe_high_level
                        let hi = self.safe_high_level as f32;
                        let lo = 32.0f32;
                        self.gray_steps = (0..6)
                            .map(|i| (lo + (hi - lo) * (i as f32 / 5.0)).round() as u8)
                            .collect();
                        let g0 = self.gray_steps[0];
                        self.patch_color = [g0, g0, g0];
                        self.phase = CalibrationPhase::GrayscaleRamp { step_idx: 0 };
                        self.status_message = format!(
                            "Phase 3/4: Measuring grayscale ramp (step 1/{})...",
                            self.gray_steps.len()
                        );
                    } else {
                        self.patch_color = [self.safe_high_level; 3];
                        self.phase = CalibrationPhase::ContrastDdc {
                            iteration: iteration + 1,
                            measuring_low: false,
                        };
                        self.status_message = format!(
                            "Phase 2/4: Tuning DDC contrast (iter {})...",
                            iteration + 2
                        );
                    }
                }
            }
            CalibrationPhase::GrayscaleRamp { step_idx } => {
                if self.last_change.elapsed() < Duration::from_millis(350) {
                    return;
                }
                self.collect_samples(samples);

                let ref_len = self
                    .sample_buffer
                    .get(&self.reference_monitor)
                    .map(|v| v.len())
                    .unwrap_or(0);
                if ref_len < 3 {
                    return;
                }

                let Some(ref_rgb) = self.mean_buffered(self.reference_monitor) else {
                    return;
                };
                let level = self.gray_steps[step_idx];

                let mon_indices: Vec<usize> = self
                    .sample_buffer
                    .keys()
                    .copied()
                    .filter(|&id| id != self.reference_monitor)
                    .collect();

                if mon_indices.is_empty() {
                    self.sample_buffer.clear();
                    return;
                }

                for mon_id in mon_indices {
                    if let Some(rgb) = self.mean_buffered(mon_id) {
                        log_line(&format!(
                            "Phase2 step={} (lvl={}) ref=({:.1},{:.1},{:.1}) Mon #{} = ({:.1},{:.1},{:.1})",
                            step_idx, level, ref_rgb[0], ref_rgb[1], ref_rgb[2], mon_id, rgb[0], rgb[1], rgb[2]
                        ));
                        self.ramp_measurements
                            .entry(mon_id)
                            .or_default()
                            .push((level, rgb, ref_rgb));
                    }
                }

                self.sample_buffer.clear();
                self.last_change = Instant::now();

                let next_step = step_idx + 1;
                if next_step < self.gray_steps.len() {
                    let g = self.gray_steps[next_step];
                    self.patch_color = [g, g, g];
                    self.phase = CalibrationPhase::GrayscaleRamp {
                        step_idx: next_step,
                    };
                    self.status_message = format!(
                        "Phase 3/4: Measuring grayscale ramp (step {}/{})...",
                        next_step + 1,
                        self.gray_steps.len()
                    );
                } else {
                    // Build LUTs and apply live for verification
                    self.luts.clear();
                    for (&mon_id, points) in &self.ramp_measurements {
                        if !points.is_empty() {
                            let lut = build_lut_from_measurements(points);
                            let _ = manager.apply_live_lut(mon_id, &lut);
                            self.luts.insert(mon_id, lut);
                        }
                    }
                    self.patch_color = [self.safe_high_level; 3];
                    self.phase = CalibrationPhase::Verify;
                    self.last_change = Instant::now();
                    self.status_message = "Phase 4/4: Verifying calibrated match...".to_string();
                }
            }
            CalibrationPhase::Verify => {
                if self.last_change.elapsed() < Duration::from_millis(450) {
                    return;
                }
                self.collect_samples(samples);

                let ref_len = self
                    .sample_buffer
                    .get(&self.reference_monitor)
                    .map(|v| v.len())
                    .unwrap_or(0);
                if ref_len < 3 {
                    return;
                }
                let Some(ref_rgb) = self.mean_buffered(self.reference_monitor) else {
                    return;
                };

                let mut results = Vec::new();
                for (&mon_id, lut) in &self.luts {
                    let measured = self.mean_buffered(mon_id);
                    let final_delta = measured
                        .map(|rgb| rgb_distance(rgb, ref_rgb))
                        .unwrap_or(0.0);
                    log_line(&format!(
                        "Phase3 Verify: ref=({:.1},{:.1},{:.1}) Mon #{} = {:?} final_dRGB={:.2}",
                        ref_rgb[0], ref_rgb[1], ref_rgb[2], mon_id, measured, final_delta
                    ));
                    let icc_path = manager.save_and_apply_icc(mon_id, lut).ok();
                    results.push(CalibrationResult {
                        monitor_index: mon_id,
                        icc_path,
                        final_delta_rgb: final_delta,
                    });
                }

                self.sample_buffer.clear();
                self.results = results;
                self.patch_color = [220, 220, 220];
                self.phase = CalibrationPhase::Done;
                self.status_message = format!(
                    "Calibration complete! Applied ICC profiles to {} monitor(s).",
                    self.results.len()
                );
            }
        }
    }

    fn collect_samples(&mut self, samples: &[DetectedMonitorSample]) {
        for s in samples {
            self.sample_buffer
                .entry(s.monitor_id)
                .or_default()
                .push(s.mean_rgb);
        }
    }

    fn mean_buffered(&self, mon_id: usize) -> Option<[f32; 3]> {
        let buf = self.sample_buffer.get(&mon_id)?;
        if buf.is_empty() {
            return None;
        }
        let n = buf.len() as f32;
        let mut sum = [0.0f32; 3];
        for rgb in buf {
            sum[0] += rgb[0];
            sum[1] += rgb[1];
            sum[2] += rgb[2];
        }
        Some([sum[0] / n, sum[1] / n, sum[2] / n])
    }
}

/// Build a smooth, strictly monotonic 256-entry 1D LUT per channel in linearized space,
/// preserving full brightness (brightest channel at 255 stays at 1.0).
fn build_lut_from_measurements(points: &[(u8, [f32; 3], [f32; 3])]) -> GammaLut {
    let mut r_curve = [0.0f32; 256];
    let mut g_curve = [0.0f32; 256];
    let mut b_curve = [0.0f32; 256];

    for ch in 0..3 {
        let mut ctrl: Vec<(f32, f32)> = Vec::with_capacity(points.len() + 2);
        ctrl.push((0.0, 0.0));

        for &(lvl, tgt, ref_v) in points {
            let x = lvl as f32 / 255.0;
            let tgt_lin = [
                (tgt[0] / 255.0).clamp(0.01, 1.0).powf(2.2),
                (tgt[1] / 255.0).clamp(0.01, 1.0).powf(2.2),
                (tgt[2] / 255.0).clamp(0.01, 1.0).powf(2.2),
            ];
            let ref_lin = [
                (ref_v[0] / 255.0).clamp(0.01, 1.0).powf(2.2),
                (ref_v[1] / 255.0).clamp(0.01, 1.0).powf(2.2),
                (ref_v[2] / 255.0).clamp(0.01, 1.0).powf(2.2),
            ];

            let tgt_luma = (0.2126 * tgt_lin[0] + 0.7152 * tgt_lin[1] + 0.0722 * tgt_lin[2]).max(1e-4);
            let ref_luma = (0.2126 * ref_lin[0] + 0.7152 * ref_lin[1] + 0.0722 * ref_lin[2]).max(1e-4);

            let tint_ratio = ((ref_lin[ch] / ref_luma) / (tgt_lin[ch] / tgt_luma)).clamp(0.55, 1.55);
            let max_tint = (0..3)
                .map(|c| ((ref_lin[c] / ref_luma) / (tgt_lin[c] / tgt_luma)).clamp(0.55, 1.55))
                .fold(1.0f32, f32::max);
            let lin_ratio = tint_ratio / max_tint;

            let damped_lin_ratio = 1.0 + (lin_ratio - 1.0) * 0.85;
            let gamma_scale = damped_lin_ratio.clamp(0.25, 1.0).powf(1.0 / 2.2);
            let y = (x * gamma_scale).clamp(0.0, 1.0);
            ctrl.push((x, y));
        }

        if let Some(&(last_x, last_y)) = ctrl.last() {
            if last_x > 0.1 && last_x < 1.0 {
                let top_y = (last_y / last_x).clamp(0.25, 1.0);
                ctrl.push((1.0, top_y));
            }
        }

        let curve = match ch {
            0 => &mut r_curve,
            1 => &mut g_curve,
            _ => &mut b_curve,
        };

        let mut prev = 0.0f32;
        for i in 0..256 {
            let x = i as f32 / 255.0;
            let y = interpolate_piecewise(&ctrl, x).max(prev);
            curve[i] = y.clamp(0.0, 1.0);
            prev = curve[i];
        }
    }

    GammaLut::from_channel_curves(&r_curve, &g_curve, &b_curve)
}

fn interpolate_piecewise(ctrl: &[(f32, f32)], x: f32) -> f32 {
    if ctrl.is_empty() {
        return x;
    }
    if x <= ctrl[0].0 {
        return ctrl[0].1;
    }
    for w in ctrl.windows(2) {
        if x <= w[1].0 {
            let span = (w[1].0 - w[0].0).max(1e-5);
            let t = (x - w[0].0) / span;
            return w[0].1 + t * (w[1].1 - w[0].1);
        }
    }
    ctrl.last().unwrap().1
}

fn luma_rgb(rgb: [f32; 3]) -> f32 {
    0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]
}

fn rgb_distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

fn chroma_distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    let sa = (a[0] + a[1] + a[2]).max(1.0);
    let sb = (b[0] + b[1] + b[2]).max(1.0);
    ((a[0] / sa - b[0] / sb).powi(2)
        + (a[1] / sa - b[1] / sb).powi(2)
        + (a[2] / sa - b[2] / sb).powi(2))
    .sqrt()
}
