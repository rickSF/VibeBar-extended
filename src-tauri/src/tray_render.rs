#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::BTreeMap;

use crate::pty_quota::{QuotaGroup, QuotaSnapshot};
use crate::storage::{
    self, AppSettings, PROVIDER_ANTIGRAVITY, PROVIDER_CLAUDE, PROVIDER_CODEX, PROVIDER_GROK,
    PROVIDER_KIMI, PROVIDER_MINIMAX, QUOTA_TRAY_PROVIDERS, TRAY_METRIC_LOWEST, TRAY_METRIC_SESSION,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayQuotaItem {
    pub provider: &'static str,
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayTokensItem {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayRenderPlan {
    pub quota_items: Vec<TrayQuotaItem>,
    pub tokens: Option<TrayTokensItem>,
}

impl TrayRenderPlan {
    pub fn is_icon_only(&self) -> bool {
        self.quota_items.is_empty() && self.tokens.is_none()
    }
}

fn is_provider_hidden(settings: &AppSettings, provider: &str) -> bool {
    settings.hidden_providers.iter().any(|h| h == provider)
}

/// Resolve which quota providers should appear in the menu bar strip.
/// - When `show_tray_title == false`: returns empty (quota strip off).
/// - When `tray_quota_providers` is non-empty: returns those pinned providers in canonical order.
/// - When `tray_quota_providers` is empty: follows `active_provider` (if it supports percentage quotas).
pub fn resolve_tray_quota_providers(settings: &AppSettings) -> Vec<&'static str> {
    if !settings.show_tray_title {
        return Vec::new();
    }
    if !settings.tray_quota_providers.is_empty() {
        let mut pinned = Vec::new();
        for raw in &settings.tray_quota_providers {
            let norm = storage::normalize_provider(raw);
            if QUOTA_TRAY_PROVIDERS.contains(&norm)
                && !is_provider_hidden(settings, norm)
                && !pinned.contains(&norm)
            {
                pinned.push(norm);
            }
        }
        pinned.sort_by_key(|p| {
            QUOTA_TRAY_PROVIDERS
                .iter()
                .position(|&q| q == *p)
                .unwrap_or(QUOTA_TRAY_PROVIDERS.len())
        });
        return pinned;
    }

    let active = storage::normalize_provider(&settings.active_provider);
    if QUOTA_TRAY_PROVIDERS.contains(&active) && !is_provider_hidden(settings, active) {
        vec![active]
    } else {
        Vec::new()
    }
}

fn select_primary_group<'a>(provider: &str, groups: &'a [QuotaGroup]) -> Option<&'a QuotaGroup> {
    if groups.is_empty() {
        return None;
    }
    match provider {
        PROVIDER_ANTIGRAVITY => groups
            .iter()
            .find(|g| g.name.to_ascii_uppercase().contains("GEMINI"))
            .or_else(|| groups.first()),
        PROVIDER_CODEX => groups
            .iter()
            .find(|g| g.name.to_ascii_uppercase().contains("CODEX"))
            .or_else(|| groups.first()),
        PROVIDER_CLAUDE => groups
            .iter()
            .find(|g| {
                let u = g.name.to_ascii_uppercase();
                u.contains("ALL MODELS") || u == "CLAUDE MODELS" || u == "CLAUDE"
            })
            .or_else(|| {
                groups
                    .iter()
                    .find(|g| g.name.to_ascii_uppercase().contains("CLAUDE"))
            })
            .or_else(|| groups.first()),
        PROVIDER_GROK => groups
            .iter()
            .find(|g| g.name.to_ascii_uppercase().contains("GROK"))
            .or_else(|| groups.first()),
        PROVIDER_KIMI => groups
            .iter()
            .find(|g| g.name.to_ascii_uppercase().contains("KIMI"))
            .or_else(|| groups.first()),
        PROVIDER_MINIMAX => groups
            .iter()
            .find(|g| g.name.to_ascii_uppercase().contains("GENERAL"))
            .or_else(|| groups.first()),
        _ => groups.first(),
    }
}

