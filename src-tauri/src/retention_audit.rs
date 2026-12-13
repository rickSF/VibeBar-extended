//! Pure read-only inspector for CLI local session retention settings (>30D history).
//!
//! Only inspects public, non-sensitive local configuration JSON files (`settings.json`) for the
//! CLIs that support automatic age-based session cleanup:
//! - Claude Code (`~/.claude/settings.json` / `$CLAUDE_CONFIG_DIR/settings.json` → `cleanupPeriodDays`, default 30d)
//! - Gemini CLI (`~/.gemini/settings.json` → `general.sessionRetention`, default enabled=true, maxAge="30d")
//! - CodeBuddy CLI (`~/.codebuddy/settings.json` / `$CODEBUDDY_CONFIG_DIR/settings.json` → `cleanupPeriodDays`, default 30d)
//! - Qoder / Qoder CN CLI (`~/.qoder*/settings.json` → `general.sessionRetention`, default enabled=false)
//!
//! Strictly read-only: NEVER writes, creates, or modifies any third-party CLI file, and NEVER
//! reads auth/token/credential files.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const DEFAULT_RETENTION_CAP_DAYS: u32 = 30;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CliRetentionStatus {
    pub id: String,
    pub provider_id: String,
    pub label: String,
    pub installed_or_present: bool,
    pub settings_path: String,
    pub display_path: String,
    pub settings_exists: bool,
    /// One of `"limited_default"`, `"limited_custom"`, `"extended"`, `"unlimited"`.
    pub status: String,
    /// Effective retention cap in days, or `None` when automatic cleanup is disabled.
    pub effective_days: Option<u32>,
    /// True when the CLI is present locally AND currently capped at `<= 30` days.
    pub needs_attention: bool,
    pub config_key: String,
    pub snippet_json: String,
    pub cli_command: Option<String>,
}

const CLAUDE_SNIPPET: &str = "{\n  \"cleanupPeriodDays\": 180\n}";
const GEMINI_SNIPPET: &str =
    "{\n  \"general\": {\n    \"sessionRetention\": {\n      \"enabled\": true,\n      \"maxAge\": \"180d\"\n    }\n  }\n}";
const CODEBUDDY_SNIPPET: &str = "{\n  \"cleanupPeriodDays\": 180\n}";
const QODER_SNIPPET: &str =
    "{\n  \"general\": {\n    \"sessionRetention\": {\n      \"enabled\": false\n    }\n  }\n}";

fn expand_tilde_with_home(raw: &str, home: Option<&Path>) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(h) = home {
        if trimmed == "~" {
            return h.to_path_buf();
        }
        if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
            return h.join(rest);
        }
    }
    PathBuf::from(trimmed)
}

fn format_display_path(path: &Path, home: Option<&Path>) -> String {
    if let Some(h) = home {
        if let Ok(rel) = path.strip_prefix(h) {
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if rel_str.is_empty() {
                return "~".to_string();
            }
            return format!("~/{rel_str}");
        }
    }
    path.to_string_lossy().into_owned()
}

/// Parse CLI duration strings like `"30d"`, `"180d"`, `"26w"`, `"6m"`, `"720h"`, or `"180"` into
/// whole days. Returns `None` for `0` or invalid/malformed strings.
pub(crate) fn parse_retention_duration_days(raw: &str) -> Option<u32> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    if let Ok(days) = s.parse::<u64>() {
        return (days >= 1).then(|| days.min(u32::MAX as u64) as u32);
    }
    let last = s.chars().last()?;
    let num_part = &s[..s.len() - last.len_utf8()];
    let val = num_part.trim().parse::<u64>().ok()?;
    if val == 0 {
        return None;
    }
    let days = match last {
        'd' => val,
        'w' => val.saturating_mul(7),
        'm' => val.saturating_mul(30),
        'y' => val.saturating_mul(365),
        'h' => val.div_ceil(24).max(1),
        _ => return None,
    };
    Some(days.min(u32::MAX as u64) as u32)
}

fn read_json_file(path: &Path) -> Option<Value> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<Value>(&raw).ok()
}

