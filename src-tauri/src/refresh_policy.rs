use crate::pty_quota::QuotaSnapshot;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

pub const REFRESH_MODE_RANDOM: &str = "random";
pub const REFRESH_MODE_FIXED: &str = "fixed";
pub const REFRESH_MODE_MANUAL: &str = "manual";

pub const RANDOM_TIER_RAPID: &str = "rapid";
pub const RANDOM_TIER_QUICK: &str = "quick";
pub const RANDOM_TIER_ACTIVE: &str = "active";
pub const RANDOM_TIER_BALANCED: &str = "balanced";
pub const RANDOM_TIER_RELAXED: &str = "relaxed";

/// Fixed auto-refresh intervals (minutes), all above the per-provider cooldown.
pub const ALLOWED_FIXED_INTERVALS: &[u32] = &[2, 5, 10, 15, 30, 60];
pub const DEFAULT_FIXED_INTERVAL_MINUTES: u32 = 30;

/// Ceiling for adaptive random backoff (150 minutes = 2.5 hours).
pub const MAX_RANDOM_DELAY_SECS: u64 = 150 * 60;
/// Minimum jitter band preserved even when hitting the backoff ceiling.
pub const MIN_JITTER_BAND_SECS: u64 = 20 * 60;

/// Natural wake/startup jitter (seconds) when a random schedule is overdue (e.g. after laptop sleep).
pub const WAKE_JITTER_MIN_SECS: u64 = 15;
pub const WAKE_JITTER_MAX_SECS: u64 = 75;
/// Fast recovery retry window (seconds) after a transient network/proxy/wake failure
/// instead of immediately jumping to 30–150 minutes of error backoff.
pub const TRANSIENT_RECOVERY_RETRY_MIN_SECS: u64 = 45;
pub const TRANSIENT_RECOVERY_RETRY_MAX_SECS: u64 = 90;
/// Short settle delay (seconds) after sleep/wake so Wi-Fi/DHCP/local proxies can recover.
pub const SLEEP_WAKE_SETTLE_MIN_SECS: u64 = 20;
pub const SLEEP_WAKE_SETTLE_MAX_SECS: u64 = 35;
/// Treat a schedule as overdue wake-from-sleep when wall-clock passed deadline by more than this.
pub const OVERDUE_WAKE_THRESHOLD_SECS: i64 = 120;

/// Maximum tracked gradient step (L0 = base, L1..=L3 = stepped-up backoff).
pub const MAX_GRADIENT_LEVEL: u8 = 3;

const IDLE_MULTIPLIERS: [f64; 4] = [1.0, 1.35, 1.8, 2.4];
const ERROR_MULTIPLIERS: [f64; 4] = [1.0, 1.5, 2.2, 3.0];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RandomWindow {
    pub min_secs: u64,
    pub max_secs: u64,
    pub gradient_level: u8,
}

pub fn normalize_refresh_mode(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "fixed" => REFRESH_MODE_FIXED,
        "manual" => REFRESH_MODE_MANUAL,
        _ => REFRESH_MODE_RANDOM,
    }
}

pub fn normalize_random_tier(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "rapid" => RANDOM_TIER_RAPID,
        "quick" => RANDOM_TIER_QUICK,
        "active" => RANDOM_TIER_ACTIVE,
        "relaxed" => RANDOM_TIER_RELAXED,
        _ => RANDOM_TIER_BALANCED,
    }
}

/// Base (L0) random interval window in seconds for each cadence tier.
pub fn tier_base_window_secs(tier: &str) -> (u64, u64) {
    match normalize_random_tier(tier) {
        RANDOM_TIER_RAPID => (2 * 60, 5 * 60),
        RANDOM_TIER_QUICK => (5 * 60, 10 * 60),
        RANDOM_TIER_ACTIVE => (12 * 60, 24 * 60),
        RANDOM_TIER_RELAXED => (40 * 60, 70 * 60),
        _ => (20 * 60, 40 * 60),
    }
}

