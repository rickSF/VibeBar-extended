use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::alerts::{sanitize_thresholds, DEFAULT_ALERT_THRESHOLDS};
use crate::pty_quota::QuotaSnapshot;
use crate::refresh_policy::{
    normalize_random_tier, normalize_refresh_mode, ALLOWED_FIXED_INTERVALS,
    DEFAULT_FIXED_INTERVAL_MINUTES, RANDOM_TIER_BALANCED, REFRESH_MODE_FIXED, REFRESH_MODE_RANDOM,
};
use crate::token_usage::{HeatmapUsageReport, LocalTokenUsageReport};

pub const PROVIDER_ANTIGRAVITY: &str = "antigravity";
pub const PROVIDER_CODEX: &str = "codex";
pub const PROVIDER_CLAUDE: &str = "claude";
pub const PROVIDER_GROK: &str = "grok";
pub const PROVIDER_KIMI: &str = "kimi";
pub const PROVIDER_MINIMAX: &str = "minimax";
pub const PROVIDER_CODEBUDDY: &str = "codebuddy";
pub const PROVIDER_QODER: &str = "qoder";
pub const PROVIDER_TRAE: &str = "trae";
pub const PROVIDER_COMMANDCODE: &str = "commandcode";
/// 本仓库新增：三家本地日志型来源（无 CLI 二进制、无网络配额接口）
pub const PROVIDER_WORKBUDDY: &str = "workbuddy";
pub const PROVIDER_DOUBAOWORK: &str = "doubaowork";
pub const PROVIDER_DSH: &str = "dsh";
pub const PROVIDER_CUSTOM: &str = "custom";
pub const ALL_PROVIDERS: &[&str] = &[
    PROVIDER_ANTIGRAVITY,
    PROVIDER_CODEX,
    PROVIDER_CLAUDE,
    PROVIDER_GROK,
    PROVIDER_KIMI,
    PROVIDER_MINIMAX,
    PROVIDER_CODEBUDDY,
    PROVIDER_QODER,
    PROVIDER_TRAE,
    PROVIDER_COMMANDCODE,
    PROVIDER_WORKBUDDY,
    PROVIDER_DOUBAOWORK,
    PROVIDER_DSH,
    PROVIDER_CUSTOM,
];

/// Core global CLIs shown by default on a fresh install; additional providers are
/// revealed automatically when detected locally or enabled on demand in Settings.
#[allow(dead_code)]
pub const DEFAULT_VISIBLE_PROVIDERS: &[&str] = &[
    PROVIDER_ANTIGRAVITY,
    PROVIDER_CODEX,
    PROVIDER_CLAUDE,
];

/// Providers that expose percentage-based quota windows and can appear in the menu bar quota strip.
pub const QUOTA_TRAY_PROVIDERS: &[&str] = &[
    PROVIDER_ANTIGRAVITY,
    PROVIDER_CODEX,
    PROVIDER_CLAUDE,
    PROVIDER_GROK,
    PROVIDER_KIMI,
    PROVIDER_MINIMAX,
];

pub const TRAY_METRIC_WEEKLY: &str = "weekly";
pub const TRAY_METRIC_SESSION: &str = "session";
pub const TRAY_METRIC_LOWEST: &str = "lowest";

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn normalize_provider(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "codex" => PROVIDER_CODEX,
        "claude" => PROVIDER_CLAUDE,
        "grok" => PROVIDER_GROK,
        "kimi" => PROVIDER_KIMI,
        "minimax" | "mmx" => PROVIDER_MINIMAX,
        "codebuddy" | "cbc" => PROVIDER_CODEBUDDY,
        "workbuddy" | "wb" => PROVIDER_WORKBUDDY,
        "doubaowork" | "doubao" | "doubao-work" | "dbw" => PROVIDER_DOUBAOWORK,
        "dsh" | "deepseek-harness" | "deepseek" => PROVIDER_DSH,
        "custom" | "extra" | "extra-agents" | "agents" => PROVIDER_CUSTOM,
        "qoder" | "qodercli" | "qodercn" | "qoderclicn" | "qoder-cn" => PROVIDER_QODER,
        "trae" | "traecli" | "trae-cli" | "traex" => PROVIDER_TRAE,
        "commandcode" | "command-code" | "cmdc" => PROVIDER_COMMANDCODE,
        _ => PROVIDER_ANTIGRAVITY,
    }
}

pub fn normalize_tray_provider(_raw: &str) -> &'static str {
    // Legacy single-provider tray field kept for backward-compatible settings parsing;
    // multi-provider selection now lives in `tray_quota_providers`.
    "active"
}

pub fn normalize_tray_quota_metric(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "session" | "5h" | "five_hour" => TRAY_METRIC_SESSION,
        "lowest" | "min" | "priority" => TRAY_METRIC_LOWEST,
        _ => TRAY_METRIC_WEEKLY,
    }
}

pub fn sanitize_tray_quota_providers(raw: &[String], hidden_providers: &[String]) -> Vec<String> {
    let mut selected: Vec<String> = Vec::new();
    for item in raw {
        let trimmed = item.trim().to_ascii_lowercase();
        let canonical = match trimmed.as_str() {
            "antigravity" | "agy" => Some(PROVIDER_ANTIGRAVITY),
            "codex" | "openai" => Some(PROVIDER_CODEX),
            "claude" | "anthropic" => Some(PROVIDER_CLAUDE),
            "grok" => Some(PROVIDER_GROK),
            "kimi" => Some(PROVIDER_KIMI),
            "minimax" | "mmx" => Some(PROVIDER_MINIMAX),
            _ => None,
        };
        if let Some(p) = canonical {
            if !hidden_providers.iter().any(|h| h == p) && !selected.iter().any(|s| s == p) {
                selected.push(p.to_string());
            }
        }
    }
    selected.sort_by_key(|id| {
        QUOTA_TRAY_PROVIDERS
            .iter()
            .position(|&p| p == id)
            .unwrap_or(QUOTA_TRAY_PROVIDERS.len())
    });
    selected
}

