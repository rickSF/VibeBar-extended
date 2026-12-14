mod alerts;
mod autostart;
mod claude_quota;
mod cli_proxy;mod codebuddy_quota;
mod codex_quota;
mod commandcode_quota;
pub mod extra_usage;
mod grok_quota;
mod hover_preview;
mod kimi_quota;
#[cfg(not(any(target_os = "macos", windows)))]
mod linux_env;
#[cfg(any(target_os = "linux", test))]
mod linux_tray;
mod macos_window;
mod minimax_quota;
mod pty_quota;
mod qoder_quota;
mod refresh_policy;
mod request_metrics;
mod retention_audit;
mod storage;
mod replay;
mod token_index;
mod token_usage;
mod trae_quota;
mod tray_render;
mod updater;

use alerts::{AlertTracker, QuotaAlertPayload};
use chrono::{DateTime, Utc};
use hover_preview::{
    classify_empty_groups_mode, compute_cache_hit_percent, compute_hover_card_height,
    format_cache_hit_percent, HoverAction, HoverOtherProvider, HoverWindowMetric,
    TrayHoverController, TrayHoverPreviewPayload, HOVER_CARD_WIDTH, TRAY_HOVER_HIDE_GRACE_MS,
    TRAY_HOVER_SHOW_DELAY_MS,
};
use pty_quota::QuotaSnapshot;
use refresh_policy::{
    MAX_GRADIENT_LEVEL, OVERDUE_WAKE_THRESHOLD_SECS, REFRESH_MODE_FIXED, REFRESH_MODE_MANUAL,
    REFRESH_MODE_RANDOM,
};
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use storage::{
    AppSettings, CachedHeatmapUsage, ALL_PROVIDERS, PROVIDER_ANTIGRAVITY, PROVIDER_CLAUDE,
    PROVIDER_CODEBUDDY, PROVIDER_CODEX, PROVIDER_COMMANDCODE, PROVIDER_GROK, PROVIDER_KIMI,
    PROVIDER_MINIMAX, PROVIDER_QODER, PROVIDER_TRAE, PROVIDER_WORKBUDDY, PROVIDER_DOUBAOWORK,
    PROVIDER_DSH, PROVIDER_CUSTOM,
};
use tauri::image::Image;
#[cfg(target_os = "macos")]
use tauri::menu::Submenu;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::window::Color;
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, State, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder, WindowEvent,
};
use request_metrics::{RequestMetricsManager, RequestMetricsQuery, RequestMetricsReport};
use token_index::TokenIndexManager;
use token_usage::{HeatmapUsageReport, LocalTokenRangeReport, LocalTokenUsageReport, TokenTotals};
use updater::{UpdateManager, UpdateStatusSnapshot, GITHUB_RELEASES_LATEST_URL};

const TRAY_ID: &str = "main-tray";
const TOAST_WINDOW_LABEL: &str = "alert-toast";
const HOVER_PREVIEW_WINDOW_LABEL: &str = "tray-hover-preview";
const TOAST_WIDTH: f64 = 368.0;
const TOAST_HEIGHT: f64 = 96.0;
const GITHUB_REPO_URL: &str = "https://github.com/NanmiCoder/VibeBar";
const MANUAL_DEBOUNCE_SECS: u64 = 10;
const AUTO_COOLDOWN_SECS: u64 = 60;
const QUERY_TIMEOUT_SECS: u64 = 22;
const TRAY_TOKEN_REFRESH_SECS: u64 = 60;
const TRAY_TOKEN_IDLE_MID_SECS: u64 = 75;
const TRAY_TOKEN_IDLE_MAX_SECS: u64 = 90;

#[derive(Debug, Clone, Serialize)]
pub struct ProviderQuotaState {
    pub provider: String,
    pub snapshot: Option<QuotaSnapshot>,
    pub refreshing: bool,
    pub last_error: Option<String>,
    pub cooldown_remaining_secs: Option<u64>,
    pub detected_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppStateSnapshot {
    pub active_provider: String,
    pub providers: BTreeMap<String, ProviderQuotaState>,
    pub snapshot: Option<QuotaSnapshot>,
    pub settings: AppSettings,
    pub resolved_language: String,
    pub resolved_theme: String,
    pub refreshing: bool,
    pub last_error: Option<String>,
    pub cooldown_remaining_secs: Option<u64>,
    pub agy_detected_path: Option<String>,
    pub next_refresh_at: Option<String>,
    pub refresh_gradient_level: u8,
    pub launch_at_login: bool,
    pub tray_available: bool,
}

#[derive(Default)]
struct ProviderRuntimeState {
    snapshot: Option<QuotaSnapshot>,
    refreshing: bool,
    last_error: Option<String>,
    cooldown_until: Option<Instant>,
    last_live_fetch: Option<Instant>,
    last_live_fetch_utc: Option<DateTime<Utc>>,
    last_attempt_utc: Option<DateTime<Utc>>,
}

#[derive(Debug, Default, Clone, Copy)]
struct AutoSweepTracker {
    active: bool,
    launching: bool,
    sweep_id: u64,
    any_succeeded: bool,
    any_failed: bool,
    any_transient_failed: bool,
    any_changed: bool,
    any_had_prev_snapshot: bool,
}

/// Local-token-only CLI probes only verify local `--version` / log files (no network call),
/// so their success must never mask network outages or advance/reset error backoff for
/// networked CLIs during an automatic sweep.
fn is_networked_provider(provider_id: &str) -> bool {
    !matches!(
        provider_id,
        PROVIDER_CODEBUDDY
            | PROVIDER_QODER
            | PROVIDER_TRAE
            | PROVIDER_COMMANDCODE
            | PROVIDER_WORKBUDDY
            | PROVIDER_DOUBAOWORK
            | PROVIDER_DSH
            | PROVIDER_CUSTOM
    )
}

/// Finalizes an automatic multi-provider sweep and updates `idle_streak` / `failure_streak`.
/// Returns `true` when zero networked providers succeeded, at least one failed with a
/// transient network/proxy error, and this was the first consecutive failed sweep
/// (`failure_streak == 0`) — signaling a one-shot fast recovery retry (45–90s)
/// instead of jumping straight into 30–150m error backoff.
fn finalize_auto_sweep(
    sweep: &mut AutoSweepTracker,
    idle_streak: &mut u8,
    failure_streak: &mut u8,
) -> bool {
    if !sweep.active {
        return false;
    }
    let mut trigger_fast_recovery = false;
    if sweep.any_succeeded {
        *failure_streak = 0;
        if sweep.any_changed || !sweep.any_had_prev_snapshot {
            *idle_streak = 0;
        } else {
            *idle_streak = idle_streak.saturating_add(1).min(MAX_GRADIENT_LEVEL);
        }
    } else if sweep.any_failed {
        if *failure_streak == 0 && sweep.any_transient_failed {
            trigger_fast_recovery = true;
        }
        *failure_streak = failure_streak.saturating_add(1).min(MAX_GRADIENT_LEVEL);
    }
    *sweep = AutoSweepTracker::default();
    trigger_fast_recovery
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshOrigin {
    Manual,
    AutoSweep,
    SelfHeal,
}

/// Detect laptop sleep / macOS DarkWake / Windows Modern Standby wall-clock jumps where
/// wall-clock time jumped significantly ahead of either monotonic elapsed time or the
/// bounded wait slice (Windows `QueryPerformanceCounter` advances across sleep).
fn detect_sleep_wake_jump(
    wall_before: DateTime<Utc>,
    wall_after: DateTime<Utc>,
    mono_elapsed: Duration,
    wait_slice: Duration,
) -> bool {
    let wall_delta = (wall_after - wall_before).num_seconds();
    let mono_delta = mono_elapsed.as_secs().min(i64::MAX as u64) as i64;
    let slice_delta = wait_slice.as_secs().min(i64::MAX as u64) as i64;
    wall_delta - mono_delta > 15 || wall_delta - slice_delta > 15
}

struct SharedState {
    providers: BTreeMap<String, ProviderRuntimeState>,
    settings: AppSettings,
    last_auto_sweep_utc: Option<DateTime<Utc>>,
    /// Whether the main window has already been positioned once (preserving user drags/resizes).
    has_positioned_main_window: bool,
    /// One-shot flag set when launched with `--autostart` so initial UI hydration stays quiet in tray.
    start_hidden_pending: bool,
    /// Timestamp of the latest `WindowEvent::Focused(false)` while the main window was visible,
    /// used to distinguish "clicking the tray icon stole focus" from "window was behind another app".
    last_focus_lost_at: Option<Instant>,
    /// Incremented whenever schedule settings or a completed refresh requires replanning.
    schedule_epoch: u64,
    /// Consecutive auto-refreshes with identical quota percentages (idle gradient backoff).
    idle_streak: u8,
    /// Consecutive failed refresh attempts (error gradient backoff).
    failure_streak: u8,
    /// Aggregates parallel multi-provider outcomes across a single automatic sweep so
    /// backoff streaks advance at most once per sweep rather than once per provider thread.
    auto_sweep: AutoSweepTracker,
    /// Monotonic identifier for automatic sweeps so stale workers never pollute newer sweeps.
    sweep_seq: u64,
    /// One-shot flag requesting a 45–90s fast recovery retry after the first all-failed
    /// transient network/proxy sweep.
    fast_recovery_pending: bool,
    /// Planned next automatic refresh timestamp (UTC), exposed to UI.
    next_refresh_utc: Option<DateTime<Utc>>,
    /// Active random gradient level (0 = base, 1..=3 = stepped-up backoff).
    refresh_gradient_level: u8,
    alert_tracker: AlertTracker,
    toast_seq: u64,
    pending_toast_alert: Option<QuotaAlertPayload>,
    /// Today's aggregated local token totals across all CLIs: `(YYYY-MM-DD local date, TokenTotals)`.
    today_totals: Option<(String, TokenTotals)>,
    /// Monotonic timestamp of the most recent live `scan_today_totals` / token scan.
    last_today_totals_scan_at: Option<Instant>,
    /// Incremented to wake the lightweight tray token watcher immediately.
    tray_token_epoch: u64,
    /// Genuine OS theme observed from the native main window ("light" or "dark").
    observed_system_theme: String,
    /// Monotonic counter bumped whenever `settings.theme` changes so stale main-thread
    /// theme-application closures abort cleanly during rapid toggles.
    theme_epoch: u64,
    /// Last rendered macOS menu bar plan so unchanged state emits avoid redundant bitmap redraws.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    last_tray_render_plan: Option<tray_render::TrayRenderPlan>,
    /// Cached OS launch-at-login state (OS LaunchAgent / Registry / XDG autostart is source of truth).
    launch_at_login: bool,
    tray_available: bool,
    #[cfg(target_os = "linux")]
    last_tray_summary: Option<(String, Vec<String>)>,
    tray_hover: TrayHoverController,
    pending_hover_preview: Option<TrayHoverPreviewPayload>,
}

impl SharedState {
    fn tray_only(&self) -> bool {
        self.tray_available && self.settings.hide_dock_icon
    }

    fn effective_theme(&self) -> String {
        resolve_effective_theme(&self.settings.theme, &self.observed_system_theme)
    }
}

fn detect_system_language() -> &'static str {
    let locale = sys_locale::get_locale().unwrap_or_default();
    if locale.to_ascii_lowercase().starts_with("zh") {
        "zh"
    } else {
        "en"
    }
}

fn resolve_language(pref: &str, system_lang: &str) -> &'static str {
    match pref.trim().to_ascii_lowercase().as_str() {
        "zh" => "zh",
        "en" => "en",
        _ => {
            if system_lang.to_ascii_lowercase().starts_with("zh") {
                "zh"
            } else {
                "en"
            }
        }
    }
}

fn parse_tauri_theme(pref: &str) -> Option<tauri::Theme> {
    match pref.trim().to_ascii_lowercase().as_str() {
        "light" => Some(tauri::Theme::Light),
        "dark" => Some(tauri::Theme::Dark),
        _ => None,
    }
}

fn tauri_theme_to_str(theme: tauri::Theme) -> &'static str {
    match theme {
        tauri::Theme::Dark => "dark",
        tauri::Theme::Light => "light",
        _ => "light",
    }
}

fn resolve_effective_theme(pref: &str, observed_system: &str) -> String {
    match pref.trim().to_ascii_lowercase().as_str() {
        "light" => "light".to_string(),
        "dark" => "dark".to_string(),
        _ => match observed_system.trim().to_ascii_lowercase().as_str() {
            "dark" => "dark".to_string(),
            _ => "light".to_string(),
        },
    }
}

fn main_window_bg_color(resolved: &str) -> Color {
    if resolved.trim().eq_ignore_ascii_case("dark") {
        Color(13, 14, 17, 255)
    } else {
        Color(243, 244, 246, 255)
    }
}

fn toast_window_bg_color(resolved: &str) -> Color {
    if resolved.trim().eq_ignore_ascii_case("dark") {
        Color(19, 20, 22, 255)
    } else {
        Color(255, 255, 255, 255)
    }
}

fn apply_window_theme_backgrounds(app: &AppHandle, resolved: &str) {
    let main_bg = main_window_bg_color(resolved);
    let toast_bg = toast_window_bg_color(resolved);
    #[cfg(target_os = "macos")]
    {
        if let Some(main_win) = app.get_webview_window("main") {
            macos_window::apply_main_window_theme_chrome(&main_win, (main_bg.0, main_bg.1, main_bg.2));
        }
        if let Some(toast_win) = app.get_webview_window(TOAST_WINDOW_LABEL) {
            macos_window::apply_toast_window_theme_chrome(
                &toast_win,
                (toast_bg.0, toast_bg.1, toast_bg.2),
            );
        }
        if let Some(hover_win) = app.get_webview_window(HOVER_PREVIEW_WINDOW_LABEL) {
            macos_window::apply_toast_window_theme_chrome(
                &hover_win,
                (main_bg.0, main_bg.1, main_bg.2),
            );
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(main_win) = app.get_webview_window("main") {
            let _ = main_win.set_background_color(Some(main_bg));
        }
        if let Some(toast_win) = app.get_webview_window(TOAST_WINDOW_LABEL) {
            let _ = toast_win.set_background_color(Some(toast_bg));
        }
        if let Some(hover_win) = app.get_webview_window(HOVER_PREVIEW_WINDOW_LABEL) {
            let _ = hover_win.set_background_color(Some(main_bg));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WindowThemeChangedAction {
    Noop,
    ApplySystem(String),
    ReassertLocked {
        locked_pref: String,
        observed_system: String,
    },
}

fn decide_window_theme_changed_action(
    settings_theme: &str,
    observed_system: &str,
    incoming_theme: &str,
    is_linux: bool,
) -> WindowThemeChangedAction {
    let pref = storage::normalize_theme(settings_theme);
    let next_observed = if incoming_theme.trim().eq_ignore_ascii_case("dark") {
        "dark"
    } else {
        "light"
    };
    if pref == "system" {
        if !observed_system.trim().eq_ignore_ascii_case(next_observed) {
            return WindowThemeChangedAction::ApplySystem(next_observed.to_string());
        }
        return WindowThemeChangedAction::Noop;
    }

    // On Linux, tao's XDG Desktop Portal listener mutates GTK's global dark preference
    // and emits ThemeChanged even when the app explicitly locked Light or Dark. Re-assert
    // the locked preference whenever the incoming theme diverges (never when it already
    // matches, preventing feedback loops) while recording the real OS theme for later.
    if is_linux && !pref.eq_ignore_ascii_case(next_observed) {
        return WindowThemeChangedAction::ReassertLocked {
            locked_pref: pref,
            observed_system: next_observed.to_string(),
        };
    }

    WindowThemeChangedAction::Noop
}

async fn apply_app_theme_on_main_thread(app: &AppHandle, state: &AppStateHandle, epoch: u64) {
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let app_main = app.clone();
    let state_main = state.clone();
    let scheduled = app.run_on_main_thread(move || {
        let pref = {
            let guard = state_main.inner.0.lock().unwrap();
            if guard.theme_epoch != epoch {
                let _ = tx.send(());
                return;
            }
            guard.settings.theme.clone()
        };

        app_main.set_theme(parse_tauri_theme(&pref));

        let observed_from_os = if pref == "system" {
            app_main
                .get_webview_window("main")
                .and_then(|w| w.theme().ok())
                .map(|t| tauri_theme_to_str(t).to_string())
        } else {
            None
        };

        let resolved = {
            let mut guard = state_main.inner.0.lock().unwrap();
            if guard.theme_epoch != epoch {
                let _ = tx.send(());
                return;
            }
            if let Some(os_theme) = observed_from_os {
                guard.observed_system_theme = os_theme;
            }
            resolve_effective_theme(&pref, &guard.observed_system_theme)
        };

        apply_window_theme_backgrounds(&app_main, &resolved);
        let _ = tx.send(());
    });

    if scheduled.is_ok() {
        let _ = tokio::time::timeout(Duration::from_millis(500), rx).await;
    }
}

fn detect_provider_binary(provider: &str, settings: &AppSettings) -> Option<String> {
    let found = match provider {
        PROVIDER_ANTIGRAVITY => {
            pty_quota::find_agy_binary(settings.custom_agy_path.as_deref()).ok()
        }
        PROVIDER_CODEX => {
            codex_quota::find_codex_binary(settings.custom_codex_path.as_deref()).ok()
        }
        PROVIDER_CLAUDE => {
            claude_quota::find_claude_binary(settings.custom_claude_path.as_deref()).ok()
        }
        PROVIDER_GROK => {
            grok_quota::find_grok_binary(settings.custom_grok_path.as_deref()).ok()
        }
        PROVIDER_KIMI => {
            kimi_quota::find_kimi_binary(settings.custom_kimi_path.as_deref()).ok()
        }
        PROVIDER_MINIMAX => {
            minimax_quota::find_mmx_binary(settings.custom_minimax_path.as_deref()).ok()
        }
        PROVIDER_CODEBUDDY => {
            codebuddy_quota::find_codebuddy_binary(settings.custom_codebuddy_path.as_deref()).ok()
        }
        PROVIDER_QODER => {
            qoder_quota::find_qoder_binary(settings.custom_qoder_path.as_deref()).ok()
        }
        PROVIDER_TRAE => {
            trae_quota::find_trae_binary(settings.custom_trae_path.as_deref()).ok()
        }
        PROVIDER_COMMANDCODE => {
            commandcode_quota::find_commandcode_binary(settings.custom_commandcode_path.as_deref())
                .ok()
        }
        _ => None,
    };
    found.map(|p| p.to_string_lossy().into_owned())
}

fn has_custom_provider_path(provider: &str, settings: &AppSettings) -> bool {
    provider_custom_path(settings, provider).is_some()
}

fn has_local_provider_logs(provider: &str) -> bool {
    match provider {
        PROVIDER_QODER => qoder_quota::has_local_qoder_logs(),
        PROVIDER_TRAE => trae_quota::has_local_trae_logs(),
        PROVIDER_COMMANDCODE => commandcode_quota::has_local_commandcode_logs(),
            PROVIDER_WORKBUDDY | PROVIDER_DOUBAOWORK | PROVIDER_DSH | PROVIDER_CUSTOM
                => extra_usage::has_local_logs(),
        _ => false,
    }
}

fn is_provider_refreshable_with(
    binary_detected: bool,
    has_custom_path: bool,
    has_local_logs: bool,
) -> bool {
    binary_detected || (!has_custom_path && has_local_logs)
}

/// Returns true when a provider can produce a live or local-log snapshot: either its CLI binary
/// is detected, or it is a local-log-capable provider with no explicit custom path override and
/// existing session logs on disk.
fn is_provider_refreshable(provider: &str, settings: &AppSettings) -> bool {
    is_provider_refreshable_with(
        detect_provider_binary(provider, settings).is_some(),
        has_custom_provider_path(provider, settings),
        has_local_provider_logs(provider),
    )
}

#[allow(clippy::too_many_arguments)]
fn choose_default_provider(
    settings_exists: bool,
    configured_provider: &str,
    agy_detected: bool,
    codex_detected: bool,
    claude_detected: bool,
    grok_detected: bool,
    kimi_detected: bool,
    minimax_detected: bool,
    codebuddy_detected: bool,
    qoder_detected: bool,
    trae_detected: bool,
    commandcode_detected: bool,
) -> &'static str {
    if settings_exists {
        return storage::normalize_provider(configured_provider);
    }
    if agy_detected {
        PROVIDER_ANTIGRAVITY
    } else if codex_detected {
        PROVIDER_CODEX
    } else if claude_detected {
        PROVIDER_CLAUDE
    } else if grok_detected {
        PROVIDER_GROK
    } else if kimi_detected {
        PROVIDER_KIMI
    } else if minimax_detected {
        PROVIDER_MINIMAX
    } else if codebuddy_detected {
        PROVIDER_CODEBUDDY
    } else if qoder_detected {
        PROVIDER_QODER
    } else if trae_detected {
        PROVIDER_TRAE
    } else if commandcode_detected {
        PROVIDER_COMMANDCODE
    } else {
        PROVIDER_ANTIGRAVITY
    }
}

/// On a brand-new install (no persisted `settings.json`), keep the sidebar focused on the
/// three major global CLIs (Antigravity, Codex, Claude Code) plus any other CLI that is
/// already installed on this machine. Uninstalled secondary CLIs start hidden and can be
/// enabled on demand from the sidebar's "Add more CLIs" button or Settings.
#[allow(clippy::too_many_arguments)]
fn choose_initial_hidden_providers(
    grok_detected: bool,
    kimi_detected: bool,
    minimax_detected: bool,
    codebuddy_detected: bool,
    qoder_detected: bool,
    trae_detected: bool,
    commandcode_detected: bool,
) -> Vec<String> {
    let mut hidden = Vec::new();
    if !grok_detected {
        hidden.push(PROVIDER_GROK.to_string());
    }
    if !kimi_detected {
        hidden.push(PROVIDER_KIMI.to_string());
    }
    if !minimax_detected {
        hidden.push(PROVIDER_MINIMAX.to_string());
    }
    if !codebuddy_detected {
        hidden.push(PROVIDER_CODEBUDDY.to_string());
    }
    if !qoder_detected {
        hidden.push(PROVIDER_QODER.to_string());
    }
    if !trae_detected {
        hidden.push(PROVIDER_TRAE.to_string());
    }
    if !commandcode_detected {
        hidden.push(PROVIDER_COMMANDCODE.to_string());
    }
    hidden
}

fn provider_display_name(provider: &str) -> &'static str {
    match provider {
        PROVIDER_CODEX => "Codex",
        PROVIDER_CLAUDE => "Claude Code",
        PROVIDER_GROK => "Grok",
        PROVIDER_KIMI => "Kimi Code",
        PROVIDER_MINIMAX => "MiniMax",
        PROVIDER_CODEBUDDY => "CodeBuddy",
        PROVIDER_QODER => "Qoder",
        PROVIDER_TRAE => "TRAE CLI",
        PROVIDER_COMMANDCODE => "Command Code",
        _ => "Antigravity",
    }
}

fn is_provider_hidden(settings: &AppSettings, provider: &str) -> bool {
    settings.hidden_providers.iter().any(|h| h == provider)
}

fn resolve_tray_provider(settings: &AppSettings) -> &'static str {
    storage::normalize_provider(&settings.active_provider)
}

#[derive(Clone)]
struct AppStateHandle {
    inner: Arc<(Mutex<SharedState>, Condvar)>,
    settings_io_lock: Arc<Mutex<()>>,
    update_check_tx: tauri::async_runtime::Sender<()>,
}

impl AppStateHandle {
    fn new(initial: SharedState) -> (Self, tauri::async_runtime::Receiver<()>) {
        let (update_check_tx, update_check_rx) = tauri::async_runtime::channel(1);
        (
            Self {
                inner: Arc::new((Mutex::new(initial), Condvar::new())),
                settings_io_lock: Arc::new(Mutex::new(())),
                update_check_tx,
            },
            update_check_rx,
        )
    }

    fn effective_lang(&self) -> &'static str {
        let pref = self.inner.0.lock().unwrap().settings.language.clone();
        resolve_language(&pref, detect_system_language())
    }

    fn effective_theme(&self) -> String {
        self.inner.0.lock().unwrap().effective_theme()
    }

    fn view(&self) -> AppStateSnapshot {
        // Clone state and drop mutex BEFORE scanning PATH on disk.
        let now = Instant::now();
        let (
            settings,
            resolved_theme,
            raw_providers,
            next_refresh_at,
            refresh_gradient_level,
            launch_at_login,
            tray_available,
        ) = {
            let guard = self.inner.0.lock().unwrap();
            let mut cloned = BTreeMap::new();
            for &id in ALL_PROVIDERS {
                if let Some(st) = guard.providers.get(id) {
                    let cooldown_remaining_secs = st
                        .cooldown_until
                        .and_then(|until| until.checked_duration_since(now))
                        .map(|d| d.as_secs().max(1));
                    cloned.insert(
                        id.to_string(),
                        (
                            st.snapshot.clone(),
                            st.refreshing,
                            st.last_error.clone(),
                            cooldown_remaining_secs,
                        ),
                    );
                } else {
                    cloned.insert(id.to_string(), (None, false, None, None));
                }
            }
            (
                guard.settings.clone(),
                guard.effective_theme(),
                cloned,
                guard.next_refresh_utc.map(|dt| dt.to_rfc3339()),
                guard.refresh_gradient_level,
                guard.launch_at_login,
                guard.tray_available,
            )
        };

        let resolved_language =
            resolve_language(&settings.language, detect_system_language()).to_string();
        let active_provider = storage::normalize_provider(&settings.active_provider).to_string();

        let mut providers = BTreeMap::new();
        for &id in ALL_PROVIDERS {
            let (snapshot, refreshing, last_error, cooldown_remaining_secs) = raw_providers
                .get(id)
                .cloned()
                .unwrap_or((None, false, None, None));
            let detected_path = detect_provider_binary(id, &settings);
            providers.insert(
                id.to_string(),
                ProviderQuotaState {
                    provider: id.to_string(),
                    snapshot,
                    refreshing,
                    last_error,
                    cooldown_remaining_secs,
                    detected_path,
                },
            );
        }

        let active = providers
            .get(&active_provider)
            .cloned()
            .unwrap_or(ProviderQuotaState {
                provider: active_provider.clone(),
                snapshot: None,
                refreshing: false,
                last_error: None,
                cooldown_remaining_secs: None,
                detected_path: None,
            });
        let agy_detected_path = providers
            .get(PROVIDER_ANTIGRAVITY)
            .and_then(|p| p.detected_path.clone());

        AppStateSnapshot {
            active_provider,
            providers,
            snapshot: active.snapshot,
            settings,
            resolved_language,
            resolved_theme,
            refreshing: active.refreshing,
            last_error: active.last_error,
            cooldown_remaining_secs: active.cooldown_remaining_secs,
            agy_detected_path,
            next_refresh_at,
            refresh_gradient_level,
            launch_at_login,
            tray_available,
        }
    }
}

