//! macOS multi-Space / focus / mixed-DPI window helpers and cross-platform tray toggle decision logic.
//!
//! Only public AppKit APIs are used (`macOSPrivateApi: false` in `tauri.conf.json`).

use tauri::WebviewWindow;

/// Focus-loss grace window when clicking the tray icon:
/// clicking the taskbar (or menu bar on another display) can steal foreground focus milliseconds
/// before the tray click event arrives, so a window that was focused just before the click
/// should toggle closed rather than re-focus.
pub const TRAY_CLICK_FOCUS_GRACE_MS: u64 = 350;

// Public AppKit `NSWindowCollectionBehavior` bit flags (macOS 10.5 - 13.0+, safe across modern macOS versions).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BEHAVIOR_CAN_JOIN_ALL_SPACES: usize = 1 << 0;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BEHAVIOR_MOVE_TO_ACTIVE_SPACE: usize = 1 << 1;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BEHAVIOR_MANAGED: usize = 1 << 2;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BEHAVIOR_TRANSIENT: usize = 1 << 3;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BEHAVIOR_STATIONARY: usize = 1 << 4;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BEHAVIOR_PARTICIPATES_IN_CYCLE: usize = 1 << 5;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BEHAVIOR_IGNORES_CYCLE: usize = 1 << 6;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BEHAVIOR_FULL_SCREEN_PRIMARY: usize = 1 << 7;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BEHAVIOR_FULL_SCREEN_AUXILIARY: usize = 1 << 8;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BEHAVIOR_FULL_SCREEN_NONE: usize = 1 << 9;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BEHAVIOR_FULL_SCREEN_ALLOWS_TILING: usize = 1 << 11;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BEHAVIOR_FULL_SCREEN_DISALLOWS_TILING: usize = 1 << 12;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BEHAVIOR_PRIMARY: usize = 1 << 16;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BEHAVIOR_AUXILIARY: usize = 1 << 17;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const BEHAVIOR_CAN_JOIN_ALL_APPLICATIONS: usize = 1 << 18;

/// Compute the AppKit `NSWindowCollectionBehavior` bitmask for the main window in standard
/// standalone desktop app mode (`ActivationPolicy::Regular`, visible in Dock & Mission Control).
///
/// Clears popover-specific / mutually exclusive flags before setting:
/// - `MoveToActiveSpace` (clears `CanJoinAllSpaces`): lives on its Space like a normal app, and
///   follows smoothly to the active Space when revealed from the menu bar or Dock.
/// - `Managed` (clears `Transient`, `Stationary`): appears properly in Mission Control & Exposé.
/// - `ParticipatesInCycle` (clears `IgnoresCycle`): participates in `Cmd+\`` window cycling.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn desktop_collection_behavior(existing: usize) -> usize {
    let conflicting = BEHAVIOR_CAN_JOIN_ALL_SPACES
        | BEHAVIOR_TRANSIENT
        | BEHAVIOR_STATIONARY
        | BEHAVIOR_IGNORES_CYCLE
        | BEHAVIOR_FULL_SCREEN_PRIMARY
        | BEHAVIOR_FULL_SCREEN_AUXILIARY
        | BEHAVIOR_FULL_SCREEN_NONE
        | BEHAVIOR_FULL_SCREEN_ALLOWS_TILING
        | BEHAVIOR_FULL_SCREEN_DISALLOWS_TILING
        | BEHAVIOR_PRIMARY
        | BEHAVIOR_AUXILIARY
        | BEHAVIOR_CAN_JOIN_ALL_APPLICATIONS;

    let desired = BEHAVIOR_MOVE_TO_ACTIVE_SPACE | BEHAVIOR_MANAGED | BEHAVIOR_PARTICIPATES_IN_CYCLE;

    (existing & !conflicting) | desired
}

/// Compute the AppKit `NSWindowCollectionBehavior` bitmask for the main window in menu-bar-only
/// mode (`hide_dock_icon == true`, running as `ActivationPolicy::Accessory` without a Dock icon).
///
/// Always clears mutually exclusive AppKit flags first to guarantee no `NSInvalidArgumentException`:
/// - Only pinned windows join all Spaces. Otherwise move on activation so a covered window
///   stays on its desktop when another app enters full screen (#26).
/// - `Transient` (clears `Managed`, `Stationary`): hides the window in Mission Control.
/// - `IgnoresCycle` (clears `ParticipatesInCycle`): excludes utility window from Cmd+` cycling.
/// - `FullScreenAuxiliary` (clears `FullScreenPrimary`, `FullScreenNone`): allows surfacing over
///   native fullscreen Spaces without kicking the user back to Desktop 1.
/// - `FullScreenDisallowsTiling` (clears `FullScreenAllowsTiling`): prevents Split View tiling.
/// - `CanJoinAllApplications` (clears `Primary`, `Auxiliary`): allows joining other apps' Stage Manager
///   sets and fullscreen Spaces on macOS 13+.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn popover_collection_behavior(existing: usize, pinned: bool) -> usize {
    let conflicting = BEHAVIOR_CAN_JOIN_ALL_SPACES
        | BEHAVIOR_MOVE_TO_ACTIVE_SPACE
        | BEHAVIOR_MANAGED
        | BEHAVIOR_STATIONARY
        | BEHAVIOR_PARTICIPATES_IN_CYCLE
        | BEHAVIOR_FULL_SCREEN_PRIMARY
        | BEHAVIOR_FULL_SCREEN_NONE
        | BEHAVIOR_FULL_SCREEN_ALLOWS_TILING
        | BEHAVIOR_PRIMARY
        | BEHAVIOR_AUXILIARY;

    let space_behavior = if pinned {
        BEHAVIOR_CAN_JOIN_ALL_SPACES
    } else {
        BEHAVIOR_MOVE_TO_ACTIVE_SPACE
    };
    let desired = space_behavior
        | BEHAVIOR_TRANSIENT
        | BEHAVIOR_IGNORES_CYCLE
        | BEHAVIOR_FULL_SCREEN_AUXILIARY
        | BEHAVIOR_FULL_SCREEN_DISALLOWS_TILING
        | BEHAVIOR_CAN_JOIN_ALL_APPLICATIONS;

    (existing & !conflicting) | desired
}