pub fn normalize_theme(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "light" => "light".to_string(),
        "dark" => "dark".to_string(),
        _ => "system".to_string(),
    }
}

pub fn normalize_update_proxy_mode(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "custom" => "custom",
        "direct" => "direct",
        _ => "system",
    }
}

pub fn sanitize_hidden_providers(raw: &[String], fallback_visible: &str) -> Vec<String> {
    let mut hidden: Vec<String> = Vec::new();
    for item in raw {
        let trimmed = item.trim().to_ascii_lowercase();
        if let Some(&canonical) = ALL_PROVIDERS.iter().find(|&&p| p == trimmed) {
            if !hidden.iter().any(|h| h == canonical) {
                hidden.push(canonical.to_string());
            }
        }
    }
    // Canonical order matching ALL_PROVIDERS for deterministic serialization.
    hidden.sort_by_key(|id| {
        ALL_PROVIDERS
            .iter()
            .position(|&p| p == id)
            .unwrap_or(ALL_PROVIDERS.len())
    });
    // Guarantee at least one provider always remains visible.
    if hidden.len() >= ALL_PROVIDERS.len() {
        let keep = normalize_provider(fallback_visible);
        hidden.retain(|id| id != keep);
    }
    hidden
}

fn sanitize_optional_path(path: Option<String>) -> Option<String> {
    path.and_then(|p| {
        let trimmed = p.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AppSettings {
    /// UI & tray language: "auto" (follow OS locale), "en", or "zh".
    pub language: String,
    /// UI & native window theme: "system" (follow OS appearance), "light", or "dark".
    pub theme: String,
    /// Refresh strategy: "random" (default), "fixed", or "manual".
    pub refresh_mode: String,
    /// Random refresh cadence tier, normalized by `normalize_random_tier`.
    pub random_refresh_tier: String,
    /// Fixed auto-refresh interval in minutes, one of `ALLOWED_FIXED_INTERVALS`.
    pub refresh_interval_minutes: u32,
    /// Currently selected provider tab: "antigravity", "codex", "claude", or "grok".
    pub active_provider: String,
    /// Optional explicit path to the official `agy` binary.
    pub custom_agy_path: Option<String>,
    /// Optional explicit path to the official `codex` binary.
    pub custom_codex_path: Option<String>,
    /// Optional explicit path to the official `claude` binary.
    pub custom_claude_path: Option<String>,
    /// Optional explicit path to the official `grok` binary.
    pub custom_grok_path: Option<String>,
    /// Optional explicit path to the official `kimi` binary.
    pub custom_kimi_path: Option<String>,
    /// Optional explicit path to the official `mmx` (MiniMax) binary.
    pub custom_minimax_path: Option<String>,
    /// Optional explicit path to the official `codebuddy` (CodeBuddy) binary.
    pub custom_codebuddy_path: Option<String>,
    /// Optional explicit path to the official `qodercli` / `qoderclicn` (Qoder) binary.
    pub custom_qoder_path: Option<String>,
    /// Optional explicit path to the official `traecli` (TRAE CLI) binary.
    pub custom_trae_path: Option<String>,
    /// Optional explicit path to the official `command-code` (Command Code) binary.
    pub custom_commandcode_path: Option<String>,
    /// Show compact percentage next to the macOS menu bar icon.
    pub show_tray_title: bool,
    /// Show today's total local token usage (all CLIs) next to the macOS menu bar icon.
    pub show_tray_tokens: bool,
    /// Legacy tray quota source field kept for settings compatibility; always normalized to "active".
    pub tray_provider: String,
    /// Pinned CLI providers shown simultaneously in the macOS menu bar.
    /// Empty means "follow active CLI provider" when `show_tray_title == true`.
    pub tray_quota_providers: Vec<String>,
    /// Quota tier preference for menu bar items: "weekly" (default), "session" (5h), or "lowest".
    pub tray_quota_metric: String,
    /// Keep main window pinned above other windows.
    pub pinned: bool,
    /// Hide Dock icon on macOS (menu bar only) or taskbar entry on Windows/Linux (tray only).
    /// Defaults to `false` so VibeBar behaves as a standalone desktop app with background tray.
    pub hide_dock_icon: bool,
    /// Hide account email in the UI (privacy mode for screenshots/streaming).
    pub mask_account: bool,
    /// Enable toast alerts when remaining quota drops to or below configured thresholds.
    pub low_quota_alert_enabled: bool,
    /// Remaining-percentage alert thresholds (descending, e.g. [10, 5]).
    pub alert_thresholds: Vec<u32>,
    /// Provider IDs hidden from the sidebar, auto-refresh, and tray provider picker.
    pub hidden_providers: Vec<String>,
    /// Automatically check GitHub Releases for new VibeBar versions in the background.
    pub auto_check_updates: bool,
    /// Proxy strategy for online updates: "system" (default), "custom", or "direct".
    pub update_proxy_mode: String,
    /// Optional explicit proxy URL when `update_proxy_mode == "custom"`.
    pub update_custom_proxy: Option<String>,
    /// Version tag skipped by the user so background checks stay quiet for that release.
    pub skipped_update_version: Option<String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            language: "auto".to_string(),
            theme: "system".to_string(),
            refresh_mode: REFRESH_MODE_RANDOM.to_string(),
            random_refresh_tier: RANDOM_TIER_BALANCED.to_string(),
            refresh_interval_minutes: DEFAULT_FIXED_INTERVAL_MINUTES,
            active_provider: PROVIDER_ANTIGRAVITY.to_string(),
            custom_agy_path: None,
            custom_codex_path: None,
            custom_claude_path: None,
            custom_grok_path: None,
            custom_kimi_path: None,
            custom_minimax_path: None,
            custom_codebuddy_path: None,
            custom_qoder_path: None,
            custom_trae_path: None,
            custom_commandcode_path: None,
            show_tray_title: true,
            show_tray_tokens: false,
            tray_provider: "active".to_string(),
            tray_quota_providers: Vec::new(),
            tray_quota_metric: TRAY_METRIC_WEEKLY.to_string(),
            pinned: false,
            hide_dock_icon: false,
            mask_account: false,
            low_quota_alert_enabled: true,
            alert_thresholds: DEFAULT_ALERT_THRESHOLDS.to_vec(),
            hidden_providers: Vec::new(),
            auto_check_updates: true,
            update_proxy_mode: "system".to_string(),
            update_custom_proxy: None,
            skipped_update_version: None,
        }
    }
}

impl AppSettings {
    pub fn sanitize(mut self) -> Self {
        self.language = match self.language.trim().to_ascii_lowercase().as_str() {
            "en" => "en".to_string(),
            "zh" | "zh-cn" | "zh-hans" | "zh-tw" | "zh-hant" => "zh".to_string(),
            _ => "auto".to_string(),
        };
        self.theme = normalize_theme(&self.theme);
        self.refresh_mode = normalize_refresh_mode(&self.refresh_mode).to_string();
        self.random_refresh_tier = normalize_random_tier(&self.random_refresh_tier).to_string();
        if !ALLOWED_FIXED_INTERVALS.contains(&self.refresh_interval_minutes) {
            self.refresh_interval_minutes = DEFAULT_FIXED_INTERVAL_MINUTES;
        }
        self.active_provider = normalize_provider(&self.active_provider).to_string();
        self.hidden_providers =
            sanitize_hidden_providers(&self.hidden_providers, &self.active_provider);
        if self.hidden_providers.contains(&self.active_provider) {
            if let Some(&first_visible) = ALL_PROVIDERS
                .iter()
                .find(|&&p| !self.hidden_providers.iter().any(|h| h == p))
            {
                self.active_provider = first_visible.to_string();
            }
        }
        self.tray_provider = normalize_tray_provider(&self.tray_provider).to_string();
        self.tray_quota_providers =
            sanitize_tray_quota_providers(&self.tray_quota_providers, &self.hidden_providers);
        self.tray_quota_metric = normalize_tray_quota_metric(&self.tray_quota_metric).to_string();
        self.custom_agy_path = sanitize_optional_path(self.custom_agy_path);
        self.custom_codex_path = sanitize_optional_path(self.custom_codex_path);
        self.custom_claude_path = sanitize_optional_path(self.custom_claude_path);
        self.custom_grok_path = sanitize_optional_path(self.custom_grok_path);
        self.custom_kimi_path = sanitize_optional_path(self.custom_kimi_path);
        self.custom_minimax_path = sanitize_optional_path(self.custom_minimax_path);
        self.custom_codebuddy_path = sanitize_optional_path(self.custom_codebuddy_path);
        self.custom_qoder_path = sanitize_optional_path(self.custom_qoder_path);
        self.custom_trae_path = sanitize_optional_path(self.custom_trae_path);
        self.custom_commandcode_path = sanitize_optional_path(self.custom_commandcode_path);
        self.alert_thresholds = sanitize_thresholds(self.alert_thresholds);
        self.update_proxy_mode = normalize_update_proxy_mode(&self.update_proxy_mode).to_string();
        self.update_custom_proxy = sanitize_optional_path(self.update_custom_proxy);
        self.skipped_update_version = sanitize_optional_path(self.skipped_update_version);
        self
    }
}

/// Parse persisted settings JSON with backward-compatible migration from pre-random configs:
/// - Legacy configs lacking `refresh_mode` with a supported fixed interval keep `"fixed"`.
/// - Legacy configs lacking `refresh_mode` with `refresh_interval_minutes == 0` (old default)
///   upgrade to the new default `"random"` (`"balanced"` tier).
pub fn parse_settings_json(raw: &str) -> Option<AppSettings> {
    let mut val: Value = serde_json::from_str(raw).ok()?;
    let obj = val.as_object_mut()?;
    // Strip explicit `null` entries so individual null fields (e.g. `"hidden_providers": null`
    // or `"alert_thresholds": null`) fall back to `#[serde(default)]` instead of wiping all settings.
    obj.retain(|_, v| !v.is_null());

    let has_refresh_mode = obj.contains_key("refresh_mode");
    let legacy_interval = obj
        .get("refresh_interval_minutes")
        .and_then(|v| v.as_u64())
        .map(|v| v as u32);

    let mut settings: AppSettings = serde_json::from_value(val).ok()?;
    if !has_refresh_mode {
        if let Some(mins) = legacy_interval {
            if ALLOWED_FIXED_INTERVALS.contains(&mins) {
                settings.refresh_mode = REFRESH_MODE_FIXED.to_string();
                settings.refresh_interval_minutes = mins;
            } else {
                settings.refresh_mode = REFRESH_MODE_RANDOM.to_string();
                settings.refresh_interval_minutes = DEFAULT_FIXED_INTERVAL_MINUTES;
            }
        }
    }
    Some(settings.sanitize())
}

pub(crate) fn app_data_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("vibebar")
}

