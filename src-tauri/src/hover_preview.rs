//! State machine, geometry helpers, and compact payload builder for the
//! tray-icon hover preview card.

use crate::macos_window::LogicalRect;
use crate::pty_quota::QuotaSnapshot;
use crate::storage::{
    normalize_provider, PROVIDER_CODEBUDDY, PROVIDER_COMMANDCODE, PROVIDER_GROK, PROVIDER_QODER,
    PROVIDER_TRAE,
};
use serde::Serialize;
use std::time::Instant;

/// Hover dwell time before showing the preview card.
/// 600ms filters out casual cursor sweeps across the menu bar / taskbar (~100–350ms)
/// while still feeling responsive when intentionally pausing to peek.
pub const TRAY_HOVER_SHOW_DELAY_MS: u64 = 600;

/// Grace delay after leaving the tray icon or preview card so the cursor can smoothly
/// bridge the gap between the status bar icon and the floating card without flicker.
pub const TRAY_HOVER_HIDE_GRACE_MS: u64 = 240;

/// Short cooldown after clicking the tray icon or hover card so closing the main popover
/// while the cursor is still resting over the tray icon does not immediately pop up the
/// preview card again.
pub const TRAY_HOVER_POST_CLICK_COOLDOWN_MS: u64 = 900;

/// Fixed logical width of the hover preview card.
pub const HOVER_CARD_WIDTH: f64 = 324.0;

/// Compact logical height when showing active CLI quota + Today KPI strip + footer.
pub const HOVER_CARD_HEIGHT_COMPACT: f64 = 266.0;

/// Expanded logical height when additional installed CLIs are summarized below.
pub const HOVER_CARD_HEIGHT_WITH_OTHERS: f64 = 298.0;

/// Watchdog interval (only active while the preview card is actually visible) to recover
/// if a non-focusable webview or OS tracking area drops a `Leave` event.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const TRAY_HOVER_WATCHDOG_MS: u64 = 260;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoverAction {
    None,
    /// Schedule a `TRAY_HOVER_SHOW_DELAY_MS` dwell timer for `epoch`.
    ScheduleShow { epoch: u64 },
    /// Schedule a `TRAY_HOVER_HIDE_GRACE_MS` grace timer for `epoch`.
    ScheduleHide { epoch: u64 },
    /// Immediately hide the hover preview window if shown.
    HideNow,
}

#[derive(Debug, Default)]
pub struct TrayHoverController {
    pub in_icon: bool,
    pub in_card: bool,
    pub visible: bool,
    pub epoch: u64,
    pub seq: u64,
    pub active_seq: Option<u64>,
    pub last_click_at: Option<Instant>,
    pub tray_rect: Option<tauri::Rect>,
}

impl TrayHoverController {
    fn in_post_click_cooldown(&self, now: Instant) -> bool {
        self.last_click_at.is_some_and(|ts| {
            now.saturating_duration_since(ts).as_millis() < u128::from(TRAY_HOVER_POST_CLICK_COOLDOWN_MS)
        })
    }

    pub fn on_tray_enter(
        &mut self,
        now: Instant,
        main_visible: bool,
        rect: tauri::Rect,
    ) -> HoverAction {
        self.tray_rect = Some(rect);
        let was_in_icon = self.in_icon;
        self.in_icon = true;

        if main_visible || self.in_post_click_cooldown(now) {
            return HoverAction::None;
        }

        if self.visible {
            // Returning from the card (or re-entering during grace) cancels any pending hide.
            self.epoch = self.epoch.wrapping_add(1);
            return HoverAction::None;
        }

        if !was_in_icon {
            self.epoch = self.epoch.wrapping_add(1);
            return HoverAction::ScheduleShow { epoch: self.epoch };
        }

        HoverAction::None
    }

    pub fn on_tray_move(
        &mut self,
        now: Instant,
        main_visible: bool,
        rect: tauri::Rect,
    ) -> HoverAction {
        self.tray_rect = Some(rect);
        if self.in_icon {
            // Never reset the running dwell timer when the cursor slightly trembles inside the icon.
            return HoverAction::None;
        }
        self.on_tray_enter(now, main_visible, rect)
    }