fn compact_group_tag(provider: &str, group_name: &str) -> String {
    let trimmed = group_name.trim();
    let upper = trimmed.to_ascii_uppercase();
    match provider {
        PROVIDER_CODEX => {
            if upper.is_empty() || upper == "CODEX" || upper == "CODEX MODELS" {
                "Codex".to_string()
            } else {
                trimmed.to_string()
            }
        }
        PROVIDER_CLAUDE => {
            if upper.is_empty()
                || upper == "CLAUDE"
                || upper == "CLAUDE MODELS"
                || upper == "ALL MODELS"
            {
                "Claude".to_string()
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
                "Kimi".to_string()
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
        _ => {
            if upper.contains("GEMINI") {
                "Gemini".to_string()
            } else if upper.contains("CLAUDE") {
                "Claude/GPT".to_string()
            } else {
                trimmed.to_string()
            }
        }
    }
}

fn select_primary_group<'a>(
    provider: &str,
    groups: &'a [pty_quota::QuotaGroup],
) -> Option<&'a pty_quota::QuotaGroup> {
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

#[cfg(any(target_os = "macos", test))]
fn format_snapshot_parts(snapshot: &QuotaSnapshot) -> (Option<String>, Vec<String>) {
    let provider = storage::normalize_provider(&snapshot.provider);
    let mut parts: Vec<String> = Vec::new();

    for g in &snapshot.groups {
        let tag = compact_group_tag(provider, &g.name);
        match (g.weekly.as_ref(), g.five_hour.as_ref()) {
            (Some(w7), Some(w5)) => parts.push(format!(
                "{tag} 7d:{:.0}% 5h:{:.0}%",
                w7.remaining_percent, w5.remaining_percent
            )),
            (Some(w7), None) => parts.push(format!("{tag} 7d:{:.0}%", w7.remaining_percent)),
            (None, Some(w5)) => parts.push(format!("{tag} 5h:{:.0}%", w5.remaining_percent)),
            (None, None) => {}
        }
    }

    // Match the UI's primary-group selection so the menu bar always agrees with Sidebar & Gauge.
    let primary_pct = select_primary_group(provider, &snapshot.groups)
        .and_then(|g| g.weekly.as_ref().or(g.five_hour.as_ref()))
        .or_else(|| {
            snapshot
                .groups
                .iter()
                .find_map(|g| g.weekly.as_ref().or(g.five_hour.as_ref()))
        })
        .map(|w| w.remaining_percent.round() as i64);

    let short_title = primary_pct.map(|pct| format!(" {pct}%"));
    (short_title, parts)
}

#[cfg(any(target_os = "macos", test))]
fn format_tray_summary(snapshot: &QuotaSnapshot) -> (Option<String>, String) {
    let provider = storage::normalize_provider(&snapshot.provider);
    let (short_title, parts) = format_snapshot_parts(snapshot);
    let tooltip = if parts.is_empty() {
        if let Some(ref plan) = snapshot.plan {
            format!("VibeBar · {} ({plan})", provider_display_name(provider))
        } else {
            format!(
                "VibeBar · {} Official CLI",
                provider_display_name(provider)
            )
        }
    } else {
        format!("VibeBar · {}", parts.join(" | "))
    };
    (short_title, tooltip)
}

#[cfg(any(target_os = "macos", test))]
fn format_multi_provider_tray(
    primary_provider: &str,
    snapshots: &BTreeMap<String, Option<QuotaSnapshot>>,
) -> (Option<String>, Option<String>) {
    let mut present: Vec<(&str, &QuotaSnapshot)> = Vec::new();
    if let Some(Some(snap)) = snapshots.get(primary_provider) {
        present.push((primary_provider, snap));
    }
    for &p in ALL_PROVIDERS {
        if p != primary_provider {
            if let Some(Some(snap)) = snapshots.get(p) {
                present.push((p, snap));
            }
        }
    }

    if present.is_empty() {
        return (None, None);
    }

    if present.len() == 1 {
        let (only_key, snap) = present[0];
        let (title, tooltip) = format_tray_summary(snap);
        let primary_title = if only_key == primary_provider {
            title
        } else {
            None
        };
        return (primary_title, Some(tooltip));
    }

    let primary_title = present
        .first()
        .filter(|(k, _)| *k == primary_provider)
        .and_then(|(_, snap)| format_snapshot_parts(snap).0);

    let mut all_parts: Vec<String> = Vec::new();
    for (key, snap) in present {
        let (_, parts) = format_snapshot_parts(snap);
        if !parts.is_empty() {
            all_parts.extend(parts);
        } else if let Some(ref plan) = snap.plan {
            all_parts.push(format!("{} ({plan})", provider_display_name(key)));
        }
    }

    let tooltip = if all_parts.is_empty() {
        "VibeBar · Official CLIs".to_string()
    } else {
        format!("VibeBar · {}", all_parts.join(" | "))
    };
    (primary_title, Some(tooltip))
}

fn build_tray_menu<R: tauri::Runtime, M: Manager<R>>(
    manager: &M,
    lang: &str,
    summary: &[String],
) -> tauri::Result<Menu<R>> {
    let is_zh = lang == "zh";
    let toggle_label = if is_zh { "显示 / 隐藏主窗口" } else { "Show / Hide Window" };
    let refresh_label = if is_zh { "立即刷新额度" } else { "Refresh Quota Now" };
    let refresh_all_label = if is_zh { "刷新全部 CLI" } else { "Refresh All CLIs" };
    let quit_label = if is_zh { "退出 VibeBar" } else { "Quit VibeBar" };

    let toggle_i = MenuItem::with_id(manager, "toggle", toggle_label, true, None::<&str>)?;
    let refresh_i = MenuItem::with_id(manager, "refresh", refresh_label, true, None::<&str>)?;
    let refresh_all_i =
        MenuItem::with_id(manager, "refresh_all", refresh_all_label, true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(manager)?;
    let quit_i = MenuItem::with_id(manager, "quit", quit_label, true, None::<&str>)?;
    let menu = Menu::new(manager)?;
    for line in summary {
        menu.append(&MenuItem::new(manager, line, false, None::<&str>)?)?;
    }
    if !summary.is_empty() {
        menu.append(&PredefinedMenuItem::separator(manager)?)?;
    }
    menu.append_items(&[&toggle_i, &refresh_i, &refresh_all_i, &sep, &quit_i])?;
    Ok(menu)
}

#[cfg(target_os = "macos")]
fn build_macos_app_menu<R: tauri::Runtime, M: Manager<R>>(
    manager: &M,
    lang: &str,
) -> tauri::Result<Menu<R>> {
    let is_zh = lang == "zh";
    let about_label = if is_zh { "关于 VibeBar" } else { "About VibeBar" };
    let hide_label = if is_zh { "隐藏 VibeBar" } else { "Hide VibeBar" };
    let hide_others_label = if is_zh { "隐藏其他" } else { "Hide Others" };
    let show_all_label = if is_zh { "全部显示" } else { "Show All" };
    let quit_label = if is_zh { "退出 VibeBar" } else { "Quit VibeBar" };

    let edit_title = if is_zh { "编辑" } else { "Edit" };
    let window_title = if is_zh { "窗口" } else { "Window" };
    let show_win_label = if is_zh { "显示主窗口" } else { "Show Main Window" };
    let minimize_label = if is_zh { "最小化" } else { "Minimize" };
    let close_to_tray_label = if is_zh { "隐藏到状态栏" } else { "Hide to Menu Bar" };

    let app_about = PredefinedMenuItem::about(manager, Some(about_label), None)?;
    let app_sep1 = PredefinedMenuItem::separator(manager)?;
    let app_hide = PredefinedMenuItem::hide(manager, Some(hide_label))?;
    let app_hide_others = PredefinedMenuItem::hide_others(manager, Some(hide_others_label))?;
    let app_show_all = PredefinedMenuItem::show_all(manager, Some(show_all_label))?;
    let app_sep2 = PredefinedMenuItem::separator(manager)?;
    let app_quit = PredefinedMenuItem::quit(manager, Some(quit_label))?;
    let app_submenu = Submenu::with_items(
        manager,
        "VibeBar",
        true,
        &[
            &app_about,
            &app_sep1,
            &app_hide,
            &app_hide_others,
            &app_show_all,
            &app_sep2,
            &app_quit,
        ],
    )?;

    let undo = PredefinedMenuItem::undo(manager, None)?;
    let redo = PredefinedMenuItem::redo(manager, None)?;
    let edit_sep = PredefinedMenuItem::separator(manager)?;
    let cut = PredefinedMenuItem::cut(manager, None)?;
    let copy = PredefinedMenuItem::copy(manager, None)?;
    let paste = PredefinedMenuItem::paste(manager, None)?;
    let select_all = PredefinedMenuItem::select_all(manager, None)?;
    let edit_submenu = Submenu::with_items(
        manager,
        edit_title,
        true,
        &[&undo, &redo, &edit_sep, &cut, &copy, &paste, &select_all],
    )?;

    let show_i = MenuItem::with_id(manager, "app_show", show_win_label, true, None::<&str>)?;
    let minimize_i = MenuItem::with_id(
        manager,
        "app_minimize",
        minimize_label,
        true,
        Some("CmdOrCtrl+M"),
    )?;
    let close_i = MenuItem::with_id(
        manager,
        "app_close_to_tray",
        close_to_tray_label,
        true,
        Some("CmdOrCtrl+W"),
    )?;
    let window_submenu = Submenu::with_items(
        manager,
        window_title,
        true,
        &[&show_i, &minimize_i, &close_i],
    )?;

    Menu::with_items(manager, &[&app_submenu, &edit_submenu, &window_submenu])
}

fn trim_trailing_zero(mut s: String) -> String {
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    s
}

/// Format a token total identically to `ui/app.js::formatTokens` so the menu bar
/// and the panel's "All → Today" figure always match 1:1.
fn format_compact_tokens(tokens: u64, is_zh: bool) -> String {
    let num = tokens as f64;
    if is_zh {
        if num >= 99_995_000.0 {
            let yi = num / 1e8;
            if yi >= 99.95 {
                return format!("{}亿", trim_trailing_zero(format!("{yi:.1}")));
            }
            if yi >= 9.995 {
                return format!("{yi:.1}亿");
            }
            return format!("{yi:.2}亿");
        }
        if num >= 9_999.5 {
            let wan = num / 1e4;
            if wan >= 99.95 {
                return format!("{}万", wan.round() as u64);
            }
            return format!("{}万", trim_trailing_zero(format!("{wan:.1}")));
        }
        return tokens.to_string();
    }

    if num >= 999_995_000_000.0 {
        format!("{:.2}T", num / 1e12)
    } else if num >= 999_950_000.0 {
        format!("{:.2}B", num / 1e9)
    } else if num >= 999_500.0 {
        let m = num / 1e6;
        if m >= 99.995 {
            format!("{m:.1}M")
        } else {
            format!("{m:.2}M")
        }
    } else if num >= 999.5 {
        let k = num / 1e3;
        if k >= 99.95 {
            format!("{}K", k.round() as u64)
        } else {
            format!("{k:.1}K")
        }
    } else {
        tokens.to_string()
    }
}

#[cfg(any(target_os = "macos", test))]
fn compose_tray_title(
    show_quota: bool,
    show_tokens: bool,
    primary_refreshing: bool,
    quota_title: Option<&str>,
    today_tokens: Option<u64>,
    is_zh: bool,
) -> String {
    let quota_part = if !show_quota {
        None
    } else if primary_refreshing {
        Some("…".to_string())
    } else {
        quota_title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    let token_part = if show_tokens {
        today_tokens.map(|n| format_compact_tokens(n, is_zh))
    } else {
        None
    };

    match (quota_part, token_part) {
        (Some(q), Some(t)) => format!(" {q} · {t}"),
        (Some(q), None) => format!(" {q}"),
        (None, Some(t)) => format!(" {t}"),
        (None, None) => String::new(),
    }
}

#[cfg(any(target_os = "linux", test))]
fn format_today_token_tooltip_segment(today_tokens: Option<u64>, is_zh: bool) -> Option<String> {
    today_tokens.map(|n| {
        let val = format_compact_tokens(n, is_zh);
        if is_zh {
            format!("今日 {val}")
        } else {
            format!("Today {val}")
        }
    })
}

#[cfg(any(target_os = "linux", test))]
fn append_today_tokens_to_tooltip(
    base_tooltip: String,
    today_tokens: Option<u64>,
    is_zh: bool,
) -> String {
    let Some(seg) = format_today_token_tooltip_segment(today_tokens, is_zh) else {
        return base_tooltip;
    };
    if base_tooltip.is_empty() {
        return seg;
    }
    if let Some(rest) = base_tooltip.strip_prefix("VibeBar · ") {
        format!("VibeBar · {seg} | {rest}")
    } else {
        format!("{base_tooltip} | {seg}")
    }
}

fn local_today_ymd() -> String {
    chrono::Local::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

fn update_tray_appearance(app: &AppHandle, state: &AppStateHandle) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    let lang = state.effective_lang();
    let is_zh = lang == "zh";
    let today_ymd = local_today_ymd();
    let (settings, snapshots, refreshing_map, today_tokens) = {
        let guard = state.inner.0.lock().unwrap();
        let mut snaps = BTreeMap::new();
        let mut ref_map = BTreeMap::new();
        for &id in ALL_PROVIDERS {
            if is_provider_hidden(&guard.settings, id) {
                continue;
            }
            let st = guard.providers.get(id);
            snaps.insert(id.to_string(), st.and_then(|p| p.snapshot.clone()));
            ref_map.insert(id.to_string(), st.map(|p| p.refreshing).unwrap_or(false));
        }
        let tokens = if guard.settings.show_tray_tokens {
            guard
                .today_totals
                .as_ref()
                .filter(|(d, _)| d == &today_ymd)
                .map(|(_, t)| t.total_tokens)
        } else {
            None
        };
        (guard.settings.clone(), snaps, ref_map, tokens)
    };

    // Linux panels offer native tooltips and menu items. macOS renders the same
    // selected data as an image. Windows uses the custom hover card.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let plan = tray_render::build_tray_render_plan(
        &settings,
        &snapshots,
        &refreshing_map,
        today_tokens.map(|n| format_compact_tokens(n, is_zh)),
    );
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let _ = tray.set_tooltip(None::<&str>);
    #[cfg(target_os = "linux")]
    {
        let lines = linux_tray::summary(&plan, is_zh);
        let changed = {
            let guard = state.inner.0.lock().unwrap();
            !matches!(&guard.last_tray_summary, Some((prev_lang, prev_lines))
                if prev_lang == lang && prev_lines == &lines)
        };
        if changed {
            let quotas = lines[..plan.quota_items.len()].join(" | ");
            let tooltip = append_today_tokens_to_tooltip(quotas, today_tokens, is_zh);
            let _ = tray.set_tooltip(Some(tooltip));
            if let Ok(menu) = build_tray_menu(app, lang, &lines) {
                if tray.set_menu(Some(menu)).is_ok() {
                    state.inner.0.lock().unwrap().last_tray_summary = Some((lang.into(), lines));
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let needs_redraw = {
            let guard = state.inner.0.lock().unwrap();
            guard.last_tray_render_plan.as_ref() != Some(&plan)
        };
        if needs_redraw {
            let applied = if plan.is_icon_only() {
                if let Ok(default_img) = Image::from_bytes(include_bytes!("../icons/tray-icon.png"))
                {
                    let _ = tray.set_icon_templated(Some(default_img));
                }
                let _ = tray.set_title(Some(""));
                true
            } else {
                let plan_for_render = plan.clone();
                let rendered = tray
                    .with_inner_tray_icon(move |_| {
                        tray_render::render_macos_tray_rgba(&plan_for_render)
                    })
                    .ok()
                    .flatten();
                if let Some((rgba, width, height)) = rendered {
                    let img = Image::new_owned(rgba, width, height);
                    let _ = tray.set_icon_templated(Some(img));
                    let _ = tray.set_title(Some(""));
                    true
                } else {
                    if let Ok(default_img) =
                        Image::from_bytes(include_bytes!("../icons/tray-icon.png"))
                    {
                        let _ = tray.set_icon_templated(Some(default_img));
                    }
                    let tray_provider = resolve_tray_provider(&settings);
                    let (quota_title, _) = format_multi_provider_tray(tray_provider, &snapshots);
                    let rendered_title = compose_tray_title(
                        settings.show_tray_title,
                        settings.show_tray_tokens,
                        refreshing_map.get(tray_provider).copied().unwrap_or(false),
                        quota_title.as_deref(),
                        today_tokens,
                        is_zh,
                    );
                    let _ = tray.set_title(Some(&rendered_title));
                    false
                }
            };
            if applied {
                let mut guard = state.inner.0.lock().unwrap();
                guard.last_tray_render_plan = Some(plan);
            }
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = (&settings, &snapshots, &refreshing_map, today_tokens, is_zh);
}

fn wake_tray_token_watcher(state: &AppStateHandle) {
    let wake = {
        let mut guard = state.inner.0.lock().unwrap();
        if guard.settings.show_tray_tokens {
            guard.tray_token_epoch = guard.tray_token_epoch.wrapping_add(1);
            true
        } else {
            false
        }
    };
    if wake {
        state.inner.1.notify_all();
    }
}

fn sync_today_totals_from_scan(
    app: &AppHandle,
    state: &AppStateHandle,
    today_ymd: String,
    totals: TokenTotals,
) {
    let (should_refresh_tray, changed) = {
        let mut guard = state.inner.0.lock().unwrap();
        let next = Some((today_ymd, totals));
        let changed = guard.today_totals != next;
        guard.today_totals = next;
        guard.last_today_totals_scan_at = Some(Instant::now());
        (changed && guard.settings.show_tray_tokens, changed)
    };
    if should_refresh_tray {
        update_tray_appearance(app, state);
    }
    if changed {
        refresh_visible_hover_preview_if_needed(app, state);
    }
}

fn maybe_refresh_today_totals_for_hover(app: &AppHandle, state: &AppStateHandle) {
    let today_ymd = local_today_ymd();
    let should_scan = {
        let mut guard = state.inner.0.lock().unwrap();
        let has_today = guard
            .today_totals
            .as_ref()
            .is_some_and(|(d, _)| d == &today_ymd);
        let recently_scanned = guard
            .last_today_totals_scan_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(30));
        if !has_today || !recently_scanned {
            // Stamp before spawning so burst hover updates don't launch duplicate scans.
            guard.last_today_totals_scan_at = Some(Instant::now());
            true
        } else {
            false
        }
    };
    if !should_scan {
        return;
    }

    let app_clone = app.clone();
    let state_clone = state.clone();
    let index_mgr = app.state::<TokenIndexManager>().inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (scanned_date, totals, _) = index_mgr.scan_today_totals(false);
        sync_today_totals_from_scan(&app_clone, &state_clone, scanned_date, totals);
    });
}

/// Lightweight condvar-driven background watcher for today's total local token count.
/// - Parks with 0 wakeups when `show_tray_tokens == false`.
/// - When enabled, reuses the shared incremental `TokenIndexManager` (`mtime >= local_midnight - 1h`)
///   so ticks with 0 changed files do zero file opens / zero disk writes, gently backing off from
///   60s -> 75s -> 90s while idle and waking immediately on toggle-on, manual refresh, or midnight rollover.
fn start_tray_token_watcher(
    app: AppHandle,
    state: AppStateHandle,
    token_index: TokenIndexManager,
) {
    thread::spawn(move || {
        let (lock, cvar) = &*state.inner;
        let mut guard = lock.lock().unwrap();
        let mut last_scan: Option<Instant> = None;
        let mut last_epoch: u64 = u64::MAX;
        let mut idle_ticks: u8 = 0;

        loop {
            if !guard.settings.show_tray_tokens {
                last_scan = None;
                idle_ticks = 0;
                guard = cvar.wait(guard).unwrap();
                continue;
            }

            let epoch = guard.tray_token_epoch;
            let today_ymd = local_today_ymd();
            let cache_matches_today = guard
                .today_totals
                .as_ref()
                .is_some_and(|(d, _)| d == &today_ymd);

            let cadence_secs = match idle_ticks {
                0 => TRAY_TOKEN_REFRESH_SECS,
                1 | 2 => TRAY_TOKEN_IDLE_MID_SECS,
                _ => TRAY_TOKEN_IDLE_MAX_SECS,
            };

            let explicit_wake = last_epoch != epoch;
            let due = last_scan.is_none()
                || explicit_wake
                || !cache_matches_today
                || last_scan
                    .map(|t| t.elapsed() >= Duration::from_secs(cadence_secs))
                    .unwrap_or(true);

            if due {
                drop(guard);
                let (scanned_date, totals, any_parsed) =
                    token_index.scan_today_totals(explicit_wake);
                guard = lock.lock().unwrap();
                let next = Some((scanned_date, totals));
                let changed = guard.today_totals != next;
                guard.today_totals = next;
                guard.last_today_totals_scan_at = Some(Instant::now());
                if explicit_wake || any_parsed || changed || !cache_matches_today {
                    idle_ticks = 0;
                } else {
                    idle_ticks = idle_ticks.saturating_add(1).min(4);
                }
                let still_enabled = guard.settings.show_tray_tokens;
                last_scan = Some(Instant::now());
                last_epoch = epoch;
                if changed {
                    drop(guard);
                    if still_enabled {
                        update_tray_appearance(&app, &state);
                    }
                    refresh_visible_hover_preview_if_needed(&app, &state);
                    guard = lock.lock().unwrap();
                }
                continue;
            }

            let remaining = last_scan
                .and_then(|t| Duration::from_secs(cadence_secs).checked_sub(t.elapsed()))
                .unwrap_or(Duration::from_secs(1));
            // Cap wait at 30s so local midnight rollover and wake-from-sleep are caught promptly.
            let slice = remaining.min(Duration::from_secs(30));
            let (next_guard, _) = cvar.wait_timeout(guard, slice).unwrap();
            guard = next_guard;
        }
    });
}

fn emit_state(app: &AppHandle, state: &AppStateHandle) -> AppStateSnapshot {
    let payload = state.view();
    let _ = app.emit("quota-state-updated", &payload);
    update_tray_appearance(app, state);
    refresh_visible_hover_preview_if_needed(app, state);
    payload
}

fn build_hover_preview_payload(state: &AppStateHandle, seq: u64) -> TrayHoverPreviewPayload {
    let today_ymd = local_today_ymd();
    // Clone lightweight state and drop the mutex BEFORE running `detect_provider_binary` disk probes.
    let (
        settings,
        lang,
        theme,
        resolved_theme,
        active_id,
        snapshot,
        refreshing,
        last_error,
        other_raw,
        today_totals_owned,
    ) = {
        let guard = state.inner.0.lock().unwrap();
        let lang = resolve_language(&guard.settings.language, detect_system_language());
        let theme = guard.settings.theme.clone();
        let resolved_theme = guard.effective_theme();
        let active_id = resolve_tray_provider(&guard.settings);
        let active_entry = guard.providers.get(active_id);

        let snapshot = active_entry.and_then(|p| p.snapshot.clone());
        let refreshing = active_entry.map(|p| p.refreshing).unwrap_or(false);
        let last_error = active_entry.and_then(|p| p.last_error.clone());

        let mut other_raw = Vec::new();
        for &pid in ALL_PROVIDERS {
            if pid == active_id || is_provider_hidden(&guard.settings, pid) {
                continue;
            }
            let Some(entry) = guard.providers.get(pid) else {
                continue;
            };
            let Some(ref snap) = entry.snapshot else {
                continue;
            };
            other_raw.push((
                pid,
                snap.clone(),
                entry.refreshing,
                entry.last_error.is_some(),
            ));
        }

        let today_totals_owned = guard
            .today_totals
            .as_ref()
            .filter(|(d, _)| d == &today_ymd)
            .map(|(_, t)| t.clone());

        (
            guard.settings.clone(),
            lang,
            theme,
            resolved_theme,
            active_id,
            snapshot,
            refreshing,
            last_error,
            other_raw,
            today_totals_owned,
        )
    };

    let is_zh = lang == "zh";
    let active_available = is_provider_refreshable(active_id, &settings);
    let active_stale =
        snapshot.is_some() && !refreshing && (last_error.is_some() || !active_available);

    let primary_group = snapshot
        .as_ref()
        .and_then(|s| select_primary_group(active_id, &s.groups));
    let weekly = primary_group.and_then(|g| g.weekly.as_ref()).map(|w| HoverWindowMetric {
        kind: "weekly".to_string(),
        remaining_percent: w.remaining_percent,
        resets_in: w.resets_in.clone(),
    });
    let five_hour = primary_group
        .and_then(|g| g.five_hour.as_ref())
        .map(|w| HoverWindowMetric {
            kind: "five_hour".to_string(),
            remaining_percent: w.remaining_percent,
            resets_in: w.resets_in.clone(),
        });
    let primary_remaining_percent = weekly
        .as_ref()
        .or(five_hour.as_ref())
        .map(|m| m.remaining_percent);

    let mode_kind = if primary_remaining_percent.is_some() {
        "quota"
    } else if let Some(ref snap) = snapshot {
        if let Some(empty_mode) = classify_empty_groups_mode(snap) {
            empty_mode
        } else if refreshing {
            "refreshing"
        } else if last_error.is_some() {
            "error"
        } else {
            "unchecked"
        }
    } else if refreshing {
        "refreshing"
    } else if last_error.is_some() {
        "error"
    } else {
        "unchecked"
    };

    let mut other_providers = Vec::new();
    for (pid, snap, other_refreshing, other_has_error) in other_raw {
        let rem = select_primary_group(pid, &snap.groups)
            .and_then(|g| g.weekly.as_ref().or(g.five_hour.as_ref()))
            .or_else(|| {
                snap.groups
                    .iter()
                    .find_map(|g| g.weekly.as_ref().or(g.five_hour.as_ref()))
            })
            .map(|w| w.remaining_percent);
        let status_tag = if rem.is_none() {
            classify_empty_groups_mode(&snap).map(|m| match m {
                "local_only" => {
                    if is_zh {
                        "本地".to_string()
                    } else {
                        "Local".to_string()
                    }
                }
                "team" => "Team".to_string(),
                _ => "API".to_string(),
            })
        } else {
            None
        };
        if rem.is_some() || status_tag.is_some() {
            let other_available = is_provider_refreshable(pid, &settings);
            let other_stale = !other_refreshing && (other_has_error || !other_available);
            other_providers.push(HoverOtherProvider {
                provider: pid.to_string(),
                name: provider_display_name(pid).to_string(),
                remaining_percent: rem,
                status_tag,
                stale: other_stale,
            });
            if other_providers.len() >= 3 {
                break;
            }
        }
    }

    let today_tokens = today_totals_owned.as_ref().map(|t| t.total_tokens);
    let today_tokens_formatted = today_tokens.map(|n| format_compact_tokens(n, is_zh));
    let today_turns = today_totals_owned.as_ref().map(|t| t.turns);
    let today_cache_hit_percent = today_totals_owned
        .as_ref()
        .and_then(|t| compute_cache_hit_percent(t.input_tokens, t.cached_input_tokens));
    let today_cache_hit_formatted = today_cache_hit_percent.map(format_cache_hit_percent);

    TrayHoverPreviewPayload {
        seq,
        language: lang.to_string(),
        theme,
        resolved_theme,
        provider: active_id.to_string(),
        provider_name: provider_display_name(active_id).to_string(),
        plan: snapshot.as_ref().and_then(|s| s.plan.clone()),
        group_name: primary_group.map(|g| compact_group_tag(active_id, &g.name)),
        primary_remaining_percent,
        weekly,
        five_hour,
        mode_kind: mode_kind.to_string(),
        refreshing,
        stale: active_stale,
        error_hint: last_error,
        fetched_at: snapshot.as_ref().map(|s| s.fetched_at.clone()),
        today_tokens,
        today_tokens_formatted,
        today_turns,
        today_cache_hit_percent,
        today_cache_hit_formatted,
        other_providers,
    }
}

fn position_hover_preview_window(
    app: &AppHandle,
    window: &WebviewWindow,
    tray_rect: Option<tauri::Rect>,
    other_count: usize,
) {
    let target_h = compute_hover_card_height(other_count);
    let _ = window.set_size(tauri::LogicalSize::new(HOVER_CARD_WIDTH, target_h));

    position_window_by_tray(app, window, tray_rect);
}

fn position_window_by_tray(
    app: &AppHandle,
    window: &WebviewWindow,
    tray_rect: Option<tauri::Rect>,
) {
    let rect = tray_rect.or_else(|| {
        // On macOS tray.rect() may describe the primary display even when
        // the user is on another screen. Prefer the event rect when available.
        #[cfg(target_os = "macos")]
        {
            if let (Some(cursor_mon), Some(primary_mon)) = (
                find_monitor_for_cursor(window),
                window.primary_monitor().ok().flatten(),
            ) {
                if cursor_mon.position() != primary_mon.position()
                    || cursor_mon.size() != primary_mon.size()
                {
                    return None;
                }
            }
        }
        app.tray_by_id(TRAY_ID)
            .and_then(|tray| tray.rect().ok().flatten())
    });

    if rect
        .as_ref()
        .and_then(|r| position_popover_near_tray(window, r))
        .is_none()
    {
        let _ = position_popover_fallback(window);
    }
}

fn hide_tray_hover_preview_window(app: &AppHandle, state: &AppStateHandle) {
    let app_clone = app.clone();
    let state_clone = state.clone();
    run_toast_op_on_main_thread(app, move || {
        let still_hidden = !state_clone.inner.0.lock().unwrap().tray_hover.visible;
        if !still_hidden {
            return;
        }
        if let Some(win) = app_clone.get_webview_window(HOVER_PREVIEW_WINDOW_LABEL) {
            let _ = win.hide();
        }
    });
}

fn dismiss_tray_hover_preview(
    app: &AppHandle,
    state: &AppStateHandle,
    record_click_cooldown: bool,
) {
    let action = {
        let mut guard = state.inner.0.lock().unwrap();
        guard.pending_hover_preview = None;
        guard.tray_hover.dismiss(Instant::now(), record_click_cooldown)
    };
    if action == HoverAction::HideNow {
        hide_tray_hover_preview_window(app, state);
    }
}

fn dispatch_hover_preview_show(app: &AppHandle, state: &AppStateHandle, seq: u64) {
    let payload = build_hover_preview_payload(state, seq);
    let other_count = payload.other_providers.len();
    let hover_bg = main_window_bg_color(&payload.resolved_theme);
    let tray_rect = {
        let mut guard = state.inner.0.lock().unwrap();
        if guard.tray_hover.active_seq != Some(seq) || !guard.tray_hover.visible {
            return;
        }
        guard.pending_hover_preview = Some(payload.clone());
        guard.tray_hover.tray_rect
    };
    maybe_refresh_today_totals_for_hover(app, state);

    let app_clone = app.clone();
    let state_clone = state.clone();
    run_toast_op_on_main_thread(app, move || {
        let main_visible = app_clone
            .get_webview_window("main")
            .map(|w| is_main_window_effectively_visible_here(&w))
            .unwrap_or(false);
        let allowed = state_clone
            .inner
            .0
            .lock()
            .unwrap()
            .tray_hover
            .should_reveal_window(Some(seq), main_visible);
        if !allowed {
            if main_visible {
                dismiss_tray_hover_preview(&app_clone, &state_clone, false);
            }
            return;
        }

        if let Some(existing) = app_clone.get_webview_window(HOVER_PREVIEW_WINDOW_LABEL) {
            macos_window::configure_toast_window(&existing);
            #[cfg(target_os = "macos")]
            macos_window::apply_toast_window_theme_chrome(
                &existing,
                (hover_bg.0, hover_bg.1, hover_bg.2),
            );
            #[cfg(not(target_os = "macos"))]
            let _ = existing.set_background_color(Some(hover_bg));
            position_hover_preview_window(&app_clone, &existing, tray_rect, other_count);
            let _ = app_clone.emit_to(
                HOVER_PREVIEW_WINDOW_LABEL,
                "tray-hover-preview-update",
                &payload,
            );
            return;
        }

        let init_height = compute_hover_card_height(other_count);
        let builder = WebviewWindowBuilder::new(
            &app_clone,
            HOVER_PREVIEW_WINDOW_LABEL,
            WebviewUrl::App("hover.html".into()),
        )
        .title("VibeBar Preview")
        .inner_size(HOVER_CARD_WIDTH, init_height)
        .resizable(false)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .focused(false)
        .focusable(false)
        .visible(false)
        .shadow(true)
        .background_color(hover_bg);

        if let Ok(win) = builder.build() {
            macos_window::configure_toast_window(&win);
            #[cfg(target_os = "macos")]
            macos_window::apply_toast_window_theme_chrome(
                &win,
                (hover_bg.0, hover_bg.1, hover_bg.2),
            );
            position_hover_preview_window(&app_clone, &win, tray_rect, other_count);
            let win_clone = win.clone();
            let state_for_close = state_clone.clone();
            win.on_window_event(move |event| {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    {
                        let mut guard = state_for_close.inner.0.lock().unwrap();
                        guard.pending_hover_preview = None;
                        guard.tray_hover.dismiss(Instant::now(), false);
                    }
                    let _ = win_clone.hide();
                }
            });
        }
    });
}

fn refresh_visible_hover_preview_if_needed(app: &AppHandle, state: &AppStateHandle) {
    let next_seq = {
        let mut guard = state.inner.0.lock().unwrap();
        guard.tray_hover.bump_live_update_seq()
    };
    if let Some(seq) = next_seq {
        dispatch_hover_preview_show(app, state, seq);
    }
}

fn schedule_hover_action(app: &AppHandle, state: &AppStateHandle, action: HoverAction) {
    match action {
        HoverAction::None => {}
        HoverAction::HideNow => {
            hide_tray_hover_preview_window(app, state);
        }
        HoverAction::ScheduleShow { epoch } => {
            let app_clone = app.clone();
            let state_clone = state.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(TRAY_HOVER_SHOW_DELAY_MS));
                let app_main = app_clone.clone();
                let state_main = state_clone.clone();
                run_toast_op_on_main_thread(&app_clone, move || {
                    let main_visible = app_main
                        .get_webview_window("main")
                        .map(|w| is_main_window_effectively_visible_here(&w))
                        .unwrap_or(false);
                    let seq = {
                        let mut guard = state_main.inner.0.lock().unwrap();
                        guard
                            .tray_hover
                            .begin_show_for_dwell(epoch, Instant::now(), main_visible)
                    };
                    if let Some(seq) = seq {
                        dispatch_hover_preview_show(&app_main, &state_main, seq);
                    }
                });
            });
        }
        HoverAction::ScheduleHide { epoch } => {
            let app_clone = app.clone();
            let state_clone = state.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(TRAY_HOVER_HIDE_GRACE_MS));
                let should_hide = {
                    let mut guard = state_clone.inner.0.lock().unwrap();
                    let hide = guard.tray_hover.should_hide_on_grace(epoch);
                    if hide {
                        guard.pending_hover_preview = None;
                    }
                    hide
                };
                if should_hide {
                    hide_tray_hover_preview_window(&app_clone, &state_clone);
                }
            });
        }
    }
}