fn legacy_agy_usage_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("agy-usage")
}

fn legacy_data_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("agy-quota")
}

fn settings_path() -> PathBuf {
    app_data_dir().join("settings.json")
}

fn cache_filename_for(provider: &str) -> Option<&'static str> {
    match provider.trim().to_ascii_lowercase().as_str() {
        PROVIDER_ANTIGRAVITY => Some("last-quota.json"),
        PROVIDER_CODEX => Some("last-quota-codex.json"),
        PROVIDER_CLAUDE => Some("last-quota-claude.json"),
        PROVIDER_GROK => Some("last-quota-grok.json"),
        PROVIDER_KIMI => Some("last-quota-kimi.json"),
        PROVIDER_MINIMAX => Some("last-quota-minimax.json"),
        PROVIDER_CODEBUDDY => Some("last-quota-codebuddy.json"),
        PROVIDER_QODER => Some("last-quota-qoder.json"),
        PROVIDER_TRAE => Some("last-quota-trae.json"),
        PROVIDER_COMMANDCODE => Some("last-quota-commandcode.json"),
        _ => None,
    }
}

fn cache_path_for(provider: &str) -> Option<PathBuf> {
    cache_filename_for(provider).map(|name| app_data_dir().join(name))
}

fn token_cache_filename_for(provider_filter: &str) -> &'static str {
    match provider_filter.trim().to_ascii_lowercase().as_str() {
        PROVIDER_ANTIGRAVITY => "last-tokens-antigravity.json",
        PROVIDER_CODEX => "last-tokens-codex.json",
        PROVIDER_CLAUDE => "last-tokens-claude.json",
        PROVIDER_GROK => "last-tokens-grok.json",
        PROVIDER_KIMI => "last-tokens-kimi.json",
        PROVIDER_MINIMAX => "last-tokens-minimax.json",
        PROVIDER_CODEBUDDY => "last-tokens-codebuddy.json",
        PROVIDER_QODER => "last-tokens-qoder.json",
        PROVIDER_TRAE => "last-tokens-trae.json",
        PROVIDER_COMMANDCODE => "last-tokens-commandcode.json",
        _ => "last-tokens-all.json",
    }
}