fn weekly_window_label(status_text: &str) -> &'static str {
    let lower = status_text.to_ascii_lowercase();
    if lower.contains("month") || lower.contains("30d") {
        "Monthly"
    } else {
        "Weekly"
    }
}

/// Choose `(label, pct)` for a single provider snapshot according to `tray_quota_metric`.
pub fn select_quota_metric_for_snapshot(
    provider: &str,
    snapshot: &QuotaSnapshot,
    metric: &str,
) -> Option<(&'static str, i64)> {
    let group = select_primary_group(provider, &snapshot.groups)
        .filter(|g| g.weekly.is_some() || g.five_hour.is_some())
        .or_else(|| {
            snapshot
                .groups
                .iter()
                .find(|g| g.weekly.is_some() || g.five_hour.is_some())
        })?;

    let w7 = group.weekly.as_ref();
    let w5 = group.five_hour.as_ref();
    let norm_metric = storage::normalize_tray_quota_metric(metric);

    let chosen = match norm_metric {
        TRAY_METRIC_SESSION => w5
            .map(|w| ("Session", w.remaining_percent))
            .or_else(|| w7.map(|w| (weekly_window_label(&w.status_text), w.remaining_percent))),
        TRAY_METRIC_LOWEST => match (w5, w7) {
            (Some(s), Some(w)) => {
                if s.remaining_percent < w.remaining_percent {
                    Some(("Session", s.remaining_percent))
                } else {
                    Some((weekly_window_label(&w.status_text), w.remaining_percent))
                }
            }
            (Some(s), None) => Some(("Session", s.remaining_percent)),
            (None, Some(w)) => Some((weekly_window_label(&w.status_text), w.remaining_percent)),
            (None, None) => None,
        },
        _ => w7
            .map(|w| (weekly_window_label(&w.status_text), w.remaining_percent))
            .or_else(|| w5.map(|w| ("Session", w.remaining_percent))),
    };

    chosen.map(|(label, pct)| (label, pct.clamp(0.0, 100.0).round() as i64))
}

fn placeholder_metric_label(metric: &str) -> &'static str {
    match storage::normalize_tray_quota_metric(metric) {
        TRAY_METRIC_SESSION => "Session",
        TRAY_METRIC_LOWEST => "Quota",
        _ => "Weekly",
    }
}

pub fn build_tray_render_plan(
    settings: &AppSettings,
    snapshots: &BTreeMap<String, Option<QuotaSnapshot>>,
    refreshing: &BTreeMap<String, bool>,
    formatted_today_tokens: Option<String>,
) -> TrayRenderPlan {
    let providers = resolve_tray_quota_providers(settings);
    let is_pinned_mode = !settings.tray_quota_providers.is_empty();
    let metric = storage::normalize_tray_quota_metric(&settings.tray_quota_metric);

    let mut quota_items = Vec::new();
    for provider in providers {
        let is_refreshing = refreshing.get(provider).copied().unwrap_or(false);
        let snap = snapshots.get(provider).and_then(|s| s.as_ref());

        if is_refreshing {
            let label = snap
                .and_then(|s| select_quota_metric_for_snapshot(provider, s, metric))
                .map(|(l, _)| l)
                .unwrap_or_else(|| placeholder_metric_label(metric));
            quota_items.push(TrayQuotaItem {
                provider,
                label: label.to_string(),
                value: "…".to_string(),
            });
            continue;
        }

        if let Some(s) = snap {
            if let Some((label, pct)) = select_quota_metric_for_snapshot(provider, s, metric) {
                quota_items.push(TrayQuotaItem {
                    provider,
                    label: label.to_string(),
                    value: format!("{pct}%"),
                });
                continue;
            }
        }

        // In explicit pinned mode, keep the slot visible with an em-dash placeholder so the
        // menu bar strip does not silently drop a user-pinned provider. In follow-active mode,
        // fall back cleanly to the plain VibeBar icon when the active CLI has no quota data yet.
        if is_pinned_mode {
            quota_items.push(TrayQuotaItem {
                provider,
                label: placeholder_metric_label(metric).to_string(),
                value: "—".to_string(),
            });
        }
    }

    let tokens = if settings.show_tray_tokens {
        formatted_today_tokens.map(|value| TrayTokensItem {
            label: "Tokens".to_string(),
            value,
        })
    } else {
        None
    };

    TrayRenderPlan {
        quota_items,
        tokens,
    }
}