#[cfg(target_os = "macos")]
fn start_macos_hover_watchdog(app: AppHandle, state: AppStateHandle, seq: u64) {
    thread::spawn(move || {
        let mut outside_ticks: u8 = 0;
        loop {
            thread::sleep(Duration::from_millis(hover_preview::TRAY_HOVER_WATCHDOG_MS));
            let (still_active, tray_rect) = {
                let guard = state.inner.0.lock().unwrap();
                (
                    guard.tray_hover.visible && guard.tray_hover.active_seq == Some(seq),
                    guard.tray_hover.tray_rect,
                )
            };
            if !still_active {
                break;
            }
            let Some(win) = app.get_webview_window(HOVER_PREVIEW_WINDOW_LABEL) else {
                break;
            };
            if !win.is_visible().unwrap_or(false) {
                continue;
            }
            let Some(cursor) = macos_window::mouse_location_logical(&win) else {
                continue;
            };
            let win_scale = win.scale_factor().unwrap_or(1.0);
            let (Ok(pos), Ok(size)) = (win.outer_position(), win.outer_size()) else {
                continue;
            };
            let lpos = pos.to_logical::<f64>(win_scale);
            let lsize = size.to_logical::<f64>(win_scale);
            let card_rect = macos_window::LogicalRect {
                x: lpos.x,
                y: lpos.y,
                width: lsize.width,
                height: lsize.height,
            };
            let tray_logical = tray_rect.map(|r| {
                let scale = find_monitor_for_tray(&win, &r)
                    .map(|m| m.scale_factor())
                    .unwrap_or(win_scale);
                let tp = r.position.to_logical::<f64>(scale);
                let ts = r.size.to_logical::<f64>(scale);
                macos_window::LogicalRect {
                    x: tp.x,
                    y: tp.y,
                    width: ts.width,
                    height: ts.height,
                }
            });

            if hover_preview::is_cursor_in_hover_zone(cursor, tray_logical, card_rect) {
                outside_ticks = 0;
            } else {
                outside_ticks = outside_ticks.saturating_add(1);
                if outside_ticks >= 2 {
                    dismiss_tray_hover_preview(&app, &state, false);
                    break;
                }
            }
        }
    });
}

fn position_alert_toast(window: &WebviewWindow) {
    #[cfg(target_os = "macos")]
    let monitor = find_monitor_for_cursor(window)
        .or_else(|| window.primary_monitor().ok().flatten())
        .or_else(|| window.current_monitor().ok().flatten());
    #[cfg(not(target_os = "macos"))]
    let monitor = window
        .primary_monitor()
        .ok()
        .flatten()
        .or_else(|| window.current_monitor().ok().flatten());
    let Some(m) = monitor else {
        return;
    };

    #[cfg(target_os = "macos")]
    {
        let scale = m.scale_factor();
        let area_pos = m.work_area().position.to_logical::<f64>(scale);
        let area_size = m.work_area().size.to_logical::<f64>(scale);
        let margin = 16.0;
        let min_x = area_pos.x + margin;
        let max_x = area_pos.x + area_size.width - TOAST_WIDTH - margin;
        let x = if max_x >= min_x { max_x } else { min_x };
        let y = area_pos.y + 12.0;
        let _ = window.set_position(tauri::LogicalPosition::new(x, y));
    }

    #[cfg(not(target_os = "macos"))]
    {
        let scale = m.scale_factor();
        let area = m.work_area();
        let win_w = (TOAST_WIDTH * scale).round() as i32;
        let win_h = (TOAST_HEIGHT * scale).round() as i32;
        let margin = (16.0 * scale).round() as i32;

        let min_x = area.position.x + margin;
        let max_x = area.position.x + area.size.width as i32 - win_w - margin;
        let x = if max_x >= min_x { max_x } else { min_x };
        let y = (area.position.y + area.size.height as i32 - win_h - margin)
            .max(area.position.y + margin);

        let _ = window.set_position(PhysicalPosition::new(x, y));
    }
}

#[derive(Debug, Clone, Serialize)]
struct ToastHidePayload {
    seq: Option<u64>,
}

fn is_main_window_effectively_visible_here(window: &WebviewWindow) -> bool {
    let is_visible = window.is_visible().unwrap_or(false);
    let is_minimized = window.is_minimized().unwrap_or(false);
    if !macos_window::is_effectively_visible_on_active_space(
        is_visible,
        is_minimized,
        macos_window::is_on_active_space(window),
    ) {
        return false;
    }
    window
        .outer_position()
        .ok()
        .map(|pos| is_window_visible_on_any_monitor(window, pos))
        .unwrap_or(true)
}

/// Serialize all toast window AppKit/Tauri operations on the main UI thread without ever
/// holding a mutex across main-thread dispatches (prevents MainThread <-> Mutex ABBA deadlocks
/// and ensures main-thread state re-checks + synchronous `orderFrontRegardless` cannot race).
fn run_toast_op_on_main_thread<F>(app: &AppHandle, f: F)
where
    F: FnOnce() + Send + 'static,
{
    if macos_window::is_main_thread() {
        f();
    } else {
        let _ = app.run_on_main_thread(f);
    }
}

fn hide_toast_window_if_cleared(app: &AppHandle, state: &AppStateHandle) {
    let app_clone = app.clone();
    let state_clone = state.clone();
    run_toast_op_on_main_thread(app, move || {
        // Re-check on the main thread: do not hide if a newer alert arrived in the meantime.
        let still_cleared = state_clone
            .inner
            .0
            .lock()
            .unwrap()
            .pending_toast_alert
            .is_none();
        if !still_cleared {
            return;
        }
        if let Some(toast_win) = app_clone.get_webview_window(TOAST_WINDOW_LABEL) {
            let _ = toast_win.hide();
        }
    });
}

fn show_desktop_toast_window(
    app: &AppHandle,
    state: &AppStateHandle,
    mut payload: QuotaAlertPayload,
) {
    let target_seq = {
        let mut guard = state.inner.0.lock().unwrap();
        // If another provider's alert is currently pending/visible and un-dismissed, merge
        // items so neither alert is permanently lost (AlertTracker has already recorded both).
        if let Some(existing) = guard.pending_toast_alert.take() {
            if !payload.is_test && !existing.is_test {
                payload.items = alerts::merge_alert_items(existing.items, payload.items);
            }
        }
        guard.toast_seq = guard.toast_seq.wrapping_add(1).max(1);
        payload.seq = guard.toast_seq;
        guard.pending_toast_alert = Some(payload.clone());
        payload.seq
    };

    let app_clone = app.clone();
    let state_clone = state.clone();
    run_toast_op_on_main_thread(app, move || {
        let (still_current, resolved_theme) = {
            let mut guard = state_clone.inner.0.lock().unwrap();
            let current = guard
                .pending_toast_alert
                .as_ref()
                .is_some_and(|p| p.seq == target_seq);
            let resolved = guard.effective_theme();
            if current {
                let live_theme = guard.settings.theme.clone();
                if let Some(ref mut pending) = guard.pending_toast_alert {
                    pending.theme = live_theme.clone();
                    pending.resolved_theme = resolved.clone();
                }
                payload.theme = live_theme;
                payload.resolved_theme = resolved.clone();
            }
            (current, resolved)
        };
        if !still_current {
            return;
        }

        // If the main popover became visible on the active Space/monitor before this ran,
        // route the alert in-app instead of flashing a desktop toast.
        let main_visible = app_clone
            .get_webview_window("main")
            .map(|w| is_main_window_effectively_visible_here(&w))
            .unwrap_or(false);
        if main_visible {
            let mut guard = state_clone.inner.0.lock().unwrap();
            if guard
                .pending_toast_alert
                .as_ref()
                .is_some_and(|p| p.seq == target_seq)
            {
                guard.pending_toast_alert = None;
            }
            drop(guard);
            let _ = app_clone.emit_to("main", "quota-alert", &payload);
            return;
        }

        if let Some(existing) = app_clone.get_webview_window(TOAST_WINDOW_LABEL) {
            let toast_bg = toast_window_bg_color(&resolved_theme);
            #[cfg(not(target_os = "macos"))]
            let _ = existing.set_background_color(Some(toast_bg));
            macos_window::configure_toast_window(&existing);
            #[cfg(target_os = "macos")]
            macos_window::apply_toast_window_theme_chrome(
                &existing,
                (toast_bg.0, toast_bg.1, toast_bg.2),
            );
            position_alert_toast(&existing);
            // Wait for `toast.js` to render & invoke `show_alert_toast_window(seq)` to avoid stale-frame flash.
            let _ = app_clone.emit_to(TOAST_WINDOW_LABEL, "quota-alert-toast", &payload);
            return;
        }

        // Lazily create a frameless, non-focusable floating toast window (revealed after first paint).
        // Intentionally omit `.theme(...)` so the window inherits the app-level theme on Windows (`tao`).
        let builder = WebviewWindowBuilder::new(
            &app_clone,
            TOAST_WINDOW_LABEL,
            WebviewUrl::App("toast.html".into()),
        )
        .title("VibeBar Alert")
        .inner_size(TOAST_WIDTH, TOAST_HEIGHT)
        .resizable(false)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .focused(false)
        .focusable(false)
        .visible(false)
        .shadow(true)
        .background_color(toast_window_bg_color(&resolved_theme));

        if let Ok(win) = builder.build() {
            macos_window::configure_toast_window(&win);
            #[cfg(target_os = "macos")]
            {
                let toast_bg = toast_window_bg_color(&resolved_theme);
                macos_window::apply_toast_window_theme_chrome(
                    &win,
                    (toast_bg.0, toast_bg.1, toast_bg.2),
                );
            }
            position_alert_toast(&win);
            let win_clone = win.clone();
            let app_for_close = app_clone.clone();
            let state_for_close = state_clone.clone();
            win.on_window_event(move |event| {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let seq = {
                        let mut guard = state_for_close.inner.0.lock().unwrap();
                        guard.pending_toast_alert.take().map(|p| p.seq)
                    };
                    let _ = app_for_close.emit_to(
                        TOAST_WINDOW_LABEL,
                        "quota-alert-toast-hide",
                        ToastHidePayload { seq },
                    );
                    let _ = win_clone.hide();
                }
            });
        }
    });
}

fn dispatch_quota_alert(app: &AppHandle, state: &AppStateHandle, payload: QuotaAlertPayload) {
    if payload.items.is_empty() {
        return;
    }
    let main_visible = app
        .get_webview_window("main")
        .map(|w| is_main_window_effectively_visible_here(&w))
        .unwrap_or(false);

    if main_visible {
        let _ = app.emit_to("main", "quota-alert", &payload);
    } else {
        show_desktop_toast_window(app, state, payload);
    }
}

/// RAII guard ensuring `entry.refreshing` is always cleared even if the worker
/// thread unwinds unexpectedly before normal completion.
struct RefreshingResetGuard {
    app: AppHandle,
    state: AppStateHandle,
    provider_id: &'static str,
    sweep_id: Option<u64>,
    disarmed: bool,
}

impl RefreshingResetGuard {
    fn new(
        app: AppHandle,
        state: AppStateHandle,
        provider_id: &'static str,
        sweep_id: Option<u64>,
    ) -> Self {
        Self {
            app,
            state,
            provider_id,
            sweep_id,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for RefreshingResetGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        {
            let mut guard = match self.state.inner.0.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            let entry = guard
                .providers
                .entry(self.provider_id.to_string())
                .or_default();
            entry.refreshing = false;
            entry.cooldown_until = None;
            if entry.last_error.is_none() {
                entry.last_error = Some(format!(
                    "Unexpected internal error while refreshing {} quota.",
                    provider_display_name(self.provider_id)
                ));
            }
            if is_networked_provider(self.provider_id)
                && self.sweep_id.is_some()
                && guard.auto_sweep.active
                && Some(guard.auto_sweep.sweep_id) == self.sweep_id
            {
                guard.auto_sweep.any_failed = true;
            }
            if !guard.auto_sweep.launching && !guard.providers.values().any(|p| p.refreshing) {
                let SharedState {
                    auto_sweep,
                    idle_streak,
                    failure_streak,
                    ..
                } = &mut *guard;
                if finalize_auto_sweep(auto_sweep, idle_streak, failure_streak) {
                    guard.fast_recovery_pending = true;
                }
                guard.next_refresh_utc = None;
                guard.schedule_epoch = guard.schedule_epoch.wrapping_add(1);
            }
        }
        self.state.inner.1.notify_all();
        emit_state(&self.app, &self.state);
    }
}

fn fetch_provider_quota_once(
    provider_id: &str,
    custom_path: Option<&str>,
    timeout: Duration,
) -> Result<QuotaSnapshot, String> {
    match provider_id {
        PROVIDER_CODEX => codex_quota::fetch_live_quota(custom_path, timeout),
        PROVIDER_CLAUDE => claude_quota::fetch_live_quota(custom_path, timeout),
        PROVIDER_GROK => grok_quota::fetch_grok_quota(custom_path, timeout),
        PROVIDER_KIMI => kimi_quota::fetch_kimi_quota(custom_path, timeout),
        PROVIDER_MINIMAX => minimax_quota::fetch_minimax_quota(custom_path, timeout),
        PROVIDER_CODEBUDDY => codebuddy_quota::fetch_codebuddy_quota(custom_path, timeout),
        PROVIDER_QODER => qoder_quota::fetch_qoder_quota(custom_path, timeout),
        PROVIDER_TRAE => trae_quota::fetch_trae_quota(custom_path, timeout),
        PROVIDER_COMMANDCODE => commandcode_quota::fetch_commandcode_quota(custom_path, timeout),
        PROVIDER_WORKBUDDY => extra_usage::fetch_local_quota(PROVIDER_WORKBUDDY, timeout),
        PROVIDER_DOUBAOWORK => extra_usage::fetch_local_quota(PROVIDER_DOUBAOWORK, timeout),
        PROVIDER_DSH => extra_usage::fetch_local_quota(PROVIDER_DSH, timeout),
        PROVIDER_CUSTOM => extra_usage::fetch_local_quota(PROVIDER_CUSTOM, timeout),
        _ => pty_quota::fetch_live_quota(custom_path, timeout),
    }
}

fn provider_custom_path<'a>(settings: &'a AppSettings, provider_id: &str) -> Option<&'a str> {
    let raw = match provider_id {
        PROVIDER_CODEX => settings.custom_codex_path.as_deref(),
        PROVIDER_CLAUDE => settings.custom_claude_path.as_deref(),
        PROVIDER_GROK => settings.custom_grok_path.as_deref(),
        PROVIDER_KIMI => settings.custom_kimi_path.as_deref(),
        PROVIDER_MINIMAX => settings.custom_minimax_path.as_deref(),
        PROVIDER_CODEBUDDY => settings.custom_codebuddy_path.as_deref(),
        PROVIDER_QODER => settings.custom_qoder_path.as_deref(),
        PROVIDER_TRAE => settings.custom_trae_path.as_deref(),
        PROVIDER_COMMANDCODE => settings.custom_commandcode_path.as_deref(),
        PROVIDER_WORKBUDDY | PROVIDER_DOUBAOWORK | PROVIDER_DSH | PROVIDER_CUSTOM => None,
        _ => settings.custom_agy_path.as_deref(),
    };
    raw.map(str::trim).filter(|s| !s.is_empty())
}

/// Choose which visible providers participate in "Refresh All" (`force == true`) or
/// automatic background sweeps (`force == false`):
/// - Any visible provider whose CLI binary is currently detected.
/// - For undetected visible providers that already hold a cached quota snapshot or an explicit
///   custom CLI path:
///   - Always included on manual "Refresh All" (`force == true`) so users see immediate errors
///     rather than stale data silently masquerading as fresh.
///   - Included at most once on background `AutoSweep` (`force == false`) when `last_error` is
///     still empty, so uninstalled CLIs don't endlessly re-trigger dismissed error banners or
///     inflate global failure backoff every sweep (and automatically resume if the CLI reappears).
fn select_refresh_all_targets<F>(
    settings: &AppSettings,
    has_cached_snapshot: &BTreeMap<String, bool>,
    has_last_error: &BTreeMap<String, bool>,
    force: bool,
    mut is_detected: F,
) -> Vec<&'static str>
where
    F: FnMut(&str) -> bool,
{
    ALL_PROVIDERS
        .iter()
        .copied()
        .filter(|&provider| {
            if is_provider_hidden(settings, provider) {
                return false;
            }
            if is_detected(provider) {
                return true;
            }
            let has_cache_or_custom = has_cached_snapshot.get(provider).copied().unwrap_or(false)
                || provider_custom_path(settings, provider).is_some();
            if !has_cache_or_custom {
                return false;
            }
            force || !has_last_error.get(provider).copied().unwrap_or(false)
        })
        .collect()
}