fn token_cache_path_for(provider_filter: &str) -> PathBuf {
    app_data_dir().join(token_cache_filename_for(provider_filter))
}

pub(crate) fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create config dir: {e}"))?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("data.bin");
    let tmp = path.with_file_name(format!(".{file_name}.{pid}.{seq}.tmp"));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Failed to write temp file: {e}"));
    }

    #[cfg(windows)]
    {
        let mut last_err = String::from("rename failed");
        for attempt in 0..4 {
            match fs::rename(&tmp, path) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    let retryable = e.kind() == std::io::ErrorKind::PermissionDenied
                        || matches!(e.raw_os_error(), Some(5 | 32 | 33));
                    last_err = e.to_string();
                    if retryable && attempt < 3 {
                        std::thread::sleep(std::time::Duration::from_millis(15));
                    } else {
                        break;
                    }
                }
            }
        }
        let _ = fs::remove_file(&tmp);
        Err(format!("Failed to commit file: {last_err}"))
    }

    #[cfg(not(windows))]
    {
        if let Err(e) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("Failed to commit file: {e}"));
        }
        Ok(())
    }
}

fn write_atomic_json(path: &Path, json: &str) -> Result<(), String> {
    write_atomic_bytes(path, json.as_bytes())
}

fn settings_file_exists_in_paths(paths: &[&Path]) -> bool {
    paths.iter().any(|path| {
        fs::read_to_string(path)
            .ok()
            .and_then(|raw| parse_settings_json(&raw))
            .is_some()
    })
}

pub fn settings_file_exists() -> bool {
    let primary = settings_path();
    let fallback_agy_usage = legacy_agy_usage_dir().join("settings.json");
    let fallback_legacy = legacy_data_dir().join("settings.json");
    settings_file_exists_in_paths(&[&primary, &fallback_agy_usage, &fallback_legacy])
}

fn load_settings_from_paths(primary: &Path, fallbacks: &[&Path]) -> AppSettings {
    if primary.is_file() {
        if let Ok(raw) = fs::read_to_string(primary) {
            if let Some(parsed) = parse_settings_json(&raw) {
                return parsed;
            }
        }
        // Primary file exists on disk but is empty, non-UTF8, or corrupt JSON: preserve a
        // one-time forensic backup before falling back to legacy settings locations.
        let backup_path = primary.with_file_name("settings.json.corrupt.bak");
        if !backup_path.exists() {
            let _ = fs::copy(primary, &backup_path);
        }
    }

    for fallback in fallbacks {
        if let Ok(raw) = fs::read_to_string(fallback) {
            if let Some(parsed) = parse_settings_json(&raw) {
                return parsed;
            }
        }
    }

    AppSettings::default()
}

pub fn load_settings() -> AppSettings {
    let primary = settings_path();
    let fallback_agy_usage = legacy_agy_usage_dir().join("settings.json");
    let fallback_legacy = legacy_data_dir().join("settings.json");
    load_settings_from_paths(&primary, &[&fallback_agy_usage, &fallback_legacy])
}

pub fn save_settings(settings: &AppSettings) -> Result<(), String> {
    let json = serde_json::to_string_pretty(settings)
        .map_err(|e| format!("Failed to serialize settings: {e}"))?;
    write_atomic_json(&settings_path(), &json)
}

fn load_cached_snapshot_from_paths(normalized: &str, paths: &[&Path]) -> Option<QuotaSnapshot> {
    for path in paths {
        let Ok(raw) = fs::read_to_string(path) else {
            continue;
        };
        if let Ok(mut snap) = serde_json::from_str::<QuotaSnapshot>(&raw) {
            snap.provider = normalized.to_string();
            snap.cached = true;
            return Some(snap);
        }
    }
    None
}

pub fn load_cached_snapshot_for(provider: &str) -> Option<QuotaSnapshot> {
    let normalized = match provider.trim().to_ascii_lowercase().as_str() {
        PROVIDER_ANTIGRAVITY => PROVIDER_ANTIGRAVITY,
        PROVIDER_CODEX => PROVIDER_CODEX,
        PROVIDER_CLAUDE => PROVIDER_CLAUDE,
        PROVIDER_GROK => PROVIDER_GROK,
        PROVIDER_KIMI => PROVIDER_KIMI,
        PROVIDER_MINIMAX => PROVIDER_MINIMAX,
        PROVIDER_CODEBUDDY => PROVIDER_CODEBUDDY,
        PROVIDER_QODER => PROVIDER_QODER,
        PROVIDER_TRAE => PROVIDER_TRAE,
        PROVIDER_COMMANDCODE => PROVIDER_COMMANDCODE,
        _ => return None,
    };
    let file_name = cache_filename_for(normalized)?;
    let path = app_data_dir().join(file_name);
    let fallback_agy_usage = legacy_agy_usage_dir().join(file_name);
    if normalized == PROVIDER_ANTIGRAVITY {
        let fallback_legacy = legacy_data_dir().join("last-quota.json");
        load_cached_snapshot_from_paths(normalized, &[&path, &fallback_agy_usage, &fallback_legacy])
    } else {
        load_cached_snapshot_from_paths(normalized, &[&path, &fallback_agy_usage])
    }
}