    pub fn on_tray_leave(&mut self) -> HoverAction {
        self.in_icon = false;
        self.epoch = self.epoch.wrapping_add(1);
        if !self.visible {
            // Pending dwell timer sees the incremented epoch and aborts cleanly.
            return HoverAction::None;
        }
        if !self.in_card {
            return HoverAction::ScheduleHide { epoch: self.epoch };
        }
        HoverAction::None
    }

    pub fn on_card_enter(&mut self) -> HoverAction {
        self.in_card = true;
        // Cancel any pending leave-grace hide timer.
        self.epoch = self.epoch.wrapping_add(1);
        HoverAction::None
    }

    pub fn on_card_leave(&mut self) -> HoverAction {
        self.in_card = false;
        self.epoch = self.epoch.wrapping_add(1);
        if self.visible && !self.in_icon {
            return HoverAction::ScheduleHide { epoch: self.epoch };
        }
        HoverAction::None
    }

    pub fn dismiss(&mut self, now: Instant, record_click_cooldown: bool) -> HoverAction {
        let was_visible = self.visible || self.active_seq.is_some();
        self.in_icon = false;
        self.in_card = false;
        self.visible = false;
        self.active_seq = None;
        self.epoch = self.epoch.wrapping_add(1);
        if record_click_cooldown {
            self.last_click_at = Some(now);
        }
        if was_visible {
            HoverAction::HideNow
        } else {
            HoverAction::None
        }
    }

    pub fn begin_show_for_dwell(&mut self, epoch: u64, now: Instant, main_visible: bool) -> Option<u64> {
        if self.epoch != epoch
            || !self.in_icon
            || self.visible
            || main_visible
            || self.in_post_click_cooldown(now)
        {
            return None;
        }
        self.visible = true;
        self.seq = self.seq.wrapping_add(1).max(1);
        self.active_seq = Some(self.seq);
        Some(self.seq)
    }

    pub fn bump_live_update_seq(&mut self) -> Option<u64> {
        if !self.visible {
            return None;
        }
        self.seq = self.seq.wrapping_add(1).max(1);
        self.active_seq = Some(self.seq);
        Some(self.seq)
    }

    pub fn should_hide_on_grace(&mut self, epoch: u64) -> bool {
        if self.epoch != epoch || self.in_icon || self.in_card || !self.visible {
            return false;
        }
        self.visible = false;
        self.active_seq = None;
        true
    }

    pub fn should_reveal_window(&self, requested_seq: Option<u64>, main_visible: bool) -> bool {
        if main_visible || !self.visible {
            return false;
        }
        match (self.active_seq, requested_seq) {
            (Some(cur), Some(req)) => cur == req,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }
}

/// Checks whether `cursor` lies inside the tray icon, the hover preview card, or the small
/// vertical bridge corridor connecting them (works for both top menu bars and bottom taskbars).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn is_cursor_in_hover_zone(
    cursor: (f64, f64),
    tray_rect: Option<LogicalRect>,
    card_rect: LogicalRect,
) -> bool {
    let (mx, my) = cursor;
    let pad = 10.0;
    let expanded_card = LogicalRect {
        x: card_rect.x - pad,
        y: card_rect.y - pad,
        width: card_rect.width + pad * 2.0,
        height: card_rect.height + pad * 2.0,
    };
    if expanded_card.contains_point(mx, my) {
        return true;
    }

    if let Some(tray) = tray_rect {
        let expanded_tray = LogicalRect {
            x: tray.x - pad,
            y: tray.y - pad,
            width: tray.width + pad * 2.0,
            height: tray.height + pad * 2.0,
        };
        if expanded_tray.contains_point(mx, my) {
            return true;
        }

        // Allow smooth vertical movement across the gap between tray icon and card.
        let bridge_left = tray.x.min(card_rect.x) - pad;
        let bridge_right = (tray.x + tray.width).max(card_rect.x + card_rect.width) + pad;
        let bridge_top = (tray.y + tray.height).min(card_rect.y + card_rect.height) - pad;
        let bridge_bottom = tray.y.max(card_rect.y) + pad;
        if mx >= bridge_left && mx <= bridge_right && my >= bridge_top && my <= bridge_bottom {
            return true;
        }
    }

    false
}