/// Compute the effective random delay window `[min_secs, max_secs]` after applying
/// idle-quota and failure backoff gradients.
pub fn compute_random_window(tier: &str, idle_streak: u8, failure_streak: u8) -> RandomWindow {
    let (base_min, base_max) = tier_base_window_secs(tier);
    let idle_idx = usize::from(idle_streak.min(MAX_GRADIENT_LEVEL));
    let err_idx = usize::from(failure_streak.min(MAX_GRADIENT_LEVEL));

    let multiplier = IDLE_MULTIPLIERS[idle_idx].max(ERROR_MULTIPLIERS[err_idx]);
    let gradient_level = idle_streak.max(failure_streak).min(MAX_GRADIENT_LEVEL);

    let max_floor = MAX_RANDOM_DELAY_SECS.saturating_sub(MIN_JITTER_BAND_SECS);
    let scaled_min = ((base_min as f64) * multiplier).round() as u64;
    let scaled_max = ((base_max as f64) * multiplier).round() as u64;

    let min_secs = scaled_min.clamp(base_min, max_floor.max(base_min));
    let max_secs = scaled_max.clamp(min_secs + 60, MAX_RANDOM_DELAY_SECS);

    RandomWindow {
        min_secs,
        max_secs,
        gradient_level,
    }
}

fn next_random_u64() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);

    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(seq);
    hasher.write_u64(nanos);

    // SplitMix64 finalizer for clean bit dispersion.
    let mut z = hasher.finish().wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn next_unit_f64() -> f64 {
    const INV_2_53: f64 = 1.0 / ((1u64 << 53) as f64);
    ((next_random_u64() >> 11) as f64) * INV_2_53
}

/// Deterministic sampling helper for unit tests and production use.
/// Uses an Irwin-Hall (triangular) distribution over `[min_secs, max_secs]` so delays cluster
/// naturally around the center rather than feeling flat/mechanical. When active (`gradient_level == 0`)
/// and 5-hour quota is low (`< 30%`), applies a gentle lower-half bias while strictly respecting `min_secs`.
pub fn sample_delay_from_units(
    window: RandomWindow,
    low_quota_active: bool,
    u1: f64,
    u2: f64,
) -> u64 {
    let a = u1.clamp(0.0, 0.999_999_999);
    let b = u2.clamp(0.0, 0.999_999_999);
    let mut t = (a + b) * 0.5;
    if low_quota_active && window.gradient_level == 0 {
        t = t.powf(1.35);
    }
    let span = window.max_secs.saturating_sub(window.min_secs);
    let offset = ((span as f64) * t).round() as u64;
    window.min_secs + offset.min(span)
}

/// Sample a randomized delay in seconds for the current tier, streaks, and quota pressure.
pub fn sample_random_delay_secs(
    tier: &str,
    idle_streak: u8,
    failure_streak: u8,
    lowest_five_hour_pct: Option<f64>,
) -> (u64, u8) {
    let window = compute_random_window(tier, idle_streak, failure_streak);
    let low_quota_active = lowest_five_hour_pct.map(|p| p < 30.0).unwrap_or(false);
    let secs = sample_delay_from_units(window, low_quota_active, next_unit_f64(), next_unit_f64());
    (secs, window.gradient_level)
}

fn sample_bounded_secs_from_unit(min_secs: u64, max_secs: u64, u: f64) -> u64 {
    let t = u.clamp(0.0, 0.999_999_999);
    let span = max_secs.saturating_sub(min_secs);
    min_secs + ((span as f64) * t).round() as u64
}

/// Sample a short natural wake/startup jitter in `[WAKE_JITTER_MIN_SECS, WAKE_JITTER_MAX_SECS]`.
pub fn sample_wake_jitter_secs() -> u64 {
    sample_wake_jitter_from_unit(next_unit_f64())
}

pub fn sample_wake_jitter_from_unit(u: f64) -> u64 {
    sample_bounded_secs_from_unit(WAKE_JITTER_MIN_SECS, WAKE_JITTER_MAX_SECS, u)
}

/// Sample a fast jittered recovery retry delay in
/// `[TRANSIENT_RECOVERY_RETRY_MIN_SECS, TRANSIENT_RECOVERY_RETRY_MAX_SECS]` (45..=90s).
pub fn sample_transient_recovery_secs() -> u64 {
    sample_transient_recovery_from_unit(next_unit_f64())
}

pub fn sample_transient_recovery_from_unit(u: f64) -> u64 {
    sample_bounded_secs_from_unit(
        TRANSIENT_RECOVERY_RETRY_MIN_SECS,
        TRANSIENT_RECOVERY_RETRY_MAX_SECS,
        u,
    )
}

/// Sample a short sleep/wake settle delay in
/// `[SLEEP_WAKE_SETTLE_MIN_SECS, SLEEP_WAKE_SETTLE_MAX_SECS]` (20..=35s).
pub fn sample_sleep_wake_settle_secs() -> u64 {
    sample_sleep_wake_settle_from_unit(next_unit_f64())
}