#[cfg(target_os = "macos")]
mod macos_render {
    use super::*;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::AllocAnyThread;
    use objc2_app_kit::{
        NSAttributedStringNSStringDrawing, NSBezierPath, NSBitmapImageRep, NSColor,
        NSCompositingOperation, NSDeviceRGBColorSpace, NSFont, NSFontAttributeName,
        NSFontWeightMedium, NSFontWeightSemibold, NSForegroundColorAttributeName,
        NSGraphicsContext, NSImage, NSImageInterpolation,
    };
    use objc2_foundation::{
        NSAttributedString, NSAttributedStringKey, NSData, NSDictionary, NSPoint, NSRect, NSSize,
        NSString,
    };

    const BAR_HEIGHT_PT: f64 = 22.0;
    const SCALE: usize = 2;
    const ICON_SIZE_PT: f64 = 15.0;
    const OUTER_PAD_PT: f64 = 2.0;
    const ICON_TEXT_GAP_PT: f64 = 4.0;
    const ITEM_GAP_PT: f64 = 10.0;
    const DIVIDER_GAP_PT: f64 = 7.0;
    const DIVIDER_WIDTH_PT: f64 = 1.0;
    const DIVIDER_HEIGHT_PT: f64 = 13.0;
    const MAX_WIDTH_PT: f64 = 640.0;

    const LABEL_FONT_SIZE: f64 = 8.5;
    const VALUE_FONT_SIZE: f64 = 11.0;
    const LABEL_ALPHA: f64 = 0.68;
    const VALUE_ALPHA: f64 = 1.0;
    const DIVIDER_ALPHA: f64 = 0.28;

    const ICON_VIBEBAR: &[u8] = include_bytes!("../icons/tray-icon.png");
    const ICON_ANTIGRAVITY: &[u8] = include_bytes!("../icons/tray-antigravity.png");
    const ICON_CODEX: &[u8] = include_bytes!("../icons/tray-codex.png");
    const ICON_CLAUDE: &[u8] = include_bytes!("../icons/tray-claude.png");
    const ICON_GROK: &[u8] = include_bytes!("../icons/tray-grok.png");
    const ICON_KIMI: &[u8] = include_bytes!("../icons/tray-kimi.png");
    const ICON_MINIMAX: &[u8] = include_bytes!("../icons/tray-minimax.png");

