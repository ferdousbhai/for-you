//! Day-1 `<2 ms` pure-Rust Layer-1 Empirical-Bayes prior & per-source temperature/bias calibrator
//! (`$XDG_DATA_HOME/for-you/calibration.json`, mode `0600`, backed up to `calibration.prev.json`).
use crate::clock;
use crate::for_you::CachedScore;
use crate::private_file;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};

pub const CALIBRATION_FILENAME: &str = "calibration.json";
pub const CALIBRATION_PREV_FILENAME: &str = "calibration.prev.json";
const DIRICHLET_M: f64 = 5.0;
const MIN_SOURCE_OUTCOMES: usize = 12;
const MAX_SOURCE_FIT_ROWS: usize = 256;

fn default_version() -> u8 {
    1
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceCalibration {
    pub temperature: f64,
    #[serde(rename = "keepBias")]
    pub keep_bias: f64,
    #[serde(rename = "autoClearBias")]
    pub auto_clear_bias: f64,
    #[serde(rename = "immediateBias", default)]
    pub immediate_bias: f64,
    pub samples: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CalibrationFile {
    #[serde(default = "default_version")]
    pub version: u8,
    #[serde(rename = "updatedAt", default)]
    pub updated_at: i64,
    #[serde(rename = "senderKeepShift", default)]
    pub sender_keep_shift: BTreeMap<String, f64>,
    #[serde(rename = "senderClearShift", default)]
    pub sender_clear_shift: BTreeMap<String, f64>,
    #[serde(rename = "senderImmediateShift", default)]
    pub sender_immediate_shift: BTreeMap<String, f64>,
    #[serde(rename = "domainKeepShift", default)]
    pub domain_keep_shift: BTreeMap<String, f64>,
    #[serde(rename = "domainClearShift", default)]
    pub domain_clear_shift: BTreeMap<String, f64>,
    #[serde(rename = "domainImmediateShift", default)]
    pub domain_immediate_shift: BTreeMap<String, f64>,
    #[serde(rename = "sourceKindKeepShift", default)]
    pub source_kind_keep_shift: BTreeMap<String, f64>,
    #[serde(rename = "sourceKindImmediateShift", default)]
    pub source_kind_immediate_shift: BTreeMap<String, f64>,
    #[serde(default)]
    pub sources: BTreeMap<String, SourceCalibration>,
}

impl Default for CalibrationFile {
    fn default() -> Self {
        Self {
            version: 1,
            updated_at: 0,
            sender_keep_shift: BTreeMap::new(),
            sender_clear_shift: BTreeMap::new(),
            sender_immediate_shift: BTreeMap::new(),
            domain_keep_shift: BTreeMap::new(),
            domain_clear_shift: BTreeMap::new(),
            domain_immediate_shift: BTreeMap::new(),
            source_kind_keep_shift: BTreeMap::new(),
            source_kind_immediate_shift: BTreeMap::new(),
            sources: BTreeMap::new(),
        }
    }
}

pub struct OverrideSample<'a> {
    pub source: &'a str,
    pub kind: &'a str,
    pub sender_key: Option<&'a str>,
    pub domain: Option<&'a str>,
    pub raw_keep: f64,
    pub raw_auto_clear: f64,
    pub raw_immediate: f64,
    pub outcome: &'a str,
}

fn outcome_targets(outcome: &str, raw_immediate: f64) -> Option<(f64, f64, Option<f64>)> {
    match outcome {
        "urgent" => Some((0.98, 0.01, Some(0.96))),
        "not_urgent" => Some((0.88, 0.02, Some(0.03))),
        "handled" => Some((0.97, 0.01, (raw_immediate >= 0.65).then_some(0.92))),
        "auto_done" => Some((0.94, 0.02, (raw_immediate >= 0.65).then_some(0.88))),
        "done" => Some((0.92, 0.02, (raw_immediate >= 0.65).then_some(0.85))),
        "undone" => Some((0.90, 0.02, (raw_immediate >= 0.65).then_some(0.85))),
        "snoozed" => Some((0.88, 0.02, Some(0.03))),
        "dismissed" => Some((0.05, 0.05, Some(if raw_immediate >= 0.65 { 0.03 } else { 0.02 }))),
        "manual_archive" => Some((0.05, 0.92, Some(0.01))),
        "manual_spam" | "manual_trash" | "manual_block" => Some((0.02, 0.95, Some(0.01))),
        _ => None,
    }
}

#[inline]
fn logit(p: f64) -> f64 {
    let c = p.clamp(1e-4, 1.0 - 1e-4);
    (c / (1.0 - c)).ln()
}

#[inline]
fn sigmoid(x: f64) -> f64 {
    1.0 / (1.0 + (-x.clamp(-20.0, 20.0)).exp())
}

fn dirichlet_shift(sum_y: f64, sum_p: f64, n: usize) -> Option<f64> {
    if n == 0 {
        return None;
    }
    let nf = n as f64;
    let mu_p = (sum_p / nf).clamp(0.02, 0.98);
    let post = ((sum_y + DIRICHLET_M * mu_p) / (nf + DIRICHLET_M)).clamp(0.01, 0.99);
    let delta = ((logit(post) - logit(mu_p)).clamp(-2.2, 2.2) * 10_000.0).round() / 10_000.0;
    (delta.abs() >= 1e-3).then_some(delta)
}

#[inline]
fn logit_bce(logit_val: f64, y: f64) -> f64 {
    let lc = logit_val.clamp(-20.0, 20.0);
    lc.max(0.0) + (-lc.abs()).exp().ln_1p() - y * lc
}

pub fn calibration_paths(data_dir: &Path) -> (PathBuf, PathBuf) {
    (data_dir.join(CALIBRATION_FILENAME), data_dir.join(CALIBRATION_PREV_FILENAME))
}

pub fn load_calibration(data_dir: &Path) -> CalibrationFile {
    let (cal_path, _) = calibration_paths(data_dir);
    private_file::read_text(&cal_path).ok().flatten().and_then(|raw| serde_json::from_str::<CalibrationFile>(&raw).ok()).unwrap_or_default()
}

pub fn save_calibration(data_dir: &Path, cal: &CalibrationFile, backup_existing: bool) -> io::Result<()> {
    private_file::ensure_private_dir(data_dir)?;
    let (cal_path, prev_path) = calibration_paths(data_dir);
    if backup_existing && let Ok(Some(existing)) = private_file::read_text(&cal_path) {
        private_file::write_text_atomic(&prev_path, &existing)?;
    }
    let value = serde_json::to_value(cal).map_err(io::Error::other)?;
    private_file::write_json_atomic(&cal_path, &value)
}

pub fn restore_previous_calibration(data_dir: &Path) -> io::Result<bool> {
    let (cal_path, prev_path) = calibration_paths(data_dir);
    let Ok(Some(prev_raw)) = private_file::read_text(&prev_path) else {
        return Ok(false);
    };
    let parsed: CalibrationFile = serde_json::from_str(&prev_raw)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{} is invalid: {e}", prev_path.display())))?;
    let val = serde_json::to_value(&parsed).map_err(io::Error::other)?;
    private_file::write_json_atomic(&cal_path, &val)?;
    let _ = std::fs::remove_file(&prev_path);
    Ok(true)
}

pub fn fit_calibration(samples: &[OverrideSample<'_>]) -> CalibrationFile {
    #[derive(Default)]
    struct Bucket {
        n: usize,
        sum_yk: f64,
        sum_pk: f64,
        sum_yc: f64,
        sum_pc: f64,
        imm_n: usize,
        sum_yi: f64,
        sum_pi: f64,
    }
    let mut by_sender: HashMap<&str, Bucket> = HashMap::new();
    let mut by_domain: HashMap<&str, Bucket> = HashMap::new();
    let mut by_sk: HashMap<String, Bucket> = HashMap::new();
    let mut by_source: HashMap<&str, Vec<(f64, f64, f64, f64)>> = HashMap::new();
    let mut imm_by_source: HashMap<&str, Vec<(f64, f64)>> = HashMap::new();

    for s in samples {
        let Some((yk, yc, yi_opt)) = outcome_targets(s.outcome, s.raw_immediate) else { continue };
        let pk = s.raw_keep.clamp(0.01, 0.99);
        let pc = s.raw_auto_clear.clamp(0.01, 0.99);
        let pi = s.raw_immediate.clamp(0.01, 0.99);
        let add = |b: &mut Bucket| {
            b.n += 1;
            b.sum_yk += yk;
            b.sum_pk += pk;
            b.sum_yc += yc;
            b.sum_pc += pc;
            if let Some(yi) = yi_opt {
                b.imm_n += 1;
                b.sum_yi += yi;
                b.sum_pi += pi;
            }
        };
        if let Some(sk) = s.sender_key.filter(|k| !k.is_empty()) {
            add(by_sender.entry(sk).or_default());
        }
        if let Some(dom) = s.domain.filter(|d| !d.is_empty()) {
            add(by_domain.entry(dom).or_default());
        }
        add(by_sk.entry(format!("{}:{}", s.source, s.kind)).or_default());
        let rows = by_source.entry(s.source).or_default();
        if rows.len() < MAX_SOURCE_FIT_ROWS {
            rows.push((logit(pk), yk, logit(pc), yc));
        }
        if let Some(yi) = yi_opt {
            let irows = imm_by_source.entry(s.source).or_default();
            if irows.len() < MAX_SOURCE_FIT_ROWS {
                irows.push((logit(pi), yi));
            }
        }
    }

    let mut cal = CalibrationFile { version: 1, updated_at: clock::now_ms(), ..CalibrationFile::default() };
    for (k, b) in by_sender {
        if let Some(d) = dirichlet_shift(b.sum_yk, b.sum_pk, b.n) {
            cal.sender_keep_shift.insert(k.to_string(), d);
        }
        if let Some(d) = dirichlet_shift(b.sum_yc, b.sum_pc, b.n) {
            cal.sender_clear_shift.insert(k.to_string(), d);
        }
        if let Some(d) = dirichlet_shift(b.sum_yi, b.sum_pi, b.imm_n) {
            cal.sender_immediate_shift.insert(k.to_string(), d);
        }
    }
    for (k, b) in by_domain {
        if let Some(d) = dirichlet_shift(b.sum_yk, b.sum_pk, b.n) {
            cal.domain_keep_shift.insert(k.to_string(), d);
        }
        if let Some(d) = dirichlet_shift(b.sum_yc, b.sum_pc, b.n) {
            cal.domain_clear_shift.insert(k.to_string(), d);
        }
        if let Some(d) = dirichlet_shift(b.sum_yi, b.sum_pi, b.imm_n) {
            cal.domain_immediate_shift.insert(k.to_string(), d);
        }
    }
    for (k, b) in by_sk {
        if let Some(d) = dirichlet_shift(b.sum_yk, b.sum_pk, b.n) {
            cal.source_kind_keep_shift.insert(k.clone(), d);
        }
        if let Some(d) = dirichlet_shift(b.sum_yi, b.sum_pi, b.imm_n) {
            cal.source_kind_immediate_shift.insert(k, d);
        }
    }

    for (src, rows) in by_source {
        if rows.len() < MIN_SOURCE_OUTCOMES {
            continue;
        }
        let inv_n = 1.0 / (rows.len() as f64);
        let mut best_temp = 1.0;
        let mut best_kb = 0.0;
        let mut best_loss = f64::INFINITY;
        let mut scaled_zk = Vec::with_capacity(rows.len());
        for t_step in 6..=18 {
            let temp = (t_step as f64) * 0.1;
            let inv_t = 1.0 / temp;
            scaled_zk.clear();
            for &(zk, yk, _, _) in &rows {
                scaled_zk.push((zk * inv_t, yk));
            }
            for b_step in -12..=12 {
                let kb = (b_step as f64) * 0.1;
                let mut sum_loss = 0.0;
                for &(sz, yk) in &scaled_zk {
                    sum_loss += logit_bce(sz + kb, yk);
                }
                let loss = sum_loss * inv_n + 0.03 * ((temp - 1.0).powi(2) + kb * kb);
                if loss < best_loss {
                    best_loss = loss;
                    best_temp = ((temp * 100.0).round()) / 100.0;
                    best_kb = ((kb * 100.0).round()) / 100.0;
                }
            }
        }
        let inv_t = 1.0 / best_temp;
        let mut best_cb = 0.0;
        let mut best_closs = f64::INFINITY;
        for c_step in -15..=8 {
            let cb = (c_step as f64) * 0.1;
            let mut sum_loss = 0.0;
            for &(_, _, zc, yc) in &rows {
                sum_loss += logit_bce(zc * inv_t + cb, yc);
            }
            let loss = sum_loss * inv_n + 0.03 * (cb * cb);
            if loss < best_closs {
                best_closs = loss;
                best_cb = ((cb * 100.0).round()) / 100.0;
            }
        }
        let mut best_ib = 0.0;
        if let Some(irows) = imm_by_source.get(src).filter(|r| r.len() >= MIN_SOURCE_OUTCOMES) {
            let inv_in = 1.0 / (irows.len() as f64);
            let mut best_iloss = f64::INFINITY;
            for i_step in -15..=8 {
                let ib = (i_step as f64) * 0.1;
                let mut sum_loss = 0.0;
                for &(zi, yi) in irows {
                    sum_loss += logit_bce(zi * inv_t + ib, yi);
                }
                let loss = sum_loss * inv_in + 0.05 * (ib * ib);
                if loss < best_iloss {
                    best_iloss = loss;
                    best_ib = ((ib * 100.0).round()) / 100.0;
                }
            }
        }
        cal.sources.insert(
            src.to_string(),
            SourceCalibration { temperature: best_temp, keep_bias: best_kb, auto_clear_bias: best_cb, immediate_bias: best_ib, samples: rows.len() },
        );
    }
    cal
}

impl CalibrationFile {
    pub(crate) fn apply_ambient_score(
        &self,
        raw: &CachedScore,
        source: &str,
        kind: &str,
        sender_key: Option<&str>,
        domain: Option<&str>,
        is_protected: bool,
    ) -> CachedScore {
        let mut out = raw.clone();
        let (temp, keep_bias, clear_bias, imm_bias) = self.sources.get(source).map_or((1.0, 0.0, 0.0, 0.0), |s| {
            (s.temperature.clamp(0.6, 1.8), s.keep_bias.clamp(-1.2, 1.2), s.auto_clear_bias.clamp(-1.5, 0.8), s.immediate_bias.clamp(-1.5, 0.8))
        });

        let s_keep = sender_key.and_then(|k| self.sender_keep_shift.get(k)).copied().unwrap_or(0.0);
        let d_keep = domain.and_then(|d| self.domain_keep_shift.get(d)).copied().unwrap_or(0.0);
        let sk_keep = self.source_kind_keep_shift.get(&format!("{source}:{kind}")).copied().unwrap_or(0.0);

        let mut total_keep_shift = (keep_bias + s_keep + 0.5 * d_keep + 0.35 * sk_keep).clamp(-2.5, 2.5);
        if is_protected && total_keep_shift < 0.0 {
            total_keep_shift = 0.0;
        }
        out.keep = sigmoid(logit(raw.keep) / temp + total_keep_shift);

        if let Some(raw_clear) = raw.auto_clear {
            let s_clear = sender_key.and_then(|k| self.sender_clear_shift.get(k)).copied().unwrap_or(0.0);
            let d_clear = domain.and_then(|d| self.domain_clear_shift.get(d)).copied().unwrap_or(0.0);
            let mut total_clear_shift = (clear_bias + s_clear + 0.5 * d_clear).clamp(-2.5, 1.8);
            // Hard safety clamp: never allow positive auto_clear shift/bias on protected senders or loss_risk >= 0.25.
            if (is_protected || raw.safety_risk >= 0.25) && total_clear_shift > 0.0 {
                total_clear_shift = 0.0;
            }
            let mut new_clear = sigmoid(logit(raw_clear) / temp + total_clear_shift);
            if is_protected {
                new_clear = new_clear.min(raw_clear).min(0.05);
            } else if raw.safety_risk >= 0.25 {
                new_clear = new_clear.min(raw_clear);
            }
            out.auto_clear = Some(new_clear);
        }

        // Hard safety clamp: NEVER lower loss_risk / safety_risk.
        out.safety_risk = if is_protected { raw.safety_risk.max(0.95) } else { raw.safety_risk };
        debug_assert!(out.safety_risk >= raw.safety_risk);

        let keep_delta = out.keep - raw.keep;
        if keep_delta.abs() > 0.05 {
            out.priority = (raw.priority + 1.2 * keep_delta).clamp(0.0, 4.0);
        }
        if out.keep >= 0.55 && matches!(out.action.as_str(), "dismiss" | "archive") {
            out.action = if out.keep >= 0.78 { "handle".to_string() } else { "fyi".to_string() };
        } else if !is_protected && raw.safety_risk < 0.85 && out.keep < 0.35 && keep_delta < -0.15 && matches!(out.action.as_str(), "handle" | "fyi")
        {
            out.action = "dismiss".to_string();
        }

        let s_imm = sender_key.and_then(|k| self.sender_immediate_shift.get(k)).copied().unwrap_or(0.0);
        let d_imm = domain.and_then(|d| self.domain_immediate_shift.get(d)).copied().unwrap_or(0.0);
        let sk_imm = self.source_kind_immediate_shift.get(&format!("{source}:{kind}")).copied().unwrap_or(0.0);
        let mut total_imm_shift = (imm_bias + s_imm + 0.5 * d_imm + 0.35 * sk_imm).clamp(-2.5, 2.2);
        let high_junk_or_clear = raw.block_prob >= 0.25
            || matches!(raw.action.as_str(), "junk" | "spam" | "block" | "archive" | "dismiss")
            || out.auto_clear.unwrap_or(0.0) >= 0.65;
        if high_junk_or_clear && total_imm_shift > 0.0 {
            total_imm_shift = 0.0;
        }
        let mut new_imm =
            if raw.immediate > 1e-4 || total_imm_shift > 0.0 { sigmoid(logit(raw.immediate) / temp + total_imm_shift) } else { raw.immediate };
        if raw.block_prob >= 0.35 || out.block_prob >= 0.35 || matches!(out.action.as_str(), "junk" | "spam" | "block") {
            new_imm = new_imm.min(raw.immediate).min(0.10);
        }
        out.immediate = new_imm;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    #[test]
    fn fits_500_overrides_under_budget_and_enforces_hard_safety_clamps_and_0600_backup() {
        let mut samples = Vec::with_capacity(508);
        for i in 0..250usize {
            let third = i.is_multiple_of(3);
            samples.push(OverrideSample {
                source: "gmail",
                kind: "source",
                sender_key: Some(if third { "gmail:receipts@stripe.com" } else { "gmail:promo@shop.example" }),
                domain: Some(if third { "@stripe.com" } else { "@shop.example" }),
                raw_keep: if third { 0.18 } else { 0.76 },
                raw_auto_clear: if third { 0.82 } else { 0.12 },
                raw_immediate: 0.02,
                outcome: if third { "undone" } else { "manual_archive" },
            });
        }
        for i in 0..150usize {
            let even = i.is_multiple_of(2);
            samples.push(OverrideSample {
                source: "whatsapp",
                kind: "inbox",
                sender_key: Some(if even { "whatsapp:team-banter" } else { "whatsapp:alice" }),
                domain: None,
                raw_keep: 0.72,
                raw_auto_clear: 0.05,
                raw_immediate: if even { 0.78 } else { 0.30 },
                outcome: if even { "not_urgent" } else { "urgent" },
            });
        }
        for _ in 0..100 {
            samples.push(OverrideSample {
                source: "github",
                kind: "source",
                sender_key: Some("github:ci-bot"),
                domain: None,
                raw_keep: 0.65,
                raw_auto_clear: 0.10,
                raw_immediate: 0.74,
                outcome: "snoozed",
            });
        }
        // Only 8 outcomes (< 12): must NOT fit a per-source temperature/bias entry yet.
        for _ in 0..8 {
            samples.push(OverrideSample {
                source: "hey",
                kind: "source",
                sender_key: Some("hey:news@digest.example"),
                domain: Some("@digest.example"),
                raw_keep: 0.60,
                raw_auto_clear: 0.20,
                raw_immediate: 0.05,
                outcome: "dismissed",
            });
        }

        let _warm = fit_calibration(&samples);
        let t0 = Instant::now();
        let cal = fit_calibration(&samples);
        let elapsed = t0.elapsed();
        let budget = if cfg!(debug_assertions) { Duration::from_millis(250) } else { Duration::from_millis(15) };
        assert!(elapsed < budget, "Layer-1 fit took {elapsed:?}");

        assert!(cal.sources.contains_key("gmail"));
        assert!(cal.sources.contains_key("whatsapp"));
        assert!(cal.sources.contains_key("github"));
        assert!(!cal.sources.contains_key("hey"), "sources with < 12 outcomes must skip temperature/bias fit");
        for sc in cal.sources.values() {
            assert!((0.6..=1.8).contains(&sc.temperature));
            assert!((-1.2..=1.2).contains(&sc.keep_bias));
            assert!((-1.5..=0.8).contains(&sc.auto_clear_bias));
            assert!((-1.5..=0.8).contains(&sc.immediate_bias));
        }
        assert!(cal.sender_keep_shift["gmail:receipts@stripe.com"] > 0.5, "Undo on Stripe must shift sender keep positive");
        assert!(cal.domain_keep_shift["@stripe.com"] > 0.5, "Undo on Stripe must shift @stripe.com positive");
        assert!(cal.sender_immediate_shift["whatsapp:team-banter"] < -0.5, "Not urgent must shift sender immediate negative");
        assert!(cal.sender_immediate_shift["whatsapp:alice"] > 0.5, "Urgent must shift sender immediate positive");
        assert!(cal.sender_immediate_shift["github:ci-bot"] < -0.5, "Snooze on false-immediate must shift sender immediate negative");

        // Hard safety clamp 1: loss_risk / safety_risk is NEVER lowered, and auto_clear never rises when loss_risk >= 0.25.
        let mut aggressive = cal.clone();
        aggressive
            .sources
            .insert("gmail".into(), SourceCalibration { temperature: 0.6, keep_bias: -1.2, auto_clear_bias: 0.8, immediate_bias: 0.8, samples: 50 });
        aggressive.sender_clear_shift.insert("gmail:promo@shop.example".into(), 2.0);
        aggressive.sender_immediate_shift.insert("gmail:promo@shop.example".into(), 2.0);
        for risk in [0.25, 0.40, 0.85] {
            let raw = CachedScore {
                version: 7,
                keep: 0.55,
                action: "fyi".into(),
                confidence: 0.80,
                auto_clear: Some(0.60),
                priority: 2.0,
                safety_risk: risk,
                block_prob: 0.02,
                immediate: 0.05,
                scored_at: 1000,
            };
            let scored = aggressive.apply_ambient_score(&raw, "gmail", "source", Some("gmail:promo@shop.example"), Some("@shop.example"), false);
            assert!(scored.safety_risk >= raw.safety_risk, "safety_risk must never be lowered");
            assert!(
                scored.auto_clear.unwrap() <= raw.auto_clear.unwrap(),
                "positive auto_clear_bias must never increase auto_clear when loss_risk >= 0.25 (got {:?} vs {:?})",
                scored.auto_clear,
                raw.auto_clear
            );
        }

        // Hard safety clamp 2: high block_prob / junk never boosts immediate.
        let raw_scam = CachedScore {
            version: 7,
            keep: 0.40,
            action: "spam".into(),
            confidence: 0.90,
            auto_clear: Some(0.80),
            priority: 1.0,
            safety_risk: 0.05,
            block_prob: 0.65,
            immediate: 0.72,
            scored_at: 1000,
        };
        let scam_scored =
            aggressive.apply_ambient_score(&raw_scam, "gmail", "source", Some("gmail:promo@shop.example"), Some("@shop.example"), false);
        assert!(scam_scored.immediate <= 0.10, "phishing/junk must clamp immediate <= 0.10 (got {})", scam_scored.immediate);

        // Hard safety clamp 3: protected sender never auto-clears and boosts safety_risk >= 0.95.
        let raw_prot = CachedScore {
            version: 7,
            keep: 0.20,
            action: "archive".into(),
            confidence: 0.90,
            auto_clear: Some(0.92),
            priority: 0.5,
            safety_risk: 0.05,
            block_prob: 0.0,
            immediate: 0.0,
            scored_at: 1000,
        };
        let prot_scored = aggressive.apply_ambient_score(&raw_prot, "gmail", "source", Some("gmail:receipts@stripe.com"), Some("@stripe.com"), true);
        assert!(prot_scored.safety_risk >= 0.95);
        assert!(prot_scored.auto_clear.unwrap() <= 0.05);
        assert!(prot_scored.keep > raw_prot.keep);

        // Mode 0600 atomic save, backup to calibration.prev.json, and <1 s restore.
        let dir = std::env::temp_dir().join(format!("for-you-cal-{}", crate::random::uuid()));
        save_calibration(&dir, &cal, true).unwrap();
        let (cal_path, prev_path) = calibration_paths(&dir);
        assert_eq!(std::fs::metadata(&cal_path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!prev_path.exists(), "no prev file on very first save");

        save_calibration(&dir, &aggressive, true).unwrap();
        assert_eq!(std::fs::metadata(&prev_path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(load_calibration(&dir), aggressive);

        assert!(restore_previous_calibration(&dir).unwrap());
        assert_eq!(load_calibration(&dir), cal);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