pub fn sample_sleep_wake_settle_from_unit(u: f64) -> u64 {
    sample_bounded_secs_from_unit(SLEEP_WAKE_SETTLE_MIN_SECS, SLEEP_WAKE_SETTLE_MAX_SECS, u)
}

/// Return the lowest remaining 5-hour percentage across all quota pools, if available.
#[allow(dead_code)]
pub fn lowest_five_hour_remaining(snapshot: Option<&QuotaSnapshot>) -> Option<f64> {
    let snap = snapshot?;
    snap.groups
        .iter()
        .filter_map(|g| g.five_hour.as_ref().map(|w| w.remaining_percent))
        .reduce(f64::min)
}

/// Return the lowest remaining quota percentage across all cached provider snapshots
/// (considering both weekly and 5-hour windows so critically low weekly pools also adapt).
pub fn lowest_remaining_across_providers<'a>(
    snapshots: impl Iterator<Item = &'a QuotaSnapshot>,
) -> Option<f64> {
    snapshots
        .flat_map(|snap| snap.groups.iter())
        .flat_map(|g| {
            [
                g.weekly.as_ref().map(|w| w.remaining_percent),
                g.five_hour.as_ref().map(|w| w.remaining_percent),
            ]
        })
        .flatten()
        .reduce(f64::min)
}