/// Core per-provider single-flight refresh runner with anti-spam cooldown protection.
/// Refreshing one provider never blocks or collides with another provider.
fn trigger_refresh_provider(
    app: AppHandle,
    state: AppStateHandle,
    provider: &str,
    origin: RefreshOrigin,
) {
    let provider_id = storage::normalize_provider(provider);
    let is_manual = origin == RefreshOrigin::Manual;
    let is_self_heal = origin == RefreshOrigin::SelfHeal;
    let (custom_path, sweep_id) = {
        let mut guard = state.inner.0.lock().unwrap();
        let custom_path = provider_custom_path(&guard.settings, provider_id).map(str::to_string);
        let sweep_id = if origin == RefreshOrigin::AutoSweep && guard.auto_sweep.active {
            Some(guard.auto_sweep.sweep_id)
        } else {
            None
        };
        let entry = guard
            .providers
            .entry(provider_id.to_string())
            .or_default();

        if entry.refreshing {
            return;
        }
        let min_gap = Duration::from_secs(if is_manual {
            MANUAL_DEBOUNCE_SECS
        } else {
            AUTO_COOLDOWN_SECS
        });
        // Allow immediate manual retry (and >=15s quiet self-heal) when the provider currently
        // shows an error, even if a stale cached snapshot succeeded recently.
        let skip_cooldown_for_error = entry.last_error.is_some()
            && (is_manual
                || entry
                    .last_attempt_utc
                    .map(|t| (Utc::now() - t).num_seconds() >= 15)
                    .unwrap_or(true));
        if !skip_cooldown_for_error {
            if let Some(last) = entry.last_live_fetch {
                let elapsed = last.elapsed();
                if elapsed < min_gap && entry.snapshot.is_some() {
                    if is_manual {
                        entry.cooldown_until = Some(last + min_gap);
                    }
                    drop(guard);
                    emit_state(&app, &state);
                    return;
                }
            }
        }
        entry.refreshing = true;
        entry.last_error = None;
        entry.cooldown_until = None;
        entry.last_attempt_utc = Some(Utc::now());
        match origin {
            RefreshOrigin::Manual => {
                // Manual check signals active user engagement: reset idle gradient back to base
                // and replan if we were stepped up in backoff.
                let was_backed_off = guard.refresh_gradient_level > 0
                    || guard.idle_streak > 0
                    || guard.failure_streak > 0;
                guard.idle_streak = 0;
                guard.refresh_gradient_level = 0;
                guard.fast_recovery_pending = false;
                if was_backed_off || guard.last_auto_sweep_utc.is_none() {
                    guard.next_refresh_utc = None;
                }
            }
            RefreshOrigin::AutoSweep => {
                guard.next_refresh_utc = None;
            }
            RefreshOrigin::SelfHeal => {
                // Quiet single-provider self-heal must NOT wipe a pending 45–90s fast-recovery
                // deadline needed by other errored providers.
            }
        }
        (custom_path, sweep_id)
    };

    emit_state(&app, &state);

    thread::spawn(move || {
        let mut reset_guard =
            RefreshingResetGuard::new(app.clone(), state.clone(), provider_id, sweep_id);
        let timeout = Duration::from_secs(QUERY_TIMEOUT_SECS);
        let res = if is_networked_provider(provider_id) {
            let initial_plan = cli_proxy::resolve_cli_proxy_plan();
            let first = cli_proxy::with_proxy_plan_override(initial_plan.clone(), || {
                fetch_provider_quota_once(provider_id, custom_path.as_deref(), timeout)
            });
            match first {
                Ok(snap) => Ok(snap),
                Err(first_err) if cli_proxy::looks_like_transient_network_error(&first_err) => {
                    if let Some(fallback_plan) =
                        cli_proxy::fallback_proxy_plan_after_error(&initial_plan)
                    {
                        let retry_timeout = timeout.min(Duration::from_secs(18));
                        match cli_proxy::with_proxy_plan_override(fallback_plan, || {
                            fetch_provider_quota_once(
                                provider_id,
                                custom_path.as_deref(),
                                retry_timeout,
                            )
                        }) {
                            Ok(snap) => Ok(snap),
                            Err(_) => Err(first_err),
                        }
                    } else {
                        Err(first_err)
                    }
                }
                Err(err) => Err(err),
            }
        } else {
            fetch_provider_quota_once(provider_id, custom_path.as_deref(), timeout)
        };

        let mut snapshot_to_persist: Option<QuotaSnapshot> = None;

        let (alert_payload, should_notify_scheduler) = {
            let mut guard = state.inner.0.lock().unwrap();
            let prev_snapshot = guard
                .providers
                .get(provider_id)
                .and_then(|p| p.snapshot.clone());
            let enabled = guard.settings.low_quota_alert_enabled;
            let thresholds = guard.settings.alert_thresholds.clone();
            let lang = resolve_language(&guard.settings.language, detect_system_language());
            let theme = guard.settings.theme.clone();
            let resolved_theme = guard.effective_theme();
            let networked = is_networked_provider(provider_id);
            let in_auto_sweep = sweep_id.is_some()
                && guard.auto_sweep.active
                && Some(guard.auto_sweep.sweep_id) == sweep_id;

            let payload = match res {
                Ok(mut snapshot) => {
                    snapshot.provider = provider_id.to_string();
                    // Headless `agy usage --json` omits account/plan metadata; preserve the
                    // last known account/plan so UI badges stay populated across fast refreshes.
                    if provider_id == PROVIDER_ANTIGRAVITY {
                        if let Some(prev) = prev_snapshot.as_ref() {
                            if snapshot.account.is_none() {
                                snapshot.account = prev.account.clone();
                            }
                            if snapshot.plan.is_none() {
                                snapshot.plan = prev.plan.clone();
                            }
                        }
                    }
                    let changed = prev_snapshot
                        .as_ref()
                        .map(|prev| refresh_policy::quota_usage_changed(prev, &snapshot));

                    if networked {
                        if in_auto_sweep {
                            guard.auto_sweep.any_succeeded = true;
                            match changed {
                                Some(true) => {
                                    guard.auto_sweep.any_had_prev_snapshot = true;
                                    guard.auto_sweep.any_changed = true;
                                }
                                Some(false) => {
                                    guard.auto_sweep.any_had_prev_snapshot = true;
                                }
                                None => {}
                            }
                        } else if sweep_id.is_none() && is_manual {
                            // Explicit manual success clears error/idle backoff.
                            // Cancelled/superseded auto-sweep workers (`sweep_id.is_some() && !in_auto_sweep`)
                            // and single-provider `SelfHeal` refreshes never mutate global streaks.
                            guard.failure_streak = 0;
                            guard.fast_recovery_pending = false;
                            guard.idle_streak = 0;
                        }
                    }

                    snapshot_to_persist = Some(snapshot.clone());
                    let items = guard.alert_tracker.evaluate(&snapshot, enabled, &thresholds);

                    let entry = guard
                        .providers
                        .entry(provider_id.to_string())
                        .or_default();
                    entry.refreshing = false;
                    entry.cooldown_until = None;
                    entry.snapshot = Some(snapshot);
                    entry.last_error = None;
                    entry.last_live_fetch = Some(Instant::now());
                    entry.last_live_fetch_utc = Some(Utc::now());

                    if items.is_empty() {
                        None
                    } else {
                        Some(QuotaAlertPayload {
                            seq: 0,
                            items,
                            language: lang.to_string(),
                            theme,
                            resolved_theme,
                            is_test: false,
                            triggered_at: Utc::now().to_rfc3339(),
                        })
                    }
                }
                Err(err) => {
                    let transient_err = cli_proxy::looks_like_transient_network_error(&err);
                    let is_agy_signed_out = provider_id == PROVIDER_ANTIGRAVITY
                        && !transient_err
                        && err.to_ascii_lowercase().contains("not signed in");
                    let entry = guard
                        .providers
                        .entry(provider_id.to_string())
                        .or_default();
                    entry.refreshing = false;
                    entry.cooldown_until = None;
                    if is_agy_signed_out {
                        // Clear account/plan on cached Antigravity snapshot so signing into
                        // a different account later never inherits the previous user's metadata.
                        if let Some(ref mut snap) = entry.snapshot {
                            snap.account = None;
                            snap.plan = None;
                        }
                    }
                    entry.last_error = Some(err);
                    if networked && in_auto_sweep {
                        guard.auto_sweep.any_failed = true;
                        if transient_err {
                            guard.auto_sweep.any_transient_failed = true;
                        }
                    }
                    None
                }
            };

            let any_still_refreshing =
                guard.auto_sweep.launching || guard.providers.values().any(|p| p.refreshing);
            if !any_still_refreshing {
                let SharedState {
                    auto_sweep,
                    idle_streak,
                    failure_streak,
                    ..
                } = &mut *guard;
                if finalize_auto_sweep(auto_sweep, idle_streak, failure_streak) {
                    guard.fast_recovery_pending = true;
                }
                if (!is_manual && !is_self_heal) || guard.next_refresh_utc.is_none() {
                    guard.next_refresh_utc = None;
                    guard.schedule_epoch = guard.schedule_epoch.wrapping_add(1);
                }
            }
            (payload, !any_still_refreshing)
        };

        // Persist cache outside `state.inner.0` mutex so disk I/O never stalls UI/window events.
        if let Some(snapshot) = snapshot_to_persist {
            storage::save_cached_snapshot_for(provider_id, &snapshot);
        }

        reset_guard.disarm();
        if should_notify_scheduler {
            state.inner.1.notify_all();
        }
        emit_state(&app, &state);
        if let Some(payload) = alert_payload {
            dispatch_quota_alert(&app, &state, payload);
        }
    });
}

/// Returns how many visible providers were targeted (whether or not cooldown skipped them).
fn trigger_refresh_all_detected(app: AppHandle, state: AppStateHandle, force: bool) -> usize {
    let (settings, has_cached_snapshot, has_last_error) = {
        let guard = state.inner.0.lock().unwrap();
        let cached_map = guard
            .providers
            .iter()
            .map(|(id, p)| (id.clone(), p.snapshot.is_some()))
            .collect::<BTreeMap<String, bool>>();
        let err_map = guard
            .providers
            .iter()
            .map(|(id, p)| (id.clone(), p.last_error.is_some()))
            .collect::<BTreeMap<String, bool>>();
        (guard.settings.clone(), cached_map, err_map)
    };

    let targets = select_refresh_all_targets(
        &settings,
        &has_cached_snapshot,
        &has_last_error,
        force,
        |provider| is_provider_refreshable(provider, &settings),
    );

    if !force && !targets.is_empty() {
        let mut guard = state.inner.0.lock().unwrap();
        guard.last_auto_sweep_utc = Some(Utc::now());
        guard.sweep_seq = guard.sweep_seq.wrapping_add(1).max(1);
        let sid = guard.sweep_seq;
        guard.auto_sweep = AutoSweepTracker {
            active: true,
            launching: true,
            sweep_id: sid,
            ..AutoSweepTracker::default()
        };
    } else if force && !targets.is_empty() {
        let mut guard = state.inner.0.lock().unwrap();
        guard.last_auto_sweep_utc = Some(Utc::now());
        guard.auto_sweep = AutoSweepTracker::default();
        guard.fast_recovery_pending = false;
        guard.next_refresh_utc = None;
    }

    let origin = if force {
        RefreshOrigin::Manual
    } else {
        RefreshOrigin::AutoSweep
    };
    for provider in &targets {
        trigger_refresh_provider(app.clone(), state.clone(), provider, origin);
    }

    if !force && !targets.is_empty() {
        let notify = {
            let mut guard = state.inner.0.lock().unwrap();
            guard.auto_sweep.launching = false;
            if !guard.providers.values().any(|p| p.refreshing) {
                let SharedState {
                    auto_sweep,
                    idle_streak,
                    failure_streak,
                    ..
                } = &mut *guard;
                if finalize_auto_sweep(auto_sweep, idle_streak, failure_streak) {
                    guard.fast_recovery_pending = true;
                }
                guard.next_refresh_utc = None;
                guard.schedule_epoch = guard.schedule_epoch.wrapping_add(1);
                true
            } else {
                false
            }
        };
        if notify {
            state.inner.1.notify_all();
        }
    } else if force && !targets.is_empty() {
        let notify = {
            let mut guard = state.inner.0.lock().unwrap();
            if !guard.providers.values().any(|p| p.refreshing) && guard.next_refresh_utc.is_none() {
                guard.schedule_epoch = guard.schedule_epoch.wrapping_add(1);
                true
            } else {
                false
            }
        };
        if notify {
            state.inner.1.notify_all();
        }
    }

    if targets.is_empty() && force {
        trigger_refresh_provider(app, state, &settings.active_provider, RefreshOrigin::Manual);
    }

    targets.len()
}

fn looks_like_missing_cli_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("cli not found")
        || lower.contains("path is not executable")
        || lower.contains("path does not exist")
        || lower.contains("path no longer exists")
}

/// Quietly retry a provider that currently holds a stale transient network/proxy error —
/// or a missing-CLI / stale-Store-path error whose binary has now reappeared — when the
/// user opens the popover or switches to that provider's tab.
fn maybe_self_heal_errored_provider(app: &AppHandle, state: &AppStateHandle, provider: &str) {
    let provider_id = storage::normalize_provider(provider);
    let settings_for_detect = {
        let guard = state.inner.0.lock().unwrap();
        if guard.settings.refresh_mode == REFRESH_MODE_MANUAL
            || is_provider_hidden(&guard.settings, provider_id)
        {
            return;
        }
        let Some(entry) = guard.providers.get(provider_id) else {
            return;
        };
        if entry.refreshing {
            return;
        }
        let Some(ref err) = entry.last_error else {
            return;
        };
        if !cli_proxy::looks_like_transient_network_error(err)
            && !looks_like_missing_cli_error(err)
        {
            return;
        }
        if let Some(last_attempt) = entry.last_attempt_utc {
            if (Utc::now() - last_attempt).num_seconds() < 15 {
                return;
            }
        }
        guard.settings.clone()
    };

    if detect_provider_binary(provider_id, &settings_for_detect).is_some() {
        trigger_refresh_provider(
            app.clone(),
            state.clone(),
            provider_id,
            RefreshOrigin::SelfHeal,
        );
    }
}

/// Bootstrap a local-only provider (`codebuddy` / `qoder` / `trae` / `commandcode`) when it is
/// visible, has no snapshot or error yet, and either its binary or local logs are available.
/// Purely offline (zero network calls) so it also heals upgraded installs and newly unhidden tabs.
fn maybe_bootstrap_local_only_provider(app: &AppHandle, state: &AppStateHandle, provider: &str) {
    let provider_id = storage::normalize_provider(provider);
    if is_networked_provider(provider_id) {
        return;
    }
    let settings = {
        let guard = state.inner.0.lock().unwrap();
        if is_provider_hidden(&guard.settings, provider_id) {
            return;
        }
        let Some(entry) = guard.providers.get(provider_id) else {
            return;
        };
        if entry.refreshing || entry.snapshot.is_some() || entry.last_error.is_some() {
            return;
        }
        guard.settings.clone()
    };

    if is_provider_refreshable(provider_id, &settings) {
        trigger_refresh_provider(
            app.clone(),
            state.clone(),
            provider_id,
            RefreshOrigin::SelfHeal,
        );
    }
}

#[cfg(target_os = "macos")]
fn monitor_to_logical(m: &tauri::Monitor) -> macos_window::LogicalMonitor {
    let scale = m.scale_factor();
    let pos = m.position().to_logical::<f64>(scale);
    let size = m.size().to_logical::<f64>(scale);
    let wa_pos = m.work_area().position.to_logical::<f64>(scale);
    let wa_size = m.work_area().size.to_logical::<f64>(scale);
    macos_window::LogicalMonitor {
        bounds: macos_window::LogicalRect {
            x: pos.x,
            y: pos.y,
            width: size.width,
            height: size.height,
        },
        work_area: macos_window::LogicalRect {
            x: wa_pos.x,
            y: wa_pos.y,
            width: wa_size.width,
            height: wa_size.height,
        },
        scale_factor: scale,
    }
}

#[cfg(target_os = "macos")]
fn find_monitor_for_cursor(window: &WebviewWindow) -> Option<tauri::Monitor> {
    let cursor = macos_window::mouse_location_logical(window)?;
    let monitors = window.available_monitors().ok()?;
    let logical: Vec<_> = monitors.iter().map(monitor_to_logical).collect();
    let idx = macos_window::select_monitor_index_for_cursor_logical(&logical, cursor)?;
    monitors.into_iter().nth(idx)
}

fn find_monitor_for_tray(
    window: &WebviewWindow,
    tray_rect: &tauri::Rect,
) -> Option<tauri::Monitor> {
    #[cfg(target_os = "macos")]
    {
        if let Ok(monitors) = window.available_monitors() {
            let logical: Vec<_> = monitors.iter().map(monitor_to_logical).collect();
            let raw_pos = tray_rect.position.to_physical::<f64>(1.0);
            let raw_size = tray_rect.size.to_physical::<f64>(1.0);
            let cursor = macos_window::mouse_location_logical(window);
            if let Some(idx) = macos_window::select_monitor_index_for_tray_logical(
                &logical,
                (raw_pos.x, raw_pos.y),
                (raw_size.width, raw_size.height),
                cursor,
            ) {
                if let Some(m) = monitors.into_iter().nth(idx) {
                    return Some(m);
                }
            }
        }
        find_monitor_for_cursor(window)
            .or_else(|| window.current_monitor().ok().flatten())
            .or_else(|| window.primary_monitor().ok().flatten())
    }

    #[cfg(not(target_os = "macos"))]
    {
        if let Ok(monitors) = window.available_monitors() {
            for m in monitors {
                let scale = m.scale_factor();
                let pos = tray_rect.position.to_physical::<i32>(scale);
                let m_pos = m.position();
                let m_size = m.size();
                let in_x = pos.x >= m_pos.x && pos.x < m_pos.x + m_size.width as i32;
                let in_y = pos.y >= m_pos.y && pos.y < m_pos.y + m_size.height as i32;
                if in_x && in_y {
                    return Some(m);
                }
            }
        }
        window
            .current_monitor()
            .ok()
            .flatten()
            .or_else(|| window.primary_monitor().ok().flatten())
    }
}

fn ensure_popover_fits_work_area(window: &WebviewWindow, monitor: &tauri::Monitor) {
    let Ok(win_size) = window.outer_size() else {
        return;
    };

    #[cfg(target_os = "macos")]
    {
        let win_scale = window.scale_factor().unwrap_or(1.0);
        let win_logical = win_size.to_logical::<f64>(win_scale);
        let m_scale = monitor.scale_factor();
        let area_logical = monitor.work_area().size.to_logical::<f64>(m_scale);
        if let Some((target_w, target_h)) = macos_window::compute_logical_fit_size(
            (win_logical.width, win_logical.height),
            (area_logical.width, area_logical.height),
        ) {
            let _ = window.set_size(tauri::LogicalSize::new(target_w, target_h));
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let area = monitor.work_area();
        let max_w = ((area.size.width as f64) * 0.94).floor() as u32;
        let max_h = ((area.size.height as f64) * 0.92).floor() as u32;
        if max_w < 320 || max_h < 240 {
            return;
        }
        if win_size.width > max_w || win_size.height > max_h {
            let target_w = win_size.width.min(max_w);
            let target_h = win_size.height.min(max_h);
            let _ = window.set_size(tauri::PhysicalSize::new(target_w, target_h));
        }
    }
}

fn position_popover_near_tray(
    window: &WebviewWindow,
    tray_rect: &tauri::Rect,
) -> Option<(i32, i32)> {
    let monitor = find_monitor_for_tray(window, tray_rect);
    if let Some(ref m) = monitor {
        ensure_popover_fits_work_area(window, m);
    }

    #[cfg(target_os = "macos")]
    {
        let scale = monitor
            .as_ref()
            .map(|m| m.scale_factor())
            .or_else(|| window.scale_factor().ok())
            .unwrap_or(1.0);
        let tray_pos = tray_rect.position.to_logical::<f64>(scale);
        let tray_size = tray_rect.size.to_logical::<f64>(scale);
        if tray_size.width <= 0.0 || tray_size.height <= 0.0 {
            return None;
        }

        let win_scale = window.scale_factor().unwrap_or(scale);
        let Ok(raw_win_size) = window.outer_size() else {
            return None;
        };
        let win_size = raw_win_size.to_logical::<f64>(win_scale);
        let work_area = monitor.as_ref().map(|m| monitor_to_logical(m).work_area);

        let (x, y) = macos_window::compute_popover_logical_position(
            macos_window::LogicalRect {
                x: tray_pos.x,
                y: tray_pos.y,
                width: tray_size.width,
                height: tray_size.height,
            },
            (win_size.width, win_size.height),
            work_area,
            8.0,
        );

        let target_logical = tauri::LogicalPosition::new(x, y);
        let current_logical = window
            .outer_position()
            .ok()
            .map(|p| p.to_logical::<f64>(win_scale));
        let needs_move = current_logical.is_none_or(|cur| {
            (cur.x - target_logical.x).abs() > 0.5 || (cur.y - target_logical.y).abs() > 0.5
        });
        if needs_move {
            let _ = window.set_position(target_logical);
        }
        Some((x.round() as i32, y.round() as i32))
    }

    #[cfg(not(target_os = "macos"))]
    {
        let scale = monitor
            .as_ref()
            .map(|m| m.scale_factor())
            .or_else(|| window.scale_factor().ok())
            .unwrap_or(1.0);

        let tray_pos = tray_rect.position.to_physical::<i32>(scale);
        let tray_size = tray_rect.size.to_physical::<u32>(scale);

        // Reject degenerate tray geometry (e.g. Linux ksni or hidden Windows overflow drawer).
        if tray_size.width == 0 || tray_size.height == 0 {
            return None;
        }

        let Ok(win_size) = window.outer_size() else {
            return None;
        };
        let current_scale = window.scale_factor().unwrap_or(scale);
        let ratio = if current_scale > 0.0 {
            scale / current_scale
        } else {
            1.0
        };
        let win_w = (win_size.width as f64 * ratio).round() as i32;
        let win_h = (win_size.height as f64 * ratio).round() as i32;
        let gap = (8.0 * scale).round() as i32;

        let mut x = tray_pos.x + (tray_size.width as i32 / 2) - (win_w / 2);
        let mut y = tray_pos.y + tray_size.height as i32 + gap;

        if let Some(m) = monitor {
            let area = m.work_area();
            let area_left = area.position.x;
            let area_top = area.position.y;
            let area_right = area.position.x + area.size.width as i32;
            let area_bottom = area.position.y + area.size.height as i32;

            let min_x = area_left + gap;
            let max_x = area_right - win_w - gap;
            if max_x >= min_x {
                x = x.clamp(min_x, max_x);
            } else {
                x = min_x;
            }

            let min_y = area_top + gap;
            let max_y = area_bottom - win_h - gap;
            // If tray sits at the bottom (Windows taskbar / bottom Linux panel), open upward.
            if y > max_y {
                y = (tray_pos.y - win_h - gap).min(max_y).max(min_y);
            } else {
                y = y.max(min_y);
            }
        }

        let target = PhysicalPosition::new(x, y);
        if window.outer_position().ok() != Some(target) {
            let _ = window.set_position(target);
        }
        Some((target.x, target.y))
    }
}

/// Platform-native corner fallback when tray rect is unavailable (e.g. first launch before
/// OS exposes tray geometry, Windows hidden overflow drawer, or Linux ksni):
/// - macOS: top-right directly beneath the menu bar.
/// - Windows / Linux: bottom-right directly above the taskbar.
fn position_popover_fallback(window: &WebviewWindow) -> Option<(i32, i32)> {
    #[cfg(target_os = "macos")]
    {
        let monitor = find_monitor_for_cursor(window)
            .or_else(|| window.primary_monitor().ok().flatten())
            .or_else(|| window.current_monitor().ok().flatten())?;
        ensure_popover_fits_work_area(window, &monitor);
        let win_scale = window.scale_factor().unwrap_or(1.0);
        let win_size = window.outer_size().ok()?.to_logical::<f64>(win_scale);
        let area = monitor_to_logical(&monitor).work_area;
        let margin = 10.0;
        let min_x = area.x + margin;
        let max_x = area.x + area.width - win_size.width - margin;
        let x = (if max_x >= min_x { max_x } else { min_x }).round();
        let y = (area.y + margin).round();
        let target_logical = tauri::LogicalPosition::new(x, y);
        let current_logical = window
            .outer_position()
            .ok()
            .map(|p| p.to_logical::<f64>(win_scale));
        let needs_move = current_logical.is_none_or(|cur| {
            (cur.x - target_logical.x).abs() > 0.5 || (cur.y - target_logical.y).abs() > 0.5
        });
        if needs_move {
            let _ = window.set_position(target_logical);
        }
        Some((x as i32, y as i32))
    }

    #[cfg(not(target_os = "macos"))]
    {
        let monitor = window
            .primary_monitor()
            .ok()
            .flatten()
            .or_else(|| window.current_monitor().ok().flatten())?;
        ensure_popover_fits_work_area(window, &monitor);
        let win_size = window.outer_size().ok()?;
        let scale = monitor.scale_factor();
        let current_scale = window.scale_factor().unwrap_or(scale);
        let ratio = if current_scale > 0.0 {
            scale / current_scale
        } else {
            1.0
        };
        let win_w = (win_size.width as f64 * ratio).round() as i32;
        let win_h = (win_size.height as f64 * ratio).round() as i32;
        let margin = (10.0 * scale).round() as i32;
        let area = monitor.work_area();

        let min_x = area.position.x + margin;
        let max_x = area.position.x + area.size.width as i32 - win_w - margin;
        let x = if max_x >= min_x { max_x } else { min_x };
        let y = (area.position.y + area.size.height as i32 - win_h - margin)
            .max(area.position.y + margin);

        let target = PhysicalPosition::new(x, y);
        if window.outer_position().ok() != Some(target) {
            let _ = window.set_position(target);
        }
        Some((target.x, target.y))
    }
}

fn is_window_visible_on_any_monitor(
    window: &WebviewWindow,
    pos: PhysicalPosition<i32>,
) -> bool {
    let Ok(win_size) = window.outer_size() else {
        return false;
    };
    let Ok(monitors) = window.available_monitors() else {
        return true;
    };

    #[cfg(target_os = "macos")]
    {
        let win_scale = window.scale_factor().unwrap_or(1.0);
        let lpos = pos.to_logical::<f64>(win_scale);
        let lsize = win_size.to_logical::<f64>(win_scale);
        let work_areas: Vec<_> = monitors
            .iter()
            .map(|m| monitor_to_logical(m).work_area)
            .collect();
        macos_window::is_logical_rect_visible_on_any_area(
            macos_window::LogicalRect {
                x: lpos.x,
                y: lpos.y,
                width: lsize.width,
                height: lsize.height,
            },
            &work_areas,
            120.0,
            80.0,
        )
    }

    #[cfg(not(target_os = "macos"))]
    {
        let w_left = pos.x;
        let w_top = pos.y;
        let w_right = pos.x + win_size.width as i32;
        let w_bottom = pos.y + win_size.height as i32;
        monitors.into_iter().any(|m| {
            let area = m.work_area();
            let a_left = area.position.x;
            let a_top = area.position.y;
            let a_right = area.position.x + area.size.width as i32;
            let a_bottom = area.position.y + area.size.height as i32;
            let overlap_x = (w_right.min(a_right) - w_left.max(a_left)).max(0);
            let overlap_y = (w_bottom.min(a_bottom) - w_top.max(a_top)).max(0);
            overlap_x >= 120 && overlap_y >= 80
        })
    }
}

fn position_main_window_on_open(window: &WebviewWindow, tray_rect: Option<tauri::Rect>) {
    #[cfg(target_os = "macos")]
    position_window_by_tray(window.app_handle(), window, tray_rect);

    #[cfg(not(target_os = "macos"))]
    {
        let _ = tray_rect;
        let Some(monitor) = window
            .primary_monitor()
            .ok()
            .flatten()
            .or_else(|| window.current_monitor().ok().flatten())
        else {
            let _ = window.center();
            return;
        };
        ensure_popover_fits_work_area(window, &monitor);
        let Ok(win_size) = window.outer_size() else {
            let _ = window.center();
            return;
        };
        let scale = monitor.scale_factor();
        let current_scale = window.scale_factor().unwrap_or(scale);
        let ratio = if current_scale > 0.0 {
            scale / current_scale
        } else {
            1.0
        };
        let win_w = (win_size.width as f64 * ratio).round() as i32;
        let win_h = (win_size.height as f64 * ratio).round() as i32;
        let area = monitor.work_area();
        let margin = (12.0 * scale).round() as i32;

        let raw_x = area.position.x + (area.size.width as i32 - win_w) / 2;
        let raw_y = area.position.y + (area.size.height as i32 - win_h) / 2;

        let min_x = area.position.x + margin;
        let max_x = area.position.x + area.size.width as i32 - win_w - margin;
        let x = if max_x >= min_x {
            raw_x.clamp(min_x, max_x)
        } else {
            area.position.x
        };

        let min_y = area.position.y + margin;
        let max_y = area.position.y + area.size.height as i32 - win_h - margin;
        let y = if max_y >= min_y {
            raw_y.clamp(min_y, max_y)
        } else {
            area.position.y
        };

        let _ = window.set_position(PhysicalPosition::new(x, y));
    }
}

/// Restore the menu-bar anchor on macOS without moving a window that's
/// merely regaining focus. Always recover windows left on disconnected screens.
fn prepare_main_window_for_reveal(
    window: &WebviewWindow,
    state: &AppStateHandle,
    tray_rect: Option<tauri::Rect>,
    hide_dock_icon: bool,
    pinned: bool,
) {
    let has_positioned = state.inner.0.lock().unwrap().has_positioned_main_window;
    let placed_on_screen = has_positioned
        && window
            .outer_position()
            .is_ok_and(|pos| is_window_visible_on_any_monitor(window, pos));

    if macos_window::prepare_main_window_for_active_space(
        window,
        hide_dock_icon,
        pinned,
        placed_on_screen,
    ) {
        position_main_window_on_open(window, tray_rect);
        state.inner.0.lock().unwrap().has_positioned_main_window = true;
    }
}

fn should_skip_initial_startup_reveal(is_initial: bool, start_hidden_pending: &mut bool) -> bool {
    let skip = is_initial && *start_hidden_pending;
    *start_hidden_pending = false;
    skip
}

fn apply_dock_taskbar_policy(
    app: &AppHandle,
    hide_dock_icon: bool,
    pinned: bool,
    refocus_if_visible: bool,
) {
    if let Some(window) = app.get_webview_window("main") {
        macos_window::apply_activation_policy_and_window_mode(
            &window,
            hide_dock_icon,
            pinned,
            refocus_if_visible,
        );
    } else {
        #[cfg(target_os = "macos")]
        {
            let policy = if hide_dock_icon {
                tauri::ActivationPolicy::Accessory
            } else {
                tauri::ActivationPolicy::Regular
            };
            let _ = app.set_activation_policy(policy);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (hide_dock_icon, pinned, refocus_if_visible);
    }
}

#[cfg(target_os = "linux")]
fn watch_linux_tray(app: AppHandle, state: AppStateHandle) {
    tauri::async_runtime::spawn(async move {
        let update = |available: bool| {
            let state = state.clone();
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                let tray_only = {
                    let mut guard = state.inner.0.lock().unwrap();
                    if guard.tray_available == available {
                        return;
                    }
                    guard.tray_available = available;
                    guard.tray_only()
                };
                if let Some(window) = handle.get_webview_window("main") {
                    if window.is_visible().unwrap_or(false) {
                        let _ = window.set_skip_taskbar(tray_only);
                    } else if !available {
                        // The panel went away while VibeBar was hidden.
                        restore_minimized(&window);
                    }
                }
                let _ = handle.emit("quota-state-updated", state.view());
            });
        };
        let _ = linux_tray::watch_panel(&update).await;
        update(false);
    });
}