/// Compute the AppKit `NSWindowCollectionBehavior` bitmask for the non-focusable floating alert toast.
///
/// Uses `Stationary` (instead of `Transient`) alongside `CanJoinAllSpaces | FullScreenAuxiliary |
/// CanJoinAllApplications` so quota alerts appear over any active Desktop, Stage Manager set, or
/// Fullscreen Space without stealing focus.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn toast_collection_behavior(existing: usize) -> usize {
    let conflicting = BEHAVIOR_MOVE_TO_ACTIVE_SPACE
        | BEHAVIOR_MANAGED
        | BEHAVIOR_TRANSIENT
        | BEHAVIOR_PARTICIPATES_IN_CYCLE
        | BEHAVIOR_FULL_SCREEN_PRIMARY
        | BEHAVIOR_FULL_SCREEN_NONE
        | BEHAVIOR_FULL_SCREEN_ALLOWS_TILING
        | BEHAVIOR_PRIMARY
        | BEHAVIOR_AUXILIARY;

    let desired = BEHAVIOR_CAN_JOIN_ALL_SPACES
        | BEHAVIOR_STATIONARY
        | BEHAVIOR_IGNORES_CYCLE
        | BEHAVIOR_FULL_SCREEN_AUXILIARY
        | BEHAVIOR_FULL_SCREEN_DISALLOWS_TILING
        | BEHAVIOR_CAN_JOIN_ALL_APPLICATIONS;

    (existing & !conflicting) | desired
}

/// Returns `true` only if the window is genuinely visible to the user on the current Space.
pub fn is_effectively_visible_on_active_space(
    is_visible: bool,
    is_minimized: bool,
    is_on_active_space: bool,
) -> bool {
    is_visible && !is_minimized && is_on_active_space
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayToggleAction {
    /// Window is already visible and frontmost on the active Space & monitor -> hide it to tray.
    Hide,
    /// Window is hidden, minimized, behind another app, on another Space, or off-screen -> reveal & focus it.
    Reveal,
}

/// Decide how clicking the tray / menu bar icon should toggle the main desktop window.
///
/// Crucial desktop invariants:
/// - If hidden, minimized, stranded on another Space (`!is_on_active_space`), or off disconnected
///   monitors (`!is_on_any_monitor`) -> `Reveal`.
/// - If visible on the active Space & monitor AND currently focused (or just lost focus moments
///   ago when the taskbar intercepted the tray click) -> `Hide`.
/// - If visible on the active Space & monitor BUT covered behind another application -> `Reveal`
///   (bring to front instead of silently hiding an occluded window).
pub fn decide_tray_toggle(
    is_visible: bool,
    is_minimized: bool,
    is_on_active_space: bool,
    is_on_any_monitor: bool,
    is_focused: bool,
    recent_focus_loss_ms: Option<u64>,
    tray_focus_grace_ms: u64,
) -> TrayToggleAction {
    if !is_effectively_visible_on_active_space(is_visible, is_minimized, is_on_active_space)
        || !is_on_any_monitor
    {
        return TrayToggleAction::Reveal;
    }

    if is_focused {
        return TrayToggleAction::Hide;
    }

    if let Some(elapsed_ms) = recent_focus_loss_ms {
        if elapsed_ms < tray_focus_grace_ms {
            return TrayToggleAction::Hide;
        }
    }

    TrayToggleAction::Reveal
}

#[cfg(any(target_os = "macos", test))]
struct MainWindowRevealPlan {
    detach: bool,
    anchor: bool,
}

/// Decide both actions before orderOut temporarily hides an open window on another Space.
#[cfg(any(target_os = "macos", test))]
fn main_window_reveal_plan(
    placed_on_screen: bool,
    visible: bool,
    on_active_space: bool,
    minimized: bool,
    pinned: bool,
) -> MainWindowRevealPlan {
    MainWindowRevealPlan {
        detach: visible && !on_active_space,
        anchor: !placed_on_screen || (!visible && !minimized && !pinned),
    }
}

/// Axis-aligned rectangle in macOS top-left global logical coordinates (points).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LogicalRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl LogicalRect {
    pub fn contains_point(self, px: f64, py: f64) -> bool {
        px >= self.x && px < self.x + self.width && py >= self.y && py < self.y + self.height
    }
}

/// Monitor geometry in macOS top-left global logical coordinates (points).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LogicalMonitor {
    pub bounds: LogicalRect,
    pub work_area: LogicalRect,
    pub scale_factor: f64,
}

/// Select the monitor containing `tray_rect` on macOS in global logical coordinates.
///
/// On macOS mixed-DPI setups (e.g., 2x Retina + 1x external monitor), `tray-icon` scales
/// `tray_rect` by the clicked status-item screen's `backingScaleFactor`, while `tao` scales
/// each monitor's origin by that monitor's own `scale_factor`. In physical pixel space those
/// rectangles can overlap! Testing candidate logical coordinates per monitor and disambiguating
/// ties with `cursor_logical` (from `NSEvent::mouseLocation()`) resolves the true monitor cleanly.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn select_monitor_index_for_tray_logical(
    monitors: &[LogicalMonitor],
    tray_physical_pos: (f64, f64),
    tray_physical_size: (f64, f64),
    cursor_logical: Option<(f64, f64)>,
) -> Option<usize> {
    if monitors.is_empty() {
        return None;
    }

    let mut matches: Vec<usize> = Vec::new();
    for (idx, m) in monitors.iter().enumerate() {
        let scale = if m.scale_factor > 0.0 {
            m.scale_factor
        } else {
            1.0
        };
        let lx = tray_physical_pos.0 / scale;
        let ly = tray_physical_pos.1 / scale;
        let cx = (tray_physical_pos.0 + tray_physical_size.0 * 0.5) / scale;
        let cy = (tray_physical_pos.1 + tray_physical_size.1 * 0.5) / scale;
        if m.bounds.contains_point(lx, ly) || m.bounds.contains_point(cx, cy) {
            matches.push(idx);
        }
    }

    if matches.len() == 1 {
        return Some(matches[0]);
    }

    if let Some((mx, my)) = cursor_logical {
        // When multiple monitors match (mixed-DPI overlap), prefer the matching monitor under the cursor.
        if let Some(&idx) = matches
            .iter()
            .find(|&&i| monitors[i].bounds.contains_point(mx, my))
        {
            return Some(idx);
        }
        // If no monitor matched the tray rect directly (e.g., rounding at menu-bar edge),
        // fall back to whichever monitor currently contains the cursor.
        if matches.is_empty() {
            if let Some(idx) = monitors
                .iter()
                .position(|m| m.bounds.contains_point(mx, my))
            {
                return Some(idx);
            }
        }
    }

    matches.first().copied()
}