#[derive(Debug, Clone, Serialize)]
pub struct HoverWindowMetric {
    pub kind: String, // "weekly" | "five_hour"
    pub remaining_percent: f64,
    pub resets_in: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HoverOtherProvider {
    pub provider: String,
    pub name: String,
    pub remaining_percent: Option<f64>,
    pub status_tag: Option<String>,
    pub stale: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TrayHoverPreviewPayload {
    pub seq: u64,
    pub language: String,
    pub theme: String,
    pub resolved_theme: String,
    pub provider: String,
    pub provider_name: String,
    pub plan: Option<String>,
    pub group_name: Option<String>,
    pub primary_remaining_percent: Option<f64>,
    pub weekly: Option<HoverWindowMetric>,
    pub five_hour: Option<HoverWindowMetric>,
    pub mode_kind: String, // "quota" | "api_key" | "team" | "local_only" | "refreshing" | "error" | "unchecked"
    pub refreshing: bool,
    pub stale: bool,
    pub error_hint: Option<String>,
    pub fetched_at: Option<String>,
    pub today_tokens: Option<u64>,
    pub today_tokens_formatted: Option<String>,
    pub today_turns: Option<u64>,
    pub today_cache_hit_percent: Option<f64>,
    pub today_cache_hit_formatted: Option<String>,
    pub other_providers: Vec<HoverOtherProvider>,
}

/// Compute prompt cache hit rate matching `ui/app.js::computeCacheHitRate`:
/// `cached_input_tokens / (input_tokens + cached_input_tokens) * 100`.
pub fn compute_cache_hit_percent(input_tokens: u64, cached_input_tokens: u64) -> Option<f64> {
    let prompt_total = input_tokens.saturating_add(cached_input_tokens);
    if prompt_total == 0 {
        return None;
    }
    let pct = (cached_input_tokens as f64 / prompt_total as f64) * 100.0;
    Some(pct.clamp(0.0, 100.0))
}

/// Format cache hit rate identically to `ui/app.js::formatCacheHitPct`.
pub fn format_cache_hit_percent(rate: f64) -> String {
    let n = rate.clamp(0.0, 100.0);
    if n <= 0.0 {
        "0%".to_string()
    } else if n >= 100.0 {
        "100%".to_string()
    } else if n > 99.9 {
        "99.9%".to_string()
    } else if n < 0.1 {
        "<0.1%".to_string()
    } else {
        format!("{n:.1}%")
    }
}

pub fn compute_hover_card_height(other_providers_count: usize) -> f64 {
    if other_providers_count > 0 {
        HOVER_CARD_HEIGHT_WITH_OTHERS
    } else {
        HOVER_CARD_HEIGHT_COMPACT
    }
}

pub fn classify_empty_groups_mode(snapshot: &QuotaSnapshot) -> Option<&'static str> {
    if !snapshot.groups.is_empty() {
        return None;
    }
    let provider = normalize_provider(&snapshot.provider);
    if matches!(
        snapshot.source.as_str(),
        "official_codebuddy_cli_local"
            | "official_qoder_cli_local"
            | "official_trae_cli_local"
            | "official_commandcode_cli_local"
    ) || matches!(
        provider,
        PROVIDER_CODEBUDDY | PROVIDER_QODER | PROVIDER_TRAE | PROVIDER_COMMANDCODE
    ) {
        return Some("local_only");
    }
    if let Some(ref plan) = snapshot.plan {
        let lower = plan.to_ascii_lowercase();
        if provider == PROVIDER_GROK
            && lower
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|w| w == "team")
        {
            return Some("team");
        }
        if lower.contains("api key")
            || lower.contains("apikey")
            || lower.contains("bedrock")
            || lower.contains("vertex")
            || lower.contains("foundry")
        {
            return Some("api_key");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn sample_rect() -> tauri::Rect {
        tauri::Rect {
            position: tauri::Position::Physical(tauri::PhysicalPosition::new(1000, 0)),
            size: tauri::Size::Physical(tauri::PhysicalSize::new(64, 24)),
        }
    }

    #[test]
    fn quick_brush_over_cancels_dwell_timer_and_never_shows() {
        let mut ctrl = TrayHoverController::default();
        let t0 = Instant::now();

        let action = ctrl.on_tray_enter(t0, false, sample_rect());
        let epoch = match action {
            HoverAction::ScheduleShow { epoch } => epoch,
            other => panic!("expected ScheduleShow, got {other:?}"),
        };

        // Cursor leaves before 600ms dwell finishes.
        assert_eq!(ctrl.on_tray_leave(), HoverAction::None);
        assert!(ctrl.begin_show_for_dwell(epoch, t0 + Duration::from_millis(600), false).is_none());
        assert!(!ctrl.visible);
    }

    #[test]
    fn tray_move_inside_icon_does_not_reset_running_dwell_timer() {
        let mut ctrl = TrayHoverController::default();
        let t0 = Instant::now();

        let epoch = match ctrl.on_tray_enter(t0, false, sample_rect()) {
            HoverAction::ScheduleShow { epoch } => epoch,
            other => panic!("expected ScheduleShow, got {other:?}"),
        };

        assert_eq!(
            ctrl.on_tray_move(t0 + Duration::from_millis(120), false, sample_rect()),
            HoverAction::None
        );
        assert_eq!(ctrl.epoch, epoch);

        let seq = ctrl
            .begin_show_for_dwell(epoch, t0 + Duration::from_millis(600), false)
            .expect("dwell should fire");
        assert!(ctrl.visible);
        assert!(ctrl.should_reveal_window(Some(seq), false));
    }

    #[test]
    fn moving_from_tray_icon_to_card_cancels_hide_grace() {
        let mut ctrl = TrayHoverController::default();
        let t0 = Instant::now();

        let epoch = match ctrl.on_tray_enter(t0, false, sample_rect()) {
            HoverAction::ScheduleShow { epoch } => epoch,
            other => panic!("expected ScheduleShow, got {other:?}"),
        };
        assert!(ctrl
            .begin_show_for_dwell(epoch, t0 + Duration::from_millis(600), false)
            .is_some());

        // Cursor leaves icon to move down to card -> schedules grace hide.
        let hide_epoch = match ctrl.on_tray_leave() {
            HoverAction::ScheduleHide { epoch } => epoch,
            other => panic!("expected ScheduleHide, got {other:?}"),
        };

        // Cursor enters card before 240ms grace expires -> cancels hide!
        assert_eq!(ctrl.on_card_enter(), HoverAction::None);
        assert!(!ctrl.should_hide_on_grace(hide_epoch));
        assert!(ctrl.visible);

        // Leaving card schedules a new grace hide which fires if cursor stays outside.
        let card_hide_epoch = match ctrl.on_card_leave() {
            HoverAction::ScheduleHide { epoch } => epoch,
            other => panic!("expected ScheduleHide, got {other:?}"),
        };
        assert!(ctrl.should_hide_on_grace(card_hide_epoch));
        assert!(!ctrl.visible);
    }

    #[test]
    fn click_dismisses_and_enforces_post_click_cooldown() {
        let mut ctrl = TrayHoverController::default();
        let t0 = Instant::now();

        let epoch = match ctrl.on_tray_enter(t0, false, sample_rect()) {
            HoverAction::ScheduleShow { epoch } => epoch,
            other => panic!("expected ScheduleShow, got {other:?}"),
        };
        assert!(ctrl
            .begin_show_for_dwell(epoch, t0 + Duration::from_millis(600), false)
            .is_some());

        let t_click = t0 + Duration::from_millis(700);
        assert_eq!(ctrl.dismiss(t_click, true), HoverAction::HideNow);
        assert!(!ctrl.visible);

        // Immediately after clicking, hovering over the tray icon is suppressed during cooldown.
        assert_eq!(
            ctrl.on_tray_enter(t_click + Duration::from_millis(300), false, sample_rect()),
            HoverAction::None
        );
        // After leaving and re-entering past cooldown, dwell works again.
        assert_eq!(ctrl.on_tray_leave(), HoverAction::None);
        assert!(matches!(
            ctrl.on_tray_enter(
                t_click + Duration::from_millis(TRAY_HOVER_POST_CLICK_COOLDOWN_MS + 50),
                false,
                sample_rect()
            ),
            HoverAction::ScheduleShow { .. }
        ));
    }

    #[test]
    fn main_window_visible_suppresses_hover_show_and_reveal() {
        let mut ctrl = TrayHoverController::default();
        let t0 = Instant::now();
        assert_eq!(ctrl.on_tray_enter(t0, true, sample_rect()), HoverAction::None);

        let _ = ctrl.on_tray_leave();
        let epoch = match ctrl.on_tray_enter(t0, false, sample_rect()) {
            HoverAction::ScheduleShow { epoch } => epoch,
            other => panic!("expected ScheduleShow, got {other:?}"),
        };
        // Main popover opened before dwell fired -> abort.
        assert!(ctrl
            .begin_show_for_dwell(epoch, t0 + Duration::from_millis(600), true)
            .is_none());
    }

    #[test]
    fn hover_zone_geometry_covers_top_menu_bar_and_bottom_taskbar_corridors() {
        // macOS top menu bar: tray at y=0..24, card at y=32..224
        let top_tray = LogicalRect {
            x: 1100.0,
            y: 0.0,
            width: 56.0,
            height: 24.0,
        };
        let top_card = LogicalRect {
            x: 968.0,
            y: 32.0,
            width: 320.0,
            height: 192.0,
        };
        assert!(is_cursor_in_hover_zone((1120.0, 12.0), Some(top_tray), top_card)); // inside tray
        assert!(is_cursor_in_hover_zone((1120.0, 28.0), Some(top_tray), top_card)); // 8px gap
        assert!(is_cursor_in_hover_zone((1050.0, 120.0), Some(top_tray), top_card)); // inside card
        assert!(!is_cursor_in_hover_zone((500.0, 300.0), Some(top_tray), top_card)); // far outside

        // Windows bottom taskbar: card at y=830..1022, tray at y=1030..1070
        let bottom_tray = LogicalRect {
            x: 1700.0,
            y: 1030.0,
            width: 32.0,
            height: 40.0,
        };
        let bottom_card = LogicalRect {
            x: 1550.0,
            y: 830.0,
            width: 320.0,
            height: 192.0,
        };
        assert!(is_cursor_in_hover_zone((1710.0, 1026.0), Some(bottom_tray), bottom_card)); // 8px gap
        assert!(!is_cursor_in_hover_zone((1200.0, 900.0), Some(bottom_tray), bottom_card));
    }

    #[test]
    fn cache_hit_rate_matches_dashboard_formula_and_formatting() {
        assert_eq!(compute_cache_hit_percent(0, 0), None);
        assert_eq!(compute_cache_hit_percent(1000, 0), Some(0.0));
        assert_eq!(format_cache_hit_percent(0.0), "0%");
        assert_eq!(compute_cache_hit_percent(0, 5000), Some(100.0));
        assert_eq!(format_cache_hit_percent(100.0), "100%");

        let rate = compute_cache_hit_percent(250, 750).unwrap();
        assert!((rate - 75.0).abs() < 1e-6);
        assert_eq!(format_cache_hit_percent(rate), "75.0%");
        assert_eq!(format_cache_hit_percent(99.96), "99.9%");
        assert_eq!(format_cache_hit_percent(0.04), "<0.1%");
    }
}