fn restore_minimized(window: &WebviewWindow) {
    macos_window::minimize_main_window_native(window);
    if !window.is_visible().unwrap_or(false) {
        let _ = window.show();
    }
}

fn hide_main_window(app: &AppHandle, state: &AppStateHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let tray_available = {
            let mut guard = state.inner.0.lock().unwrap();
            guard.last_focus_lost_at = None;
            guard.tray_available
        };
        if tray_available {
            macos_window::hide_main_window_native(&window);
        } else {
            restore_minimized(&window);
        }
    }
}

fn minimize_main_window(app: &AppHandle, state: &AppStateHandle) {
    let hide_dock_icon = state.inner.0.lock().unwrap().tray_only();
    if hide_dock_icon {
        // Without a Dock / Taskbar entry there is no place to minimize into; hide to tray cleanly.
        hide_main_window(app, state);
        return;
    }
    if let Some(window) = app.get_webview_window("main") {
        state.inner.0.lock().unwrap().last_focus_lost_at = None;
        macos_window::minimize_main_window_native(&window);
    }
}

fn reveal_main_window(
    app: &AppHandle,
    state: &AppStateHandle,
    forward_pending_alert: bool,
    tray_rect: Option<tauri::Rect>,
) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let (hide_dock_icon, pinned, pending_alert) = {
        let mut guard = state.inner.0.lock().unwrap();
        guard.start_hidden_pending = false;
        guard.last_focus_lost_at = None;
        let hide_dock = guard.tray_only();
        let pinned = guard.settings.pinned;
        let theme = guard.settings.theme.clone();
        let resolved_theme = guard.effective_theme();
        let pending = guard.pending_toast_alert.take().map(|mut p| {
            p.theme = theme;
            p.resolved_theme = resolved_theme;
            p
        });
        (hide_dock, pinned, pending)
    };
    let seq = pending_alert.as_ref().map(|p| p.seq);
    dismiss_tray_hover_preview(app, state, false);
    if app.get_webview_window(TOAST_WINDOW_LABEL).is_some() {
        let _ = app.emit_to(
            TOAST_WINDOW_LABEL,
            "quota-alert-toast-hide",
            ToastHidePayload { seq },
        );
        hide_toast_window_if_cleared(app, state);
    }
    prepare_main_window_for_reveal(&window, state, tray_rect, hide_dock_icon, pinned);
    macos_window::reveal_main_window_native(&window, hide_dock_icon, pinned);
    if forward_pending_alert {
        if let Some(payload) = pending_alert {
            let _ = app.emit_to("main", "quota-alert", &payload);
        }
    }
}

/// A direct click supplies the status item's screen rect. The tray menu's
/// explicit Show/Hide command has no click rect and toggles regardless of focus.
fn toggle_main_window(app: &AppHandle, state: &AppStateHandle, tray_rect: Option<tauri::Rect>) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let is_visible = window.is_visible().unwrap_or(false);
    let is_minimized = window.is_minimized().unwrap_or(false);
    let is_on_active_space = macos_window::is_on_active_space(&window);
    let is_on_any_monitor = if is_visible && !is_minimized {
        window
            .outer_position()
            .ok()
            .map(|pos| is_window_visible_on_any_monitor(&window, pos))
            .unwrap_or(true)
    } else {
        true
    };

    let action = if tray_rect.is_none() {
        if macos_window::is_effectively_visible_on_active_space(
            is_visible,
            is_minimized,
            is_on_active_space,
        ) && is_on_any_monitor
        {
            macos_window::TrayToggleAction::Hide
        } else {
            macos_window::TrayToggleAction::Reveal
        }
    } else {
        let is_focused = window.is_focused().unwrap_or(false);
        let recent_focus_loss_ms = {
            let guard = state.inner.0.lock().unwrap();
            guard
                .last_focus_lost_at
                .map(|ts| ts.elapsed().as_millis().min(u64::MAX as u128) as u64)
        };
        macos_window::decide_tray_toggle(
            is_visible,
            is_minimized,
            is_on_active_space,
            is_on_any_monitor,
            is_focused,
            recent_focus_loss_ms,
            macos_window::TRAY_CLICK_FOCUS_GRACE_MS,
        )
    };

    match action {
        macos_window::TrayToggleAction::Hide => {
            hide_main_window(app, state);
        }
        macos_window::TrayToggleAction::Reveal => {
            reveal_main_window(app, state, true, tray_rect);
            let active_provider = state
                .inner
                .0
                .lock()
                .unwrap()
                .settings
                .active_provider
                .clone();
            maybe_self_heal_errored_provider(app, state, &active_provider);
        }
    }
}

/// Resolve the wall-clock anchor for the low-frequency auto-refresh scheduler.
/// - With a single known provider, a manual refresh cleanly advances the anchor.
/// - With multiple known providers, uses the stalest provider timestamp (or `last_auto_sweep_utc`
///   whichever is newer) so manually refreshing one provider never starves background auto-refresh
///   for other installed providers.
/// - When no prior sweep, attempt, live fetch, or cached snapshot timestamp exists,
///   persists `now` into `last_auto_sweep_utc` once so subsequent 60s wakeups advance
///   elapsed time instead of perpetually resetting the deadline.
fn resolve_scheduler_anchor(
    last_auto_sweep_utc: &mut Option<DateTime<Utc>>,
    providers: &BTreeMap<String, ProviderRuntimeState>,
    hidden_providers: &[String],
    now: DateTime<Utc>,
) -> DateTime<Utc> {
    let provider_anchor = providers
        .iter()
        .filter(|(id, _)| !hidden_providers.iter().any(|h| h == id.as_str()))
        .filter_map(|(_, p)| {
            p.last_attempt_utc.or(p.last_live_fetch_utc).or_else(|| {
                p.snapshot
                    .as_ref()
                    .and_then(|s| DateTime::parse_from_rfc3339(&s.fetched_at).ok())
                    .map(|dt| dt.with_timezone(&Utc))
            })
        })
        .min();

    match (*last_auto_sweep_utc).max(provider_anchor) {
        Some(ts) => ts,
        None => {
            *last_auto_sweep_utc = Some(now);
            now
        }
    }
}

/// Condvar-driven low-frequency scheduler:
/// - Default `random` mode: organic randomized cadence with idle/error gradient backoff and wake jitter.
/// - Optional `fixed` mode: wall-clock interval from `refresh_policy::ALLOWED_FIXED_INTERVALS`.
/// - Optional `manual` mode: zero wakeups (0% CPU).
/// - Uses wall-clock `Utc::now()` so waking from laptop sleep catches overdue intervals cleanly.
/// - Refreshes all detected providers in parallel while respecting each provider's cooldown.
fn start_low_freq_scheduler(app: AppHandle, state: AppStateHandle) {
    thread::spawn(move || {
        let (lock, cvar) = &*state.inner;
        let mut guard = lock.lock().unwrap();
        let mut wake_jitter_epoch: Option<u64> = None;

        loop {
            let mode = guard.settings.refresh_mode.clone();
            let epoch = guard.schedule_epoch;

            if mode == REFRESH_MODE_MANUAL {
                let changed =
                    guard.next_refresh_utc.take().is_some() || guard.refresh_gradient_level != 0;
                guard.refresh_gradient_level = 0;
                if changed {
                    drop(guard);
                    emit_state(&app, &state);
                    guard = lock.lock().unwrap();
                    continue;
                }
                guard = cvar.wait(guard).unwrap();
                continue;
            }

            // Wait cleanly while any in-flight provider refresh completes and bumps schedule_epoch.
            if guard.providers.values().any(|p| p.refreshing) {
                guard = cvar.wait(guard).unwrap();
                continue;
            }

            let now = Utc::now();

            // Sample / compute the next deadline once per cycle and publish it to the UI.
            let deadline = if let Some(existing) = guard.next_refresh_utc {
                existing
            } else if guard.fast_recovery_pending {
                guard.fast_recovery_pending = false;
                let retry_secs = refresh_policy::sample_transient_recovery_secs() as i64;
                guard.next_refresh_utc = Some(now + chrono::Duration::seconds(retry_secs));
                guard.refresh_gradient_level = 0;
                drop(guard);
                emit_state(&app, &state);
                guard = lock.lock().unwrap();
                continue;
            } else {
                let anchor_utc = {
                    let SharedState {
                        last_auto_sweep_utc,
                        providers,
                        settings,
                        ..
                    } = &mut *guard;
                    resolve_scheduler_anchor(
                        last_auto_sweep_utc,
                        providers,
                        &settings.hidden_providers,
                        now,
                    )
                };

                let (target_secs, level) = if mode == REFRESH_MODE_FIXED {
                    (u64::from(guard.settings.refresh_interval_minutes) * 60, 0)
                } else {
                    let hidden = &guard.settings.hidden_providers;
                    let lowest_remaining = refresh_policy::lowest_remaining_across_providers(
                        guard
                            .providers
                            .iter()
                            .filter(|(id, _)| !hidden.iter().any(|h| h == id.as_str()))
                            .filter_map(|(_, p)| p.snapshot.as_ref()),
                    );
                    refresh_policy::sample_random_delay_secs(
                        &guard.settings.random_refresh_tier,
                        guard.idle_streak,
                        guard.failure_streak,
                        lowest_remaining,
                    )
                };

                let planned = anchor_utc + chrono::Duration::seconds(target_secs as i64);
                let effective_deadline = if planned <= now {
                    let settle = if mode == REFRESH_MODE_RANDOM {
                        refresh_policy::sample_wake_jitter_secs() as i64
                    } else {
                        refresh_policy::sample_sleep_wake_settle_secs() as i64
                    };
                    now + chrono::Duration::seconds(settle)
                } else {
                    planned
                };

                guard.next_refresh_utc = Some(effective_deadline);
                guard.refresh_gradient_level = level;
                drop(guard);
                emit_state(&app, &state);
                guard = lock.lock().unwrap();
                continue;
            };

            let remaining_secs = (deadline - now).num_seconds();
            if remaining_secs > 0 {
                // Cap wait slice at 60s so wall-clock sleep/wake drift is detected promptly.
                let slice = Duration::from_secs((remaining_secs as u64).min(60));
                let wall_before = Utc::now();
                let mono_before = Instant::now();
                let (next_guard, _) = cvar.wait_timeout(guard, slice).unwrap();
                guard = next_guard;
                if guard.schedule_epoch != epoch {
                    continue;
                }
                let wall_after = Utc::now();
                if detect_sleep_wake_jump(wall_before, wall_after, mono_before.elapsed(), slice) {
                    let remaining_after = (deadline - wall_after).num_seconds();
                    if remaining_after <= refresh_policy::SLEEP_WAKE_SETTLE_MAX_SECS as i64 {
                        let settle = refresh_policy::sample_sleep_wake_settle_secs() as i64;
                        wake_jitter_epoch = Some(epoch);
                        guard.next_refresh_utc =
                            Some(wall_after + chrono::Duration::seconds(settle));
                        drop(guard);
                        emit_state(&app, &state);
                        guard = lock.lock().unwrap();
                        continue;
                    }
                }
                continue;
            }

            // If wall-clock jumped far past deadline (e.g. waking from sleep) in either
            // random or fixed mode, insert a one-time short settle delay so Wi-Fi/DHCP/local
            // proxies can recover before spawning CLIs.
            if (-remaining_secs) > OVERDUE_WAKE_THRESHOLD_SECS && wake_jitter_epoch != Some(epoch)
            {
                let jitter = if mode == REFRESH_MODE_RANDOM {
                    refresh_policy::sample_wake_jitter_secs() as i64
                } else {
                    refresh_policy::sample_sleep_wake_settle_secs() as i64
                };
                wake_jitter_epoch = Some(epoch);
                guard.next_refresh_utc = Some(now + chrono::Duration::seconds(jitter));
                drop(guard);
                emit_state(&app, &state);
                guard = lock.lock().unwrap();
                continue;
            }

            guard.next_refresh_utc = None;
            guard.last_auto_sweep_utc = Some(Utc::now());
            let prev_latest_attempt = guard
                .providers
                .values()
                .filter_map(|p| p.last_attempt_utc)
                .max();
            drop(guard);
            let detected_count =
                trigger_refresh_all_detected(app.clone(), state.clone(), false);
            guard = lock.lock().unwrap();

            // If CLIs were detected but all were skipped solely due to recent cooldown, wait one
            // cooldown window before re-checking; if 0 CLIs are detected, leave `next_refresh_utc`
            // as `None` so the next iteration replans a normal interval from `last_auto_sweep_utc`
            // and publishes it to the UI instead of spinning every 60s forever.
            let any_refreshing = guard.providers.values().any(|p| p.refreshing);
            let now_latest_attempt = guard
                .providers
                .values()
                .filter_map(|p| p.last_attempt_utc)
                .max();
            if detected_count > 0 && !any_refreshing && now_latest_attempt == prev_latest_attempt {
                guard.next_refresh_utc =
                    Some(Utc::now() + chrono::Duration::seconds(AUTO_COOLDOWN_SECS as i64));
                drop(guard);
                emit_state(&app, &state);
                guard = lock.lock().unwrap();
            }
        }
    });
}

#[tauri::command]
fn get_state(state: State<'_, AppStateHandle>) -> AppStateSnapshot {
    if let Ok(actual) = autostart::is_enabled() {
        state.inner.0.lock().unwrap().launch_at_login = actual;
    }
    state.view()
}

#[tauri::command]
fn get_launch_at_login(state: State<'_, AppStateHandle>) -> bool {
    match autostart::is_enabled() {
        Ok(actual) => {
            state.inner.0.lock().unwrap().launch_at_login = actual;
            actual
        }
        Err(_) => state.inner.0.lock().unwrap().launch_at_login,
    }
}

#[tauri::command]
fn set_launch_at_login(
    app: AppHandle,
    state: State<'_, AppStateHandle>,
    enabled: bool,
) -> Result<AppStateSnapshot, String> {
    let _io_guard = state.settings_io_lock.lock().unwrap();
    match autostart::set_enabled(enabled) {
        Ok(actual) => {
            state.inner.0.lock().unwrap().launch_at_login = actual;
            Ok(emit_state(&app, state.inner()))
        }
        Err(err) => {
            let actual = autostart::is_enabled_or_false();
            state.inner.0.lock().unwrap().launch_at_login = actual;
            emit_state(&app, state.inner());
            Err(err)
        }
    }
}

#[tauri::command]
fn refresh_quota(
    app: AppHandle,
    state: State<'_, AppStateHandle>,
    provider: Option<String>,
    force: Option<bool>,
) -> AppStateSnapshot {
    let target = provider.unwrap_or_else(|| {
        state
            .inner
            .0
            .lock()
            .unwrap()
            .settings
            .active_provider
            .clone()
    });
    wake_tray_token_watcher(state.inner());
    let origin = if force.unwrap_or(true) {
        RefreshOrigin::Manual
    } else {
        RefreshOrigin::SelfHeal
    };
    trigger_refresh_provider(app, state.inner().clone(), &target, origin);
    state.view()
}

#[tauri::command]
fn refresh_all_quotas(
    app: AppHandle,
    state: State<'_, AppStateHandle>,
    force: Option<bool>,
) -> AppStateSnapshot {
    wake_tray_token_watcher(state.inner());
    trigger_refresh_all_detected(app, state.inner().clone(), force.unwrap_or(true));
    state.view()
}

#[tauri::command]
fn set_active_provider(
    app: AppHandle,
    state: State<'_, AppStateHandle>,
    provider: String,
) -> Result<AppStateSnapshot, String> {
    let _io_guard = state.settings_io_lock.lock().unwrap();
    let normalized = storage::normalize_provider(&provider).to_string();

    let updated = {
        let guard = state.inner.0.lock().unwrap();
        let mut candidate = guard.settings.clone();
        candidate.active_provider = normalized;
        candidate.sanitize()
    };
    storage::save_settings(&updated)?;
    {
        let mut guard = state.inner.0.lock().unwrap();
        guard.settings = updated;
    }
    let snap = emit_state(&app, state.inner());
    maybe_self_heal_errored_provider(&app, state.inner(), &snap.active_provider);
    maybe_bootstrap_local_only_provider(&app, state.inner(), &snap.active_provider);
    Ok(snap)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn update_settings(
    app: AppHandle,
    state: State<'_, AppStateHandle>,
    settings: Option<AppSettings>,
    language: Option<String>,
    theme: Option<String>,
    refresh_mode: Option<String>,
    random_refresh_tier: Option<String>,
    refresh_interval_minutes: Option<u32>,
    custom_agy_path: Option<String>,
    custom_codex_path: Option<String>,
    custom_claude_path: Option<String>,
    custom_grok_path: Option<String>,
    custom_kimi_path: Option<String>,
    custom_minimax_path: Option<String>,
    custom_codebuddy_path: Option<String>,
    custom_qoder_path: Option<String>,
    custom_trae_path: Option<String>,
    custom_commandcode_path: Option<String>,
    show_tray_title: Option<bool>,
    show_tray_tokens: Option<bool>,
    pinned: Option<bool>,
    hide_dock_icon: Option<bool>,
    mask_account: Option<bool>,
    tray_provider: Option<String>,
    tray_quota_providers: Option<Vec<String>>,
    tray_quota_metric: Option<String>,
    active_provider: Option<String>,
    low_quota_alert_enabled: Option<bool>,
    alert_thresholds: Option<Vec<u32>>,
    hidden_providers: Option<Vec<String>>,
    auto_check_updates: Option<bool>,
    update_proxy_mode: Option<String>,
    update_custom_proxy: Option<String>,
    skipped_update_version: Option<String>,
) -> Result<AppStateSnapshot, String> {
    // Serialize file persistence and in-memory mutation inside a scoped block so the
    // std::sync::MutexGuard is dropped before any `.await`.
    let (
        pinned_val,
        hide_dock_icon_val,
        notify_workers,
        lang_changed,
        pinned_changed,
        hide_dock_icon_changed,
        notify_updater,
        theme_epoch,
    ) = {
        let _io_guard = state.settings_io_lock.lock().unwrap();

        let clean = if let Some(full) = settings {
            full.sanitize()
        } else {
            let current = state.inner.0.lock().unwrap().settings.clone();
            let is_full_flat_payload = language.is_some()
                && refresh_interval_minutes.is_some()
                && show_tray_title.is_some()
                && mask_account.is_some();

            let merged = AppSettings {
                language: language.unwrap_or(current.language),
                theme: theme.unwrap_or(current.theme),
                refresh_mode: refresh_mode.unwrap_or(current.refresh_mode),
                random_refresh_tier: random_refresh_tier.unwrap_or(current.random_refresh_tier),
                refresh_interval_minutes: refresh_interval_minutes
                    .unwrap_or(current.refresh_interval_minutes),
                active_provider: active_provider.unwrap_or(current.active_provider),
                custom_agy_path: if is_full_flat_payload {
                    custom_agy_path
                } else {
                    custom_agy_path.or(current.custom_agy_path)
                },
                custom_codex_path: if is_full_flat_payload {
                    custom_codex_path
                } else {
                    custom_codex_path.or(current.custom_codex_path)
                },
                custom_claude_path: if is_full_flat_payload {
                    custom_claude_path
                } else {
                    custom_claude_path.or(current.custom_claude_path)
                },
                custom_grok_path: if is_full_flat_payload {
                    custom_grok_path
                } else {
                    custom_grok_path.or(current.custom_grok_path)
                },
                custom_kimi_path: if is_full_flat_payload {
                    custom_kimi_path
                } else {
                    custom_kimi_path.or(current.custom_kimi_path)
                },
                custom_minimax_path: if is_full_flat_payload {
                    custom_minimax_path
                } else {
                    custom_minimax_path.or(current.custom_minimax_path)
                },
                custom_codebuddy_path: if is_full_flat_payload {
                    custom_codebuddy_path
                } else {
                    custom_codebuddy_path.or(current.custom_codebuddy_path)
                },
                custom_qoder_path: if is_full_flat_payload {
                    custom_qoder_path
                } else {
                    custom_qoder_path.or(current.custom_qoder_path)
                },
                custom_trae_path: if is_full_flat_payload {
                    custom_trae_path
                } else {
                    custom_trae_path.or(current.custom_trae_path)
                },
                custom_commandcode_path: if is_full_flat_payload {
                    custom_commandcode_path
                } else {
                    custom_commandcode_path.or(current.custom_commandcode_path)
                },
                show_tray_title: show_tray_title.unwrap_or(current.show_tray_title),
                show_tray_tokens: show_tray_tokens.unwrap_or(current.show_tray_tokens),
                tray_provider: tray_provider.unwrap_or(current.tray_provider),
                tray_quota_providers: tray_quota_providers
                    .unwrap_or(current.tray_quota_providers),
                tray_quota_metric: tray_quota_metric.unwrap_or(current.tray_quota_metric),
                pinned: pinned.unwrap_or(current.pinned),
                hide_dock_icon: hide_dock_icon.unwrap_or(current.hide_dock_icon),
                mask_account: mask_account.unwrap_or(current.mask_account),
                low_quota_alert_enabled: low_quota_alert_enabled
                    .unwrap_or(current.low_quota_alert_enabled),
                alert_thresholds: alert_thresholds.unwrap_or(current.alert_thresholds),
                hidden_providers: hidden_providers.unwrap_or(current.hidden_providers),
                auto_check_updates: auto_check_updates.unwrap_or(current.auto_check_updates),
                update_proxy_mode: update_proxy_mode.unwrap_or(current.update_proxy_mode),
                update_custom_proxy: if is_full_flat_payload {
                    update_custom_proxy
                } else {
                    update_custom_proxy.or(current.update_custom_proxy)
                },
                skipped_update_version: if is_full_flat_payload {
                    skipped_update_version
                } else {
                    skipped_update_version.or(current.skipped_update_version)
                },
            };
            merged.sanitize()
        };

        storage::save_settings(&clean)?;

        let pinned_val = clean.pinned;
        let hide_dock_icon_val =
            clean.hide_dock_icon && state.inner.0.lock().unwrap().tray_available;
        let (
            notify_workers,
            lang_changed,
            pinned_changed,
            hide_dock_icon_changed,
            notify_updater,
            theme_epoch,
        ) = {
            let mut guard = state.inner.0.lock().unwrap();
            let schedule_changed = guard.settings.refresh_mode != clean.refresh_mode
                || guard.settings.random_refresh_tier != clean.random_refresh_tier
                || guard.settings.refresh_interval_minutes != clean.refresh_interval_minutes
                || guard.settings.hidden_providers != clean.hidden_providers;
            let tray_tokens_changed = guard.settings.show_tray_tokens != clean.show_tray_tokens;
            let tray_tokens_enabled = clean.show_tray_tokens;
            let agy_path_changed = guard.settings.custom_agy_path != clean.custom_agy_path;
            let codex_path_changed = guard.settings.custom_codex_path != clean.custom_codex_path;
            let claude_path_changed = guard.settings.custom_claude_path != clean.custom_claude_path;
            let grok_path_changed = guard.settings.custom_grok_path != clean.custom_grok_path;
            let kimi_path_changed = guard.settings.custom_kimi_path != clean.custom_kimi_path;
            let minimax_path_changed =
                guard.settings.custom_minimax_path != clean.custom_minimax_path;
            let codebuddy_path_changed =
                guard.settings.custom_codebuddy_path != clean.custom_codebuddy_path;
            let qoder_path_changed = guard.settings.custom_qoder_path != clean.custom_qoder_path;
            let trae_path_changed = guard.settings.custom_trae_path != clean.custom_trae_path;
            let commandcode_path_changed =
                guard.settings.custom_commandcode_path != clean.custom_commandcode_path;
            let lang_changed = guard.settings.language != clean.language;
            let theme_changed = guard.settings.theme != clean.theme;
            let pinned_changed = guard.settings.pinned != clean.pinned;
            let hide_dock_icon_changed = guard.settings.hide_dock_icon != clean.hide_dock_icon;
            let alert_changed = guard.settings.low_quota_alert_enabled
                != clean.low_quota_alert_enabled
                || guard.settings.alert_thresholds != clean.alert_thresholds;
            let notify_updater = (!guard.settings.auto_check_updates && clean.auto_check_updates)
                || (clean.auto_check_updates
                    && (guard.settings.update_proxy_mode != clean.update_proxy_mode
                        || guard.settings.update_custom_proxy != clean.update_custom_proxy));

            guard.settings = clean;
            for (provider_id, changed) in [
                (PROVIDER_ANTIGRAVITY, agy_path_changed),
                (PROVIDER_CODEX, codex_path_changed),
                (PROVIDER_CLAUDE, claude_path_changed),
                (PROVIDER_GROK, grok_path_changed),
                (PROVIDER_KIMI, kimi_path_changed),
                (PROVIDER_MINIMAX, minimax_path_changed),
                (PROVIDER_CODEBUDDY, codebuddy_path_changed),
                (PROVIDER_QODER, qoder_path_changed),
                (PROVIDER_TRAE, trae_path_changed),
                (PROVIDER_COMMANDCODE, commandcode_path_changed),
            ] {
                if let Some(entry) = guard.providers.get_mut(provider_id) {
                    entry.cooldown_until = None;
                    if changed {
                        // Allow immediate manual refresh and clear stale path errors after changing a custom binary path.
                        entry.last_live_fetch = None;
                        entry.last_error = None;
                        if !is_networked_provider(provider_id) {
                            entry.snapshot = None;
                        }
                    }
                }
            }
            if schedule_changed {
                guard.idle_streak = 0;
                guard.failure_streak = 0;
                guard.fast_recovery_pending = false;
                guard.refresh_gradient_level = 0;
                guard.next_refresh_utc = None;
                guard.schedule_epoch = guard.schedule_epoch.wrapping_add(1);
            }
            if tray_tokens_changed && tray_tokens_enabled {
                guard.tray_token_epoch = guard.tray_token_epoch.wrapping_add(1);
            }
            if alert_changed {
                guard.alert_tracker.reset();
            }
            let theme_epoch = if theme_changed {
                guard.theme_epoch = guard.theme_epoch.wrapping_add(1);
                Some(guard.theme_epoch)
            } else {
                None
            };
            (
                schedule_changed || (tray_tokens_changed && tray_tokens_enabled),
                lang_changed,
                pinned_changed,
                hide_dock_icon_changed,
                notify_updater,
                theme_epoch,
            )
        };
        (
            pinned_val,
            hide_dock_icon_val,
            notify_workers,
            lang_changed,
            pinned_changed,
            hide_dock_icon_changed,
            notify_updater,
            theme_epoch,
        )
    };

    if notify_workers {
        state.inner.1.notify_all();
    }
    if notify_updater {
        let _ = state.update_check_tx.try_send(());
    }

    if lang_changed && !cfg!(target_os = "linux") {
        let lang = state.effective_lang();
        if let Some(tray) = app.tray_by_id(TRAY_ID) {
            if let Ok(menu) = build_tray_menu(&app, lang, &[]) {
                let _ = tray.set_menu(Some(menu));
            }
        }
        #[cfg(target_os = "macos")]
        if let Ok(app_menu) = build_macos_app_menu(&app, lang) {
            let _ = app.set_menu(app_menu);
        }
    }

    if hide_dock_icon_changed {
        apply_dock_taskbar_policy(&app, hide_dock_icon_val, pinned_val, true);
    }

    if pinned_changed {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.set_always_on_top(pinned_val);
            macos_window::configure_main_window(&window, hide_dock_icon_val, pinned_val);
        }
    }

    // Apply native theme & refresh OS observed_system_theme on the main thread BEFORE
    // broadcasting or returning AppStateSnapshot so callers never observe a stale
    // resolved_theme snapshot.
    if let Some(epoch) = theme_epoch {
        apply_app_theme_on_main_thread(&app, state.inner(), epoch).await;
    }

    let emitted = emit_state(&app, state.inner());
    for &provider_id in ALL_PROVIDERS {
        maybe_bootstrap_local_only_provider(&app, state.inner(), provider_id);
    }
    Ok(emitted)
}