pub fn save_cached_snapshot_for(provider: &str, snapshot: &QuotaSnapshot) {
    let Some(path) = cache_path_for(provider) else {
        return;
    };
    let mut to_save = snapshot.clone();
    to_save.provider = normalize_provider(provider).to_string();
    if let Ok(json) = serde_json::to_string_pretty(&to_save) {
        let _ = write_atomic_json(&path, &json);
    }
}

#[allow(dead_code)]
pub fn load_cached_snapshot() -> Option<QuotaSnapshot> {
    load_cached_snapshot_for(PROVIDER_ANTIGRAVITY)
}

#[allow(dead_code)]
pub fn save_cached_snapshot(snapshot: &QuotaSnapshot) {
    let provider = if snapshot.provider.trim().is_empty() {
        PROVIDER_ANTIGRAVITY
    } else {
        snapshot.provider.as_str()
    };
    save_cached_snapshot_for(provider, snapshot);
}

pub fn load_cached_token_usage_for(provider_filter: Option<&str>) -> Option<LocalTokenUsageReport> {
    let key = provider_filter.unwrap_or("all");
    let path = token_cache_path_for(key);
    let raw = fs::read_to_string(&path).ok()?;
    let report = serde_json::from_str::<LocalTokenUsageReport>(&raw).ok()?;
    // Reject cross-midnight stale caches so a previous calendar day is never labeled "Today".
    let today_local = chrono::Local::now().date_naive();
    let scanned_local = chrono::DateTime::parse_from_rfc3339(&report.scanned_at)
        .ok()
        .map(|dt| dt.with_timezone(&chrono::Local).date_naive());
    if scanned_local != Some(today_local) {
        return None;
    }
    Some(report)
}

pub fn save_cached_token_usage_for(provider_filter: &str, report: &LocalTokenUsageReport) {
    let path = token_cache_path_for(provider_filter);
    if let Ok(json) = serde_json::to_string(report) {
        let _ = write_atomic_json(&path, &json);
    }
}

pub const MIN_DISPLAYABLE_HEATMAP_SCHEMA_VERSION: u32 = 3;
pub const HEATMAP_CACHE_FRESH_TTL_SECS: i64 = 180;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedHeatmapUsage {
    pub report: HeatmapUsageReport,
    pub stale: bool,
}

pub fn parse_cached_heatmap_usage(
    raw: &str,
    now_utc: chrono::DateTime<chrono::Utc>,
    today_str: &str,
) -> Option<CachedHeatmapUsage> {
    let report = serde_json::from_str::<HeatmapUsageReport>(raw).ok()?;
    if report.schema_version < MIN_DISPLAYABLE_HEATMAP_SCHEMA_VERSION || report.daily.is_empty() {
        return None;
    }
    let age_stale = chrono::DateTime::parse_from_rfc3339(&report.scanned_at)
        .ok()
        .map(|dt| {
            let secs = (now_utc - dt.with_timezone(&chrono::Utc)).num_seconds();
            secs >= HEATMAP_CACHE_FRESH_TTL_SECS
        })
        .unwrap_or(true);
    let stale = report.today != today_str
        || report.schema_version < crate::token_usage::HEATMAP_SCHEMA_VERSION
        || age_stale;
    Some(CachedHeatmapUsage { report, stale })
}

fn heatmap_cache_path() -> PathBuf {
    app_data_dir().join("last-heatmap-usage.json")
}

pub fn load_cached_heatmap_usage() -> Option<CachedHeatmapUsage> {
    let raw = fs::read_to_string(heatmap_cache_path()).ok()?;
    let today_str = chrono::Local::now().date_naive().format("%Y-%m-%d").to_string();
    parse_cached_heatmap_usage(&raw, chrono::Utc::now(), &today_str)
}