fn extract_positive_days_number(val: Option<&Value>) -> Option<u32> {
    let v = val?;
    if let Some(u) = v.as_u64() {
        return (u >= 1).then(|| u.min(u32::MAX as u64) as u32);
    }
    if let Some(i) = v.as_i64() {
        return (i >= 1).then(|| (i as u64).min(u32::MAX as u64) as u32);
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f >= 1.0 {
            return Some((f.floor() as u64).min(u32::MAX as u64) as u32);
        }
    }
    None
}

fn evaluate_cleanup_period_days(
    id: &str,
    provider_id: &str,
    label: &str,
    config_dir: &Path,
    home: Option<&Path>,
    snippet_json: &str,
    cli_command: Option<&str>,
) -> CliRetentionStatus {
    let settings_path = config_dir.join("settings.json");
    let settings_exists = settings_path.is_file();
    let installed_or_present = settings_exists || config_dir.is_dir();

    let configured_days = if settings_exists {
        read_json_file(&settings_path)
            .and_then(|v| extract_positive_days_number(v.get("cleanupPeriodDays")))
    } else {
        None
    };

    let (status, effective_days) = match configured_days {
        None => ("limited_default".to_string(), Some(DEFAULT_RETENTION_CAP_DAYS)),
        Some(d) if d <= DEFAULT_RETENTION_CAP_DAYS => ("limited_custom".to_string(), Some(d)),
        Some(d) => ("extended".to_string(), Some(d)),
    };
    let needs_attention =
        installed_or_present && effective_days.is_some_and(|d| d <= DEFAULT_RETENTION_CAP_DAYS);

    CliRetentionStatus {
        id: id.to_string(),
        provider_id: provider_id.to_string(),
        label: label.to_string(),
        installed_or_present,
        settings_path: settings_path.to_string_lossy().into_owned(),
        display_path: format_display_path(&settings_path, home),
        settings_exists,
        status,
        effective_days,
        needs_attention,
        config_key: "cleanupPeriodDays".to_string(),
        snippet_json: snippet_json.to_string(),
        cli_command: cli_command.map(str::to_string),
    }
}

struct RetentionBlockSpec<'a> {
    id: &'a str,
    provider_id: &'a str,
    label: &'a str,
    default_enabled: bool,
    snippet_json: &'a str,
}

fn evaluate_session_retention_block(
    spec: &RetentionBlockSpec<'_>,
    config_dir: &Path,
    installed_or_present: bool,
    home: Option<&Path>,
) -> CliRetentionStatus {
    let settings_path = config_dir.join("settings.json");
    let settings_exists = settings_path.is_file();
    let present = installed_or_present || settings_exists;

    let retention_obj = if settings_exists {
        read_json_file(&settings_path).and_then(|v| {
            v.get("general")
                .and_then(|g| g.get("sessionRetention"))
                .cloned()
        })
    } else {
        None
    };

    let enabled_opt = retention_obj
        .as_ref()
        .and_then(|r| r.get("enabled"))
        .and_then(Value::as_bool);
    let effective_enabled = enabled_opt.unwrap_or(spec.default_enabled);

    let (status, effective_days) = if !effective_enabled {
        ("unlimited".to_string(), None)
    } else {
        let max_age_days = retention_obj
            .as_ref()
            .and_then(|r| r.get("maxAge"))
            .and_then(|v| {
                v.as_str()
                    .and_then(parse_retention_duration_days)
                    .or_else(|| extract_positive_days_number(Some(v)))
            });
        match max_age_days {
            None => {
                if spec.default_enabled {
                    ("limited_default".to_string(), Some(DEFAULT_RETENTION_CAP_DAYS))
                } else {
                    ("limited_custom".to_string(), Some(DEFAULT_RETENTION_CAP_DAYS))
                }
            }
            Some(d) if d <= DEFAULT_RETENTION_CAP_DAYS => {
                if spec.default_enabled && enabled_opt.is_none() && d == DEFAULT_RETENTION_CAP_DAYS {
                    ("limited_default".to_string(), Some(d))
                } else {
                    ("limited_custom".to_string(), Some(d))
                }
            }
            Some(d) => ("extended".to_string(), Some(d)),
        }
    };

    let needs_attention =
        present && effective_days.is_some_and(|d| d <= DEFAULT_RETENTION_CAP_DAYS);

    CliRetentionStatus {
        id: spec.id.to_string(),
        provider_id: spec.provider_id.to_string(),
        label: spec.label.to_string(),
        installed_or_present: present,
        settings_path: settings_path.to_string_lossy().into_owned(),
        display_path: format_display_path(&settings_path, home),
        settings_exists,
        status,
        effective_days,
        needs_attention,
        config_key: "general.sessionRetention".to_string(),
        snippet_json: spec.snippet_json.to_string(),
        cli_command: None,
    }
}