    fn provider_icon_bytes(provider: &str) -> &'static [u8] {
        match provider {
            PROVIDER_ANTIGRAVITY => ICON_ANTIGRAVITY,
            PROVIDER_CODEX => ICON_CODEX,
            PROVIDER_CLAUDE => ICON_CLAUDE,
            PROVIDER_GROK => ICON_GROK,
            PROVIDER_KIMI => ICON_KIMI,
            PROVIDER_MINIMAX => ICON_MINIMAX,
            _ => ICON_VIBEBAR,
        }
    }

    fn make_attributed(
        text: &str,
        font: &NSFont,
        color: &NSColor,
    ) -> Retained<NSAttributedString> {
        let ns_str = NSString::from_str(text);
        let keys: [&NSAttributedStringKey; 2] = unsafe {
            [
                NSFontAttributeName,
                NSForegroundColorAttributeName,
            ]
        };
        let font_obj: &AnyObject = font.as_ref();
        let color_obj: &AnyObject = color.as_ref();
        let values: [&AnyObject; 2] = [font_obj, color_obj];
        let attrs: Retained<NSDictionary<NSAttributedStringKey, AnyObject>> =
            NSDictionary::from_slices(&keys, &values);
        unsafe {
            NSAttributedString::initWithString_attributes(
                NSAttributedString::alloc(),
                &ns_str,
                Some(&attrs),
            )
        }
    }

    fn load_nsimage(bytes: &[u8]) -> Option<Retained<NSImage>> {
        let data = NSData::with_bytes(bytes);
        NSImage::initWithData(NSImage::alloc(), &data)
    }

    /// Render a `TrayRenderPlan` into a 2x Retina template RGBA buffer `(rgba, width_px, height_px)`.
    /// Every pixel uses pure black RGB `(0, 0, 0, alpha)` so macOS `NSImage.isTemplate = true`
    /// adapts cleanly to both Light and Dark menu bars with native translucency hierarchy.
    pub fn render_macos_tray_rgba(plan: &TrayRenderPlan) -> Option<(Vec<u8>, u32, u32)> {
        if plan.is_icon_only() {
            return None;
        }

        let label_font = unsafe { NSFont::systemFontOfSize_weight(LABEL_FONT_SIZE, NSFontWeightMedium) };
        let value_font = unsafe {
            NSFont::monospacedDigitSystemFontOfSize_weight(VALUE_FONT_SIZE, NSFontWeightSemibold)
        };
        let label_color = NSColor::colorWithCalibratedWhite_alpha(0.0, LABEL_ALPHA);
        let value_color = NSColor::colorWithCalibratedWhite_alpha(0.0, VALUE_ALPHA);
        let divider_color = NSColor::colorWithCalibratedWhite_alpha(0.0, DIVIDER_ALPHA);

        struct MeasuredItem {
            icon_bytes: &'static [u8],
            label_attr: Retained<NSAttributedString>,
            value_attr: Retained<NSAttributedString>,
            text_width: f64,
        }

        let mut measured_quota: Vec<MeasuredItem> = Vec::with_capacity(plan.quota_items.len());
        for item in &plan.quota_items {
            let label_attr = make_attributed(&item.label, &label_font, &label_color);
            let value_attr = make_attributed(&item.value, &value_font, &value_color);
            let lw = label_attr.size().width;
            let vw = value_attr.size().width;
            measured_quota.push(MeasuredItem {
                icon_bytes: provider_icon_bytes(item.provider),
                label_attr,
                value_attr,
                text_width: lw.max(vw).ceil(),
            });
        }

        let measured_tokens = plan.tokens.as_ref().map(|tok| {
            let label_attr = make_attributed(&tok.label, &label_font, &label_color);
            let value_attr = make_attributed(&tok.value, &value_font, &value_color);
            let lw = label_attr.size().width;
            let vw = value_attr.size().width;
            (label_attr, value_attr, lw.max(vw).ceil())
        });

        let mut total_width_pt = OUTER_PAD_PT * 2.0;
        for (idx, item) in measured_quota.iter().enumerate() {
            if idx > 0 {
                total_width_pt += ITEM_GAP_PT;
            }
            total_width_pt += ICON_SIZE_PT + ICON_TEXT_GAP_PT + item.text_width;
        }
        if let Some((_, _, tok_w)) = &measured_tokens {
            if measured_quota.is_empty() {
                // Tokens-only mode: VibeBar icon + stacked Tokens / value
                total_width_pt += ICON_SIZE_PT + ICON_TEXT_GAP_PT + tok_w;
            } else {
                total_width_pt += DIVIDER_GAP_PT * 2.0 + DIVIDER_WIDTH_PT + tok_w;
            }
        }

        let width_pt = total_width_pt.ceil().clamp(BAR_HEIGHT_PT, MAX_WIDTH_PT);
        let width_px = (width_pt as usize) * SCALE;
        let height_px = (BAR_HEIGHT_PT as usize) * SCALE;
        let bytes_per_row = width_px * 4;

        let rep = unsafe {
            NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
                NSBitmapImageRep::alloc(),
                std::ptr::null_mut(),
                width_px as isize,
                height_px as isize,
                8,
                4,
                true,
                false,
                NSDeviceRGBColorSpace,
                bytes_per_row as isize,
                32,
            )
        }?;
        rep.setSize(NSSize::new(width_pt, BAR_HEIGHT_PT));

        let ctx = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
        NSGraphicsContext::saveGraphicsState_class();
        NSGraphicsContext::setCurrentContext(Some(&ctx));
        ctx.setImageInterpolation(NSImageInterpolation::High);

        let mut cursor_x = OUTER_PAD_PT;
        let icon_y = (BAR_HEIGHT_PT - ICON_SIZE_PT) / 2.0;
        let label_y = 10.8;
        let value_y = 0.5;

        for (idx, item) in measured_quota.iter().enumerate() {
            if idx > 0 {
                cursor_x += ITEM_GAP_PT;
            }
            if let Some(icon_img) = load_nsimage(item.icon_bytes) {
                icon_img.drawInRect_fromRect_operation_fraction(
                    NSRect::new(
                        NSPoint::new(cursor_x, icon_y),
                        NSSize::new(ICON_SIZE_PT, ICON_SIZE_PT),
                    ),
                    NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0)),
                    NSCompositingOperation::SourceOver,
                    1.0,
                );
            }
            cursor_x += ICON_SIZE_PT + ICON_TEXT_GAP_PT;
            item.label_attr
                .drawAtPoint(NSPoint::new(cursor_x, label_y));
            item.value_attr
                .drawAtPoint(NSPoint::new(cursor_x, value_y));
            cursor_x += item.text_width;
        }

        if let Some((label_attr, value_attr, _tok_w)) = measured_tokens {
            if measured_quota.is_empty() {
                if let Some(icon_img) = load_nsimage(ICON_VIBEBAR) {
                    icon_img.drawInRect_fromRect_operation_fraction(
                        NSRect::new(
                            NSPoint::new(cursor_x, icon_y),
                            NSSize::new(ICON_SIZE_PT, ICON_SIZE_PT),
                        ),
                        NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0)),
                        NSCompositingOperation::SourceOver,
                        1.0,
                    );
                }
                cursor_x += ICON_SIZE_PT + ICON_TEXT_GAP_PT;
            } else {
                cursor_x += DIVIDER_GAP_PT;
                divider_color.setFill();
                NSBezierPath::fillRect(NSRect::new(
                    NSPoint::new(cursor_x, (BAR_HEIGHT_PT - DIVIDER_HEIGHT_PT) / 2.0),
                    NSSize::new(DIVIDER_WIDTH_PT, DIVIDER_HEIGHT_PT),
                ));
                cursor_x += DIVIDER_WIDTH_PT + DIVIDER_GAP_PT;
            }
            label_attr.drawAtPoint(NSPoint::new(cursor_x, label_y));
            value_attr.drawAtPoint(NSPoint::new(cursor_x, value_y));
        }

        ctx.flushGraphics();
        NSGraphicsContext::restoreGraphicsState_class();

        let data_ptr = rep.bitmapData();
        if data_ptr.is_null() {
            return None;
        }
        let stride = rep.bytesPerRow() as usize;
        let mut rgba = vec![0u8; width_px * height_px * 4];
        unsafe {
            for y in 0..height_px {
                let src_row = std::slice::from_raw_parts(data_ptr.add(y * stride), width_px * 4);
                let dst_row = &mut rgba[y * width_px * 4..(y + 1) * width_px * 4];
                for x in 0..width_px {
                    let a = src_row[x * 4 + 3];
                    // Normalize every pixel to pure black + alpha for crisp template rendering.
                    dst_row[x * 4] = 0;
                    dst_row[x * 4 + 1] = 0;
                    dst_row[x * 4 + 2] = 0;
                    dst_row[x * 4 + 3] = a;
                }
            }
        }

        Some((rgba, width_px as u32, height_px as u32))
    }
}