/// Select the monitor containing `cursor_logical`, if any.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn select_monitor_index_for_cursor_logical(
    monitors: &[LogicalMonitor],
    cursor_logical: (f64, f64),
) -> Option<usize> {
    monitors
        .iter()
        .position(|m| m.bounds.contains_point(cursor_logical.0, cursor_logical.1))
}

/// Compute a clamped top-left logical position for the popover anchored beneath `tray_logical`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn compute_popover_logical_position(
    tray_logical: LogicalRect,
    win_logical_size: (f64, f64),
    work_area: Option<LogicalRect>,
    gap: f64,
) -> (f64, f64) {
    let (win_w, win_h) = win_logical_size;
    let mut x = tray_logical.x + tray_logical.width * 0.5 - win_w * 0.5;
    let mut y = tray_logical.y + tray_logical.height + gap;

    if let Some(area) = work_area {
        let min_x = area.x + gap;
        let max_x = area.x + area.width - win_w - gap;
        if max_x >= min_x {
            x = x.clamp(min_x, max_x);
        } else {
            x = min_x;
        }

        let min_y = area.y + gap;
        let max_y = area.y + area.height - win_h - gap;
        if y > max_y {
            y = (tray_logical.y - win_h - gap).min(max_y).max(min_y);
        } else {
            y = y.max(min_y);
        }
    }

    (x.round(), y.round())
}

/// Compute a shrunk logical size if the window exceeds 94% width / 92% height of `work_area_size`.
/// Returns `None` when the window already fits cleanly.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn compute_logical_fit_size(
    win_size: (f64, f64),
    work_area_size: (f64, f64),
) -> Option<(f64, f64)> {
    let max_w = (work_area_size.0 * 0.94).floor();
    let max_h = (work_area_size.1 * 0.92).floor();
    if max_w < 320.0 || max_h < 240.0 {
        return None;
    }
    if win_size.0 > max_w || win_size.1 > max_h {
        Some((win_size.0.min(max_w), win_size.1.min(max_h)))
    } else {
        None
    }
}

/// Check whether a window rectangle in global logical coordinates has at least
/// `(min_overlap_w, min_overlap_h)` logical points of overlap with any connected monitor work area.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn is_logical_rect_visible_on_any_area(
    win_rect: LogicalRect,
    work_areas: &[LogicalRect],
    min_overlap_w: f64,
    min_overlap_h: f64,
) -> bool {
    let w_left = win_rect.x;
    let w_top = win_rect.y;
    let w_right = win_rect.x + win_rect.width;
    let w_bottom = win_rect.y + win_rect.height;

    work_areas.iter().any(|area| {
        let a_left = area.x;
        let a_top = area.y;
        let a_right = area.x + area.width;
        let a_bottom = area.y + area.height;
        let overlap_x = (w_right.min(a_right) - w_left.max(a_left)).max(0.0);
        let overlap_y = (w_bottom.min(a_bottom) - w_top.max(a_top)).max(0.0);
        overlap_x >= min_overlap_w && overlap_y >= min_overlap_h
    })
}