/// Detect whether actual quota consumption or reset changed between two snapshots.
/// Ignores `resets_in` countdown strings so passive time passing counts as idle.
pub fn quota_usage_changed(prev: &QuotaSnapshot, next: &QuotaSnapshot) -> bool {
    const EPS: f64 = 0.01;
    if prev.groups.len() != next.groups.len() {
        return true;
    }
    for (a, b) in prev.groups.iter().zip(next.groups.iter()) {
        if a.name != b.name {
            return true;
        }
        let fh_diff = match (&a.five_hour, &b.five_hour) {
            (Some(x), Some(y)) => (x.remaining_percent - y.remaining_percent).abs() > EPS,
            (None, None) => false,
            _ => true,
        };
        if fh_diff {
            return true;
        }
        let wk_diff = match (&a.weekly, &b.weekly) {
            (Some(x), Some(y)) => (x.remaining_percent - y.remaining_percent).abs() > EPS,
            (None, None) => false,
            _ => true,
        };
        if wk_diff {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty_quota::{QuotaGroup, QuotaWindow};

    fn make_snap(five_hour_pct: f64, weekly_pct: f64, resets_in: &str) -> QuotaSnapshot {
        QuotaSnapshot {
            provider: "antigravity".to_string(),
            source: "official_agy_cli_usage".to_string(),
            agy_binary: "/bin/agy".to_string(),
            cli_version: Some("1.5.21".to_string()),
            account: None,
            plan: None,
            fetched_at: "2026-01-01T00:00:00Z".to_string(),
            cached: false,
            groups: vec![QuotaGroup {
                name: "GEMINI MODELS".to_string(),
                models: vec![],
                five_hour: Some(QuotaWindow {
                    remaining_percent: five_hour_pct,
                    used_percent: 100.0 - five_hour_pct,
                    status_text: format!("Refreshes in {resets_in}"),
                    resets_in: Some(resets_in.to_string()),
                }),
                weekly: Some(QuotaWindow {
                    remaining_percent: weekly_pct,
                    used_percent: 100.0 - weekly_pct,
                    status_text: "Refreshes in 3d".to_string(),
                    resets_in: Some("3d".to_string()),
                }),
            }],
        }
    }

    #[test]
    fn short_tiers_use_their_base_windows_and_back_off_when_idle_or_failing() {
        for (tier, min, max, idle_max, error_max) in
            [("rapid", 2, 5, 12, 15), ("quick", 5, 10, 24, 30)]
        {
            let base = compute_random_window(tier, 0, 0);
            assert_eq!((base.min_secs, base.max_secs), (min * 60, max * 60));
            let idle = compute_random_window(tier, MAX_GRADIENT_LEVEL, 0);
            assert_eq!(idle.max_secs, idle_max * 60);
            let failed = compute_random_window(tier, 0, MAX_GRADIENT_LEVEL);
            assert_eq!(failed.max_secs, error_max * 60);
        }
    }

    #[test]
    fn gradient_windows_step_up_and_respect_ceiling() {
        let l0 = compute_random_window("balanced", 0, 0);
        let l1 = compute_random_window("balanced", 1, 0);
        let l2 = compute_random_window("balanced", 2, 0);
        let l3 = compute_random_window("balanced", 3, 0);

        assert_eq!(l0.min_secs, 20 * 60);
        assert_eq!(l0.max_secs, 40 * 60);
        assert_eq!(l0.gradient_level, 0);

        assert!(l1.min_secs > l0.min_secs && l1.max_secs > l0.max_secs);
        assert!(l2.min_secs > l1.min_secs && l2.max_secs > l1.max_secs);
        assert!(l3.min_secs > l2.min_secs && l3.max_secs > l2.max_secs);
        assert_eq!(l3.gradient_level, 3);
        assert_eq!(l3.max_secs, 96 * 60);

        // Relaxed + max error backoff stays capped at 150m while preserving jitter band
        let capped = compute_random_window("relaxed", 5, 5);
        assert_eq!(capped.gradient_level, 3);
        assert_eq!(capped.max_secs, MAX_RANDOM_DELAY_SECS);
        assert!(capped.max_secs - capped.min_secs >= MIN_JITTER_BAND_SECS);
    }

    #[test]
    fn sampling_stays_within_window_and_biases_gently_when_quota_low() {
        let win = compute_random_window("balanced", 0, 0);
        let min_s = sample_delay_from_units(win, false, 0.0, 0.0);
        let max_s = sample_delay_from_units(win, false, 0.9999, 0.9999);
        assert_eq!(min_s, win.min_secs);
        assert_eq!(max_s, win.max_secs);

        let mid_normal = sample_delay_from_units(win, false, 0.5, 0.5);
        let mid_low = sample_delay_from_units(win, true, 0.5, 0.5);
        assert!(mid_low < mid_normal);
        assert!(mid_low >= win.min_secs);

        // When stepped up (idle gradient), low-quota tilt does not apply
        let idle_win = compute_random_window("balanced", 2, 0);
        assert_eq!(
            sample_delay_from_units(idle_win, true, 0.5, 0.5),
            sample_delay_from_units(idle_win, false, 0.5, 0.5)
        );
    }

    #[test]
    fn wake_jitter_stays_in_bounds() {
        assert_eq!(sample_wake_jitter_from_unit(0.0), WAKE_JITTER_MIN_SECS);
        assert_eq!(sample_wake_jitter_from_unit(0.9999), WAKE_JITTER_MAX_SECS);
        for _ in 0..32 {
            let j = sample_wake_jitter_secs();
            assert!((WAKE_JITTER_MIN_SECS..=WAKE_JITTER_MAX_SECS).contains(&j));
        }
    }

    #[test]
    fn transient_recovery_and_sleep_wake_settle_stay_in_bounds() {
        assert_eq!(
            sample_transient_recovery_from_unit(0.0),
            TRANSIENT_RECOVERY_RETRY_MIN_SECS
        );
        assert_eq!(
            sample_transient_recovery_from_unit(0.9999),
            TRANSIENT_RECOVERY_RETRY_MAX_SECS
        );
        for _ in 0..32 {
            let s = sample_transient_recovery_secs();
            assert!(
                (TRANSIENT_RECOVERY_RETRY_MIN_SECS..=TRANSIENT_RECOVERY_RETRY_MAX_SECS)
                    .contains(&s)
            );
        }

        assert_eq!(
            sample_sleep_wake_settle_from_unit(0.0),
            SLEEP_WAKE_SETTLE_MIN_SECS
        );
        assert_eq!(
            sample_sleep_wake_settle_from_unit(0.9999),
            SLEEP_WAKE_SETTLE_MAX_SECS
        );
        for _ in 0..32 {
            let s = sample_sleep_wake_settle_secs();
            assert!((SLEEP_WAKE_SETTLE_MIN_SECS..=SLEEP_WAKE_SETTLE_MAX_SECS).contains(&s));
        }
    }

    #[test]
    fn quota_change_ignores_countdown_tick_and_detects_real_usage() {
        let s1 = make_snap(82.5, 91.0, "4h 12m");
        let s2 = make_snap(82.5, 91.0, "3h 40m");
        let s3 = make_snap(79.0, 91.0, "3h 35m");

        assert!(!quota_usage_changed(&s1, &s2));
        assert!(quota_usage_changed(&s2, &s3));
        assert_eq!(lowest_five_hour_remaining(Some(&s3)), Some(79.0));
    }
}