#[derive(Debug, Default)]
pub(crate) struct RetentionEnvOverrides {
    pub claude_config_dir: Option<PathBuf>,
    pub codebuddy_config_dir: Option<PathBuf>,
    pub qodercn_config_dir: Option<PathBuf>,
    pub qoder_config_dir: Option<PathBuf>,
}

impl RetentionEnvOverrides {
    fn from_process_env(home: Option<&Path>) -> Self {
        let read_env = |key: &str| {
            env::var(key)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .map(|v| expand_tilde_with_home(&v, home))
        };
        Self {
            claude_config_dir: read_env("CLAUDE_CONFIG_DIR"),
            codebuddy_config_dir: read_env("CODEBUDDY_CONFIG_DIR"),
            qodercn_config_dir: read_env("QODERCN_CONFIG_DIR"),
            qoder_config_dir: read_env("QODER_CONFIG_DIR"),
        }
    }
}

pub(crate) fn inspect_with_roots(
    home: Option<&Path>,
    overrides: &RetentionEnvOverrides,
) -> Vec<CliRetentionStatus> {
    let fallback_home = PathBuf::from(".");
    let base_home = home.unwrap_or(&fallback_home);

    // 1. Claude Code (`~/.claude/settings.json` → `cleanupPeriodDays`, default 30d)
    let claude_dir = overrides
        .claude_config_dir
        .clone()
        .unwrap_or_else(|| base_home.join(".claude"));
    let claude = evaluate_cleanup_period_days(
        "claude",
        "claude",
        "Claude Code",
        &claude_dir,
        home,
        CLAUDE_SNIPPET,
        None,
    );

    // 2. Gemini CLI (`~/.gemini/settings.json` → `general.sessionRetention`, default enabled=true, 30d)
    // Only mark Gemini CLI present if `~/.gemini/tmp` or `~/.gemini/settings.json` exists, so
    // users running Antigravity IDE (`~/.gemini/antigravity`) alone are not falsely warned.
    let gemini_dir = base_home.join(".gemini");
    let gemini_present =
        gemini_dir.join("tmp").is_dir() || gemini_dir.join("settings.json").is_file();
    let gemini_spec = RetentionBlockSpec {
        id: "gemini",
        provider_id: "antigravity",
        label: "Gemini CLI",
        default_enabled: true,
        snippet_json: GEMINI_SNIPPET,
    };
    let gemini = evaluate_session_retention_block(&gemini_spec, &gemini_dir, gemini_present, home);

    // 3. CodeBuddy CLI (`~/.codebuddy/settings.json` → `cleanupPeriodDays`, default 30d)
    let codebuddy_dir = overrides
        .codebuddy_config_dir
        .clone()
        .unwrap_or_else(|| base_home.join(".codebuddy"));
    let codebuddy = evaluate_cleanup_period_days(
        "codebuddy",
        "codebuddy",
        "CodeBuddy CLI",
        &codebuddy_dir,
        home,
        CODEBUDDY_SNIPPET,
        Some("codebuddy config set -g cleanupPeriodDays 180"),
    );

    // 4. Qoder / Qoder CN CLI (`general.sessionRetention.enabled` defaults to false; only warn
    // if user explicitly enabled automatic cleanup with maxAge <= 30d).
    let mut qoder_dirs = Vec::new();
    if let Some(ref d) = overrides.qodercn_config_dir {
        qoder_dirs.push(d.clone());
    }
    if let Some(ref d) = overrides.qoder_config_dir {
        if !qoder_dirs.contains(d) {
            qoder_dirs.push(d.clone());
        }
    }
    let default_qoder_cn = base_home.join(".qoder-cn");
    let default_qoder_intl = base_home.join(".qoder");
    for d in [default_qoder_cn, default_qoder_intl] {
        if !qoder_dirs.contains(&d) {
            qoder_dirs.push(d);
        }
    }

    let qoder_spec = RetentionBlockSpec {
        id: "qoder",
        provider_id: "qoder",
        label: "Qoder CLI",
        default_enabled: false,
        snippet_json: QODER_SNIPPET,
    };
    let qoder_candidates: Vec<CliRetentionStatus> = qoder_dirs
        .iter()
        .map(|dir| evaluate_session_retention_block(&qoder_spec, dir, dir.is_dir(), home))
        .collect();
    let qoder = qoder_candidates
        .iter()
        .find(|c| c.needs_attention)
        .or_else(|| qoder_candidates.iter().find(|c| c.settings_exists))
        .or_else(|| qoder_candidates.iter().find(|c| c.installed_or_present))
        .or_else(|| qoder_candidates.first())
        .cloned()
        .expect("qoder_candidates always has at least one default dir");

    vec![claude, gemini, codebuddy, qoder]
}