/// Pure decision helper guarding main-thread toast reveals against stale async requests
/// (e.g. a toast that was dismissed or superseded by opening the main popover before the
/// reveal callback executed on the main thread).
pub fn should_reveal_toast(
    pending_seq: Option<u64>,
    requested_seq: Option<u64>,
    main_visible: bool,
) -> bool {
    if main_visible {
        return false;
    }
    match (pending_seq, requested_seq) {
        (Some(cur), Some(req)) => cur == req,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSColor, NSEvent, NSFloatingWindowLevel,
        NSNormalWindowLevel, NSScreen, NSWindow, NSWindowCollectionBehavior,
    };
    use objc2_quartz_core::kCACornerCurveContinuous;
    use std::sync::mpsc;
    use std::time::Duration;

    const MAIN_WINDOW_CORNER_RADIUS: f64 = 18.0;
    const TOAST_WINDOW_CORNER_RADIUS: f64 = 16.0;

    const MAIN_THREAD_QUERY_TIMEOUT: Duration = Duration::from_millis(250);

    fn with_ns_window_inline<T>(
        window: &WebviewWindow,
        mtm: MainThreadMarker,
        default: T,
        f: impl FnOnce(&NSWindow, MainThreadMarker) -> T,
    ) -> T {
        let Ok(raw_ptr) = window.ns_window() else {
            return default;
        };
        if raw_ptr.is_null() {
            return default;
        }
        // SAFETY: We are verified to be on the AppKit main thread (`mtm`), `window` is alive for
        // the entire borrow, and Tauri's `ns_window()` returns a valid `NSWindow*` on macOS.
        let ns_window: &NSWindow = unsafe { &*raw_ptr.cast::<NSWindow>() };
        f(ns_window, mtm)
    }

    /// Execute an AppKit query/operation on the main thread and return its result.
    /// Runs synchronously inline when already on the main thread (never deadlocks); otherwise
    /// dispatches to the main thread with a bounded timeout.
    fn query_with_ns_window<T, F>(window: &WebviewWindow, default: T, f: F) -> T
    where
        T: Send + 'static,
        F: FnOnce(&NSWindow, MainThreadMarker) -> T + Send + 'static,
    {
        if let Some(mtm) = MainThreadMarker::new() {
            return with_ns_window_inline(window, mtm, default, f);
        }

        let (tx, rx) = mpsc::sync_channel(1);
        let win_clone = window.clone();
        if window
            .run_on_main_thread(move || {
                if let Some(mtm) = MainThreadMarker::new() {
                    if let Ok(raw_ptr) = win_clone.ns_window() {
                        if !raw_ptr.is_null() {
                            let ns_window: &NSWindow = unsafe { &*raw_ptr.cast::<NSWindow>() };
                            let _ = tx.send(f(ns_window, mtm));
                        }
                    }
                }
            })
            .is_err()
        {
            return default;
        }
        rx.recv_timeout(MAIN_THREAD_QUERY_TIMEOUT).unwrap_or(default)
    }

    /// Fire-and-forget AppKit mutation on the main thread (safe even when caller holds a mutex).
    fn run_with_ns_window_async<F>(window: &WebviewWindow, f: F)
    where
        F: FnOnce(&NSWindow, MainThreadMarker) + Send + 'static,
    {
        if let Some(mtm) = MainThreadMarker::new() {
            with_ns_window_inline(window, mtm, (), f);
            return;
        }

        let win_clone = window.clone();
        let _ = window.run_on_main_thread(move || {
            if let Some(mtm) = MainThreadMarker::new() {
                with_ns_window_inline(&win_clone, mtm, (), f);
            }
        });
    }

    fn apply_rounded_window_chrome(
        ns_window: &NSWindow,
        radius: f64,
        layer_bg: Option<(u8, u8, u8)>,
    ) {
        ns_window.setOpaque(false);
        ns_window.setBackgroundColor(Some(&NSColor::clearColor()));
        ns_window.setHasShadow(true);
        if let Some(content_view) = ns_window.contentView() {
            content_view.setWantsLayer(true);
            if let Some(layer) = content_view.layer() {
                layer.setCornerRadius(radius);
                unsafe {
                    layer.setCornerCurve(kCACornerCurveContinuous);
                }
                layer.setMasksToBounds(true);
                if let Some((r, g, b)) = layer_bg {
                    let bg = NSColor::colorWithSRGBRed_green_blue_alpha(
                        f64::from(r) / 255.0,
                        f64::from(g) / 255.0,
                        f64::from(b) / 255.0,
                        1.0,
                    );
                    let cg = bg.CGColor();
                    layer.setBackgroundColor(Some(&cg));
                }
            }
        }
        ns_window.invalidateShadow();
    }

    fn apply_main_window_behavior(ns_window: &NSWindow, hide_dock_icon: bool, pinned: bool) {
        let current = ns_window.collectionBehavior().bits();
        let target_bits = if hide_dock_icon {
            popover_collection_behavior(current, pinned)
        } else {
            desktop_collection_behavior(current)
        };
        let updated = NSWindowCollectionBehavior::from_bits_retain(target_bits);
        if updated != ns_window.collectionBehavior() {
            ns_window.setCollectionBehavior(updated);
        }
        ns_window.setHidesOnDeactivate(false);
        let desired_level = if pinned {
            NSFloatingWindowLevel
        } else {
            NSNormalWindowLevel
        };
        if ns_window.level() != desired_level {
            ns_window.setLevel(desired_level);
        }
        apply_rounded_window_chrome(ns_window, MAIN_WINDOW_CORNER_RADIUS, None);
    }

    fn apply_toast_behavior(ns_window: &NSWindow) {
        let current = ns_window.collectionBehavior().bits();
        let updated =
            NSWindowCollectionBehavior::from_bits_retain(toast_collection_behavior(current));
        if updated != ns_window.collectionBehavior() {
            ns_window.setCollectionBehavior(updated);
        }
        ns_window.setHidesOnDeactivate(false);
        if ns_window.level() < NSFloatingWindowLevel {
            ns_window.setLevel(NSFloatingWindowLevel);
        }
        apply_rounded_window_chrome(ns_window, TOAST_WINDOW_CORNER_RADIUS, None);
    }

    pub fn apply_main_window_theme_chrome(window: &WebviewWindow, rgb: (u8, u8, u8)) {
        run_with_ns_window_async(window, move |ns_window, _mtm| {
            apply_rounded_window_chrome(ns_window, MAIN_WINDOW_CORNER_RADIUS, Some(rgb));
        });
    }

    pub fn apply_toast_window_theme_chrome(window: &WebviewWindow, rgb: (u8, u8, u8)) {
        run_with_ns_window_async(window, move |ns_window, _mtm| {
            apply_rounded_window_chrome(ns_window, TOAST_WINDOW_CORNER_RADIUS, Some(rgb));
        });
    }

    pub fn configure_main_window(window: &WebviewWindow, hide_dock_icon: bool, pinned: bool) {
        run_with_ns_window_async(window, move |ns_window, _mtm| {
            apply_main_window_behavior(ns_window, hide_dock_icon, pinned);
        });
    }

    pub fn configure_toast_window(window: &WebviewWindow) {
        run_with_ns_window_async(window, |ns_window, _mtm| {
            apply_toast_behavior(ns_window);
        });
    }

    pub fn is_on_active_space(window: &WebviewWindow) -> bool {
        query_with_ns_window(window, true, |ns_window, _mtm| ns_window.isOnActiveSpace())
    }

    /// Detach from a stale Space and return whether to position the window below the menu bar.
    pub fn prepare_main_window_for_active_space(
        window: &WebviewWindow,
        hide_dock_icon: bool,
        pinned: bool,
        placed_on_screen: bool,
    ) -> bool {
        query_with_ns_window(window, !placed_on_screen, move |ns_window, _mtm| {
            apply_main_window_behavior(ns_window, hide_dock_icon, pinned);
            let plan = main_window_reveal_plan(
                placed_on_screen,
                ns_window.isVisible(),
                ns_window.isOnActiveSpace(),
                ns_window.isMiniaturized(),
                pinned,
            );
            if plan.detach {
                ns_window.orderOut(None);
            }
            plan.anchor
        })
    }

    /// Reveal and focus the main window cleanly on the current active Space without triggering
    /// unwanted macOS Space-switching back to another Desktop.
    pub fn reveal_main_window_native(window: &WebviewWindow, hide_dock_icon: bool, pinned: bool) {
        query_with_ns_window(window, (), move |ns_window, mtm| {
            apply_main_window_behavior(ns_window, hide_dock_icon, pinned);
            if ns_window.isMiniaturized() {
                ns_window.deminiaturize(None);
            }
            if ns_window.isVisible() && !ns_window.isOnActiveSpace() {
                ns_window.orderOut(None);
            }
            // Order onto the active Space BEFORE activating the app so macOS's
            // "Switch to a Space with open windows for the application" sees the window
            // already on the current Space and never swooshes away to another Desktop.
            ns_window.orderFrontRegardless();
            let app = NSApplication::sharedApplication(mtm);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
            ns_window.makeKeyAndOrderFront(None);
        });
    }

    /// Switch macOS `NSApplication` activation policy directly via AppKit on the main thread,
    /// update the main window's collection behavior & level, and optionally re-focus it if visible.
    pub fn apply_activation_policy_and_window_mode(
        window: &WebviewWindow,
        hide_dock_icon: bool,
        pinned: bool,
        refocus_if_visible: bool,
    ) {
        query_with_ns_window(window, (), move |ns_window, mtm| {
            let app = NSApplication::sharedApplication(mtm);
            let policy = if hide_dock_icon {
                NSApplicationActivationPolicy::Accessory
            } else {
                NSApplicationActivationPolicy::Regular
            };
            let _ = app.setActivationPolicy(policy);
            apply_main_window_behavior(ns_window, hide_dock_icon, pinned);
            if refocus_if_visible && ns_window.isVisible() {
                ns_window.orderFrontRegardless();
                #[allow(deprecated)]
                app.activateIgnoringOtherApps(true);
                ns_window.makeKeyAndOrderFront(None);
            }
        });
    }

    pub fn hide_main_window_native(window: &WebviewWindow) {
        run_with_ns_window_async(window, |ns_window, _mtm| {
            ns_window.orderOut(None);
        });
    }

    pub fn minimize_main_window_native(window: &WebviewWindow) {
        run_with_ns_window_async(window, |ns_window, _mtm| {
            ns_window.miniaturize(None);
        });
    }

    /// Reveal the floating alert toast on the current active Space WITHOUT activating the app
    /// or stealing keyboard focus from the user's foreground window.
    pub fn reveal_toast_window(window: &WebviewWindow) {
        run_with_ns_window_async(window, |ns_window, _mtm| {
            apply_toast_behavior(ns_window);
            if ns_window.isVisible() && !ns_window.isOnActiveSpace() {
                ns_window.orderOut(None);
            }
            ns_window.orderFrontRegardless();
        });
    }

    pub fn is_main_thread() -> bool {
        MainThreadMarker::new().is_some()
    }

    /// Read the current mouse cursor location in macOS top-left global logical coordinates (points).
    pub fn mouse_location_logical(window: &WebviewWindow) -> Option<(f64, f64)> {
        let compute = |mtm: MainThreadMarker| -> Option<(f64, f64)> {
            let screens = NSScreen::screens(mtm);
            let primary = screens.firstObject()?;
            let primary_height = primary.frame().size.height;
            let pt = NSEvent::mouseLocation();
            Some((pt.x, primary_height - pt.y))
        };

        if let Some(mtm) = MainThreadMarker::new() {
            return compute(mtm);
        }

        let (tx, rx) = mpsc::sync_channel(1);
        if window
            .run_on_main_thread(move || {
                if let Some(mtm) = MainThreadMarker::new() {
                    let _ = tx.send(compute(mtm));
                }
            })
            .is_err()
        {
            return None;
        }
        rx.recv_timeout(MAIN_THREAD_QUERY_TIMEOUT)
            .ok()
            .flatten()
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;

    pub fn configure_main_window(_window: &WebviewWindow, _hide_dock_icon: bool, _pinned: bool) {}

    pub fn configure_toast_window(_window: &WebviewWindow) {}

    #[allow(dead_code)]
    pub fn apply_main_window_theme_chrome(_window: &WebviewWindow, _rgb: (u8, u8, u8)) {}

    #[allow(dead_code)]
    pub fn apply_toast_window_theme_chrome(_window: &WebviewWindow, _rgb: (u8, u8, u8)) {}

    pub fn is_on_active_space(_window: &WebviewWindow) -> bool {
        true
    }

    pub fn prepare_main_window_for_active_space(
        _window: &WebviewWindow,
        _hide_dock_icon: bool,
        _pinned: bool,
        placed_on_screen: bool,
    ) -> bool {
        !placed_on_screen
    }

    pub fn reveal_main_window_native(
        window: &WebviewWindow,
        hide_dock_icon: bool,
        _pinned: bool,
    ) {
        let _ = window.set_skip_taskbar(hide_dock_icon);
        if window.is_minimized().unwrap_or(false) {
            let _ = window.unminimize();
        }
        let _ = window.show();
        let _ = window.set_focus();
    }

    pub fn apply_activation_policy_and_window_mode(
        window: &WebviewWindow,
        hide_dock_icon: bool,
        _pinned: bool,
        _refocus_if_visible: bool,
    ) {
        let visible = window.is_visible().unwrap_or(false);
        let skip = !visible || hide_dock_icon;
        let _ = window.set_skip_taskbar(skip);
    }

    pub fn hide_main_window_native(window: &WebviewWindow) {
        let _ = window.hide();
        let _ = window.set_skip_taskbar(true);
    }

    pub fn minimize_main_window_native(window: &WebviewWindow) {
        let _ = window.set_skip_taskbar(false);
        let _ = window.minimize();
    }

    pub fn reveal_toast_window(window: &WebviewWindow) {
        if !window.is_visible().unwrap_or(false) {
            let _ = window.show();
        }
    }

    pub fn is_main_thread() -> bool {
        false
    }

    #[allow(dead_code)]
    pub fn mouse_location_logical(_window: &WebviewWindow) -> Option<(f64, f64)> {
        None
    }
}

pub use platform::{
    apply_activation_policy_and_window_mode, configure_main_window, configure_toast_window,
    hide_main_window_native, is_main_thread, is_on_active_space, minimize_main_window_native,
    prepare_main_window_for_active_space, reveal_main_window_native, reveal_toast_window,
};

#[cfg(target_os = "macos")]
pub use platform::{
    apply_main_window_theme_chrome, apply_toast_window_theme_chrome, mouse_location_logical,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_reveal_toast_rejects_cleared_mismatched_and_main_visible_states() {
        // Matching seq while main popover is hidden -> reveal.
        assert!(should_reveal_toast(Some(5), Some(5), false));
        // Unspecified seq while a toast is pending and main hidden -> reveal.
        assert!(should_reveal_toast(Some(5), None, false));
        // Cleared pending toast (e.g. main popover opened or user dismissed) -> never resurrect.
        assert!(!should_reveal_toast(None, Some(5), false));
        assert!(!should_reveal_toast(None, None, false));
        // Superseded by newer seq -> skip stale reveal.
        assert!(!should_reveal_toast(Some(6), Some(5), false));
        // Main popover is visible on active space -> never show desktop toast on top.
        assert!(!should_reveal_toast(Some(5), Some(5), true));
        assert!(!should_reveal_toast(Some(5), None, true));
    }

    #[test]
    fn desktop_collection_behavior_sets_managed_flags_and_clears_popover_flags() {
        let popover_existing = popover_collection_behavior(0, true);
        let result = desktop_collection_behavior(popover_existing);

        assert_ne!(result & BEHAVIOR_MOVE_TO_ACTIVE_SPACE, 0);
        assert_ne!(result & BEHAVIOR_MANAGED, 0);
        assert_ne!(result & BEHAVIOR_PARTICIPATES_IN_CYCLE, 0);

        // Popover-only and mutually exclusive bits must all be cleared.
        assert_eq!(result & BEHAVIOR_CAN_JOIN_ALL_SPACES, 0);
        assert_eq!(result & BEHAVIOR_TRANSIENT, 0);
        assert_eq!(result & BEHAVIOR_STATIONARY, 0);
        assert_eq!(result & BEHAVIOR_IGNORES_CYCLE, 0);
        assert_eq!(result & BEHAVIOR_FULL_SCREEN_PRIMARY, 0);
        assert_eq!(result & BEHAVIOR_FULL_SCREEN_AUXILIARY, 0);
        assert_eq!(result & BEHAVIOR_FULL_SCREEN_NONE, 0);
        assert_eq!(result & BEHAVIOR_FULL_SCREEN_ALLOWS_TILING, 0);
        assert_eq!(result & BEHAVIOR_FULL_SCREEN_DISALLOWS_TILING, 0);
        assert_eq!(result & BEHAVIOR_PRIMARY, 0);
        assert_eq!(result & BEHAVIOR_AUXILIARY, 0);
        assert_eq!(result & BEHAVIOR_CAN_JOIN_ALL_APPLICATIONS, 0);

        // Idempotent when applied repeatedly.
        assert_eq!(desktop_collection_behavior(result), result);
    }

    #[test]
    fn unpinned_popover_moves_on_activation_instead_of_following_other_apps_into_fullscreen() {
        let pinned = popover_collection_behavior(0, true);
        for existing in [0, desktop_collection_behavior(0), pinned] {
            let result = popover_collection_behavior(existing, false);
            assert_eq!(result & BEHAVIOR_CAN_JOIN_ALL_SPACES, 0);
            assert_ne!(result & BEHAVIOR_MOVE_TO_ACTIVE_SPACE, 0);
            // An explicit menu-bar click can still reveal the window over fullscreen content.
            assert_ne!(result & BEHAVIOR_FULL_SCREEN_AUXILIARY, 0);
            assert_eq!(popover_collection_behavior(result, false), result);
            assert_eq!(popover_collection_behavior(result, true), pinned);
        }
    }

    #[test]
    fn pinned_popover_sets_multi_space_flags_and_clears_conflicts() {
        let conflicting_existing = BEHAVIOR_MOVE_TO_ACTIVE_SPACE
            | BEHAVIOR_MANAGED
            | BEHAVIOR_STATIONARY
            | BEHAVIOR_PARTICIPATES_IN_CYCLE
            | BEHAVIOR_FULL_SCREEN_PRIMARY
            | BEHAVIOR_FULL_SCREEN_NONE
            | BEHAVIOR_FULL_SCREEN_ALLOWS_TILING
            | BEHAVIOR_PRIMARY
            | BEHAVIOR_AUXILIARY;

        let result = popover_collection_behavior(conflicting_existing, true);

        assert_ne!(result & BEHAVIOR_CAN_JOIN_ALL_SPACES, 0);
        assert_ne!(result & BEHAVIOR_TRANSIENT, 0);
        assert_ne!(result & BEHAVIOR_IGNORES_CYCLE, 0);
        assert_ne!(result & BEHAVIOR_FULL_SCREEN_AUXILIARY, 0);
        assert_ne!(result & BEHAVIOR_FULL_SCREEN_DISALLOWS_TILING, 0);
        assert_ne!(result & BEHAVIOR_CAN_JOIN_ALL_APPLICATIONS, 0);

        // Mutually exclusive bits must all be cleared so AppKit never raises an exception.
        assert_eq!(result & BEHAVIOR_MOVE_TO_ACTIVE_SPACE, 0);
        assert_eq!(result & BEHAVIOR_MANAGED, 0);
        assert_eq!(result & BEHAVIOR_STATIONARY, 0);
        assert_eq!(result & BEHAVIOR_PARTICIPATES_IN_CYCLE, 0);
        assert_eq!(result & BEHAVIOR_FULL_SCREEN_PRIMARY, 0);
        assert_eq!(result & BEHAVIOR_FULL_SCREEN_NONE, 0);
        assert_eq!(result & BEHAVIOR_FULL_SCREEN_ALLOWS_TILING, 0);
        assert_eq!(result & BEHAVIOR_PRIMARY, 0);
        assert_eq!(result & BEHAVIOR_AUXILIARY, 0);

        // Idempotent when applied repeatedly.
        assert_eq!(popover_collection_behavior(result, true), result);
    }

    #[test]
    fn toast_collection_behavior_sets_stationary_multi_space_flags_and_clears_conflicts() {
        let existing = BEHAVIOR_MOVE_TO_ACTIVE_SPACE
            | BEHAVIOR_TRANSIENT
            | BEHAVIOR_MANAGED
            | BEHAVIOR_PARTICIPATES_IN_CYCLE
            | BEHAVIOR_FULL_SCREEN_PRIMARY
            | BEHAVIOR_FULL_SCREEN_ALLOWS_TILING
            | BEHAVIOR_PRIMARY
            | BEHAVIOR_AUXILIARY;

        let result = toast_collection_behavior(existing);

        assert_ne!(result & BEHAVIOR_CAN_JOIN_ALL_SPACES, 0);
        assert_ne!(result & BEHAVIOR_STATIONARY, 0);
        assert_ne!(result & BEHAVIOR_IGNORES_CYCLE, 0);
        assert_ne!(result & BEHAVIOR_FULL_SCREEN_AUXILIARY, 0);
        assert_ne!(result & BEHAVIOR_FULL_SCREEN_DISALLOWS_TILING, 0);
        assert_ne!(result & BEHAVIOR_CAN_JOIN_ALL_APPLICATIONS, 0);

        assert_eq!(result & BEHAVIOR_MOVE_TO_ACTIVE_SPACE, 0);
        assert_eq!(result & BEHAVIOR_TRANSIENT, 0);
        assert_eq!(result & BEHAVIOR_MANAGED, 0);
        assert_eq!(result & BEHAVIOR_PARTICIPATES_IN_CYCLE, 0);
        assert_eq!(result & BEHAVIOR_FULL_SCREEN_PRIMARY, 0);
        assert_eq!(result & BEHAVIOR_FULL_SCREEN_NONE, 0);
        assert_eq!(result & BEHAVIOR_FULL_SCREEN_ALLOWS_TILING, 0);
        assert_eq!(result & BEHAVIOR_PRIMARY, 0);
        assert_eq!(result & BEHAVIOR_AUXILIARY, 0);

        assert_eq!(toast_collection_behavior(result), result);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn behavior_bit_constants_match_appkit_bindings() {
        use objc2_app_kit::{NSFloatingWindowLevel, NSWindowCollectionBehavior as B};
        assert_eq!(BEHAVIOR_CAN_JOIN_ALL_SPACES, B::CanJoinAllSpaces.bits());
        assert_eq!(BEHAVIOR_MOVE_TO_ACTIVE_SPACE, B::MoveToActiveSpace.bits());
        assert_eq!(BEHAVIOR_MANAGED, B::Managed.bits());
        assert_eq!(BEHAVIOR_TRANSIENT, B::Transient.bits());
        assert_eq!(BEHAVIOR_STATIONARY, B::Stationary.bits());
        assert_eq!(
            BEHAVIOR_PARTICIPATES_IN_CYCLE,
            B::ParticipatesInCycle.bits()
        );
        assert_eq!(BEHAVIOR_IGNORES_CYCLE, B::IgnoresCycle.bits());
        assert_eq!(BEHAVIOR_FULL_SCREEN_PRIMARY, B::FullScreenPrimary.bits());
        assert_eq!(
            BEHAVIOR_FULL_SCREEN_AUXILIARY,
            B::FullScreenAuxiliary.bits()
        );
        assert_eq!(BEHAVIOR_FULL_SCREEN_NONE, B::FullScreenNone.bits());
        assert_eq!(
            BEHAVIOR_FULL_SCREEN_ALLOWS_TILING,
            B::FullScreenAllowsTiling.bits()
        );
        assert_eq!(
            BEHAVIOR_FULL_SCREEN_DISALLOWS_TILING,
            B::FullScreenDisallowsTiling.bits()
        );
        assert_eq!(BEHAVIOR_PRIMARY, B::Primary.bits());
        assert_eq!(BEHAVIOR_AUXILIARY, B::Auxiliary.bits());
        assert_eq!(
            BEHAVIOR_CAN_JOIN_ALL_APPLICATIONS,
            B::CanJoinAllApplications.bits()
        );
        assert_eq!(NSFloatingWindowLevel, 3);
    }

    #[test]
    fn toggle_reveals_when_hidden_minimized_other_space_offscreen_or_occluded() {
        // Hidden -> reveal.
        assert_eq!(
            decide_tray_toggle(false, false, true, true, false, None, 350),
            TrayToggleAction::Reveal
        );
        // Visible on Space 1, user clicks tray on Space 2 -> reveal on active Space.
        assert_eq!(
            decide_tray_toggle(true, false, false, true, true, None, 350),
            TrayToggleAction::Reveal
        );
        // Minimized -> reveal/deminiaturize.
        assert_eq!(
            decide_tray_toggle(true, true, true, true, false, None, 350),
            TrayToggleAction::Reveal
        );
        // Stranded off disconnected monitor -> reveal/recover.
        assert_eq!(
            decide_tray_toggle(true, false, true, false, true, None, 350),
            TrayToggleAction::Reveal
        );
        // Visible on active Space, but buried behind another app -> bring to front instead of hiding.
        assert_eq!(
            decide_tray_toggle(true, false, true, true, false, None, 350),
            TrayToggleAction::Reveal
        );
        assert_eq!(
            decide_tray_toggle(true, false, true, true, false, Some(600), 350),
            TrayToggleAction::Reveal
        );
    }

    #[test]
    fn toggle_hides_when_frontmost_or_just_focused_before_taskbar_tray_click() {
        // Visible & focused on active Space -> hide to tray.
        assert_eq!(
            decide_tray_toggle(true, false, true, true, true, None, 350),
            TrayToggleAction::Hide
        );
        // Windows/Linux tray click steals focus moments before click callback -> hide to tray.
        assert_eq!(
            decide_tray_toggle(true, false, true, true, false, Some(120), 350),
            TrayToggleAction::Hide
        );
        // Boundary: elapsed == grace_ms is no longer treated as taskbar focus-steal -> reveal.
        assert_eq!(
            decide_tray_toggle(true, false, true, true, false, Some(350), 350),
            TrayToggleAction::Reveal
        );
    }

    #[test]
    fn moving_an_open_window_between_spaces_preserves_its_manual_position() {
        let other_space = main_window_reveal_plan(true, true, false, false, false);
        assert!(other_space.detach);
        assert!(!other_space.anchor);

        let hidden = main_window_reveal_plan(true, false, false, false, false);
        assert!(!hidden.detach);
        assert!(hidden.anchor);

        let disconnected = main_window_reveal_plan(false, true, false, false, false);
        assert!(disconnected.detach);
        assert!(disconnected.anchor);
    }

    #[test]
    fn main_window_anchors_on_open_but_keeps_manual_positions_on_focus_and_restore() {
        let plan = |placed, visible, minimized, pinned| {
            main_window_reveal_plan(placed, visible, true, minimized, pinned)
        };
        assert!(plan(false, false, false, false).anchor);
        assert!(plan(true, false, false, false).anchor);
        let focused = plan(true, true, false, false);
        assert!(!focused.detach);
        assert!(!focused.anchor);
        assert!(!plan(true, false, true, false).anchor);
        assert!(!plan(true, false, false, true).anchor);
        // An initial launch or disconnected display wins even when pinned.
        assert!(plan(false, true, false, true).anchor);
    }

    #[test]
    fn main_window_opens_under_status_item_and_stays_inside_work_area() {
        let area = LogicalRect {
            x: 0.0,
            y: 37.0,
            width: 1512.0,
            height: 945.0,
        };
        let tray = LogicalRect {
            x: 870.0,
            y: 0.0,
            width: 60.0,
            height: 37.0,
        };
        let anchor = |x| {
            compute_popover_logical_position(
                LogicalRect { x, ..tray },
                (984.0, 584.0),
                Some(area),
                8.0,
            )
        };
        assert_eq!(anchor(tray.x), (408.0, 45.0));
        assert_eq!(anchor(1450.0), (520.0, 45.0));
        assert_eq!(anchor(0.0), (8.0, 45.0));
    }

    #[test]
    fn mixed_dpi_monitor_selection_disambiguates_overlapping_physical_rects() {
        // Built-in Retina 2x (0..1512) + external 1x to the right (1512..3432).
        let monitors = [
            LogicalMonitor {
                bounds: LogicalRect {
                    x: 0.0,
                    y: 0.0,
                    width: 1512.0,
                    height: 982.0,
                },
                work_area: LogicalRect {
                    x: 0.0,
                    y: 37.0,
                    width: 1512.0,
                    height: 945.0,
                },
                scale_factor: 2.0,
            },
            LogicalMonitor {
                bounds: LogicalRect {
                    x: 1512.0,
                    y: 0.0,
                    width: 1920.0,
                    height: 1080.0,
                },
                work_area: LogicalRect {
                    x: 1512.0,
                    y: 25.0,
                    width: 1920.0,
                    height: 1055.0,
                },
                scale_factor: 1.0,
            },
        ];

        // Clicking tray on Monitor 2 at logical (1800, 0) yields physical (1800, 0) at 1x,
        // which divided by 2x (900, 0) ALSO falls inside Monitor 1! Cursor disambiguates to Monitor 2.
        assert_eq!(
            select_monitor_index_for_tray_logical(
                &monitors,
                (1800.0, 0.0),
                (60.0, 24.0),
                Some((1820.0, 12.0)),
            ),
            Some(1)
        );

        // Clicking tray on Monitor 1 at logical (1400, 0) yields physical (2800, 0) at 2x,
        // which divided by 1x (2800, 0) ALSO falls inside Monitor 2! Cursor disambiguates to Monitor 1.
        assert_eq!(
            select_monitor_index_for_tray_logical(
                &monitors,
                (2800.0, 0.0),
                (120.0, 74.0),
                Some((1420.0, 18.0)),
            ),
            Some(0)
        );
    }

    #[test]
    fn logical_fit_and_visibility_work_across_mixed_dpi_and_negative_coords() {
        // 984x584 logical window fits comfortably on 1920x1055 1x external monitor (no bogus 2x shrink!).
        assert_eq!(
            compute_logical_fit_size((984.0, 584.0), (1920.0, 1055.0)),
            None
        );
        // Shrinks only when truly larger than 94% width / 92% height.
        assert_eq!(
            compute_logical_fit_size((1400.0, 900.0), (1280.0, 720.0)),
            Some((1203.0, 662.0))
        );

        // Display placed ABOVE primary (negative Y coordinates).
        let top_monitor_area = LogicalRect {
            x: 0.0,
            y: -1055.0,
            width: 1920.0,
            height: 1055.0,
        };
        let (x, y) = compute_popover_logical_position(
            LogicalRect {
                x: 1700.0,
                y: -1080.0,
                width: 60.0,
                height: 24.0,
            },
            (984.0, 584.0),
            Some(top_monitor_area),
            8.0,
        );
        assert_eq!(x, 928.0); // Clamped right edge: 1920 - 984 - 8
        assert_eq!(y, -1047.0); // Clamped below menu bar: -1055 + 8

        assert!(is_logical_rect_visible_on_any_area(
            LogicalRect {
                x,
                y,
                width: 984.0,
                height: 584.0,
            },
            &[top_monitor_area],
            120.0,
            80.0,
        ));

        // Disconnected monitor coordinates are properly detected as off-screen.
        assert!(!is_logical_rect_visible_on_any_area(
            LogicalRect {
                x: 2400.0,
                y: 120.0,
                width: 984.0,
                height: 584.0,
            },
            &[top_monitor_area],
            120.0,
            80.0,
        ));
    }

    #[test]
    fn effective_visibility_and_cursor_fallback_cover_remaining_edge_cases() {
        assert!(is_effectively_visible_on_active_space(true, false, true));
        assert!(!is_effectively_visible_on_active_space(false, false, true));
        assert!(!is_effectively_visible_on_active_space(true, true, true));
        assert!(!is_effectively_visible_on_active_space(true, false, false));

        // External display placed to the LEFT of primary (negative X) + tray rect slight edge miss.
        let monitors = [
            LogicalMonitor {
                bounds: LogicalRect {
                    x: -1920.0,
                    y: 0.0,
                    width: 1920.0,
                    height: 1080.0,
                },
                work_area: LogicalRect {
                    x: -1920.0,
                    y: 25.0,
                    width: 1920.0,
                    height: 1055.0,
                },
                scale_factor: 1.0,
            },
            LogicalMonitor {
                bounds: LogicalRect {
                    x: 0.0,
                    y: 0.0,
                    width: 1512.0,
                    height: 982.0,
                },
                work_area: LogicalRect {
                    x: 0.0,
                    y: 37.0,
                    width: 1512.0,
                    height: 945.0,
                },
                scale_factor: 2.0,
            },
        ];

        assert_eq!(
            select_monitor_index_for_tray_logical(
                &monitors,
                (-100.0, -30.0),
                (40.0, 24.0),
                Some((-120.0, 10.0)),
            ),
            Some(0)
        );
        assert_eq!(
            select_monitor_index_for_cursor_logical(&monitors, (-500.0, 400.0)),
            Some(0)
        );
        assert_eq!(
            select_monitor_index_for_cursor_logical(&monitors, (500.0, 400.0)),
            Some(1)
        );
    }
}