#[tauri::command]
fn get_cached_token_usage(provider: Option<String>) -> Option<LocalTokenUsageReport> {
    storage::load_cached_token_usage_for(provider.as_deref())
}

#[derive(serde::Serialize)]
struct ExtraAgentView {
    id: String,
    name: String,
    path: String,
    enabled: bool,
    configured: bool,
    events: u64,
    tokens: u64,
}

/// 自定义 Agent 列表：配置里的条目 + Agent Meter 已识别但未登记的来源。
#[tauri::command]
fn list_extra_agents() -> Vec<ExtraAgentView> {
    let stats: std::collections::HashMap<String, (u64, u64)> =
        extra_usage::discovered_custom_sources()
            .into_iter()
            .map(|(id, events, tokens)| (id, (events, tokens)))
            .collect();
    let configured = extra_usage::load_custom_agents();
    let unconfigured_means_all = configured.is_empty();
    let mut out: Vec<ExtraAgentView> = configured
        .iter()
        .map(|a| {
            let (events, tokens) = stats.get(&a.id).copied().unwrap_or((0, 0));
            ExtraAgentView {
                id: a.id.clone(),
                name: if a.name.trim().is_empty() {
                    a.id.clone()
                } else {
                    a.name.clone()
                },
                path: a.path.clone(),
                enabled: a.enabled,
                configured: true,
                events,
                tokens,
            }
        })
        .collect();
    for (id, (events, tokens)) in stats {
        if configured.iter().any(|a| a.id == id) {
            continue;
        }
        out.push(ExtraAgentView {
            id: id.clone(),
            name: id,
            path: String::new(),
            enabled: unconfigured_means_all,
            configured: false,
            events,
            tokens,
        });
    }
    out.sort_by(|a, b| b.tokens.cmp(&a.tokens).then(a.name.cmp(&b.name)));
    out
}

#[tauri::command]
fn upsert_extra_agent(
    id: String,
    name: String,
    path: String,
    enabled: bool,
) -> Result<(), String> {
    let mut list = extra_usage::load_custom_agents();
    let trimmed = id.trim().to_string();
    if trimmed.is_empty() {
        return Err("Agent 标识不能为空".to_string());
    }
    match list.iter_mut().find(|a| a.id == trimmed) {
        Some(a) => {
            a.name = name;
            a.path = path;
            a.enabled = enabled;
        }
        None => list.push(extra_usage::CustomAgent {
            id: trimmed,
            name,
            path,
            enabled,
        }),
    }
    extra_usage::save_custom_agents(&list)
}

#[tauri::command]
fn remove_extra_agent(id: String) -> Result<(), String> {
    let mut list = extra_usage::load_custom_agents();
    list.retain(|a| a.id != id);
    extra_usage::save_custom_agents(&list)
}

#[tauri::command]
async fn get_local_token_usage(
    app: AppHandle,
    state: State<'_, AppStateHandle>,
    token_index: State<'_, TokenIndexManager>,
    provider: Option<String>,
    force: Option<bool>,
) -> Result<LocalTokenUsageReport, String> {
    let state_handle = state.inner().clone();
    let index_mgr = token_index.inner().clone();
    let force_sync = force.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        let (report, should_save) =
            index_mgr.local_token_usage(provider.as_deref(), force_sync);
        if should_save {
            storage::save_cached_token_usage_for(&report.provider_filter, &report);
        }
        if report.provider_filter == "all" {
            let today_ymd = report
                .today
                .daily
                .last()
                .map(|d| d.date.clone())
                .unwrap_or_else(local_today_ymd);
            sync_today_totals_from_scan(
                &app,
                &state_handle,
                today_ymd,
                report.today.totals.clone(),
            );
        }
        report
    })
    .await
    .map_err(|e| format!("Local token scan task failed: {e}"))
}

#[tauri::command]
async fn scan_token_usage(
    app: AppHandle,
    state: State<'_, AppStateHandle>,
    token_index: State<'_, TokenIndexManager>,
    provider: Option<String>,
    force: Option<bool>,
) -> Result<LocalTokenUsageReport, String> {
    get_local_token_usage(app, state, token_index, provider, force).await
}

#[tauri::command]
async fn get_token_usage_range(
    token_index: State<'_, TokenIndexManager>,
    provider: Option<String>,
    days: Option<i64>,
    force: Option<bool>,
) -> Result<LocalTokenRangeReport, String> {
    let index_mgr = token_index.inner().clone();
    let force_sync = force.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        index_mgr.range_token_usage(provider.as_deref(), days, force_sync)
    })
    .await
    .map_err(|e| format!("Token range scan task failed: {e}"))
}

#[tauri::command]
async fn get_cached_request_metrics(
    metrics: State<'_, RequestMetricsManager>,
    query: Option<RequestMetricsQuery>,
) -> Result<Option<RequestMetricsReport>, String> {
    let mgr = metrics.inner().clone();
    let req = query.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || mgr.query_cached(&req))
        .await
        .map_err(|e| format!("Cached request metrics read failed: {e}"))?
}

#[tauri::command]
async fn get_request_metrics(
    metrics: State<'_, RequestMetricsManager>,
    query: Option<RequestMetricsQuery>,
) -> Result<RequestMetricsReport, String> {
    let mgr = metrics.inner().clone();
    let req = query.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || mgr.query(&req))
        .await
        .map_err(|e| format!("Request metrics scan task failed: {e}"))?
}

#[tauri::command]
fn get_cached_heatmap_usage() -> Option<CachedHeatmapUsage> {
    storage::load_cached_heatmap_usage()
}

#[tauri::command]
async fn get_heatmap_token_usage(
    app: AppHandle,
    state: State<'_, AppStateHandle>,
    token_index: State<'_, TokenIndexManager>,
    force: Option<bool>,
) -> Result<HeatmapUsageReport, String> {
    let state_handle = state.inner().clone();
    let index_mgr = token_index.inner().clone();
    let force_sync = force.unwrap_or(false);
    tauri::async_runtime::spawn_blocking(move || {
        let app_for_progress = app.clone();
        let (report, should_save) = index_mgr.heatmap_token_usage(force_sync, move |progress| {
            let _ = app_for_progress.emit_to("main", "heatmap-scan-progress", &progress);
        });
        if should_save {
            storage::save_cached_heatmap_usage(&report);
        }
        if let Some(today_pt) = report.daily.last() {
            sync_today_totals_from_scan(
                &app,
                &state_handle,
                report.today.clone(),
                today_pt.totals.clone(),
            );
        }
        report
    })
    .await
    .map_err(|e| format!("Heatmap token scan task failed: {e}"))
}

const MAX_SHARE_PNG_BYTES: usize = 20 * 1024 * 1024;
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn decode_base64_bytes(input: &str) -> Result<Vec<u8>, String> {
    let trimmed = input
        .trim()
        .strip_prefix("data:image/png;base64,")
        .unwrap_or(input.trim());
    let mut out = Vec::with_capacity((trimmed.len() / 4) * 3);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    let mut padding_seen = false;

    for b in trimmed.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            padding_seen = true;
            continue;
        }
        if padding_seen {
            return Err("Invalid base64 padding".to_string());
        }
        let val: u32 = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => return Err("Invalid base64 character".to_string()),
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
            if out.len() > MAX_SHARE_PNG_BYTES {
                return Err("PNG image exceeds maximum allowed size".to_string());
            }
        }
    }
    Ok(out)
}

fn decode_and_validate_png(png_base64: &str) -> Result<Vec<u8>, String> {
    let bytes = decode_base64_bytes(png_base64)?;
    if bytes.len() < PNG_MAGIC.len() || &bytes[..PNG_MAGIC.len()] != PNG_MAGIC {
        return Err("Invalid PNG image payload".to_string());
    }
    Ok(bytes)
}

fn sanitize_share_filename(raw: &str) -> String {
    let mut stem = String::new();
    let trimmed = raw
        .trim()
        .strip_suffix(".png")
        .or_else(|| raw.trim().strip_suffix(".PNG"))
        .unwrap_or(raw.trim());
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            stem.push(ch);
            if stem.len() >= 64 {
                break;
            }
        }
    }
    let clean = stem.trim_matches(|c| c == '-' || c == '_');
    if clean.is_empty() {
        "vibebar-usage".to_string()
    } else {
        clean.to_string()
    }
}

struct TempFileGuard(std::path::PathBuf);
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[tauri::command]
async fn copy_png_to_clipboard(png_base64: String) -> Result<(), String> {
    let bytes = decode_and_validate_png(&png_base64)?;
    tauri::async_runtime::spawn_blocking(move || {
        use std::sync::atomic::{AtomicU64, Ordering};
        static CLIP_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = CLIP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = std::env::temp_dir().join(format!(
            "vibebar-clip-{}-{seq}.png",
            std::process::id()
        ));
        std::fs::write(&tmp_path, &bytes)
            .map_err(|e| format!("Failed to stage clipboard PNG: {e}"))?;
        let _guard = TempFileGuard(tmp_path.clone());

        #[cfg(target_os = "macos")]
        {
            let status = std::process::Command::new("osascript")
                .args([
                    "-e",
                    "on run argv",
                    "-e",
                    "set the clipboard to (read (POSIX file (item 1 of argv)) as «class PNGf»)",
                    "-e",
                    "end run",
                    "--",
                ])
                .arg(&tmp_path)
                .status()
                .map_err(|e| format!("Failed to invoke macOS clipboard: {e}"))?;
            if !status.success() {
                return Err("macOS clipboard copy returned non-zero status".to_string());
            }
            Ok(())
        }

        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let script = "Add-Type -AssemblyName System.Windows.Forms; \
                Add-Type -AssemblyName System.Drawing; \
                $img = [System.Drawing.Image]::FromFile($env:VIBEBAR_CLIP_PNG); \
                try { [System.Windows.Forms.Clipboard]::SetImage($img) } finally { $img.Dispose() }";
            let status = std::process::Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-STA", "-Command", script])
                .env("VIBEBAR_CLIP_PNG", &tmp_path)
                .creation_flags(CREATE_NO_WINDOW)
                .status()
                .map_err(|e| format!("Failed to invoke Windows clipboard: {e}"))?;
            if !status.success() {
                return Err("Windows clipboard copy returned non-zero status".to_string());
            }
            Ok(())
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let wl = linux_env::host_command("wl-copy")
                .args(["--type", "image/png"])
                .stdin(
                    std::fs::File::open(&tmp_path)
                        .map_err(|e| format!("Failed to reopen PNG: {e}"))?,
                )
                .status();
            if matches!(wl, Ok(s) if s.success()) {
                return Ok(());
            }
            let xclip = linux_env::host_command("xclip")
                .args(["-selection", "clipboard", "-t", "image/png", "-i"])
                .arg(&tmp_path)
                .status()
                .map_err(|e| format!("Clipboard tool (wl-copy/xclip) unavailable: {e}"))?;
            if !xclip.success() {
                return Err("xclip clipboard copy failed".to_string());
            }
            Ok(())
        }
    })
    .await
    .map_err(|e| format!("Clipboard task failed: {e}"))?
}

#[tauri::command]
async fn save_share_png(png_base64: String, filename: String) -> Result<String, String> {
    let bytes = decode_and_validate_png(&png_base64)?;
    let stem = sanitize_share_filename(&filename);
    tauri::async_runtime::spawn_blocking(move || {
        let dir = dirs::download_dir()
            .or_else(dirs::desktop_dir)
            .or_else(dirs::home_dir)
            .ok_or_else(|| "Unable to resolve Downloads directory".to_string())?;
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed to access Downloads directory: {e}"))?;

        let mut target = dir.join(format!("{stem}.png"));
        if target.exists() {
            for idx in 2..=999u32 {
                let candidate = dir.join(format!("{stem}-{idx}.png"));
                if !candidate.exists() {
                    target = candidate;
                    break;
                }
            }
        }
        let tmp = target.with_file_name(format!(
            ".{}.{}.tmp",
            target
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("share.png"),
            std::process::id()
        ));
        std::fs::write(&tmp, &bytes).map_err(|e| format!("Failed to write PNG: {e}"))?;
        if let Err(e) = std::fs::rename(&tmp, &target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("Failed to finalize PNG file: {e}"));
        }
        Ok(target.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| format!("Save PNG task failed: {e}"))?
}

fn open_external_url(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("Failed to open browser: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Failed to open browser: {e}"))?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        linux_env::host_command("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("Failed to open browser: {e}"))?;
        Ok(())
    }
}

#[tauri::command]
fn open_github_repo() -> Result<(), String> {
    open_external_url(GITHUB_REPO_URL)
}

#[tauri::command]
fn open_release_page() -> Result<(), String> {
    open_external_url(GITHUB_RELEASES_LATEST_URL)
}

#[tauri::command]
async fn inspect_cli_session_retention() -> Result<Vec<retention_audit::CliRetentionStatus>, String> {
    tauri::async_runtime::spawn_blocking(retention_audit::inspect_cli_session_retention)
        .await
        .map_err(|e| format!("CLI retention inspection task failed: {e}"))
}

#[tauri::command]
async fn open_cli_retention_settings(cli_id: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        retention_audit::open_cli_retention_settings_in_os(&cli_id)
    })
    .await
    .map_err(|e| format!("Open CLI retention settings task failed: {e}"))?
}

fn provider_install_url(provider: &str, lang: &str) -> &'static str {
    let is_zh = lang.trim().to_ascii_lowercase().starts_with("zh");
    match storage::normalize_provider(provider) {
        PROVIDER_ANTIGRAVITY => "https://antigravity.google/download",
        PROVIDER_CODEX => "https://developers.openai.com/codex/cli",
        PROVIDER_CLAUDE => {
            if is_zh {
                "https://code.claude.com/docs/zh-CN/quickstart"
            } else {
                "https://code.claude.com/docs/en/quickstart"
            }
        }
        PROVIDER_GROK => "https://grok.com/build",
        PROVIDER_KIMI => {
            if is_zh {
                "https://www.kimi.com/code/docs/kimi-code-cli/guides/getting-started"
            } else {
                "https://www.kimi.com/code/docs/en/kimi-code-cli/guides/getting-started"
            }
        }
        PROVIDER_MINIMAX => "https://github.com/MiniMax-AI/cli",
        PROVIDER_CODEBUDDY => {
            if is_zh {
                "https://www.codebuddy.cn/docs/cli/quickstart"
            } else {
                "https://www.codebuddy.ai/docs/cli/quickstart"
            }
        }
        PROVIDER_QODER => {
            if is_zh {
                "https://docs.qoder.cn/cli/quick-start"
            } else {
                "https://docs.qoder.com/cli/quick-start"
            }
        }
        PROVIDER_TRAE => {
            if is_zh {
                "https://docs.trae.cn/"
            } else {
                "https://docs.trae.ai/"
            }
        }
        PROVIDER_COMMANDCODE => "https://commandcode.ai/docs/quickstart",
        _ => "https://antigravity.google/download",
    }
}

#[tauri::command]
fn open_provider_install_page(
    state: State<'_, AppStateHandle>,
    provider: String,
    lang: Option<String>,
) -> Result<(), String> {
    let effective_lang = lang
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| state.effective_lang());
    open_external_url(provider_install_url(&provider, effective_lang))
}

#[tauri::command]
async fn get_update_status(
    app: AppHandle,
    state: State<'_, AppStateHandle>,
    updater: State<'_, UpdateManager>,
) -> Result<UpdateStatusSnapshot, String> {
    let skipped = state
        .inner
        .0
        .lock()
        .unwrap()
        .settings
        .skipped_update_version
        .clone();
    let manager = updater.inner().clone();
    Ok(manager.snapshot_async(&app, skipped.as_deref()).await)
}

#[tauri::command]
async fn check_for_updates(
    app: AppHandle,
    state: State<'_, AppStateHandle>,
    updater: State<'_, UpdateManager>,
) -> Result<UpdateStatusSnapshot, String> {
    let (proxy_mode, custom_proxy, skipped) = {
        let guard = state.inner.0.lock().unwrap();
        (
            guard.settings.update_proxy_mode.clone(),
            guard.settings.update_custom_proxy.clone(),
            guard.settings.skipped_update_version.clone(),
        )
    };
    let manager = updater.inner().clone();
    Ok(manager
        .check_for_updates(&app, &proxy_mode, custom_proxy.as_deref(), skipped.as_deref())
        .await)
}

#[tauri::command]
async fn download_and_install_update(
    app: AppHandle,
    state: State<'_, AppStateHandle>,
    updater: State<'_, UpdateManager>,
) -> Result<UpdateStatusSnapshot, String> {
    let (proxy_mode, custom_proxy, skipped) = {
        let guard = state.inner.0.lock().unwrap();
        (
            guard.settings.update_proxy_mode.clone(),
            guard.settings.update_custom_proxy.clone(),
            guard.settings.skipped_update_version.clone(),
        )
    };
    let manager = updater.inner().clone();
    manager
        .download_and_install(&app, &proxy_mode, custom_proxy.as_deref(), skipped.as_deref())
        .await
}

#[tauri::command]
async fn test_quota_alert(
    app: AppHandle,
    state: State<'_, AppStateHandle>,
) -> Result<(), String> {
    let payload = {
        let mut guard = state.inner.0.lock().unwrap();
        let lang = resolve_language(&guard.settings.language, detect_system_language());
        let theme = guard.settings.theme.clone();
        let resolved_theme = guard.effective_theme();
        let thresholds = guard.settings.alert_thresholds.clone();
        let active_provider = guard.settings.active_provider.clone();
        guard.alert_tracker.build_test_payload_for(
            &active_provider,
            &thresholds,
            lang,
            &theme,
            &resolved_theme,
        )
    };
    let state_handle = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        dispatch_quota_alert(&app, &state_handle, payload);
    })
    .await
    .map_err(|e| format!("Alert dispatch task failed: {e}"))?;
    Ok(())
}

#[tauri::command]
fn get_pending_alert(state: State<'_, AppStateHandle>) -> Option<QuotaAlertPayload> {
    let guard = state.inner.0.lock().unwrap();
    guard.pending_toast_alert.clone().map(|mut payload| {
        payload.theme = guard.settings.theme.clone();
        payload.resolved_theme = guard.effective_theme();
        payload
    })
}

#[tauri::command]
fn get_tray_hover_preview(state: State<'_, AppStateHandle>) -> Option<TrayHoverPreviewPayload> {
    let guard = state.inner.0.lock().unwrap();
    let theme = guard.settings.theme.clone();
    let resolved_theme = guard.effective_theme();
    guard.pending_hover_preview.clone().map(|mut p| {
        p.theme = theme;
        p.resolved_theme = resolved_theme;
        p
    })
}

#[tauri::command]
fn show_tray_hover_window(app: AppHandle, state: State<'_, AppStateHandle>, seq: Option<u64>) {
    let app_clone = app.clone();
    let state_clone = state.inner().clone();
    run_toast_op_on_main_thread(&app, move || {
        let main_visible = app_clone
            .get_webview_window("main")
            .map(|w| is_main_window_effectively_visible_here(&w))
            .unwrap_or(false);
        let (allowed, tray_rect, other_count, active_seq, resolved_theme) = {
            let guard = state_clone.inner.0.lock().unwrap();
            let ok = guard.tray_hover.should_reveal_window(seq, main_visible);
            let others = guard
                .pending_hover_preview
                .as_ref()
                .map(|p| p.other_providers.len())
                .unwrap_or(0);
            (
                ok,
                guard.tray_hover.tray_rect,
                others,
                guard.tray_hover.active_seq,
                guard.effective_theme(),
            )
        };
        if !allowed {
            return;
        }
        if let Some(win) = app_clone.get_webview_window(HOVER_PREVIEW_WINDOW_LABEL) {
            macos_window::configure_toast_window(&win);
            let hover_bg = main_window_bg_color(&resolved_theme);
            #[cfg(target_os = "macos")]
            macos_window::apply_toast_window_theme_chrome(
                &win,
                (hover_bg.0, hover_bg.1, hover_bg.2),
            );
            #[cfg(not(target_os = "macos"))]
            let _ = win.set_background_color(Some(hover_bg));
            position_hover_preview_window(&app_clone, &win, tray_rect, other_count);
            macos_window::reveal_toast_window(&win);
            #[cfg(target_os = "macos")]
            if let Some(active_seq) = active_seq {
                start_macos_hover_watchdog(app_clone.clone(), state_clone.clone(), active_seq);
            }
            #[cfg(not(target_os = "macos"))]
            let _ = active_seq;
        }
    });
}

#[tauri::command]
fn set_tray_hover_card_hovered(app: AppHandle, state: State<'_, AppStateHandle>, hovered: bool) {
    let action = {
        let mut guard = state.inner.0.lock().unwrap();
        if hovered {
            guard.tray_hover.on_card_enter()
        } else {
            guard.tray_hover.on_card_leave()
        }
    };
    schedule_hover_action(&app, state.inner(), action);
}

#[tauri::command]
fn open_main_from_hover_preview(app: AppHandle, state: State<'_, AppStateHandle>) {
    let tray_rect = state.inner.0.lock().unwrap().tray_hover.tray_rect;
    dismiss_tray_hover_preview(&app, state.inner(), true);
    if app.get_webview_window("main").is_some() {
        reveal_main_window(&app, state.inner(), true, tray_rect);
        let active_provider = state
            .inner
            .0
            .lock()
            .unwrap()
            .settings
            .active_provider
            .clone();
        maybe_self_heal_errored_provider(&app, state.inner(), &active_provider);
    }
}

#[tauri::command]
fn show_alert_toast_window(
    app: AppHandle,
    state: State<'_, AppStateHandle>,
    seq: Option<u64>,
) {
    let app_clone = app.clone();
    let state_clone = state.inner().clone();
    run_toast_op_on_main_thread(&app, move || {
        let main_visible = app_clone
            .get_webview_window("main")
            .map(|w| is_main_window_effectively_visible_here(&w))
            .unwrap_or(false);
        let pending_seq = state_clone
            .inner
            .0
            .lock()
            .unwrap()
            .pending_toast_alert
            .as_ref()
            .map(|p| p.seq);
        if !macos_window::should_reveal_toast(pending_seq, seq, main_visible) {
            return;
        }

        if let Some(win) = app_clone.get_webview_window(TOAST_WINDOW_LABEL) {
            macos_window::configure_toast_window(&win);
            position_alert_toast(&win);
            macos_window::reveal_toast_window(&win);
        }
    });
}

#[tauri::command]
fn dismiss_alert_toast(app: AppHandle, state: State<'_, AppStateHandle>, seq: Option<u64>) {
    let hidden_seq = {
        let mut guard = state.inner.0.lock().unwrap();
        match (&guard.pending_toast_alert, seq) {
            (Some(pending), Some(s)) if pending.seq != s => return,
            (Some(pending), _) => {
                let s = pending.seq;
                guard.pending_toast_alert = None;
                Some(s)
            }
            (None, _) => seq,
        }
    };
    if app.get_webview_window(TOAST_WINDOW_LABEL).is_some() {
        let _ = app.emit_to(
            TOAST_WINDOW_LABEL,
            "quota-alert-toast-hide",
            ToastHidePayload { seq: hidden_seq },
        );
        hide_toast_window_if_cleared(&app, state.inner());
    }
}

#[tauri::command]
fn open_main_from_toast(app: AppHandle, state: State<'_, AppStateHandle>) {
    let alert_provider = {
        let guard = state.inner.0.lock().unwrap();
        guard
            .pending_toast_alert
            .as_ref()
            .and_then(|p| p.items.first())
            .map(|item| storage::normalize_provider(&item.provider).to_string())
    };
    if let Some(target_provider) = alert_provider {
        let _io_guard = state.settings_io_lock.lock().unwrap();
        let updated = {
            let guard = state.inner.0.lock().unwrap();
            if guard.settings.active_provider != target_provider {
                let mut candidate = guard.settings.clone();
                candidate.active_provider = target_provider;
                Some(candidate.sanitize())
            } else {
                None
            }
        };
        if let Some(clean) = updated {
            if storage::save_settings(&clean).is_ok() {
                state.inner.0.lock().unwrap().settings = clean;
                emit_state(&app, state.inner());
            }
        }
    }
    if app.get_webview_window("main").is_some() {
        reveal_main_window(&app, state.inner(), false, None);
        let _ = app.emit_to("main", "navigate-view", "models");
    } else {
        let seq = state.inner.0.lock().unwrap().pending_toast_alert.take().map(|p| p.seq);
        if app.get_webview_window(TOAST_WINDOW_LABEL).is_some() {
            let _ = app.emit_to(
                TOAST_WINDOW_LABEL,
                "quota-alert-toast-hide",
                ToastHidePayload { seq },
            );
            hide_toast_window_if_cleared(&app, state.inner());
        }
    }
}

#[tauri::command]
fn show_main_window(app: AppHandle, state: State<'_, AppStateHandle>, initial: Option<bool>) {
    let (should_skip, tray_available) = {
        let mut guard = state.inner.0.lock().unwrap();
        let skip = should_skip_initial_startup_reveal(
            initial.unwrap_or(false),
            &mut guard.start_hidden_pending,
        );
        (skip, guard.tray_available)
    };
    if should_skip {
        if !tray_available {
            if let Some(window) = app.get_webview_window("main") {
                restore_minimized(&window);
            }
        }
        return;
    }
    if let Some(window) = app.get_webview_window("main") {
        if !is_main_window_effectively_visible_here(&window) || !window.is_focused().unwrap_or(false)
        {
            reveal_main_window(&app, state.inner(), true, None);
        }
    }
}

#[tauri::command]
fn minimize_window(app: AppHandle, state: State<'_, AppStateHandle>) {
    minimize_main_window(&app, state.inner());
}

#[tauri::command]
fn hide_window(app: AppHandle, state: State<'_, AppStateHandle>) {
    hide_main_window(&app, state.inner());
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    app.exit(0);
}