pub fn save_cached_heatmap_usage(report: &HeatmapUsageReport) {
    if let Ok(json) = serde_json::to_string(report) {
        let _ = write_atomic_json(&heatmap_cache_path(), &json);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refresh_policy::{RANDOM_TIER_ACTIVE, REFRESH_MODE_MANUAL};

    #[test]
    fn deserializes_legacy_settings_with_multi_provider_defaults() {
        let raw = r#"{
            "language": "zh",
            "refresh_interval_minutes": 30,
            "custom_agy_path": "/usr/local/bin/agy",
            "show_tray_title": false,
            "pinned": true,
            "mask_account": true
        }"#;
        let clean = parse_settings_json(raw).unwrap();
        assert_eq!(clean.language, "zh");
        assert_eq!(clean.refresh_mode, REFRESH_MODE_FIXED);
        assert_eq!(clean.refresh_interval_minutes, 30);
        assert_eq!(clean.active_provider, "antigravity");
        assert_eq!(clean.tray_provider, "active");
        assert_eq!(clean.custom_agy_path.as_deref(), Some("/usr/local/bin/agy"));
        assert_eq!(clean.custom_codex_path, None);
        assert_eq!(clean.custom_claude_path, None);
        assert!(!clean.show_tray_title);
        assert!(!clean.show_tray_tokens);
        assert!(clean.pinned);
        assert!(clean.mask_account);
        assert!(clean.low_quota_alert_enabled);
        assert_eq!(clean.alert_thresholds, vec![10, 5]);
    }

    #[test]
    fn sanitizes_provider_fields_and_empty_paths() {
        let raw = AppSettings {
            language: "ZH-CN".to_string(),
            refresh_interval_minutes: 99,
            active_provider: "CODEX".to_string(),
            custom_agy_path: Some("   ".to_string()),
            custom_codex_path: Some("  /opt/homebrew/bin/codex  ".to_string()),
            custom_claude_path: Some("".to_string()),
            show_tray_title: true,
            tray_provider: "invalid".to_string(),
            pinned: false,
            hide_dock_icon: false,
            mask_account: false,
            ..AppSettings::default()
        };
        let clean = raw.sanitize();
        assert_eq!(clean.language, "zh");
        assert_eq!(clean.refresh_interval_minutes, DEFAULT_FIXED_INTERVAL_MINUTES);
        assert_eq!(clean.active_provider, "codex");
        assert_eq!(clean.tray_provider, "active");
        assert_eq!(clean.custom_agy_path, None);
        assert_eq!(
            clean.custom_codex_path.as_deref(),
            Some("/opt/homebrew/bin/codex")
        );
        assert_eq!(clean.custom_claude_path, None);

        let legacy_pinned_tray = AppSettings {
            tray_provider: "CLAUDE".to_string(),
            active_provider: "unknown".to_string(),
            ..AppSettings::default()
        }
        .sanitize();
        assert_eq!(legacy_pinned_tray.tray_provider, "active");
        assert_eq!(legacy_pinned_tray.active_provider, "antigravity");
    }

    #[test]
    fn maps_cache_filenames_per_provider() {
        assert_eq!(cache_filename_for("antigravity"), Some("last-quota.json"));
        assert_eq!(cache_filename_for("codex"), Some("last-quota-codex.json"));
        assert_eq!(cache_filename_for("claude"), Some("last-quota-claude.json"));
        assert_eq!(cache_filename_for("unknown"), None);
        assert_eq!(
            token_cache_filename_for("antigravity"),
            "last-tokens-antigravity.json"
        );
        assert_eq!(token_cache_filename_for("codex"), "last-tokens-codex.json");
        assert_eq!(
            token_cache_filename_for("claude"),
            "last-tokens-claude.json"
        );
        assert_eq!(token_cache_filename_for("all"), "last-tokens-all.json");
        assert_eq!(token_cache_filename_for("unknown"), "last-tokens-all.json");
    }

    #[test]
    fn default_settings_use_balanced_random_mode() {
        let s = AppSettings::default();
        assert_eq!(s.refresh_mode, REFRESH_MODE_RANDOM);
        assert_eq!(s.random_refresh_tier, RANDOM_TIER_BALANCED);
        assert_eq!(s.refresh_interval_minutes, 30);
        assert_eq!(s.active_provider, PROVIDER_ANTIGRAVITY);
        assert_eq!(s.tray_provider, "active");
        assert!(s.show_tray_title);
        assert!(!s.show_tray_tokens);
        assert!(s.low_quota_alert_enabled);
        assert_eq!(s.alert_thresholds, vec![10, 5]);
    }

    #[test]
    fn migrates_legacy_settings_cleanly() {
        // Legacy default (0 = manual) upgrades to new default random mode
        let legacy_default = r#"{"language":"zh","refresh_interval_minutes":0}"#;
        let parsed = parse_settings_json(legacy_default).unwrap();
        assert_eq!(parsed.language, "zh");
        assert_eq!(parsed.refresh_mode, REFRESH_MODE_RANDOM);
        assert_eq!(parsed.random_refresh_tier, RANDOM_TIER_BALANCED);
        assert_eq!(parsed.refresh_interval_minutes, 30);
        assert!(parsed.low_quota_alert_enabled);
        assert_eq!(parsed.alert_thresholds, vec![10, 5]);

        // Legacy explicit fixed interval (15/30/60) stays fixed with that interval
        let legacy_fixed = r#"{"language":"en","refresh_interval_minutes":15}"#;
        let parsed = parse_settings_json(legacy_fixed).unwrap();
        assert_eq!(parsed.refresh_mode, REFRESH_MODE_FIXED);
        assert_eq!(parsed.refresh_interval_minutes, 15);

        // Explicit manual mode is preserved
        let explicit_manual =
            r#"{"refresh_mode":"manual","random_refresh_tier":"active","refresh_interval_minutes":60}"#;
        let parsed = parse_settings_json(explicit_manual).unwrap();
        assert_eq!(parsed.refresh_mode, REFRESH_MODE_MANUAL);
        assert_eq!(parsed.random_refresh_tier, RANDOM_TIER_ACTIVE);
        assert_eq!(parsed.refresh_interval_minutes, 60);
    }

    #[test]
    fn short_refresh_presets_survive_settings_round_trip() {
        for tier in ["rapid", "quick"] {
            let settings = AppSettings {
                random_refresh_tier: tier.to_string(),
                ..AppSettings::default()
            };
            let parsed = parse_settings_json(&serde_json::to_string(&settings).unwrap()).unwrap();
            assert_eq!(parsed.refresh_mode, REFRESH_MODE_RANDOM);
            assert_eq!(parsed.random_refresh_tier, tier);
        }
        for mins in [2, 5, 10] {
            let settings = AppSettings {
                refresh_mode: REFRESH_MODE_FIXED.to_string(),
                refresh_interval_minutes: mins,
                ..AppSettings::default()
            };
            let parsed = parse_settings_json(&serde_json::to_string(&settings).unwrap()).unwrap();
            assert_eq!(parsed.refresh_mode, REFRESH_MODE_FIXED);
            assert_eq!(parsed.refresh_interval_minutes, mins);
        }
    }

    #[test]
    fn sanitizes_invalid_values() {
        let bad = AppSettings {
            language: "fr".to_string(),
            refresh_mode: "turbo".to_string(),
            random_refresh_tier: "instant".to_string(),
            refresh_interval_minutes: 1,
            custom_agy_path: Some("   ".to_string()),
            alert_thresholds: vec![0, 99],
            ..AppSettings::default()
        }
        .sanitize();
        assert_eq!(bad.language, "auto");
        assert_eq!(bad.refresh_mode, REFRESH_MODE_RANDOM);
        assert_eq!(bad.random_refresh_tier, RANDOM_TIER_BALANCED);
        assert_eq!(bad.refresh_interval_minutes, 30);
        assert_eq!(bad.custom_agy_path, None);
        assert_eq!(bad.alert_thresholds, vec![10, 5]);
    }

    #[test]
    fn sanitizes_hidden_providers_and_keeps_active_visible() {
        // Hiding active provider and tray provider cleanly falls back to first visible
        let s = AppSettings {
            active_provider: "claude".to_string(),
            tray_provider: "grok".to_string(),
            hidden_providers: vec![
                "GROK".to_string(),
                "claude".to_string(),
                "unknown".to_string(),
                "claude".to_string(),
            ],
            ..AppSettings::default()
        }
        .sanitize();
        assert_eq!(s.hidden_providers, vec!["claude", "grok"]);
        assert_eq!(s.active_provider, "antigravity");
        assert_eq!(s.tray_provider, "active");

        // Attempting to hide all 10 providers keeps active_provider visible
        let all_hidden = AppSettings {
            active_provider: "codex".to_string(),
            hidden_providers: vec![
                "antigravity".to_string(),
                "codex".to_string(),
                "claude".to_string(),
                "grok".to_string(),
                "kimi".to_string(),
                "minimax".to_string(),
                "codebuddy".to_string(),
                "qoder".to_string(),
                "trae".to_string(),
                "commandcode".to_string(),
            ],
            ..AppSettings::default()
        }
        .sanitize();
        assert_eq!(
            all_hidden.hidden_providers,
            vec![
                "antigravity",
                "claude",
                "grok",
                "kimi",
                "minimax",
                "codebuddy",
                "qoder",
                "trae",
                "commandcode"
            ]
        );
        assert_eq!(all_hidden.active_provider, "codex");

        // Update proxy mode sanitization
        let p = AppSettings {
            update_proxy_mode: "BOGUS".to_string(),
            update_custom_proxy: Some("   ".to_string()),
            ..AppSettings::default()
        }
        .sanitize();
        assert_eq!(p.update_proxy_mode, "system");
        assert_eq!(p.update_custom_proxy, None);
    }

    #[test]
    fn parse_settings_json_survives_null_fields_and_preserves_other_settings() {
        let raw = r#"{
            "language": "zh",
            "active_provider": "claude",
            "pinned": true,
            "mask_account": true,
            "custom_codex_path": "/opt/homebrew/bin/codex",
            "hidden_providers": null,
            "alert_thresholds": null,
            "tray_provider": null,
            "custom_agy_path": null
        }"#;
        let parsed = parse_settings_json(raw).expect("null fields must fall back to defaults");
        assert_eq!(parsed.language, "zh");
        assert_eq!(parsed.active_provider, "claude");
        assert!(parsed.pinned);
        assert!(parsed.mask_account);
        assert_eq!(
            parsed.custom_codex_path.as_deref(),
            Some("/opt/homebrew/bin/codex")
        );
        assert!(parsed.hidden_providers.is_empty());
        assert_eq!(parsed.alert_thresholds, vec![10, 5]);
        assert_eq!(parsed.tray_provider, "active");
        assert_eq!(parsed.custom_agy_path, None);
        assert!(parse_settings_json("null").is_none());
        assert!(parse_settings_json("").is_none());
    }

    #[test]
    fn corrupt_empty_primary_settings_backs_up_and_falls_back_to_legacy() {
        let root = std::env::temp_dir().join(format!(
            "vibebar-storage-recovery-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let primary_dir = root.join("vibebar");
        let legacy_dir = root.join("agy-usage");
        fs::create_dir_all(&primary_dir).expect("create primary dir");
        fs::create_dir_all(&legacy_dir).expect("create legacy dir");

        let primary = primary_dir.join("settings.json");
        let legacy = legacy_dir.join("settings.json");
        // Empty 0-byte primary settings file (e.g. crash/truncate)
        fs::write(&primary, "").expect("write empty primary");
        assert!(
            !settings_file_exists_in_paths(&[&primary]),
            "0-byte corrupt primary file must not count as existing settings"
        );

        fs::write(
            &legacy,
            r#"{"language":"zh","active_provider":"codex","pinned":true}"#,
        )
        .expect("write legacy settings");
        assert!(settings_file_exists_in_paths(&[&primary, &legacy]));

        let loaded = load_settings_from_paths(&primary, &[&legacy]);
        assert_eq!(loaded.language, "zh");
        assert_eq!(loaded.active_provider, "codex");
        assert!(loaded.pinned);
        assert!(
            primary_dir.join("settings.json.corrupt.bak").is_file(),
            "corrupt primary settings must be backed up once"
        );

        // Cached snapshot recovery: corrupt primary falls back to valid legacy snapshot
        let primary_snap = primary_dir.join("last-quota.json");
        let legacy_snap = legacy_dir.join("last-quota.json");
        fs::write(&primary_snap, "{broken json").expect("write corrupt snap");
        fs::write(
            &legacy_snap,
            r#"{"provider":"antigravity","source":"official-agy-cli","agy_binary":"/bin/agy","cli_version":"1.0","account":null,"plan":"Pro","fetched_at":"2026-12-01T00:00:00Z","cached":false,"groups":[]}"#,
        )
        .expect("write valid legacy snap");
        let snap = load_cached_snapshot_from_paths(
            PROVIDER_ANTIGRAVITY,
            &[&primary_snap, &legacy_snap],
        )
        .expect("must recover valid legacy snapshot");
        assert!(snap.cached);
        assert_eq!(snap.plan.as_deref(), Some("Pro"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn normalize_tray_provider_always_migrates_legacy_values_to_active() {
        assert_eq!(normalize_tray_provider("active"), "active");
        assert_eq!(normalize_tray_provider("codebuddy"), "active");
        assert_eq!(normalize_tray_provider("cbc"), "active");
        assert_eq!(normalize_tray_provider("workbuddy"), "active");
        assert_eq!(normalize_tray_provider("codex"), "active");
        assert_eq!(normalize_tray_provider("minimax"), "active");

        let parsed = parse_settings_json(
            r#"{"active_provider":"antigravity","tray_provider":"minimax"}"#,
        )
        .expect("legacy pinned tray_provider json should parse");
        assert_eq!(parsed.active_provider, PROVIDER_ANTIGRAVITY);
        assert_eq!(parsed.tray_provider, "active");
    }

    #[test]
    fn theme_defaults_normalizes_and_deserializes_backward_compatibly() {
        // Default is "system"
        assert_eq!(AppSettings::default().theme, "system");

        // normalize_theme valid, case-insensitive, whitespace-trimmed, and fallback cases
        assert_eq!(normalize_theme("system"), "system");
        assert_eq!(normalize_theme("light"), "light");
        assert_eq!(normalize_theme("dark"), "dark");
        assert_eq!(normalize_theme("  LIGHT  "), "light");
        assert_eq!(normalize_theme("DaRk"), "dark");
        assert_eq!(normalize_theme("SYSTEM"), "system");
        assert_eq!(normalize_theme(""), "system");
        assert_eq!(normalize_theme("auto"), "system");
        assert_eq!(normalize_theme("obsidian"), "system");

        // sanitize() normalizes theme
        let sanitized = AppSettings {
            theme: "  DARK ".to_string(),
            ..AppSettings::default()
        }
        .sanitize();
        assert_eq!(sanitized.theme, "dark");

        let sanitized_invalid = AppSettings {
            theme: "sepia".to_string(),
            ..AppSettings::default()
        }
        .sanitize();
        assert_eq!(sanitized_invalid.theme, "system");

        // Backward-compatible deserialization: missing "theme"
        let missing = parse_settings_json(r#"{"language":"en","pinned":true}"#).unwrap();
        assert_eq!(missing.theme, "system");

        // Backward-compatible deserialization: null "theme"
        let null_theme =
            parse_settings_json(r#"{"language":"zh","theme":null,"pinned":true}"#).unwrap();
        assert_eq!(null_theme.theme, "system");
        assert_eq!(null_theme.language, "zh");
        assert!(null_theme.pinned);

        // Explicit valid and invalid JSON values
        let explicit_dark = parse_settings_json(r#"{"theme":" DARK "}"#).unwrap();
        assert_eq!(explicit_dark.theme, "dark");
        let explicit_bad = parse_settings_json(r#"{"theme":"bogus"}"#).unwrap();
        assert_eq!(explicit_bad.theme, "system");
    }

    #[test]
    fn tray_quota_providers_and_metric_sanitize_and_migrate_cleanly() {
        assert_eq!(normalize_tray_quota_metric("weekly"), TRAY_METRIC_WEEKLY);
        assert_eq!(normalize_tray_quota_metric("  5H "), TRAY_METRIC_SESSION);
        assert_eq!(normalize_tray_quota_metric("session"), TRAY_METRIC_SESSION);
        assert_eq!(normalize_tray_quota_metric("lowest"), TRAY_METRIC_LOWEST);
        assert_eq!(normalize_tray_quota_metric("MIN"), TRAY_METRIC_LOWEST);
        assert_eq!(normalize_tray_quota_metric("unknown"), TRAY_METRIC_WEEKLY);

        let sanitized = AppSettings {
            tray_quota_providers: vec![
                "mmx".to_string(),
                "openai".to_string(),
                "anthropic".to_string(),
                "codebuddy".to_string(),
                "codex".to_string(),
                "bogus".to_string(),
            ],
            hidden_providers: vec!["claude".to_string()],
            tray_quota_metric: "5h".to_string(),
            ..AppSettings::default()
        }
        .sanitize();
        assert_eq!(
            sanitized.tray_quota_providers,
            vec![PROVIDER_CODEX.to_string(), PROVIDER_MINIMAX.to_string()]
        );
        assert_eq!(sanitized.tray_quota_metric, TRAY_METRIC_SESSION);

        // Legacy settings JSON without new fields migrates to Follow Active + Weekly
        let legacy = parse_settings_json(
            r#"{"active_provider":"antigravity","tray_provider":"minimax","show_tray_title":true,"show_tray_tokens":false}"#,
        )
        .expect("legacy settings json should parse");
        assert!(legacy.tray_quota_providers.is_empty());
        assert_eq!(legacy.tray_quota_metric, TRAY_METRIC_WEEKLY);
        assert_eq!(legacy.tray_provider, "active");

        // Null resilience for new fields
        let with_nulls = parse_settings_json(
            r#"{"tray_quota_providers":null,"tray_quota_metric":null,"show_tray_tokens":true}"#,
        )
        .expect("null fields should fall back to defaults");
        assert!(with_nulls.tray_quota_providers.is_empty());
        assert_eq!(with_nulls.tray_quota_metric, TRAY_METRIC_WEEKLY);
        assert!(with_nulls.show_tray_tokens);

        // Full round-trip with multi-select and lowest metric
        let multi = parse_settings_json(
            r#"{"tray_quota_providers":["minimax","codex","claude"],"tray_quota_metric":"lowest","show_tray_tokens":true}"#,
        )
        .expect("multi-provider settings should parse");
        assert_eq!(
            multi.tray_quota_providers,
            vec![
                PROVIDER_CODEX.to_string(),
                PROVIDER_CLAUDE.to_string(),
                PROVIDER_MINIMAX.to_string()
            ]
        );
        assert_eq!(multi.tray_quota_metric, TRAY_METRIC_LOWEST);
        assert!(multi.show_tray_tokens);
    }

    #[test]
    fn hide_dock_icon_defaults_to_false_and_roundtrips() {
        assert!(!AppSettings::default().hide_dock_icon);

        let missing = parse_settings_json(r#"{"language":"en"}"#).unwrap();
        assert!(!missing.hide_dock_icon);

        let null_val = parse_settings_json(r#"{"hide_dock_icon":null,"pinned":true}"#).unwrap();
        assert!(!null_val.hide_dock_icon);
        assert!(null_val.pinned);

        let enabled = parse_settings_json(r#"{"hide_dock_icon":true}"#).unwrap();
        assert!(enabled.hide_dock_icon);
    }
}