/// Inspect local session retention configuration across all CLIs that support age-based cleanup.
pub fn inspect_cli_session_retention() -> Vec<CliRetentionStatus> {
    let home = dirs::home_dir();
    let overrides = RetentionEnvOverrides::from_process_env(home.as_deref());
    inspect_with_roots(home.as_deref(), &overrides)
}

/// Reveal an allowlisted CLI's `settings.json` (or open its existing parent config directory if
/// `settings.json` hasn't been created yet) in the OS file manager. Strictly read-only: never
/// creates or modifies files, and never accepts arbitrary filesystem paths from the frontend.
pub fn open_cli_retention_settings_in_os(cli_id: &str) -> Result<String, String> {
    let normalized = cli_id.trim().to_ascii_lowercase();
    if !matches!(normalized.as_str(), "claude" | "gemini" | "codebuddy" | "qoder") {
        return Err(format!("Unsupported CLI retention settings target: {cli_id}"));
    }
    let items = inspect_cli_session_retention();
    let Some(item) = items.into_iter().find(|i| i.id == normalized) else {
        return Err(format!("Unknown CLI retention target: {cli_id}"));
    };

    let settings_path = PathBuf::from(&item.settings_path);
    let parent_dir = settings_path.parent().map(Path::to_path_buf);

    if settings_path.is_file() {
        reveal_file_in_os(&settings_path)?;
        return Ok(item.display_path);
    }
    if let Some(dir) = parent_dir {
        if dir.is_dir() {
            open_dir_in_os(&dir)?;
            return Ok(item.display_path);
        }
    }

    Err(format!(
        "Config folder not found yet for {} ({}). Run the CLI once or create the settings file manually.",
        item.label, item.display_path
    ))
}