pub fn run_statusline_capture_if_requested() -> bool {
    pty_quota::run_statusline_capture_if_requested()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "linux")]
    linux_env::prepare_desktop_path();

    let settings_existed = storage::settings_file_exists();
    let mut initial_settings = storage::load_settings();
    if !settings_existed {
        let agy_detected = detect_provider_binary(PROVIDER_ANTIGRAVITY, &initial_settings).is_some();
        let codex_detected = detect_provider_binary(PROVIDER_CODEX, &initial_settings).is_some();
        let claude_detected = detect_provider_binary(PROVIDER_CLAUDE, &initial_settings).is_some();
        let grok_detected = detect_provider_binary(PROVIDER_GROK, &initial_settings).is_some();
        let kimi_detected = detect_provider_binary(PROVIDER_KIMI, &initial_settings).is_some();
        let minimax_detected =
            detect_provider_binary(PROVIDER_MINIMAX, &initial_settings).is_some();
        let codebuddy_detected =
            detect_provider_binary(PROVIDER_CODEBUDDY, &initial_settings).is_some();
        let qoder_detected = detect_provider_binary(PROVIDER_QODER, &initial_settings).is_some()
            || qoder_quota::has_local_qoder_logs();
        let trae_detected = detect_provider_binary(PROVIDER_TRAE, &initial_settings).is_some()
            || trae_quota::has_local_trae_logs();
        let commandcode_detected =
            detect_provider_binary(PROVIDER_COMMANDCODE, &initial_settings).is_some()
                || commandcode_quota::has_local_commandcode_logs();
        initial_settings.hidden_providers = choose_initial_hidden_providers(
            grok_detected,
            kimi_detected,
            minimax_detected,
            codebuddy_detected,
            qoder_detected,
            trae_detected,
            commandcode_detected,
        );
        initial_settings.active_provider = choose_default_provider(
            false,
            &initial_settings.active_provider,
            agy_detected,
            codex_detected,
            claude_detected,
            grok_detected,
            kimi_detected,
            minimax_detected,
            codebuddy_detected,
            qoder_detected,
            trae_detected,
            commandcode_detected,
        )
        .to_string();
        initial_settings = initial_settings.sanitize();
    }

    let mut initial_providers = BTreeMap::new();
    for &provider_id in ALL_PROVIDERS {
        let cached = storage::load_cached_snapshot_for(provider_id);
        let cached_utc = cached
            .as_ref()
            .and_then(|s| DateTime::parse_from_rfc3339(&s.fetched_at).ok())
            .map(|dt| dt.with_timezone(&Utc));
        initial_providers.insert(
            provider_id.to_string(),
            ProviderRuntimeState {
                snapshot: cached,
                refreshing: false,
                last_error: None,
                cooldown_until: None,
                last_live_fetch: None,
                last_live_fetch_utc: cached_utc,
                last_attempt_utc: None,
            },
        );
    }

    let initial_pinned = initial_settings.pinned;
    let initial_hide_dock_icon = initial_settings.hide_dock_icon;
    let initial_theme = initial_settings.theme.clone();
    let started_from_autostart = autostart::has_autostart_arg(std::env::args());
    let initial_has_any_cache = initial_providers
        .iter()
        .filter(|(id, _)| !is_provider_hidden(&initial_settings, id))
        .any(|(_, p)| p.snapshot.is_some());
    let initial_auto_bootstrap =
        !initial_has_any_cache && initial_settings.refresh_mode != REFRESH_MODE_MANUAL;
    let initial_today_totals = storage::load_cached_token_usage_for(None).map(|report| {
        let today_ymd = report
            .today
            .daily
            .last()
            .map(|d| d.date.clone())
            .unwrap_or_else(local_today_ymd);
        (today_ymd, report.today.totals)
    });

    autostart::reconcile_stale_entry_if_needed();
    let initial_launch_at_login = autostart::is_enabled_or_false();

    let (shared, mut update_check_rx) = AppStateHandle::new(SharedState {
        providers: initial_providers,
        settings: initial_settings,
        // Leave None so `resolve_scheduler_anchor` naturally picks the stalest cached provider.
        last_auto_sweep_utc: None,
        has_positioned_main_window: false,
        start_hidden_pending: started_from_autostart,
        tray_available: !cfg!(target_os = "linux"),
        #[cfg(target_os = "linux")]
        last_tray_summary: None,
        last_focus_lost_at: None,
        schedule_epoch: 0,
        idle_streak: 0,
        failure_streak: 0,
        auto_sweep: AutoSweepTracker::default(),
        sweep_seq: 0,
        fast_recovery_pending: false,
        next_refresh_utc: None,
        refresh_gradient_level: 0,
        alert_tracker: AlertTracker::default(),
        toast_seq: 0,
        pending_toast_alert: None,
        today_totals: initial_today_totals,
        last_today_totals_scan_at: None,
        tray_token_epoch: 0,
        observed_system_theme: "light".to_string(),
        theme_epoch: 0,
        last_tray_render_plan: None,
        launch_at_login: initial_launch_at_login,
        tray_hover: TrayHoverController::default(),
        pending_hover_preview: None,
    });

    let token_index = TokenIndexManager::new_default();
    let token_index_setup = token_index.clone();
    let request_metrics = RequestMetricsManager::new_default();
    let request_metrics_setup = request_metrics.clone();
    let update_manager = UpdateManager::default();
    let update_manager_setup = update_manager.clone();

    let state_for_single_instance = shared.clone();
    let state_for_run = shared.clone();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(move |app, argv, _cwd| {
            if autostart::has_autostart_arg(argv.iter()) {
                return;
            }
            let app_clone = app.clone();
            let state_clone = state_for_single_instance.clone();
            let _ = app.run_on_main_thread(move || {
                reveal_main_window(&app_clone, &state_clone, true, None);
            });
        }))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(shared.clone())
        .manage(token_index)
        .manage(replay::ReplayControl::default())
        .manage(replay::ReplayVideo::default())
        .manage(request_metrics)
        .manage(update_manager)
        .setup(move |app| {
            // Standalone desktop app by default (visible in Dock / Taskbar), with optional
            // "Hide Dock / Taskbar Icon" menu-bar/tray-only mode.
            #[cfg(target_os = "macos")]
            {
                let policy = if initial_hide_dock_icon {
                    tauri::ActivationPolicy::Accessory
                } else {
                    tauri::ActivationPolicy::Regular
                };
                app.set_activation_policy(policy);
                if let Ok(app_menu) = build_macos_app_menu(app, shared.effective_lang()) {
                    let _ = app.set_menu(app_menu);
                }
                let state_for_app_menu = shared.clone();
                app.on_menu_event(move |app_handle, event| match event.id.as_ref() {
                    "app_show" => {
                        reveal_main_window(app_handle, &state_for_app_menu, true, None);
                    }
                    "app_minimize" => {
                        minimize_main_window(app_handle, &state_for_app_menu);
                    }
                    "app_close_to_tray" => {
                        hide_main_window(app_handle, &state_for_app_menu);
                    }
                    _ => {}
                });
            }

            if let Some(window) = app.get_webview_window("main") {
                // 1. Read the genuine OS theme BEFORE calling `set_theme(...)`.
                if let Ok(os_theme) = window.theme() {
                    shared.inner.0.lock().unwrap().observed_system_theme =
                        tauri_theme_to_str(os_theme).to_string();
                }
                // 2. Apply initial app-level theme via AppHandle::set_theme.
                app.handle().set_theme(parse_tauri_theme(&initial_theme));
                // 3. Sync main window background / rounded layer chrome immediately before first reveal.
                let resolved_initial_theme = shared.effective_theme();
                let main_bg = main_window_bg_color(&resolved_initial_theme);
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = window.set_background_color(Some(main_bg));
                    // Keep out of taskbar while still hidden at startup (especially `--autostart`);
                    // `reveal_main_window_native` restores taskbar visibility on reveal.
                    let _ = window.set_skip_taskbar(true);
                }

                let _ = window.set_always_on_top(initial_pinned);
                macos_window::configure_main_window(&window, initial_hide_dock_icon, initial_pinned);
                #[cfg(target_os = "macos")]
                macos_window::apply_main_window_theme_chrome(
                    &window,
                    (main_bg.0, main_bg.1, main_bg.2),
                );
                let state_for_window = shared.clone();
                let win_clone = window.clone();
                window.on_window_event(move |event| match event {
                    WindowEvent::ThemeChanged(new_theme) => {
                        let next_observed = tauri_theme_to_str(*new_theme);
                        let action = {
                            let mut guard = state_for_window.inner.0.lock().unwrap();
                            let action = decide_window_theme_changed_action(
                                &guard.settings.theme,
                                &guard.observed_system_theme,
                                next_observed,
                                cfg!(target_os = "linux"),
                            );
                            match &action {
                                WindowThemeChangedAction::ApplySystem(resolved) => {
                                    guard.observed_system_theme = resolved.clone();
                                }
                                WindowThemeChangedAction::ReassertLocked {
                                    observed_system, ..
                                } => {
                                    guard.observed_system_theme = observed_system.clone();
                                }
                                WindowThemeChangedAction::Noop => {}
                            }
                            action
                        };
                        match action {
                            WindowThemeChangedAction::ApplySystem(resolved) => {
                                let app_handle = win_clone.app_handle();
                                apply_window_theme_backgrounds(app_handle, &resolved);
                                emit_state(app_handle, &state_for_window);
                            }
                            WindowThemeChangedAction::ReassertLocked { locked_pref, .. } => {
                                let app_handle = win_clone.app_handle();
                                app_handle.set_theme(parse_tauri_theme(&locked_pref));
                                apply_window_theme_backgrounds(app_handle, &locked_pref);
                            }
                            WindowThemeChangedAction::Noop => {}
                        }
                    }
                    WindowEvent::CloseRequested { api, .. } => {
                        api.prevent_close();
                        hide_main_window(win_clone.app_handle(), &state_for_window);
                    }
                    WindowEvent::Focused(true) => {
                        state_for_window.inner.0.lock().unwrap().last_focus_lost_at = None;
                    }
                    WindowEvent::Focused(false) => {
                        if win_clone.is_visible().unwrap_or(false) {
                            state_for_window.inner.0.lock().unwrap().last_focus_lost_at =
                                Some(Instant::now());
                        }
                    }
                    _ => {}
                });
            } else {
                app.handle().set_theme(parse_tauri_theme(&initial_theme));
            }

            // Build native system tray icon + localized context menu
            let menu = build_tray_menu(app, shared.effective_lang(), &[]);

            // macOS uses monochrome template icon (auto-inverts for light/dark menu bar);
            // Windows & Linux use dark-backed colored icon so it stays visible on light taskbars.
            #[cfg(target_os = "macos")]
            let tray_bytes: &[u8] = include_bytes!("../icons/tray-icon.png");
            #[cfg(not(target_os = "macos"))]
            let tray_bytes: &[u8] = include_bytes!("../icons/32x32.png");

            let tray_image = Image::from_bytes(tray_bytes)
                .unwrap_or_else(|_| app.default_window_icon().unwrap().clone());

            let state_for_menu = shared.clone();
            let state_for_click = shared.clone();
            let builder = TrayIconBuilder::with_id(TRAY_ID)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, event| {
                    dismiss_tray_hover_preview(app, &state_for_menu, true);
                    match event.id.as_ref() {
                        "toggle" => {
                            toggle_main_window(app, &state_for_menu, None);
                        }
                        "refresh" => {
                            let active = state_for_menu
                                .inner
                                .0
                                .lock()
                                .unwrap()
                                .settings
                                .active_provider
                                .clone();
                            wake_tray_token_watcher(&state_for_menu);
                            trigger_refresh_provider(
                                app.clone(),
                                state_for_menu.clone(),
                                &active,
                                RefreshOrigin::Manual,
                            );
                        }
                        "refresh_all" => {
                            wake_tray_token_watcher(&state_for_menu);
                            trigger_refresh_all_detected(app.clone(), state_for_menu.clone(), true);
                        }
                        "quit" => app.exit(0),
                        _ => {}
                    }
                })
                .on_tray_icon_event(move |tray, event| {
                    #[cfg(target_os = "windows")]
                    let expected_state = MouseButtonState::Down;
                    #[cfg(not(target_os = "windows"))]
                    let expected_state = MouseButtonState::Up;

                    let app = tray.app_handle();
                    match event {
                        TrayIconEvent::Click {
                            button,
                            button_state,
                            rect,
                            ..
                        } => {
                            dismiss_tray_hover_preview(app, &state_for_click, true);
                            if button == MouseButton::Left && button_state == expected_state {
                                toggle_main_window(app, &state_for_click, Some(rect));
                            }
                        }
                        TrayIconEvent::Enter { rect, .. } => {
                            let main_visible = app
                                .get_webview_window("main")
                                .map(|w| is_main_window_effectively_visible_here(&w))
                                .unwrap_or(false);
                            let action = state_for_click
                                .inner
                                .0
                                .lock()
                                .unwrap()
                                .tray_hover
                                .on_tray_enter(Instant::now(), main_visible, rect);
                            schedule_hover_action(app, &state_for_click, action);
                        }
                        TrayIconEvent::Move { rect, .. } => {
                            let main_visible = app
                                .get_webview_window("main")
                                .map(|w| is_main_window_effectively_visible_here(&w))
                                .unwrap_or(false);
                            let action = state_for_click
                                .inner
                                .0
                                .lock()
                                .unwrap()
                                .tray_hover
                                .on_tray_move(Instant::now(), main_visible, rect);
                            schedule_hover_action(app, &state_for_click, action);
                        }
                        TrayIconEvent::Leave { .. } => {
                            let action = state_for_click
                                .inner
                                .0
                                .lock()
                                .unwrap()
                                .tray_hover
                                .on_tray_leave();
                            schedule_hover_action(app, &state_for_click, action);
                        }
                        _ => {}
                    }
                });

            #[cfg(target_os = "linux")]
            let builder = builder.title("VibeBar");

            #[cfg(target_os = "macos")]
            let builder = builder.icon_templated(tray_image);
            #[cfg(not(target_os = "macos"))]
            let builder = builder.icon(tray_image);

            let tray = menu.and_then(|menu| builder.menu(&menu).build(app));
            #[cfg(not(target_os = "linux"))]
            tray?;
            #[cfg(target_os = "linux")]
            match tray {
                Ok(_) => watch_linux_tray(app.handle().clone(), shared.clone()),
                Err(err) => eprintln!("System tray unavailable, using the taskbar: {err}"),
            }
            update_tray_appearance(app.handle(), &shared);
            if initial_auto_bootstrap {
                let _ = trigger_refresh_all_detected(app.handle().clone(), shared.clone(), false);
            } else {
                for &provider_id in ALL_PROVIDERS {
                    maybe_bootstrap_local_only_provider(app.handle(), &shared, provider_id);
                }
            }
            start_low_freq_scheduler(app.handle().clone(), shared.clone());
            start_tray_token_watcher(app.handle().clone(), shared.clone(), token_index_setup.clone());

            // Gentle background warmup for request-metrics SQLite index after initial launch settles
            // so opening the Requests tab for the first time responds immediately from warm cache.
            let warm_metrics = request_metrics_setup.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(3));
                warm_metrics.warm_sync();
            });

            // Gentle background update check: wait 20s after launch, retry once in 5m on
            // initial network error, then every 12 hours (or immediately when user enables
            // auto-check or changes update proxy settings).
            let auto_update_app = app.handle().clone();
            let auto_update_state = shared.clone();
            let auto_update_mgr = update_manager_setup.clone();
            tauri::async_runtime::spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(20), update_check_rx.recv()).await;
                let mut startup_retry_done = false;
                loop {
                    let (enabled, proxy_mode, custom_proxy, skipped) = {
                        let guard = auto_update_state.inner.0.lock().unwrap();
                        (
                            guard.settings.auto_check_updates,
                            guard.settings.update_proxy_mode.clone(),
                            guard.settings.update_custom_proxy.clone(),
                            guard.settings.skipped_update_version.clone(),
                        )
                    };
                    let mut wait_dur = Duration::from_secs(12 * 3600);
                    if enabled {
                        let snap = auto_update_mgr
                            .check_for_updates_silent(
                                &auto_update_app,
                                &proxy_mode,
                                custom_proxy.as_deref(),
                                skipped.as_deref(),
                            )
                            .await;
                        if snap.last_error.is_some() && !startup_retry_done {
                            startup_retry_done = true;
                            wait_dur = Duration::from_secs(5 * 60);
                        } else {
                            startup_retry_done = true;
                        }
                    }
                    let _ = tokio::time::timeout(wait_dur, update_check_rx.recv()).await;
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            get_cached_token_usage,
            get_local_token_usage,
            list_extra_agents,
            upsert_extra_agent,
            remove_extra_agent,
            get_token_usage_range,
            refresh_quota,
            refresh_all_quotas,
            set_active_provider,
            scan_token_usage,
            get_cached_heatmap_usage,
            get_heatmap_token_usage,
            get_cached_request_metrics,
            get_request_metrics,
            copy_png_to_clipboard,
            save_share_png,
            replay::build_replay,
            replay::cancel_replay,
            replay::save_replay_video,
            replay::reveal_replay_video,
            update_settings,
            get_launch_at_login,
            set_launch_at_login,
            test_quota_alert,
            get_pending_alert,
            get_tray_hover_preview,
            show_tray_hover_window,
            set_tray_hover_card_hovered,
            open_main_from_hover_preview,
            show_alert_toast_window,
            dismiss_alert_toast,
            open_main_from_toast,
            open_github_repo,
            open_release_page,
            open_provider_install_page,
            inspect_cli_session_retention,
            open_cli_retention_settings,
            get_update_status,
            check_for_updates,
            download_and_install_update,
            show_main_window,
            minimize_window,
            hide_window,
            quit_app
        ])
        .build(tauri::generate_context!())
        .expect("error while building VibeBar");

    app.run(move |app_handle, event| {
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = event {
            reveal_main_window(app_handle, &state_for_run, true, None);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (app_handle, event, &state_for_run);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty_quota::{QuotaGroup, QuotaWindow};

    fn make_snap(provider: &str, group_name: &str, five_h: Option<f64>, weekly: Option<f64>) -> QuotaSnapshot {
        QuotaSnapshot {
            provider: provider.to_string(),
            source: format!("official-{provider}-cli"),
            agy_binary: format!("/bin/{provider}"),
            cli_version: Some("1.0.0".to_string()),
            account: None,
            plan: None,
            fetched_at: Utc::now().to_rfc3339(),
            cached: false,
            groups: vec![QuotaGroup {
                name: group_name.to_string(),
                models: vec![],
                weekly: weekly.map(|rem| QuotaWindow {
                    remaining_percent: rem,
                    used_percent: 100.0 - rem,
                    status_text: "Refreshes in 2d".to_string(),
                    resets_in: Some("2d".to_string()),
                }),
                five_hour: five_h.map(|rem| QuotaWindow {
                    remaining_percent: rem,
                    used_percent: 100.0 - rem,
                    status_text: "Refreshes in 2h".to_string(),
                    resets_in: Some("2h".to_string()),
                }),
            }],
        }
    }

    #[test]
    fn tray_summary_includes_weekly_only_groups() {
        let snap = make_snap(PROVIDER_ANTIGRAVITY, "GEMINI MODELS", None, Some(88.0));
        let (title, tooltip) = format_tray_summary(&snap);
        assert_eq!(title.as_deref(), Some(" 88%"));
        assert!(tooltip.contains("Gemini 7d:88%"));
    }

    #[test]
    fn tray_summary_handles_codex_and_claude_multi_provider() {
        let codex_snap = make_snap(PROVIDER_CODEX, "CODEX", None, Some(72.0));
        let (codex_title, codex_tip) = format_tray_summary(&codex_snap);
        assert_eq!(codex_title.as_deref(), Some(" 72%"));
        assert!(codex_tip.contains("Codex 7d:72%"));

        let claude_snap = make_snap(PROVIDER_CLAUDE, "CLAUDE MODELS", Some(91.0), Some(84.0));
        let (claude_title, claude_tip) = format_tray_summary(&claude_snap);
        assert_eq!(claude_title.as_deref(), Some(" 84%"));
        assert!(claude_tip.contains("Claude 7d:84% 5h:91%"));

        let five_hour_only = make_snap(PROVIDER_CLAUDE, "CLAUDE MODELS", Some(77.0), None);
        let (fh_title, fh_tip) = format_tray_summary(&five_hour_only);
        assert_eq!(fh_title.as_deref(), Some(" 77%"));
        assert!(fh_tip.contains("Claude 5h:77%"));

        let mut snaps = BTreeMap::new();
        snaps.insert(PROVIDER_ANTIGRAVITY.to_string(), None);
        snaps.insert(PROVIDER_CODEX.to_string(), Some(codex_snap));
        snaps.insert(PROVIDER_CLAUDE.to_string(), Some(claude_snap));

        let (multi_title, multi_tip) = format_multi_provider_tray(PROVIDER_CLAUDE, &snaps);
        assert_eq!(multi_title.as_deref(), Some(" 84%"));
        let tip = multi_tip.unwrap();
        assert!(tip.contains("Claude 7d:84% 5h:91%"));
        assert!(tip.contains("Codex 7d:72%"));
    }

    #[test]
    fn smart_startup_provider_selection() {
        assert_eq!(
            choose_default_provider(
                false, "antigravity", true, true, true, true, true, true, true, true, true, true
            ),
            PROVIDER_ANTIGRAVITY
        );
        assert_eq!(
            choose_default_provider(
                false, "antigravity", false, true, true, true, true, true, true, true, true, true
            ),
            PROVIDER_CODEX
        );
        assert_eq!(
            choose_default_provider(
                false, "antigravity", false, false, true, true, true, true, true, true, true, true
            ),
            PROVIDER_CLAUDE
        );
        assert_eq!(
            choose_default_provider(
                false, "antigravity", false, false, false, true, true, true, true, true, true, true
            ),
            PROVIDER_GROK
        );
        assert_eq!(
            choose_default_provider(
                false, "antigravity", false, false, false, false, true, true, true, true, true, true
            ),
            PROVIDER_KIMI
        );
        assert_eq!(
            choose_default_provider(
                false, "antigravity", false, false, false, false, false, true, true, true, true, true
            ),
            PROVIDER_MINIMAX
        );
        assert_eq!(
            choose_default_provider(
                false, "antigravity", false, false, false, false, false, false, true, true, true, true
            ),
            PROVIDER_CODEBUDDY
        );
        assert_eq!(
            choose_default_provider(
                false, "antigravity", false, false, false, false, false, false, false, true, true, true
            ),
            PROVIDER_QODER
        );
        assert_eq!(
            choose_default_provider(
                false, "antigravity", false, false, false, false, false, false, false, false, true, true
            ),
            PROVIDER_TRAE
        );
        assert_eq!(
            choose_default_provider(
                false, "antigravity", false, false, false, false, false, false, false, false, false, true
            ),
            PROVIDER_COMMANDCODE
        );
        assert_eq!(
            choose_default_provider(
                false, "antigravity", false, false, false, false, false, false, false, false, false, false
            ),
            PROVIDER_ANTIGRAVITY
        );
        // Existing settings always respected even if CLI isn't detected
        assert_eq!(
            choose_default_provider(
                true, "claude", true, true, false, false, false, false, false, false, false, false
            ),
            PROVIDER_CLAUDE
        );
        assert_eq!(
            choose_default_provider(
                true, "kimi", true, true, true, true, false, false, false, false, false, false
            ),
            PROVIDER_KIMI
        );
        assert_eq!(
            choose_default_provider(
                true, "minimax", true, true, true, true, true, false, false, false, false, false
            ),
            PROVIDER_MINIMAX
        );
        assert_eq!(
            choose_default_provider(
                true, "codebuddy", true, true, true, true, true, true, false, false, false, false
            ),
            PROVIDER_CODEBUDDY
        );
        assert_eq!(
            choose_default_provider(
                true, "qoder", true, true, true, true, true, true, true, false, false, false
            ),
            PROVIDER_QODER
        );
        assert_eq!(
            choose_default_provider(
                true, "trae", true, true, true, true, true, true, true, true, false, false
            ),
            PROVIDER_TRAE
        );
        assert_eq!(
            choose_default_provider(
                true, "commandcode", true, true, true, true, true, true, true, true, true, false
            ),
            PROVIDER_COMMANDCODE
        );
    }

    #[test]
    fn initial_hidden_providers_defaults_to_global_three_plus_detected() {
        // Fresh machine with nothing installed: hide the 7 secondary CLIs, keep Antigravity/Codex/Claude visible.
        assert_eq!(
            choose_initial_hidden_providers(false, false, false, false, false, false, false),
            vec!["grok", "kimi", "minimax", "codebuddy", "qoder", "trae", "commandcode"]
        );

        // Machine with Kimi, CodeBuddy, Qoder, and TRAE detected: surface those automatically alongside the global 3.
        assert_eq!(
            choose_initial_hidden_providers(false, true, false, true, true, true, false),
            vec!["grok", "minimax", "commandcode"]
        );

        // Machine with all secondary CLIs installed: nothing hidden by default.
        assert!(choose_initial_hidden_providers(true, true, true, true, true, true, true).is_empty());

        // Ensure chosen active_provider is never hidden after sanitize().
        let mut s = AppSettings::default();
        s.hidden_providers =
            choose_initial_hidden_providers(false, true, false, false, false, false, false);
        s.active_provider = choose_default_provider(
            false,
            &s.active_provider,
            false,
            false,
            false,
            false,
            true,
            false,
            false,
            false,
            false,
            false,
        )
        .to_string();
        let clean = s.sanitize();
        assert_eq!(clean.active_provider, PROVIDER_KIMI);
        assert!(!clean.hidden_providers.contains(&clean.active_provider));
    }

    #[test]
    fn provider_install_urls_are_allowlisted_https_and_locale_aware() {
        assert_eq!(
            provider_install_url("antigravity", "en"),
            "https://antigravity.google/download"
        );
        assert_eq!(
            provider_install_url("codex", "zh"),
            "https://developers.openai.com/codex/cli"
        );
        assert_eq!(
            provider_install_url("claude", "en"),
            "https://code.claude.com/docs/en/quickstart"
        );
        assert_eq!(
            provider_install_url("claude", "zh-CN"),
            "https://code.claude.com/docs/zh-CN/quickstart"
        );
        assert_eq!(provider_install_url("grok", "en"), "https://grok.com/build");
        assert_eq!(
            provider_install_url("kimi", "en"),
            "https://www.kimi.com/code/docs/en/kimi-code-cli/guides/getting-started"
        );
        assert_eq!(
            provider_install_url("kimi", "zh"),
            "https://www.kimi.com/code/docs/kimi-code-cli/guides/getting-started"
        );
        assert_eq!(
            provider_install_url("minimax", "zh"),
            "https://github.com/MiniMax-AI/cli"
        );
        assert_eq!(
            provider_install_url("codebuddy", "en"),
            "https://www.codebuddy.ai/docs/cli/quickstart"
        );
        assert_eq!(
            provider_install_url("codebuddy", "zh"),
            "https://www.codebuddy.cn/docs/cli/quickstart"
        );
        assert_eq!(
            provider_install_url("qoder", "en"),
            "https://docs.qoder.com/cli/quick-start"
        );
        assert_eq!(
            provider_install_url("qoder", "zh"),
            "https://docs.qoder.cn/cli/quick-start"
        );
        assert_eq!(provider_install_url("trae", "en"), "https://docs.trae.ai/");
        assert_eq!(provider_install_url("trae", "zh"), "https://docs.trae.cn/");
        assert_eq!(
            provider_install_url("commandcode", "en"),
            "https://commandcode.ai/docs/quickstart"
        );
        // Unknown / untrusted provider input always normalizes to allowlisted Antigravity URL
        assert_eq!(
            provider_install_url("javascript:alert(1)", "en"),
            "https://antigravity.google/download"
        );
        for &pid in ALL_PROVIDERS {
            for lang in ["en", "zh"] {
                assert!(provider_install_url(pid, lang).starts_with("https://"));
            }
        }
    }

    #[test]
    fn scheduler_anchor_persists_across_wakeups_when_no_cache_exists() {
        let mut last_auto_sweep_utc: Option<DateTime<Utc>> = None;
        let mut providers: BTreeMap<String, ProviderRuntimeState> = BTreeMap::new();
        providers.insert(
            PROVIDER_ANTIGRAVITY.to_string(),
            ProviderRuntimeState::default(),
        );

        let t0 = DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let no_hidden: Vec<String> = Vec::new();
        let anchor0 = resolve_scheduler_anchor(&mut last_auto_sweep_utc, &providers, &no_hidden, t0);
        assert_eq!(anchor0, t0);
        assert_eq!(last_auto_sweep_utc, Some(t0));

        // Simulate 60s wakeup slice: anchor MUST remain at t0 so elapsed time advances.
        let t1 = t0 + chrono::Duration::seconds(60);
        let anchor1 = resolve_scheduler_anchor(&mut last_auto_sweep_utc, &providers, &no_hidden, t1);
        assert_eq!(anchor1, t0);
        assert_eq!((t1 - anchor1).num_seconds(), 60);

        // Simulate reaching 15-minute target (900s).
        let t_due = t0 + chrono::Duration::seconds(900);
        let anchor_due =
            resolve_scheduler_anchor(&mut last_auto_sweep_utc, &providers, &no_hidden, t_due);
        assert_eq!(anchor_due, t0);
        assert_eq!((t_due - anchor_due).num_seconds(), 900);

        // A newer manual provider attempt advances the effective anchor cleanly for a single provider.
        let t_manual = t0 + chrono::Duration::seconds(300);
        providers.get_mut(PROVIDER_ANTIGRAVITY).unwrap().last_attempt_utc = Some(t_manual);
        let anchor_after_manual =
            resolve_scheduler_anchor(&mut last_auto_sweep_utc, &providers, &no_hidden, t_due);
        assert_eq!(anchor_after_manual, t_manual);

        // With multiple providers, manually refreshing only Claude MUST NOT starve Antigravity.
        let t_claude_manual = t0 + chrono::Duration::seconds(600);
        providers.insert(
            PROVIDER_CLAUDE.to_string(),
            ProviderRuntimeState {
                last_attempt_utc: Some(t_claude_manual),
                ..ProviderRuntimeState::default()
            },
        );
        let anchor_multi =
            resolve_scheduler_anchor(&mut last_auto_sweep_utc, &providers, &no_hidden, t_due);
        assert_eq!(anchor_multi, t_manual);

        // Hiding a provider with a stale cached timestamp must NOT drag the scheduler anchor backward.
        let t_stale = t0 - chrono::Duration::days(3);
        providers.insert(
            PROVIDER_GROK.to_string(),
            ProviderRuntimeState {
                last_live_fetch_utc: Some(t_stale),
                ..ProviderRuntimeState::default()
            },
        );
        let mut fresh_sweep: Option<DateTime<Utc>> = None;
        let hide_grok = vec![PROVIDER_GROK.to_string()];
        let anchor_ignoring_hidden =
            resolve_scheduler_anchor(&mut fresh_sweep, &providers, &hide_grok, t_due);
        assert_eq!(anchor_ignoring_hidden, t_manual);
    }

    #[test]
    fn multi_provider_auto_sweep_updates_backoff_once_per_sweep() {
        let mut idle = 0u8;
        let mut fail = 0u8;

        // 3 idle providers in one sweep must only increment idle_streak by 1 (not 3).
        let mut sweep = AutoSweepTracker {
            active: true,
            launching: false,
            sweep_id: 1,
            any_succeeded: true,
            any_failed: false,
            any_transient_failed: false,
            any_changed: false,
            any_had_prev_snapshot: true,
        };
        assert!(!finalize_auto_sweep(&mut sweep, &mut idle, &mut fail));
        assert_eq!(idle, 1);
        assert_eq!(fail, 0);
        assert!(!sweep.active);

        // 1 active provider (changed) + 2 idle providers + 1 failed provider in one sweep:
        // resets both idle_streak and failure_streak because user is actively burning quota.
        fail = 2;
        let mut mixed = AutoSweepTracker {
            active: true,
            launching: false,
            sweep_id: 2,
            any_succeeded: true,
            any_failed: true,
            any_transient_failed: true,
            any_changed: true,
            any_had_prev_snapshot: true,
        };
        assert!(!finalize_auto_sweep(&mut mixed, &mut idle, &mut fail));
        assert_eq!(idle, 0);
        assert_eq!(fail, 0);

        // First all-failed sweep with transient network errors triggers one-shot fast recovery.
        let mut offline_first = AutoSweepTracker {
            active: true,
            launching: false,
            sweep_id: 3,
            any_succeeded: false,
            any_failed: true,
            any_transient_failed: true,
            any_changed: false,
            any_had_prev_snapshot: false,
        };
        assert!(finalize_auto_sweep(&mut offline_first, &mut idle, &mut fail));
        assert_eq!(fail, 1);

        // Second consecutive all-failed sweep does NOT re-trigger fast recovery (falls into backoff).
        let mut offline_second = AutoSweepTracker {
            active: true,
            launching: false,
            sweep_id: 4,
            any_succeeded: false,
            any_failed: true,
            any_transient_failed: true,
            any_changed: false,
            any_had_prev_snapshot: false,
        };
        assert!(!finalize_auto_sweep(&mut offline_second, &mut idle, &mut fail));
        assert_eq!(fail, 2);
    }

    #[test]
    fn sleep_wake_jump_and_networked_provider_helpers() {
        assert!(!is_networked_provider(PROVIDER_CODEBUDDY));
        assert!(!is_networked_provider(PROVIDER_QODER));
        assert!(!is_networked_provider(PROVIDER_TRAE));
        assert!(!is_networked_provider(PROVIDER_COMMANDCODE));
        assert!(is_networked_provider(PROVIDER_ANTIGRAVITY));
        assert!(is_networked_provider(PROVIDER_MINIMAX));
        assert!(is_networked_provider(PROVIDER_GROK));

        let t0 = DateTime::parse_from_rfc3339("2026-12-03T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t_normal = t0 + chrono::Duration::seconds(60);
        assert!(!detect_sleep_wake_jump(
            t0,
            t_normal,
            Duration::from_secs(60),
            Duration::from_secs(60),
        ));
        // 45-minute laptop sleep where monotonic timer paused (macOS/Linux)
        let t_slept = t0 + chrono::Duration::seconds(2700);
        assert!(detect_sleep_wake_jump(
            t0,
            t_slept,
            Duration::from_secs(60),
            Duration::from_secs(60),
        ));
        // Windows sleep/Modern Standby where QPC/monotonic timer also advanced during sleep
        assert!(detect_sleep_wake_jump(
            t0,
            t_slept,
            Duration::from_secs(2700),
            Duration::from_secs(60),
        ));
    }

    #[test]
    fn tray_provider_resolution_always_follows_active_provider() {
        let mut s = AppSettings {
            active_provider: PROVIDER_ANTIGRAVITY.to_string(),
            tray_provider: PROVIDER_MINIMAX.to_string(),
            ..AppSettings::default()
        };
        assert_eq!(resolve_tray_provider(&s), PROVIDER_ANTIGRAVITY);

        let mut snaps = BTreeMap::new();
        snaps.insert(
            PROVIDER_ANTIGRAVITY.to_string(),
            Some(make_snap(
                PROVIDER_ANTIGRAVITY,
                "Gemini Models",
                Some(99.62),
                Some(23.54),
            )),
        );
        snaps.insert(
            PROVIDER_MINIMAX.to_string(),
            Some(make_snap(
                PROVIDER_MINIMAX,
                "MiniMax General",
                Some(100.0),
                Some(78.0),
            )),
        );
        snaps.insert(
            PROVIDER_CODEX.to_string(),
            Some(make_snap(PROVIDER_CODEX, "CODEX MODELS", None, Some(100.0))),
        );

        let (agy_title, _) = format_multi_provider_tray(resolve_tray_provider(&s), &snaps);
        assert_eq!(agy_title.as_deref(), Some(" 24%"));

        s.active_provider = PROVIDER_CODEX.to_string();
        let (codex_title, _) = format_multi_provider_tray(resolve_tray_provider(&s), &snaps);
        assert_eq!(codex_title.as_deref(), Some(" 100%"));

        s.active_provider = PROVIDER_MINIMAX.to_string();
        let (mmx_title, _) = format_multi_provider_tray(resolve_tray_provider(&s), &snaps);
        assert_eq!(mmx_title.as_deref(), Some(" 78%"));
    }

    #[test]
    fn resolves_language_from_preference_and_system_locale() {
        assert_eq!(resolve_language("auto", "zh-Hans-CN"), "zh");
        assert_eq!(resolve_language("auto", "zh_CN"), "zh");
        assert_eq!(resolve_language("auto", "en-US"), "en");
        assert_eq!(resolve_language("auto", "ja-JP"), "en");
        assert_eq!(resolve_language("en", "zh-CN"), "en");
        assert_eq!(resolve_language("zh", "en-US"), "zh");
    }

    #[test]
    fn decodes_and_validates_share_png_and_filename() {
        // Valid 1x1 PNG header bytes encoded in base64: \x89PNG\r\n\x1a\n + 4 zero bytes
        let valid = "data:image/png;base64,iVBORw0KGgoAAAAA";
        let decoded = decode_and_validate_png(valid).expect("valid png header");
        assert_eq!(&decoded[..8], PNG_MAGIC);

        // Non-PNG payload rejected
        assert!(decode_and_validate_png("SGVsbG8gd29ybGQ=").is_err());

        // Filename sanitization blocks path traversal and odd characters
        assert_eq!(
            sanitize_share_filename("../evil/vibebar-all_6m.png"),
            "evilvibebar-all_6m"
        );
        assert_eq!(sanitize_share_filename("   ///   "), "vibebar-usage");
    }

    #[test]
    fn compact_token_formatter_matches_dashboard_rules() {
        // Chinese formatting (matches ui/app.js::formatTokens)
        assert_eq!(format_compact_tokens(0, true), "0");
        assert_eq!(format_compact_tokens(999, true), "999");
        assert_eq!(format_compact_tokens(12_340, true), "1.2万");
        assert_eq!(format_compact_tokens(120_000, true), "12万");
        assert_eq!(format_compact_tokens(1_234_567, true), "123万");
        assert_eq!(format_compact_tokens(99_995_000, true), "1.00亿");
        assert_eq!(format_compact_tokens(125_000_000, true), "1.25亿");
        assert_eq!(format_compact_tokens(999_500_000, true), "10.0亿");
        assert_eq!(format_compact_tokens(1_500_000_000, true), "15.0亿");
        assert_eq!(format_compact_tokens(10_000_000_000, true), "100亿");

        // English formatting (matches ui/app.js::formatTokens)
        assert_eq!(format_compact_tokens(0, false), "0");
        assert_eq!(format_compact_tokens(850, false), "850");
        assert_eq!(format_compact_tokens(12_340, false), "12.3K");
        assert_eq!(format_compact_tokens(100_000, false), "100K");
        assert_eq!(format_compact_tokens(999_500, false), "1.00M");
        assert_eq!(format_compact_tokens(1_234_567, false), "1.23M");
        assert_eq!(format_compact_tokens(125_000_000, false), "125.0M");
        assert_eq!(format_compact_tokens(999_950_000, false), "1.00B");
        assert_eq!(format_compact_tokens(1_500_000_000, false), "1.50B");
        assert_eq!(format_compact_tokens(1_250_000_000_000, false), "1.25T");
    }

    #[test]
    fn tray_title_composition_covers_all_modes_and_edge_cases() {
        // Off
        assert_eq!(
            compose_tray_title(false, false, false, Some(" 93%"), Some(1_234_567), true),
            ""
        );
        // Quota only
        assert_eq!(
            compose_tray_title(true, false, false, Some(" 93%"), Some(1_234_567), true),
            " 93%"
        );
        // Tokens only (even when quota is refreshing or absent!)
        assert_eq!(
            compose_tray_title(false, true, true, None, Some(1_234_567), true),
            " 123万"
        );
        assert_eq!(
            compose_tray_title(false, true, false, Some(" 93%"), Some(1_234_567), false),
            " 1.23M"
        );
        // Both quota + tokens
        assert_eq!(
            compose_tray_title(true, true, false, Some(" 93%"), Some(1_234_567), true),
            " 93% · 123万"
        );
        assert_eq!(
            compose_tray_title(true, true, false, Some(" 93%"), Some(1_234_567), false),
            " 93% · 1.23M"
        );
        // Both enabled, quota refreshing keeps today's token total visible
        assert_eq!(
            compose_tray_title(true, true, true, Some(" 93%"), Some(1_234_567), true),
            " … · 123万"
        );
        // Both enabled, API Key / Team / unchecked (no quota) still displays tokens cleanly
        assert_eq!(
            compose_tray_title(true, true, false, None, Some(1_234_567), true),
            " 123万"
        );
        // Today = 0 is explicitly shown once scanned
        assert_eq!(
            compose_tray_title(true, true, false, Some(" 93%"), Some(0), true),
            " 93% · 0"
        );
        // Before initial token scan finishes, quota alone is shown cleanly without placeholder flicker
        assert_eq!(
            compose_tray_title(true, true, false, Some(" 93%"), None, true),
            " 93%"
        );
    }

    #[test]
    fn tooltip_appends_today_tokens_cleanly() {
        let base = "VibeBar · Gemini 7d:93% 5h:100%".to_string();
        assert_eq!(
            append_today_tokens_to_tooltip(base.clone(), Some(1_234_567), true),
            "VibeBar · 今日 123万 | Gemini 7d:93% 5h:100%"
        );
        assert_eq!(
            append_today_tokens_to_tooltip(base.clone(), Some(1_234_567), false),
            "VibeBar · Today 1.23M | Gemini 7d:93% 5h:100%"
        );
        assert_eq!(append_today_tokens_to_tooltip(base.clone(), None, true), base);
        assert_eq!(append_today_tokens_to_tooltip(String::new(), Some(0), false), "Today 0");
    }

    #[test]
    fn theme_helpers_parse_resolve_and_map_window_backgrounds() {
        // parse_tauri_theme
        assert_eq!(parse_tauri_theme("light"), Some(tauri::Theme::Light));
        assert_eq!(parse_tauri_theme(" LIGHT "), Some(tauri::Theme::Light));
        assert_eq!(parse_tauri_theme("dark"), Some(tauri::Theme::Dark));
        assert_eq!(parse_tauri_theme("DaRk"), Some(tauri::Theme::Dark));
        assert_eq!(parse_tauri_theme("system"), None);
        assert_eq!(parse_tauri_theme("unknown"), None);

        // tauri_theme_to_str
        assert_eq!(tauri_theme_to_str(tauri::Theme::Dark), "dark");
        assert_eq!(tauri_theme_to_str(tauri::Theme::Light), "light");

        // resolve_effective_theme
        assert_eq!(resolve_effective_theme("light", "dark"), "light");
        assert_eq!(resolve_effective_theme("dark", "light"), "dark");
        assert_eq!(resolve_effective_theme("system", "dark"), "dark");
        assert_eq!(resolve_effective_theme("system", "DARK"), "dark");
        assert_eq!(resolve_effective_theme("system", "light"), "light");
        assert_eq!(resolve_effective_theme("system", "unknown"), "light");
        assert_eq!(resolve_effective_theme("invalid", "dark"), "dark");

        // main_window_bg_color & toast_window_bg_color
        assert_eq!(main_window_bg_color("dark"), Color(13, 14, 17, 255));
        assert_eq!(main_window_bg_color("DARK"), Color(13, 14, 17, 255));
        assert_eq!(main_window_bg_color("light"), Color(243, 244, 246, 255));
        assert_eq!(main_window_bg_color("other"), Color(243, 244, 246, 255));

        assert_eq!(toast_window_bg_color("dark"), Color(19, 20, 22, 255));
        assert_eq!(toast_window_bg_color("light"), Color(255, 255, 255, 255));
        assert_eq!(toast_window_bg_color("other"), Color(255, 255, 255, 255));
    }

    #[test]
    fn shared_state_view_and_alert_payload_reflect_resolved_theme() {
        let (handle, _rx) = AppStateHandle::new(SharedState {
            providers: BTreeMap::new(),
            settings: AppSettings {
                theme: "system".to_string(),
                ..AppSettings::default()
            },
            last_auto_sweep_utc: None,
            has_positioned_main_window: false,
            start_hidden_pending: false,
            tray_available: true,
            #[cfg(target_os = "linux")]
            last_tray_summary: None,
            last_focus_lost_at: None,
            schedule_epoch: 0,
            idle_streak: 0,
            failure_streak: 0,
            auto_sweep: AutoSweepTracker::default(),
            sweep_seq: 0,
            fast_recovery_pending: false,
            next_refresh_utc: None,
            refresh_gradient_level: 0,
            alert_tracker: AlertTracker::default(),
            toast_seq: 0,
            pending_toast_alert: None,
            today_totals: None,
            last_today_totals_scan_at: None,
            tray_token_epoch: 0,
            observed_system_theme: "dark".to_string(),
            theme_epoch: 0,
            last_tray_render_plan: None,
            launch_at_login: false,
            tray_hover: TrayHoverController::default(),
            pending_hover_preview: None,
        });

        let snap = handle.view();
        assert_eq!(snap.settings.theme, "system");
        assert_eq!(snap.resolved_theme, "dark");

        // Switching preference to explicit light overrides observed OS dark theme
        {
            let mut guard = handle.inner.0.lock().unwrap();
            guard.settings.theme = "light".to_string();
        }
        assert_eq!(handle.effective_theme(), "light");
        let snap_light = handle.view();
        assert_eq!(snap_light.resolved_theme, "light");

        // Serialized AppStateSnapshot includes `resolved_theme`
        let snap_json = serde_json::to_value(&snap_light).expect("serialize AppStateSnapshot");
        assert_eq!(snap_json["resolved_theme"], "light");
        assert_eq!(snap_json["settings"]["theme"], "light");

        // QuotaAlertPayload preserves theme & resolved_theme
        let alert = QuotaAlertPayload {
            seq: 1,
            items: Vec::new(),
            language: "en".to_string(),
            theme: snap_light.settings.theme.clone(),
            resolved_theme: snap_light.resolved_theme.clone(),
            is_test: true,
            triggered_at: Utc::now().to_rfc3339(),
        };
        let alert_json = serde_json::to_value(&alert).expect("serialize QuotaAlertPayload");
        assert_eq!(alert_json["theme"], "light");
        assert_eq!(alert_json["resolved_theme"], "light");
    }

    #[test]
    fn window_theme_changed_decision_handles_system_and_linux_lock_reassertion() {
        // System mode applies only when observed OS theme actually changes.
        assert_eq!(
            decide_window_theme_changed_action("system", "light", "dark", false),
            WindowThemeChangedAction::ApplySystem("dark".to_string())
        );
        assert_eq!(
            decide_window_theme_changed_action("system", "dark", "dark", false),
            WindowThemeChangedAction::Noop
        );

        // Non-Linux ignores ThemeChanged when manually locked.
        assert_eq!(
            decide_window_theme_changed_action("light", "light", "dark", false),
            WindowThemeChangedAction::Noop
        );

        // Linux re-asserts locked preference when OS portal flips away from locked theme,
        // and records observed_system for when the user returns to "system".
        assert_eq!(
            decide_window_theme_changed_action("light", "light", "dark", true),
            WindowThemeChangedAction::ReassertLocked {
                locked_pref: "light".to_string(),
                observed_system: "dark".to_string(),
            }
        );

        // Linux does NOT loop when ThemeChanged arrives with the already-locked theme.
        assert_eq!(
            decide_window_theme_changed_action("light", "dark", "light", true),
            WindowThemeChangedAction::Noop
        );
    }

    #[test]
    fn initial_startup_reveal_skips_once_only_when_launched_with_autostart() {
        // Normal manual launch: initial reveal is allowed.
        let mut pending = false;
        assert!(!should_skip_initial_startup_reveal(true, &mut pending));
        assert!(!pending);

        // Launch at Login (`--autostart`): initial hydration stays quiet in tray once,
        // then subsequent reveals show the window normally.
        let mut pending_autostart = true;
        assert!(should_skip_initial_startup_reveal(true, &mut pending_autostart));
        assert!(!pending_autostart);
        assert!(!should_skip_initial_startup_reveal(true, &mut pending_autostart));

        // Explicit non-initial reveal (e.g., error banner or Dock/Spotlight click before init finishes)
        // clears the pending flag and reveals immediately.
        let mut pending_early_open = true;
        assert!(!should_skip_initial_startup_reveal(false, &mut pending_early_open));
        assert!(!pending_early_open);
    }

    #[test]
    fn refresh_all_targets_include_stale_cached_and_broken_custom_path_providers() {
        let mut settings = AppSettings::default();
        settings.hidden_providers = vec![PROVIDER_GROK.to_string(), PROVIDER_CODEBUDDY.to_string()];
        // Claude has an explicit (broken/stale) custom path configured, even with no cache yet.
        settings.custom_claude_path = Some("/missing/claude".to_string());

        let mut cached = BTreeMap::new();
        // Codex previously succeeded (has cached snapshot), but its CLI is no longer detected.
        cached.insert(PROVIDER_CODEX.to_string(), true);
        // Hidden provider with cache must still stay excluded.
        cached.insert(PROVIDER_GROK.to_string(), true);

        let no_errors = BTreeMap::new();

        // Manual "Refresh All" (`force = true`) includes detected + undetected cached/custom.
        let manual_targets = select_refresh_all_targets(
            &settings,
            &cached,
            &no_errors,
            true,
            |provider| provider == PROVIDER_ANTIGRAVITY,
        );
        assert_eq!(
            manual_targets,
            vec![PROVIDER_ANTIGRAVITY, PROVIDER_CODEX, PROVIDER_CLAUDE],
            "Manual Refresh All should include detected providers plus undetected visible providers that have cached quota or explicit custom paths, while skipping hidden and never-installed CLIs"
        );

        // Background AutoSweep (`force = false`) includes undetected cached/custom once when
        // `last_error` is not set yet, then skips already-errored missing CLIs so dismissed
        // banners are not resurrected every sweep.
        let first_auto = select_refresh_all_targets(
            &settings,
            &cached,
            &no_errors,
            false,
            |provider| provider == PROVIDER_ANTIGRAVITY,
        );
        assert_eq!(first_auto, vec![PROVIDER_ANTIGRAVITY, PROVIDER_CODEX, PROVIDER_CLAUDE]);

        let mut errored = BTreeMap::new();
        errored.insert(PROVIDER_CODEX.to_string(), true);
        errored.insert(PROVIDER_CLAUDE.to_string(), true);

        let subsequent_auto = select_refresh_all_targets(
            &settings,
            &cached,
            &errored,
            false,
            |provider| provider == PROVIDER_ANTIGRAVITY,
        );
        assert_eq!(
            subsequent_auto,
            vec![PROVIDER_ANTIGRAVITY],
            "Background AutoSweep must not repeatedly poll already-errored missing CLIs"
        );

        // Manual Refresh All still retries already-errored missing CLIs on explicit user action.
        let manual_retry = select_refresh_all_targets(
            &settings,
            &cached,
            &errored,
            true,
            |provider| provider == PROVIDER_ANTIGRAVITY,
        );
        assert_eq!(manual_retry, vec![PROVIDER_ANTIGRAVITY, PROVIDER_CODEX, PROVIDER_CLAUDE]);

        // Once a missing CLI reappears (`is_detected == true`), AutoSweep automatically resumes it.
        let resumed_auto = select_refresh_all_targets(
            &settings,
            &cached,
            &errored,
            false,
            |provider| provider == PROVIDER_ANTIGRAVITY || provider == PROVIDER_CODEX,
        );
        assert_eq!(resumed_auto, vec![PROVIDER_ANTIGRAVITY, PROVIDER_CODEX]);

        // Self-heal classifier recognizes missing-CLI and stale-Store-path errors.
        assert!(looks_like_missing_cli_error(
            "Official `codex` CLI not found. Install Codex CLI or set the binary path in Settings."
        ));
        assert!(looks_like_missing_cli_error(
            "Saved Microsoft Store `codex` path no longer exists (C:\\old\\codex.exe), and no updated Store `codex.exe` was found."
        ));
        assert!(!looks_like_missing_cli_error(
            "Not logged in to Codex CLI. Run `codex login`."
        ));
    }

    #[test]
    fn hover_preview_payload_marks_stale_for_missing_active_and_errored_other_providers() {
        let mut providers = BTreeMap::new();
        providers.insert(
            PROVIDER_ANTIGRAVITY.to_string(),
            ProviderRuntimeState {
                snapshot: Some(make_snap(PROVIDER_ANTIGRAVITY, "GEMINI", Some(90.0), Some(80.0))),
                refreshing: false,
                last_error: None,
                ..ProviderRuntimeState::default()
            },
        );
        providers.insert(
            PROVIDER_CODEX.to_string(),
            ProviderRuntimeState {
                snapshot: Some(make_snap(PROVIDER_CODEX, "CODEX", Some(70.0), Some(60.0))),
                refreshing: false,
                last_error: Some("Official `codex` CLI not found.".to_string()),
                ..ProviderRuntimeState::default()
            },
        );

        let mut settings = AppSettings::default();
        settings.active_provider = PROVIDER_ANTIGRAVITY.to_string();
        // Force Antigravity detection to fail via nonexistent custom path while keeping last_error = None
        // (mirrors restarted state with cached snapshot on disk and missing CLI).
        settings.custom_agy_path = Some("/nonexistent/vibebar-test/agy".to_string());

        let (handle, _rx) = AppStateHandle::new(SharedState {
            providers,
            settings,
            last_auto_sweep_utc: None,
            has_positioned_main_window: false,
            start_hidden_pending: false,
            tray_available: true,
            #[cfg(target_os = "linux")]
            last_tray_summary: None,
            last_focus_lost_at: None,
            schedule_epoch: 0,
            idle_streak: 0,
            failure_streak: 0,
            auto_sweep: AutoSweepTracker::default(),
            sweep_seq: 0,
            fast_recovery_pending: false,
            next_refresh_utc: None,
            refresh_gradient_level: 0,
            alert_tracker: AlertTracker::default(),
            toast_seq: 0,
            pending_toast_alert: None,
            today_totals: None,
            last_today_totals_scan_at: None,
            tray_token_epoch: 0,
            observed_system_theme: "light".to_string(),
            theme_epoch: 0,
            last_tray_render_plan: None,
            launch_at_login: false,
            tray_hover: TrayHoverController::default(),
            pending_hover_preview: None,
        });

        let payload = build_hover_preview_payload(&handle, 1);
        assert!(
            payload.stale,
            "Active provider with cached snapshot and missing CLI must set stale=true even when last_error is None"
        );
        let codex_other = payload
            .other_providers
            .iter()
            .find(|p| p.provider == PROVIDER_CODEX)
            .expect("Codex should appear in hover other_providers");
        assert!(
            codex_other.stale,
            "Errored other_provider must set stale=true in tray hover preview"
        );
    }

    #[test]
    fn provider_refreshable_supports_local_log_only_fallback_unless_custom_path_overrides() {
        // Binary detected -> always refreshable.
        assert!(is_provider_refreshable_with(true, false, false));
        assert!(is_provider_refreshable_with(true, true, false));
        // No binary, no custom override, local logs exist -> refreshable (Local Token Mode).
        assert!(is_provider_refreshable_with(false, false, true));
        // No binary, explicit custom path broken -> NOT silently masked by local logs.
        assert!(!is_provider_refreshable_with(false, true, true));
        // Neither binary nor local logs -> not refreshable.
        assert!(!is_provider_refreshable_with(false, false, false));

        let mut settings = AppSettings::default();
        assert!(!has_custom_provider_path(PROVIDER_QODER, &settings));
        settings.custom_qoder_path = Some("   ".to_string());
        assert!(!has_custom_provider_path(PROVIDER_QODER, &settings));
        settings.custom_qoder_path = Some("/custom/qodercli".to_string());
        assert!(has_custom_provider_path(PROVIDER_QODER, &settings));
    }
}

