use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::pty_quota::{QuotaSnapshot, QuotaWindow};
use crate::storage::{
    normalize_provider, normalize_theme, PROVIDER_ANTIGRAVITY, PROVIDER_CLAUDE, PROVIDER_CODEBUDDY,
    PROVIDER_CODEX, PROVIDER_COMMANDCODE, PROVIDER_GROK, PROVIDER_KIMI, PROVIDER_MINIMAX,
    PROVIDER_QODER, PROVIDER_TRAE,
};

pub const DEFAULT_ALERT_THRESHOLDS: &[u32] = &[10, 5];
pub const MIN_ALERT_THRESHOLD: u32 = 1;
pub const MAX_ALERT_THRESHOLD: u32 = 50;
const EPSILON: f64 = 1e-6;

fn default_alert_provider() -> String {
    PROVIDER_ANTIGRAVITY.to_string()
}

fn default_alert_theme() -> String {
    "system".to_string()
}

fn default_alert_resolved_theme() -> String {
    "dark".to_string()
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AlertSeverity {
    Warning,
    Critical,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum QuotaWindowKind {
    #[serde(rename = "5h")]
    FiveHour,
    #[serde(rename = "weekly")]
    Weekly,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaAlertItem {
    pub id: String,
    #[serde(default = "default_alert_provider")]
    pub provider: String,
    pub group_name: String,
    pub group_short_name: String,
    pub window: QuotaWindowKind,
    pub remaining_percent: f64,
    pub threshold_percent: u32,
    pub severity: AlertSeverity,
    pub resets_in: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaAlertPayload {
    #[serde(default)]
    pub seq: u64,
    pub items: Vec<QuotaAlertItem>,
    pub language: String,
    #[serde(default = "default_alert_theme")]
    pub theme: String,
    #[serde(default = "default_alert_resolved_theme")]
    pub resolved_theme: String,
    pub is_test: bool,
    pub triggered_at: String,
}

/// Sanitize user-configured thresholds: keep values in 1..=50, sort descending, deduplicate.
/// Falls back to `[10, 5]` if empty.
pub fn sanitize_thresholds(raw: Vec<u32>) -> Vec<u32> {
    let mut clean: Vec<u32> = raw
        .into_iter()
        .filter(|&t| (MIN_ALERT_THRESHOLD..=MAX_ALERT_THRESHOLD).contains(&t))
        .collect();
    clean.sort_unstable_by(|a, b| b.cmp(a));
    clean.dedup();
    if clean.is_empty() {
        return DEFAULT_ALERT_THRESHOLDS.to_vec();
    }
    clean
}

pub fn short_group_name(name: &str) -> String {
    let upper = name.to_ascii_uppercase();
    if upper.contains("GEMINI") {
        return "Gemini".to_string();
    }
    if upper.contains("CLAUDE") {
        return "Claude & GPT".to_string();
    }
    let trimmed = name.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() > 7 && bytes[bytes.len() - 7..].eq_ignore_ascii_case(b" MODELS") {
        trimmed[..bytes.len() - 7].trim().to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn short_group_name_for(provider: &str, name: &str) -> String {
    let trimmed = name.trim();
    let upper = trimmed.to_ascii_uppercase();
    match normalize_provider(provider) {
        PROVIDER_CODEX => {
            if upper.is_empty() || upper == "CODEX" || upper == "CODEX MODELS" {
                "Codex".to_string()
            } else if upper.contains("CODEX") {
                trimmed.to_string()
            } else {
                format!("Codex · {trimmed}")
            }
        }
        PROVIDER_CLAUDE => {
            if upper.is_empty()
                || upper == "CLAUDE"
                || upper == "CLAUDE MODELS"
                || upper == "ALL MODELS"
            {
                "Claude Code".to_string()
            } else if upper.contains("SONNET") {
                "Claude Sonnet".to_string()
            } else if upper.contains("OPUS") {
                "Claude Opus".to_string()
            } else {
                trimmed.to_string()
            }
        }
        PROVIDER_GROK => {
            if upper.is_empty() || upper == "GROK" || upper == "GROK MODELS" {
                "Grok".to_string()
            } else {
                trimmed.to_string()
            }
        }
        PROVIDER_KIMI => {
            if upper.is_empty() || upper == "KIMI" || upper == "KIMI CODE" {
                "Kimi Code".to_string()
            } else {
                trimmed.to_string()
            }
        }
        PROVIDER_MINIMAX => {
            if upper.is_empty() || upper == "MINIMAX" || upper == "MINIMAX GENERAL" {
                "MiniMax".to_string()
            } else {
                trimmed.to_string()
            }
        }
        PROVIDER_CODEBUDDY => {
            if upper.is_empty() || upper == "CODEBUDDY" || upper == "CODEBUDDY CLI" {
                "CodeBuddy".to_string()
            } else {
                trimmed.to_string()
            }
        }
        PROVIDER_QODER => {
            if upper.is_empty() || upper == "QODER" || upper == "QODER CLI" {
                "Qoder".to_string()
            } else {
                trimmed.to_string()
            }
        }
        PROVIDER_TRAE => {
            if upper.is_empty() || upper == "TRAE" || upper == "TRAE CLI" {
                "TRAE CLI".to_string()
            } else {
                trimmed.to_string()
            }
        }
        PROVIDER_COMMANDCODE => {
            if upper.is_empty() || upper == "COMMANDCODE" || upper == "COMMAND CODE" {
                "Command Code".to_string()
            } else {
                trimmed.to_string()
            }
        }
        _ => short_group_name(name),
    }
}

fn lowest_breached_threshold(remaining_percent: f64, thresholds: &[u32]) -> Option<u32> {
    thresholds
        .iter()
        .copied()
        .filter(|&t| remaining_percent <= f64::from(t) + EPSILON)
        .min()
}

fn classify_severity(remaining_percent: f64, matched_threshold: u32) -> AlertSeverity {
    if matched_threshold <= 5 || remaining_percent <= 5.0 + EPSILON {
        AlertSeverity::Critical
    } else {
        AlertSeverity::Warning
    }
}

pub fn sort_alert_items(items: &mut [QuotaAlertItem]) {
    items.sort_by(|a, b| {
        let sev_rank = |s: AlertSeverity| match s {
            AlertSeverity::Critical => 0u8,
            AlertSeverity::Warning => 1u8,
        };
        sev_rank(a.severity)
            .cmp(&sev_rank(b.severity))
            .then_with(|| {
                a.remaining_percent
                    .partial_cmp(&b.remaining_percent)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
}

/// Merge newly triggered alert items into an existing pending desktop toast's items so
/// concurrent multi-provider alerts never overwrite and permanently drop one another.
pub fn merge_alert_items(
    existing: Vec<QuotaAlertItem>,
    incoming: Vec<QuotaAlertItem>,
) -> Vec<QuotaAlertItem> {
    let mut by_key: HashMap<(String, String, QuotaWindowKind), QuotaAlertItem> = HashMap::new();
    for item in existing {
        let key = (
            normalize_provider(&item.provider).to_string(),
            item.group_name.clone(),
            item.window,
        );
        by_key.insert(key, item);
    }
    for item in incoming {
        let key = (
            normalize_provider(&item.provider).to_string(),
            item.group_name.clone(),
            item.window,
        );
        by_key.insert(key, item);
    }
    let mut merged: Vec<QuotaAlertItem> = by_key.into_values().collect();
    sort_alert_items(&mut merged);
    merged
}

#[derive(Debug, Default)]
pub struct AlertTracker {
    /// Tracks the lowest (most severe) threshold already notified for each
    /// `(provider, group, window)` during the current low-quota episode.
    /// Scoped per provider so refreshing one CLI never clears another CLI's dedup state.
    notified_tier: HashMap<(String, String, QuotaWindowKind), u32>,
    test_cycle: usize,
}

impl AlertTracker {
    pub fn reset(&mut self) {
        self.notified_tier.clear();
    }

    /// Evaluate a fresh live quota snapshot against configured thresholds.
    ///
    /// Rules:
    /// - Fires when a window drops to or below a configured threshold for the first time.
    /// - Re-fires when it escalates to a lower (more severe) threshold (e.g. 10% -> 5%).
    /// - Suppresses duplicate notifications at the same or milder tier across repeated polls.
    /// - Automatically re-arms once remaining quota recovers above all configured thresholds.
    pub fn evaluate(
        &mut self,
        snapshot: &QuotaSnapshot,
        enabled: bool,
        thresholds: &[u32],
    ) -> Vec<QuotaAlertItem> {
        if !enabled || thresholds.is_empty() {
            return Vec::new();
        }

        let provider_id = normalize_provider(&snapshot.provider);
        let mut triggered: Vec<QuotaAlertItem> = Vec::new();

        for group in &snapshot.groups {
            let windows: [(QuotaWindowKind, Option<&QuotaWindow>); 2] = [
                (QuotaWindowKind::FiveHour, group.five_hour.as_ref()),
                (QuotaWindowKind::Weekly, group.weekly.as_ref()),
            ];

            for (kind, maybe_win) in windows {
                let Some(win) = maybe_win else {
                    continue;
                };
                let key = (provider_id.to_string(), group.name.clone(), kind);

                let remaining = win.remaining_percent.clamp(0.0, 100.0);
                let Some(matched) = lowest_breached_threshold(remaining, thresholds) else {
                    // Recovered above all configured thresholds -> re-arm for future drops.
                    self.notified_tier.remove(&key);
                    continue;
                };

                let should_notify = match self.notified_tier.get(&key).copied() {
                    None => true,
                    Some(prev_threshold) => matched < prev_threshold,
                };

                if should_notify {
                    self.notified_tier.insert(key, matched);
                    let severity = classify_severity(remaining, matched);
                    let kind_slug = match kind {
                        QuotaWindowKind::FiveHour => "5h",
                        QuotaWindowKind::Weekly => "weekly",
                    };
                    let short = short_group_name_for(provider_id, &group.name);
                    triggered.push(QuotaAlertItem {
                        id: format!(
                            "{}-{}-{}-{}-{}",
                            provider_id,
                            short.to_ascii_lowercase().replace(' ', "-"),
                            kind_slug,
                            matched,
                            Utc::now().timestamp_millis()
                        ),
                        provider: provider_id.to_string(),
                        group_name: group.name.clone(),
                        group_short_name: short,
                        window: kind,
                        remaining_percent: remaining,
                        threshold_percent: matched,
                        severity,
                        resets_in: win.resets_in.clone(),
                    });
                }
            }
        }

        // Do NOT prune `notified_tier` entries merely because a group/window is absent from
        // this snapshot (e.g. transient empty/API-Key response or a truncated PTY scrape missing
        // one group). Present windows that recover above all thresholds are explicitly removed
        // above to re-arm.
        sort_alert_items(&mut triggered);

        triggered
    }

    /// Build a realistic preview alert cycling across the user's configured thresholds
    /// for the specified provider.
    pub fn build_test_payload_for(
        &mut self,
        provider: &str,
        thresholds: &[u32],
        language: &str,
        theme: &str,
        resolved_theme: &str,
    ) -> QuotaAlertPayload {
        let provider_id = normalize_provider(provider);
        let normalized_theme = normalize_theme(theme);
        let normalized_resolved_theme = match resolved_theme.trim().to_ascii_lowercase().as_str() {
            "light" => "light".to_string(),
            _ => "dark".to_string(),
        };
        let mut sorted = sanitize_thresholds(thresholds.to_vec());
        // Sort descending (e.g. [10, 5]) so first click previews warning, second previews critical.
        sorted.sort_unstable_by(|a, b| b.cmp(a));
        let idx = self.test_cycle % sorted.len();
        self.test_cycle = self.test_cycle.wrapping_add(1);
        let threshold = sorted[idx];
        let remaining = if threshold <= 5 {
            (f64::from(threshold) - 1.2).max(1.0)
        } else {
            (f64::from(threshold) - 1.6).max(1.0)
        };
        let remaining_rounded = (remaining * 10.0).round() / 10.0;
        let severity = classify_severity(remaining_rounded, threshold);

        let (group_name, group_short_name, window) = match provider_id {
            PROVIDER_CODEX => ("CODEX", "Codex", QuotaWindowKind::Weekly),
            PROVIDER_CLAUDE => ("CLAUDE MODELS", "Claude Code", QuotaWindowKind::FiveHour),
            PROVIDER_GROK => ("GROK", "Grok", QuotaWindowKind::Weekly),
            PROVIDER_KIMI => ("KIMI CODE", "Kimi Code", QuotaWindowKind::Weekly),
            PROVIDER_MINIMAX => ("MINIMAX GENERAL", "MiniMax", QuotaWindowKind::Weekly),
            PROVIDER_CODEBUDDY => ("CODEBUDDY", "CodeBuddy", QuotaWindowKind::Weekly),
            PROVIDER_QODER => ("QODER", "Qoder", QuotaWindowKind::Weekly),
            PROVIDER_TRAE => ("TRAE CLI", "TRAE CLI", QuotaWindowKind::Weekly),
            PROVIDER_COMMANDCODE => ("COMMAND CODE", "Command Code", QuotaWindowKind::Weekly),
            _ => ("GEMINI MODELS", "Gemini", QuotaWindowKind::FiveHour),
        };

        QuotaAlertPayload {
            seq: 0,
            items: vec![QuotaAlertItem {
                id: format!(
                    "test-{provider_id}-{threshold}-{}",
                    Utc::now().timestamp_millis()
                ),
                provider: provider_id.to_string(),
                group_name: group_name.to_string(),
                group_short_name: group_short_name.to_string(),
                window,
                remaining_percent: remaining_rounded,
                threshold_percent: threshold,
                severity,
                resets_in: Some("1h 42m".to_string()),
            }],
            language: language.to_string(),
            theme: normalized_theme,
            resolved_theme: normalized_resolved_theme,
            is_test: true,
            triggered_at: Utc::now().to_rfc3339(),
        }
    }

    /// Build a realistic preview alert cycling across the user's configured thresholds.
    #[allow(dead_code)]
    pub fn build_test_payload(&mut self, thresholds: &[u32], language: &str) -> QuotaAlertPayload {
        self.build_test_payload_for(
            PROVIDER_ANTIGRAVITY,
            thresholds,
            language,
            &default_alert_theme(),
            &default_alert_resolved_theme(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty_quota::QuotaGroup;

    fn make_provider_snapshot(
        provider: &str,
        group_name: &str,
        five_h: Option<f64>,
        weekly: Option<f64>,
    ) -> QuotaSnapshot {
        QuotaSnapshot {
            provider: provider.to_string(),
            source: format!("official-{provider}-cli"),
            agy_binary: format!("/usr/local/bin/{provider}"),
            cli_version: Some("1.5.21".to_string()),
            account: Some("dev@example.com".to_string()),
            plan: Some("Pro".to_string()),
            fetched_at: Utc::now().to_rfc3339(),
            cached: false,
            groups: vec![QuotaGroup {
                name: group_name.to_string(),
                models: vec![],
                five_hour: five_h.map(|rem| QuotaWindow {
                    remaining_percent: rem,
                    used_percent: 100.0 - rem,
                    status_text: "Refreshes in 2h 10m".to_string(),
                    resets_in: Some("2h 10m".to_string()),
                }),
                weekly: weekly.map(|rem| QuotaWindow {
                    remaining_percent: rem,
                    used_percent: 100.0 - rem,
                    status_text: "Refreshes in 3d".to_string(),
                    resets_in: Some("3d".to_string()),
                }),
            }],
        }
    }

    fn make_snapshot(gemini_5h: f64, gemini_wk: f64) -> QuotaSnapshot {
        make_provider_snapshot(
            PROVIDER_ANTIGRAVITY,
            "GEMINI MODELS",
            Some(gemini_5h),
            Some(gemini_wk),
        )
    }

    #[test]
    fn sanitize_thresholds_dedups_clamps_and_falls_back() {
        assert_eq!(sanitize_thresholds(vec![5, 10, 10, 0, 99, 20]), vec![20, 10, 5]);
        assert_eq!(sanitize_thresholds(vec![]), vec![10, 5]);
        assert_eq!(sanitize_thresholds(vec![0, 100]), vec![10, 5]);
    }

    #[test]
    fn fires_warning_then_escalates_to_critical_and_rearms_after_recovery() {
        let mut tracker = AlertTracker::default();
        let thresholds = vec![10, 5];

        // Healthy: no alert
        assert!(tracker
            .evaluate(&make_snapshot(42.0, 80.0), true, &thresholds)
            .is_empty());

        // Drops below 10%: fires warning once
        let first = tracker.evaluate(&make_snapshot(9.2, 80.0), true, &thresholds);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].threshold_percent, 10);
        assert_eq!(first[0].severity, AlertSeverity::Warning);
        assert_eq!(first[0].group_short_name, "Gemini");

        // Stays in 10% tier: suppressed
        assert!(tracker
            .evaluate(&make_snapshot(7.4, 80.0), true, &thresholds)
            .is_empty());

        // Escalates to <= 5%: fires critical once
        let second = tracker.evaluate(&make_snapshot(4.5, 80.0), true, &thresholds);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].threshold_percent, 5);
        assert_eq!(second[0].severity, AlertSeverity::Critical);

        // Stays in 5% tier: suppressed
        assert!(tracker
            .evaluate(&make_snapshot(2.0, 80.0), true, &thresholds)
            .is_empty());

        // Recovers above 10% after quota reset: silent & re-arms
        assert!(tracker
            .evaluate(&make_snapshot(100.0, 80.0), true, &thresholds)
            .is_empty());

        // Drops below 10% again: fires again
        let rearmed = tracker.evaluate(&make_snapshot(8.0, 80.0), true, &thresholds);
        assert_eq!(rearmed.len(), 1);
        assert_eq!(rearmed[0].threshold_percent, 10);
    }

    #[test]
    fn disabled_alerts_never_fire() {
        let mut tracker = AlertTracker::default();
        assert!(tracker
            .evaluate(&make_snapshot(2.0, 3.0), false, &[10, 5])
            .is_empty());
    }

    #[test]
    fn sorts_critical_before_warning() {
        let mut tracker = AlertTracker::default();
        let items = tracker.evaluate(&make_snapshot(8.0, 3.5), true, &[10, 5]);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].window, QuotaWindowKind::Weekly);
        assert_eq!(items[0].severity, AlertSeverity::Critical);
        assert_eq!(items[1].window, QuotaWindowKind::FiveHour);
        assert_eq!(items[1].severity, AlertSeverity::Warning);
    }

    #[test]
    fn test_payload_cycles_through_thresholds() {
        let mut tracker = AlertTracker::default();
        let p1 = tracker.build_test_payload(&[10, 5], "zh");
        let p2 = tracker.build_test_payload(&[10, 5], "zh");
        assert!(p1.is_test);
        assert_eq!(p1.items[0].threshold_percent, 10);
        assert_eq!(p1.items[0].severity, AlertSeverity::Warning);
        assert_eq!(p2.items[0].threshold_percent, 5);
        assert_eq!(p2.items[0].severity, AlertSeverity::Critical);
    }

    #[test]
    fn short_group_name_handles_multibyte_utf8_without_panic() {
        assert_eq!(short_group_name("测试模型分组"), "测试模型分组");
        assert_eq!(short_group_name("测试分组 MODELS"), "测试分组");
        assert_eq!(short_group_name("GEMINI MODELS"), "Gemini");
        assert_eq!(short_group_name("CLAUDE AND GPT MODELS"), "Claude & GPT");
        assert_eq!(short_group_name("CUSTOM MODELS"), "CUSTOM");
    }

    #[test]
    fn provider_scoped_dedup_prevents_cross_provider_false_resets() {
        let mut tracker = AlertTracker::default();
        let thresholds = vec![10, 5];

        // 1. Antigravity drops to 8% -> alerts once.
        let agy_low = make_snapshot(8.0, 90.0);
        let first = tracker.evaluate(&agy_low, true, &thresholds);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].provider, PROVIDER_ANTIGRAVITY);

        // 2. Refreshing Codex (even healthy or low) MUST NOT wipe Antigravity's notified state.
        let codex_low = make_provider_snapshot(PROVIDER_CODEX, "CODEX", None, Some(4.0));
        let codex_items = tracker.evaluate(&codex_low, true, &thresholds);
        assert_eq!(codex_items.len(), 1);
        assert_eq!(codex_items[0].provider, PROVIDER_CODEX);
        assert_eq!(codex_items[0].group_short_name, "Codex");
        assert_eq!(codex_items[0].severity, AlertSeverity::Critical);

        // 3. Re-evaluating Antigravity at 7.5% stays suppressed (no duplicate!).
        assert!(tracker
            .evaluate(&make_snapshot(7.5, 90.0), true, &thresholds)
            .is_empty());

        // 4. Claude Code alerts independently with provider-specific short name.
        let claude_low =
            make_provider_snapshot(PROVIDER_CLAUDE, "CLAUDE MODELS", Some(9.0), Some(80.0));
        let claude_items = tracker.evaluate(&claude_low, true, &thresholds);
        assert_eq!(claude_items.len(), 1);
        assert_eq!(claude_items[0].provider, PROVIDER_CLAUDE);
        assert_eq!(claude_items[0].group_short_name, "Claude Code");

        // 5. Codex stays suppressed while Claude recovers independently.
        assert!(tracker.evaluate(&codex_low, true, &thresholds).is_empty());
        assert!(tracker
            .evaluate(
                &make_provider_snapshot(PROVIDER_CLAUDE, "CLAUDE MODELS", Some(85.0), Some(80.0)),
                true,
                &thresholds
            )
            .is_empty());
        // Codex is still suppressed even though Claude recovered.
        assert!(tracker.evaluate(&codex_low, true, &thresholds).is_empty());
    }

    #[test]
    fn merge_alert_items_preserves_multi_provider_alerts_and_sorts_critical_first() {
        let mut tracker = AlertTracker::default();
        let thresholds = vec![10, 5];

        let agy_items = tracker.evaluate(&make_snapshot(8.0, 90.0), true, &thresholds);
        let codex_items = tracker.evaluate(
            &make_provider_snapshot(PROVIDER_CODEX, "CODEX", None, Some(3.0)),
            true,
            &thresholds,
        );

        let merged = merge_alert_items(agy_items, codex_items);
        assert_eq!(merged.len(), 2);
        // Critical Codex alert must sort ahead of Warning Antigravity alert.
        assert_eq!(merged[0].provider, PROVIDER_CODEX);
        assert_eq!(merged[0].severity, AlertSeverity::Critical);
        assert_eq!(merged[1].provider, PROVIDER_ANTIGRAVITY);
        assert_eq!(merged[1].severity, AlertSeverity::Warning);
    }

    #[test]
    fn empty_or_truncated_snapshot_preserves_dedup_state() {
        let mut tracker = AlertTracker::default();
        let thresholds = vec![10, 5];

        // Two groups present: Gemini at 8% (5h) and Claude/GPT at 7% (weekly).
        let mut full = make_snapshot(8.0, 90.0);
        full.groups.push(QuotaGroup {
            name: "CLAUDE AND GPT MODELS".to_string(),
            models: vec![],
            five_hour: None,
            weekly: Some(QuotaWindow {
                remaining_percent: 7.0,
                used_percent: 93.0,
                status_text: "Refreshes in 3d".to_string(),
                resets_in: Some("3d".to_string()),
            }),
        });

        let first = tracker.evaluate(&full, true, &thresholds);
        assert_eq!(first.len(), 2);

        // 1. Transient empty snapshot (e.g. partial/API-Key/empty scrape) must NOT wipe dedup state.
        let mut empty = full.clone();
        empty.groups.clear();
        assert!(tracker.evaluate(&empty, true, &thresholds).is_empty());
        assert!(
            tracker.evaluate(&full, true, &thresholds).is_empty(),
            "alert must stay suppressed after transient empty snapshot"
        );

        // 2. Truncated snapshot missing CLAUDE AND GPT MODELS must NOT wipe its dedup state,
        //    while GEMINI recovering to 100% still re-arms GEMINI cleanly.
        let truncated = make_snapshot(100.0, 90.0);
        assert!(tracker.evaluate(&truncated, true, &thresholds).is_empty());

        // Returning to full snapshot: GEMINI re-fires (recovered above threshold earlier),
        // while CLAUDE AND GPT MODELS stays suppressed (never recovered, only absent once).
        let after = tracker.evaluate(&full, true, &thresholds);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].group_name, "GEMINI MODELS");
    }

    #[test]
    fn quota_alert_payload_populates_and_defaults_theme_fields() {
        let mut tracker = AlertTracker::default();
        let payload =
            tracker.build_test_payload_for(PROVIDER_CODEX, &[10, 5], "en", "LIGHT", "light");
        assert_eq!(payload.theme, "light");
        assert_eq!(payload.resolved_theme, "light");

        // Legacy JSON missing `theme` and `resolved_theme` falls back to "system" / "dark"
        let legacy_json = r#"{
            "seq": 3,
            "items": [],
            "language": "zh",
            "is_test": false,
            "triggered_at": "2026-12-04T00:00:00Z"
        }"#;
        let parsed: QuotaAlertPayload =
            serde_json::from_str(legacy_json).expect("legacy payload should deserialize");
        assert_eq!(parsed.seq, 3);
        assert_eq!(parsed.language, "zh");
        assert_eq!(parsed.theme, "system");
        assert_eq!(parsed.resolved_theme, "dark");
    }
}