fn reveal_file_in_os(file: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(file)
            .spawn()
            .map_err(|e| format!("Failed to reveal file in Finder: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("explorer")
            .arg(format!("/select,{}", file.display()))
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Failed to reveal file in Explorer: {e}"))?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let target = file.parent().unwrap_or(file);
        crate::linux_env::host_command("xdg-open")
            .arg(target)
            .spawn()
            .map_err(|e| format!("Failed to open config folder: {e}"))?;
        Ok(())
    }
}

fn open_dir_in_os(dir: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(dir)
            .spawn()
            .map_err(|e| format!("Failed to open folder in Finder: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("explorer")
            .arg(dir)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("Failed to open folder in Explorer: {e}"))?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        crate::linux_env::host_command("xdg-open")
            .arg(dir)
            .spawn()
            .map_err(|e| format!("Failed to open folder: {e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_home(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "vibebar-retention-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_duration_strings_and_rejects_zero() {
        assert_eq!(parse_retention_duration_days("30d"), Some(30));
        assert_eq!(parse_retention_duration_days("180d"), Some(180));
        assert_eq!(parse_retention_duration_days("26w"), Some(182));
        assert_eq!(parse_retention_duration_days("6m"), Some(180));
        assert_eq!(parse_retention_duration_days("24h"), Some(1));
        assert_eq!(parse_retention_duration_days("720h"), Some(30));
        assert_eq!(parse_retention_duration_days("365"), Some(365));
        assert_eq!(parse_retention_duration_days("0"), None);
        assert_eq!(parse_retention_duration_days("0d"), None);
        assert_eq!(parse_retention_duration_days("abc"), None);
    }

    #[test]
    fn empty_home_reports_nothing_needing_attention() {
        let home = temp_home("empty");
        let items = inspect_with_roots(Some(&home), &RetentionEnvOverrides::default());
        assert_eq!(items.len(), 4);
        assert!(items.iter().all(|i| !i.installed_or_present && !i.needs_attention));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn antigravity_only_gemini_dir_does_not_flag_gemini_cli() {
        let home = temp_home("agy-only");
        fs::create_dir_all(home.join(".gemini/antigravity/conversations")).unwrap();
        let items = inspect_with_roots(Some(&home), &RetentionEnvOverrides::default());
        let gemini = items.iter().find(|i| i.id == "gemini").unwrap();
        assert!(!gemini.installed_or_present);
        assert!(!gemini.needs_attention);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn detects_default_30d_caps_and_clears_when_user_extends_or_disables() {
        let home = temp_home("defaults-and-extended");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".gemini/tmp")).unwrap();
        fs::create_dir_all(home.join(".codebuddy")).unwrap();
        fs::create_dir_all(home.join(".qoder-cn")).unwrap();

        // 1. No settings.json yet -> Claude/Gemini/CodeBuddy flagged (default 30d); Qoder NOT flagged!
        let items = inspect_with_roots(Some(&home), &RetentionEnvOverrides::default());
        let by_id = |id: &str| items.iter().find(|i| i.id == id).unwrap().clone();
        assert!(by_id("claude").needs_attention);
        assert_eq!(by_id("claude").effective_days, Some(30));
        assert!(by_id("gemini").needs_attention);
        assert_eq!(by_id("gemini").effective_days, Some(30));
        assert!(by_id("codebuddy").needs_attention);
        assert_eq!(by_id("codebuddy").effective_days, Some(30));
        assert!(!by_id("qoder").needs_attention, "Qoder defaults to sessionRetention.enabled=false");
        assert_eq!(by_id("qoder").status, "unlimited");

        // 2. Claude set to invalid 0 -> still flagged as limited_default 30d.
        fs::write(home.join(".claude/settings.json"), r#"{"cleanupPeriodDays": 0}"#).unwrap();
        let items_zero = inspect_with_roots(Some(&home), &RetentionEnvOverrides::default());
        let claude_zero = items_zero.iter().find(|i| i.id == "claude").unwrap();
        assert!(claude_zero.needs_attention);
        assert_eq!(claude_zero.status, "limited_default");

        // 3. Extend Claude (180d), disable Gemini cleanup, extend CodeBuddy (365d), enable Qoder 30d.
        fs::write(home.join(".claude/settings.json"), r#"{"cleanupPeriodDays": 180}"#).unwrap();
        fs::write(
            home.join(".gemini/settings.json"),
            r#"{"general":{"sessionRetention":{"enabled":false}}}"#,
        )
        .unwrap();
        fs::write(
            home.join(".codebuddy/settings.json"),
            r#"{"cleanupPeriodDays": 365}"#,
        )
        .unwrap();
        fs::write(
            home.join(".qoder-cn/settings.json"),
            r#"{"general":{"sessionRetention":{"enabled":true,"maxAge":"30d"}}}"#,
        )
        .unwrap();

        let items2 = inspect_with_roots(Some(&home), &RetentionEnvOverrides::default());
        let by_id2 = |id: &str| items2.iter().find(|i| i.id == id).unwrap().clone();
        assert!(!by_id2("claude").needs_attention);
        assert_eq!(by_id2("claude").status, "extended");
        assert_eq!(by_id2("claude").effective_days, Some(180));
        assert!(!by_id2("gemini").needs_attention);
        assert_eq!(by_id2("gemini").status, "unlimited");
        assert!(!by_id2("codebuddy").needs_attention);
        assert_eq!(by_id2("codebuddy").effective_days, Some(365));
        assert!(
            by_id2("qoder").needs_attention,
            "Qoder explicitly enabled with maxAge 30d should be flagged"
        );
        assert_eq!(by_id2("qoder").effective_days, Some(30));

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn open_cli_retention_settings_rejects_unlisted_targets() {
        assert!(open_cli_retention_settings_in_os("codex").is_err());
        assert!(open_cli_retention_settings_in_os("../etc/passwd").is_err());
    }
}