#[cfg(target_os = "macos")]
pub use macos_render::render_macos_tray_rgba;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty_quota::QuotaWindow;
    use crate::storage::{PROVIDER_CODEBUDDY, TRAY_METRIC_WEEKLY};

    fn make_window(pct: f64, status: &str) -> QuotaWindow {
        QuotaWindow {
            remaining_percent: pct,
            used_percent: (100.0 - pct).max(0.0),
            status_text: status.to_string(),
            resets_in: None,
        }
    }

    fn make_snap(
        provider: &str,
        group_name: &str,
        five_h: Option<f64>,
        weekly: Option<f64>,
    ) -> QuotaSnapshot {
        QuotaSnapshot {
            provider: provider.to_string(),
            source: "test".to_string(),
            agy_binary: provider.to_string(),
            cli_version: None,
            account: None,
            plan: None,
            fetched_at: "2026-12-05T00:00:00Z".to_string(),
            cached: false,
            groups: vec![QuotaGroup {
                name: group_name.to_string(),
                models: vec![],
                weekly: weekly.map(|p| make_window(p, "Resets in 2d")),
                five_hour: five_h.map(|p| make_window(p, "Resets in 2h")),
            }],
        }
    }

    #[test]
    fn resolve_providers_supports_follow_active_pinned_multi_and_off() {
        let mut s = AppSettings {
            show_tray_title: true,
            active_provider: PROVIDER_CLAUDE.to_string(),
            tray_quota_providers: vec![],
            ..AppSettings::default()
        };
        assert_eq!(resolve_tray_quota_providers(&s), vec![PROVIDER_CLAUDE]);

        // CodeBuddy has no percentage quota -> empty quota list in follow-active mode.
        s.active_provider = PROVIDER_CODEBUDDY.to_string();
        assert!(resolve_tray_quota_providers(&s).is_empty());

        // Pinned multi-select preserves canonical order and ignores hidden/non-quota providers.
        s.tray_quota_providers = vec![
            PROVIDER_MINIMAX.to_string(),
            PROVIDER_CODEX.to_string(),
            PROVIDER_CLAUDE.to_string(),
            PROVIDER_CODEBUDDY.to_string(),
        ];
        s.hidden_providers = vec![PROVIDER_CLAUDE.to_string()];
        assert_eq!(
            resolve_tray_quota_providers(&s),
            vec![PROVIDER_CODEX, PROVIDER_MINIMAX]
        );

        // Turning off show_tray_title hides all quota items.
        s.show_tray_title = false;
        assert!(resolve_tray_quota_providers(&s).is_empty());
    }

    #[test]
    fn metric_selection_handles_weekly_session_lowest_and_fallbacks() {
        let claude = make_snap(PROVIDER_CLAUDE, "CLAUDE MODELS", Some(18.0), Some(86.0));
        assert_eq!(
            select_quota_metric_for_snapshot(PROVIDER_CLAUDE, &claude, TRAY_METRIC_WEEKLY),
            Some(("Weekly", 86))
        );
        assert_eq!(
            select_quota_metric_for_snapshot(PROVIDER_CLAUDE, &claude, TRAY_METRIC_SESSION),
            Some(("Session", 18))
        );
        assert_eq!(
            select_quota_metric_for_snapshot(PROVIDER_CLAUDE, &claude, TRAY_METRIC_LOWEST),
            Some(("Session", 18))
        );

        // Codex with weekly-only falls back cleanly when session is requested.
        let codex = make_snap(PROVIDER_CODEX, "CODEX MODELS", None, Some(82.0));
        assert_eq!(
            select_quota_metric_for_snapshot(PROVIDER_CODEX, &codex, TRAY_METRIC_SESSION),
            Some(("Weekly", 82))
        );

        // Tie in lowest mode prefers Weekly.
        let tied = make_snap(PROVIDER_MINIMAX, "MiniMax General", Some(50.0), Some(50.0));
        assert_eq!(
            select_quota_metric_for_snapshot(PROVIDER_MINIMAX, &tied, TRAY_METRIC_LOWEST),
            Some(("Weekly", 50))
        );
    }

    #[test]
    fn build_plan_handles_multi_provider_tokens_refreshing_and_icon_only() {
        let mut snaps = BTreeMap::new();
        snaps.insert(
            PROVIDER_CODEX.to_string(),
            Some(make_snap(PROVIDER_CODEX, "CODEX MODELS", Some(91.0), Some(82.0))),
        );
        snaps.insert(
            PROVIDER_CLAUDE.to_string(),
            Some(make_snap(PROVIDER_CLAUDE, "CLAUDE MODELS", Some(18.0), Some(86.0))),
        );
        snaps.insert(
            PROVIDER_MINIMAX.to_string(),
            Some(make_snap(PROVIDER_MINIMAX, "MiniMax General", Some(100.0), Some(78.0))),
        );
        let mut refreshing = BTreeMap::new();
        refreshing.insert(PROVIDER_MINIMAX.to_string(), true);

        let s = AppSettings {
            show_tray_title: true,
            show_tray_tokens: true,
            tray_quota_providers: vec![
                PROVIDER_CODEX.to_string(),
                PROVIDER_CLAUDE.to_string(),
                PROVIDER_MINIMAX.to_string(),
            ],
            tray_quota_metric: TRAY_METRIC_LOWEST.to_string(),
            ..AppSettings::default()
        };
        let plan = build_tray_render_plan(&s, &snaps, &refreshing, Some("12.3M".to_string()));
        assert!(!plan.is_icon_only());
        assert_eq!(
            plan.quota_items,
            vec![
                TrayQuotaItem {
                    provider: PROVIDER_CODEX,
                    label: "Weekly".to_string(),
                    value: "82%".to_string(),
                },
                TrayQuotaItem {
                    provider: PROVIDER_CLAUDE,
                    label: "Session".to_string(),
                    value: "18%".to_string(),
                },
                TrayQuotaItem {
                    provider: PROVIDER_MINIMAX,
                    label: "Weekly".to_string(),
                    value: "…".to_string(),
                },
            ]
        );
        assert_eq!(
            plan.tokens,
            Some(TrayTokensItem {
                label: "Tokens".to_string(),
                value: "12.3M".to_string(),
            })
        );

        // Both off -> icon-only plan.
        let off = AppSettings {
            show_tray_title: false,
            show_tray_tokens: false,
            ..AppSettings::default()
        };
        let off_plan = build_tray_render_plan(&off, &snaps, &BTreeMap::new(), None);
        assert!(off_plan.is_icon_only());

        // Tokens only -> quota_items empty, tokens present.
        let tok_only = AppSettings {
            show_tray_title: false,
            show_tray_tokens: true,
            ..AppSettings::default()
        };
        let tok_plan =
            build_tray_render_plan(&tok_only, &snaps, &BTreeMap::new(), Some("450万".to_string()));
        assert!(!tok_plan.is_icon_only());
        assert!(tok_plan.quota_items.is_empty());
        assert_eq!(
            tok_plan.tokens,
            Some(TrayTokensItem {
                label: "Tokens".to_string(),
                value: "450万".to_string(),
            })
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_renderer_produces_non_empty_retina_template_rgba() {
        let plan = TrayRenderPlan {
            quota_items: vec![
                TrayQuotaItem {
                    provider: PROVIDER_CODEX,
                    label: "Weekly".to_string(),
                    value: "82%".to_string(),
                },
                TrayQuotaItem {
                    provider: PROVIDER_CLAUDE,
                    label: "Session".to_string(),
                    value: "18%".to_string(),
                },
                TrayQuotaItem {
                    provider: PROVIDER_MINIMAX,
                    label: "Weekly".to_string(),
                    value: "78%".to_string(),
                },
            ],
            tokens: Some(TrayTokensItem {
                label: "Tokens".to_string(),
                value: "12.3M".to_string(),
            }),
        };
        let (rgba, w, h) = render_macos_tray_rgba(&plan).expect("should render retina strip");
        assert_eq!(h, 44);
        assert!(w > 200);
        assert_eq!(rgba.len(), (w as usize) * (h as usize) * 4);
        // Must contain visible non-zero alpha pixels and strictly black RGB channels.
        let non_zero_alpha = rgba.chunks_exact(4).filter(|px| px[3] > 0).count();
        assert!(non_zero_alpha > 200);
        assert!(rgba
            .chunks_exact(4)
            .all(|px| px[0] == 0 && px[1] == 0 && px[2] == 0));

        // Optional visual dump when VIBEBAR_DUMP_TRAY_PREVIEW is set to a directory path.
        if let Ok(out_dir) = std::env::var("VIBEBAR_DUMP_TRAY_PREVIEW") {
            let dir = std::path::Path::new(&out_dir);
            let _ = std::fs::create_dir_all(dir);
            let cases: Vec<(&str, TrayRenderPlan)> = vec![
                ("multi_with_tokens", plan),
                (
                    "two_items_like_ref",
                    TrayRenderPlan {
                        quota_items: vec![
                            TrayQuotaItem {
                                provider: PROVIDER_CLAUDE,
                                label: "Session".to_string(),
                                value: "18%".to_string(),
                            },
                            TrayQuotaItem {
                                provider: PROVIDER_CODEX,
                                label: "Weekly".to_string(),
                                value: "71%".to_string(),
                            },
                        ],
                        tokens: None,
                    },
                ),
                (
                    "all_six_providers",
                    TrayRenderPlan {
                        quota_items: vec![
                            TrayQuotaItem {
                                provider: PROVIDER_ANTIGRAVITY,
                                label: "Weekly".to_string(),
                                value: "15%".to_string(),
                            },
                            TrayQuotaItem {
                                provider: PROVIDER_CODEX,
                                label: "Weekly".to_string(),
                                value: "82%".to_string(),
                            },
                            TrayQuotaItem {
                                provider: PROVIDER_CLAUDE,
                                label: "Session".to_string(),
                                value: "18%".to_string(),
                            },
                            TrayQuotaItem {
                                provider: PROVIDER_GROK,
                                label: "Weekly".to_string(),
                                value: "94%".to_string(),
                            },
                            TrayQuotaItem {
                                provider: PROVIDER_KIMI,
                                label: "Weekly".to_string(),
                                value: "63%".to_string(),
                            },
                            TrayQuotaItem {
                                provider: PROVIDER_MINIMAX,
                                label: "Weekly".to_string(),
                                value: "78%".to_string(),
                            },
                        ],
                        tokens: None,
                    },
                ),
                (
                    "tokens_only",
                    TrayRenderPlan {
                        quota_items: vec![],
                        tokens: Some(TrayTokensItem {
                            label: "Tokens".to_string(),
                            value: "1234万".to_string(),
                        }),
                    },
                ),
            ];
            for (name, p) in cases {
                if let Some((buf, cw, ch)) = render_macos_tray_rgba(&p) {
                    let raw_path = dir.join(format!("{name}_{cw}x{ch}.rgba"));
                    let _ = std::fs::write(&raw_path, &buf);
                }
            }
        }
    }
}
