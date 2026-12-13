//! Official Grok Build (`grok`) quota fetcher & offline local session token scanner.
//!
//! Zero-OAuth / zero-HTTP design:
//! - Live quota is fetched exclusively by spawning the user's unmodified local `grok` binary
//!   in official ACP stdio mode (`grok agent --no-leader stdio`) and issuing read-only
//!   `initialize`, `authenticate` (`cached_token`), and `_x.ai/billing` JSON-RPC calls.
//!   All authentication and networking stay 100% inside the official `grok` binary.
//! - Token analytics is scanned purely offline from `~/.grok/{sessions,archived_sessions}/*/*/updates.jsonl`.

use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::pty_quota::{QuotaGroup, QuotaSnapshot, QuotaWindow};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const STDERR_CAP_BYTES: u64 = 16 * 1024;
const MAX_JSONL_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SANITY_TOKENS: u64 = 1_000_000_000;

#[derive(Debug, Clone)]
pub struct GrokUsageRecord {
    pub local_date: NaiveDate,
    pub model: String,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub turns: u64,
}

fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    } else if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(trimmed)
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|meta| (meta.permissions().mode() & 0o111) != 0)
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(ext.as_deref(), Some("exe" | "cmd" | "bat" | "com"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        true
    }
}

fn find_in_path(binary_name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat", "com"] {
                let with_ext = dir.join(format!("{binary_name}.{ext}"));
                if is_executable_file(&with_ext) {
                    return Some(with_ext);
                }
            }
        }
        #[cfg(not(windows))]
        {
            let candidate = dir.join(binary_name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn find_grok_binary(custom_path: Option<&str>) -> Result<PathBuf, String> {
    if let Some(custom) = custom_path.map(str::trim).filter(|s| !s.is_empty()) {
        let p = expand_tilde(custom);
        if is_executable_file(&p) {
            return Ok(p);
        }
        return Err(format!("Configured grok binary not executable: {custom}"));
    }

    if let Some(found) = find_in_path("grok") {
        return Ok(found);
    }

    let mut fallbacks: Vec<PathBuf> = Vec::new();
    let home = dirs::home_dir();

    #[cfg(windows)]
    {
        if let Some(ref h) = home {
            for ext in ["exe", "cmd", "bat"] {
                fallbacks.push(h.join(".local").join("bin").join(format!("grok.{ext}")));
                fallbacks.push(h.join(".grok").join("bin").join(format!("grok.{ext}")));
                fallbacks.push(h.join(".cargo").join("bin").join(format!("grok.{ext}")));
            }
        }
        if let Ok(local_app_data) = env::var("LOCALAPPDATA") {
            let base = PathBuf::from(local_app_data);
            fallbacks.push(base.join("Programs").join("grok").join("grok.exe"));
            fallbacks.push(base.join("grok").join("grok.exe"));
        }
    }

    #[cfg(not(windows))]
    {
        if let Some(ref h) = home {
            fallbacks.push(h.join(".local").join("bin").join("grok"));
            fallbacks.push(h.join(".grok").join("bin").join("grok"));
            fallbacks.push(h.join(".cargo").join("bin").join("grok"));
            fallbacks.push(h.join(".bun").join("bin").join("grok"));
        }
        fallbacks.push(PathBuf::from("/opt/homebrew/bin/grok"));
        fallbacks.push(PathBuf::from("/usr/local/bin/grok"));
    }

    for candidate in fallbacks {
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }

    Err(
        "Official `grok` CLI not found. Install Grok Build CLI or set the binary path in Settings."
            .to_string(),
    )
}

fn augmented_path_env(grok_path: &Path) -> String {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut push_unique = |dir: PathBuf| {
        if !dir.as_os_str().is_empty() && !paths.contains(&dir) {
            paths.push(dir);
        }
    };

    if let Some(parent) = grok_path.parent() {
        push_unique(parent.to_path_buf());
    }
    if let Ok(canon) = fs::canonicalize(grok_path) {
        if let Some(parent) = canon.parent() {
            push_unique(parent.to_path_buf());
        }
    }
    if let Some(existing) = env::var_os("PATH") {
        for dir in env::split_paths(&existing) {
            push_unique(dir);
        }
    }

    #[cfg(not(windows))]
    {
        for extra in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
            push_unique(PathBuf::from(extra));
        }
        if let Some(home) = dirs::home_dir() {
            for rel in [".local/bin", ".grok/bin", ".cargo/bin", ".bun/bin"] {
                let candidate = home.join(rel);
                if candidate.is_dir() {
                    push_unique(candidate);
                }
            }
        }
    }

    env::join_paths(paths)
        .map(|os| os.to_string_lossy().into_owned())
        .unwrap_or_default()
}

struct ChildGuard {
    child: Child,
    #[cfg_attr(not(any(unix, windows)), allow(dead_code))]
    pid: u32,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        let pid = child.id();
        Self { child, pid }
    }

    fn shutdown(mut self, stdin: Option<ChildStdin>) {
        drop(stdin);
        let grace_deadline = Instant::now() + Duration::from_millis(280);
        while Instant::now() < grace_deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        self.force_kill();
    }

    fn force_kill(&mut self) {
        #[cfg(windows)]
        if self.pid > 0 {
            use std::os::windows::process::CommandExt;
            let _ = Command::new("taskkill")
                .args(["/PID", &self.pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        }
        let _ = self.child.kill();
        #[cfg(unix)]
        if self.pid > 1 {
            unsafe {
                libc::kill(-(self.pid as i32), libc::SIGKILL);
            }
        }
        let _ = self.child.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.force_kill();
        }
    }
}

fn build_grok_command(grok_path: &Path, sandbox_dir: &Path) -> Command {
    const ARGS: &[&str] = &["agent", "--no-leader", "stdio"];

    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let is_batch = matches!(
            grok_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .as_deref(),
            Some("cmd" | "bat")
        );
        let mut c = if is_batch {
            let comspec = env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
            let mut inner = Command::new(comspec);
            let raw_cmd = crate::pty_quota::format_windows_cmd_c_raw_arg(
                &grok_path.to_string_lossy(),
                ARGS,
            );
            inner.args(["/D", "/S", "/C"]).raw_arg(raw_cmd);
            inner
        } else {
            let mut inner = Command::new(grok_path);
            inner.args(ARGS);
            inner
        };
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };

    #[cfg(not(windows))]
    let mut cmd = {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new(grok_path);
        c.process_group(0);
        c.args(ARGS);
        c
    };

    cmd.current_dir(sandbox_dir)
        .env("PATH", augmented_path_env(grok_path))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::cli_proxy::resolve_cli_proxy_plan().apply_to_std_command(&mut cmd);
    cmd
}

fn send_jsonrpc(stdin: &mut ChildStdin, payload: &Value) -> Result<(), String> {
    let line = serde_json::to_string(payload)
        .map_err(|e| format!("Failed to encode grok JSON-RPC request: {e}"))?;
    stdin
        .write_all(line.as_bytes())
        .and_then(|_| stdin.write_all(b"\n"))
        .and_then(|_| stdin.flush())
        .map_err(|e| format!("Failed to write to grok stdio: {e}"))
}

fn wait_for_response(
    rx: &mpsc::Receiver<String>,
    expected_id: u64,
    deadline: Instant,
) -> Result<Value, String> {
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(format!(
                "Timed out waiting for grok ACP response (id={expected_id})"
            ));
        }
        let remain = deadline.saturating_duration_since(now);
        match rx.recv_timeout(remain) {
            Ok(line) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                // Ignore server-initiated JSON-RPC requests/notifications which carry a `method` field.
                if val.get("method").is_some() {
                    continue;
                }
                if val.get("id").and_then(Value::as_u64) == Some(expected_id)
                    && (val.get("result").is_some() || val.get("error").is_some())
                {
                    return Ok(val);
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                return Err(format!(
                    "Timed out waiting for grok ACP response (id={expected_id})"
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err("grok agent stdio exited unexpectedly before replying".to_string());
            }
        }
    }
}

fn format_resets_in_from_rfc3339(rfc3339: &str, now_utc: DateTime<Utc>) -> Option<String> {
    let dt = DateTime::parse_from_rfc3339(rfc3339.trim())
        .ok()?
        .with_timezone(&Utc);
    let secs = (dt - now_utc).num_seconds();
    if secs <= 0 {
        return Some("<1m".to_string());
    }
    let total_mins = (secs + 59) / 60;
    let days = total_mins / (24 * 60);
    let hours = (total_mins % (24 * 60)) / 60;
    let mins = total_mins % 60;

    if days > 0 {
        if hours > 0 {
            Some(format!("{days}d {hours}h"))
        } else {
            Some(format!("{days}d"))
        }
    } else if hours > 0 {
        if mins > 0 {
            Some(format!("{hours}h {mins}m"))
        } else {
            Some(format!("{hours}h"))
        }
    } else {
        Some(format!("{mins}m"))
    }
}

fn parse_available_models(init_resp: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(arr) = init_resp
        .pointer("/result/_meta/modelState/availableModels")
        .and_then(Value::as_array)
    else {
        return out;
    };
    for item in arr {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| item.get("modelId").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(n) = name {
            if !out.iter().any(|existing: &String| existing == n) {
                out.push(n.to_string());
            }
        }
    }
    out
}

fn init_is_api_key_mode(init_resp: &Value) -> bool {
    let default_method = init_resp
        .pointer("/result/_meta/defaultAuthMethodId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    default_method == "xai.api_key"
        || default_method == "api_key"
        || default_method.contains("api_key")
}

fn format_plan_tier(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "supergrok" => "SuperGrok".to_string(),
        "supergrok heavy" | "supergrok_heavy" => "SuperGrok Heavy".to_string(),
        "grok pro" | "grok_pro" => "Grok Pro".to_string(),
        "free" => "Free".to_string(),
        _ => trimmed.to_string(),
    }
}

fn parse_grok_rpc_error_message(resp: &Value) -> Option<String> {
    let err = resp.get("error")?;
    let msg = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Unknown error")
        .trim();
    let data = err
        .get("data")
        .and_then(|d| {
            d.as_str()
                .map(str::to_string)
                .or_else(|| d.get("message").and_then(Value::as_str).map(str::to_string))
                .or_else(|| d.get("details").and_then(Value::as_str).map(str::to_string))
        })
        .unwrap_or_default();
    if data.is_empty() || msg.contains(&data) {
        Some(msg.to_string())
    } else {
        Some(format!("{msg}: {data}"))
    }
}

fn is_transient_transport_error(lower: &str) -> bool {
    lower.contains("transport_")
        || lower.contains("error sending request")
        || lower.contains("connection")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("dns")
        || lower.contains("reset by peer")
        || lower.contains("broken pipe")
        || lower.contains("proxy")
        || lower.contains("eof")
        || lower.contains("lock")
}

fn is_auth_required_error(lower: &str) -> bool {
    if is_transient_transport_error(lower) {
        return false;
    }
    lower.contains("authentication required")
        || lower.contains("not authenticated")
        || lower.contains("not logged in")
        || lower.contains("unauth")
        || lower.contains("401")
        || lower.contains("no cached token")
        || lower.contains("invalid token")
        || lower.contains("token expired")
        || lower.contains("token rejected")
        || lower.contains("run grok login")
        || lower.contains("run `grok login`")
}

fn detect_non_period_grok_plan(
    result: &Value,
    config: Option<&serde_json::Map<String, Value>>,
    auth_meta: Option<&Value>,
    base_plan: Option<String>,
) -> Option<String> {
    let has_true_flag = |keys: &[&str]| {
        keys.iter().any(|k| {
            config
                .and_then(|c| c.get(*k))
                .and_then(Value::as_bool)
                == Some(true)
                || result.get(*k).and_then(Value::as_bool) == Some(true)
                || auth_meta
                    .and_then(|m| m.get(*k))
                    .and_then(Value::as_bool)
                    == Some(true)
        })
    };
    let has_present_field = |keys: &[&str]| {
        keys.iter().any(|k| {
            config
                .and_then(|c| c.get(*k))
                .is_some_and(|v| !v.is_null())
                || result.get(*k).is_some_and(|v| !v.is_null())
        })
    };

    if has_true_flag(&["is_organization_principal", "isOrganizationPrincipal"]) {
        return Some(match base_plan {
            Some(p) => format!("{p} · Organization"),
            None => "Grok Organization".to_string(),
        });
    }
    if has_true_flag(&["is_team_principal", "isTeamPrincipal"]) {
        return Some(match base_plan {
            Some(p) => format!("{p} · Team"),
            None => "Grok Team".to_string(),
        });
    }
    if has_present_field(&[
        "prepaidBalance",
        "prepaid_balance",
        "onDemandCap",
        "on_demand_cap",
    ]) {
        return Some(match base_plan {
            Some(p) => format!("{p} · Prepaid"),
            None => "Prepaid Credits".to_string(),
        });
    }
    if has_true_flag(&["backend_billed", "backendBilled"]) {
        return Some(base_plan.unwrap_or_else(|| "API Billing".to_string()));
    }
    None
}

fn build_grok_snapshot(
    grok_binary: &str,
    cli_version: Option<String>,
    available_models: Vec<String>,
    init_api_key_mode: bool,
    auth_resp: &Value,
    billing_resp: &Value,
    now_utc: DateTime<Utc>,
) -> Result<QuotaSnapshot, String> {
    if init_api_key_mode {
        return Ok(QuotaSnapshot {
            provider: "grok".to_string(),
            source: "official-grok-cli".to_string(),
            agy_binary: grok_binary.to_string(),
            cli_version,
            account: None,
            plan: Some("API Key".to_string()),
            fetched_at: now_utc.to_rfc3339(),
            cached: false,
            groups: Vec::new(),
        });
    }

    if let Some(err_msg) = parse_grok_rpc_error_message(auth_resp) {
        let lower = err_msg.to_ascii_lowercase();
        if is_transient_transport_error(&lower) {
            return Err(format!("Grok CLI network/auth request failed: {err_msg}"));
        }
        if is_auth_required_error(&lower) {
            return Err(format!(
                "Grok CLI is not logged in ({err_msg}). Run `grok login` to sign in."
            ));
        }
        return Err(format!("Grok CLI authentication check failed: {err_msg}"));
    }

    let auth_meta = auth_resp
        .pointer("/result/_meta")
        .or_else(|| auth_resp.pointer("/result/meta"));
    let account = auth_meta
        .and_then(|m| m.get("email"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let auth_mode = auth_meta
        .and_then(|m| m.get("auth_mode"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let auth_tier = auth_meta
        .and_then(|m| m.get("subscription_tier"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(format_plan_tier);

    if auth_mode.contains("api_key") || auth_mode.contains("apikey") {
        return Ok(QuotaSnapshot {
            provider: "grok".to_string(),
            source: "official-grok-cli".to_string(),
            agy_binary: grok_binary.to_string(),
            cli_version,
            account,
            plan: Some("API Key".to_string()),
            fetched_at: now_utc.to_rfc3339(),
            cached: false,
            groups: Vec::new(),
        });
    }

    if let Some(err_msg) = parse_grok_rpc_error_message(billing_resp) {
        let lower = err_msg.to_ascii_lowercase();
        if lower.contains("no personal team") {
            let team_plan = match auth_tier {
                Some(t) => format!("{t} · Team"),
                None => "Grok Team".to_string(),
            };
            return Ok(QuotaSnapshot {
                provider: "grok".to_string(),
                source: "official-grok-cli".to_string(),
                agy_binary: grok_binary.to_string(),
                cli_version,
                account,
                plan: Some(team_plan),
                fetched_at: now_utc.to_rfc3339(),
                cached: false,
                groups: Vec::new(),
            });
        }
        if is_transient_transport_error(&lower) {
            return Err(format!("Grok CLI network/auth request failed: {err_msg}"));
        }
        if is_auth_required_error(&lower) {
            return Err(format!(
                "Grok CLI is not logged in ({err_msg}). Run `grok login` to sign in."
            ));
        }
        return Err(format!("Grok billing query failed: {err_msg}"));
    }

    let result = billing_resp
        .get("result")
        .ok_or_else(|| "Grok `_x.ai/billing` returned no result object".to_string())?;
    let plan = result
        .get("subscription_tier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(format_plan_tier)
        .or(auth_tier);

    let config_opt = result.get("config").and_then(Value::as_object);
    let period_opt = config_opt
        .and_then(|c| c.get("currentPeriod"))
        .and_then(Value::as_object);

    if period_opt.is_none() {
        if let Some(non_period_plan) =
            detect_non_period_grok_plan(result, config_opt, auth_meta, plan.clone())
        {
            return Ok(QuotaSnapshot {
                provider: "grok".to_string(),
                source: "official-grok-cli".to_string(),
                agy_binary: grok_binary.to_string(),
                cli_version,
                account,
                plan: Some(non_period_plan),
                fetched_at: now_utc.to_rfc3339(),
                cached: false,
                groups: Vec::new(),
            });
        }
    }

    let config = config_opt
        .ok_or_else(|| "Grok `_x.ai/billing` returned no quota config".to_string())?;

    // Strict period validation matching OpenUsage GrokCreditsConfigDecoder:
    // only treat an omitted proto-JSON `creditUsagePercent` as 0% when a valid active period exists.
    let period = period_opt
        .ok_or_else(|| "Grok billing config has no active subscription quota period".to_string())?;
    let period_type = period
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Grok billing currentPeriod is missing period type".to_string())?
        .to_ascii_uppercase();
    let start_str = period
        .get("start")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Grok billing currentPeriod is missing start timestamp".to_string())?;
    let end_str = period
        .get("end")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Grok billing currentPeriod is missing end timestamp".to_string())?;
    let start_dt = DateTime::parse_from_rfc3339(start_str)
        .map_err(|_| "Invalid currentPeriod.start timestamp in Grok billing response".to_string())?;
    let end_dt = DateTime::parse_from_rfc3339(end_str)
        .map_err(|_| "Invalid currentPeriod.end timestamp in Grok billing response".to_string())?;
    if end_dt <= start_dt {
        return Err("Invalid Grok billing period: end <= start".to_string());
    }

    let used_pct = match config.get("creditUsagePercent") {
        Some(v) => v
            .as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(|| "Invalid creditUsagePercent in Grok billing response".to_string())?
            .clamp(0.0, 100.0),
        None => 0.0,
    };
    let remaining_pct = (100.0 - used_pct).clamp(0.0, 100.0);

    let resets_in = format_resets_in_from_rfc3339(end_str, now_utc);
    let status_text = match &resets_in {
        Some(r) => format!("Resets in {r}"),
        None => format!("{used_pct:.1}% used"),
    };

    let window = QuotaWindow {
        remaining_percent: (remaining_pct * 100.0).round() / 100.0,
        used_percent: (used_pct * 100.0).round() / 100.0,
        status_text,
        resets_in,
    };

    let is_short_window = period_type.contains("HOUR") || period_type.contains("5H");
    let group = QuotaGroup {
        name: "GROK".to_string(),
        models: available_models,
        weekly: if is_short_window { None } else { Some(window.clone()) },
        five_hour: if is_short_window { Some(window) } else { None },
    };

    Ok(QuotaSnapshot {
        provider: "grok".to_string(),
        source: "official-grok-cli".to_string(),
        agy_binary: grok_binary.to_string(),
        cli_version,
        account,
        plan,
        fetched_at: now_utc.to_rfc3339(),
        cached: false,
        groups: vec![group],
    })
}

pub fn fetch_grok_quota(
    custom_path: Option<&str>,
    timeout: Duration,
) -> Result<QuotaSnapshot, String> {
    let grok_path = find_grok_binary(custom_path)?;
    let grok_str = grok_path.to_string_lossy().into_owned();
    let sandbox_dir = env::temp_dir();

    let mut cmd = build_grok_command(&grok_path, &sandbox_dir);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn official `grok` CLI ({grok_str}): {e}"))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "Failed to attach stdin to grok agent".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Failed to attach stdout to grok agent".to_string())?;
    let stderr = child.stderr.take();

    let guard = ChildGuard::new(child);

    let (tx, rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let Ok(n) = (&mut reader)
                .take(MAX_JSONL_LINE_BYTES as u64)
                .read_until(b'\n', &mut buf)
            else {
                break;
            };
            if n == 0 {
                break;
            }
            if let Ok(line) = String::from_utf8(buf.clone()) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        }
    });

    let (stderr_tx, stderr_rx) = mpsc::channel::<String>();
    if let Some(se) = stderr {
        thread::spawn(move || {
            let mut capped = String::new();
            let _ = se.take(STDERR_CAP_BYTES).read_to_string(&mut capped);
            let first = capped
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with("A new version of Grok"))
                .unwrap_or("")
                .chars()
                .take(240)
                .collect::<String>();
            let _ = stderr_tx.send(first);
        });
    } else {
        let _ = stderr_tx.send(String::new());
    }

    let deadline = Instant::now() + timeout;

    let res = (|| -> Result<QuotaSnapshot, String> {
        send_jsonrpc(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {
                        "name": "vibebar",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }
            }),
        )?;
        let init_resp = wait_for_response(&rx, 1, deadline)?;
        let cli_version = init_resp
            .pointer("/result/_meta/agentVersion")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let available_models = parse_available_models(&init_resp);

        // Fast-path: real `grok` CLI exposes `defaultAuthMethodId == "xai.api_key"` when using XAI_API_KEY.
        if init_is_api_key_mode(&init_resp) {
            return build_grok_snapshot(
                &grok_str,
                cli_version,
                available_models,
                true,
                &Value::Null,
                &Value::Null,
                Utc::now(),
            );
        }

        send_jsonrpc(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "authenticate",
                "params": {
                    "methodId": "cached_token"
                }
            }),
        )?;
        let auth_resp = wait_for_response(&rx, 2, deadline)?;

        if parse_grok_rpc_error_message(&auth_resp).is_some() {
            return build_grok_snapshot(
                &grok_str,
                cli_version,
                available_models,
                false,
                &auth_resp,
                &Value::Null,
                Utc::now(),
            );
        }
        let auth_mode = auth_resp
            .pointer("/result/_meta/auth_mode")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if auth_mode.contains("api_key") || auth_mode.contains("apikey") {
            return build_grok_snapshot(
                &grok_str,
                cli_version,
                available_models,
                false,
                &auth_resp,
                &Value::Null,
                Utc::now(),
            );
        }

        send_jsonrpc(
            &mut stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "_x.ai/billing",
                "params": {}
            }),
        )?;
        let billing_resp = wait_for_response(&rx, 3, deadline)?;

        build_grok_snapshot(
            &grok_str,
            cli_version,
            available_models,
            false,
            &auth_resp,
            &billing_resp,
            Utc::now(),
        )
    })();

    guard.shutdown(Some(stdin));

    res.map_err(|e| {
        let stderr_hint = stderr_rx
            .recv_timeout(Duration::from_millis(150))
            .unwrap_or_default();
        if stderr_hint.is_empty() || e.contains(&stderr_hint) {
            e
        } else {
            format!("{e} ({stderr_hint})")
        }
    })
}

pub(crate) fn default_grok_session_roots() -> Vec<PathBuf> {
    let base = env::var("GROK_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".grok")));
    let Some(home) = base else {
        return Vec::new();
    };
    vec![home.join("sessions"), home.join("archived_sessions")]
}

#[derive(Debug, Clone)]
pub(crate) struct GrokCandidateSession {
    pub session_dir: PathBuf,
    pub updates_path: PathBuf,
    pub summary_path: PathBuf,
}

#[derive(Debug, Clone)]
pub(crate) struct GrokParsedTurn {
    pub local_date: NaiveDate,
    pub prompt_id: Option<String>,
    pub records: Vec<GrokUsageRecord>,
}

#[derive(Debug, Clone)]
pub(crate) struct GrokParsedSession {
    pub created_at: String,
    pub is_subagent_child: bool,
    pub turns: Vec<GrokParsedTurn>,
}

fn file_recently_modified(path: &Path, cutoff: SystemTime) -> bool {
    path.metadata()
        .and_then(|m| m.modified())
        .map(|mtime| mtime >= cutoff)
        .unwrap_or(false)
}

fn parse_unix_local_date(ts_raw: i64) -> Option<NaiveDate> {
    let secs = if ts_raw > 100_000_000_000 {
        ts_raw / 1000
    } else {
        ts_raw
    };
    let dt_utc = Utc.timestamp_opt(secs, 0).single()?;
    Some(dt_utc.with_timezone(&Local).date_naive())
}

pub(crate) fn parse_event_timestamp_ms(root: &Value) -> Option<i64> {
    if let Some(ms) = root
        .pointer("/params/_meta/agentTimestampMs")
        .and_then(Value::as_i64)
    {
        return Some(if ms > 100_000_000_000 {
            ms
        } else {
            ms.saturating_mul(1000)
        });
    }
    if let Some(us) = root
        .get("timestamp_us")
        .and_then(Value::as_i64)
        .filter(|&v| v > 1_000_000_000_000)
    {
        return Some(us / 1000);
    }
    if let Some(n) = root.get("timestamp").and_then(Value::as_i64) {
        return Some(if n > 100_000_000_000 {
            n
        } else {
            n.saturating_mul(1000)
        });
    }
    if let Some(s) = root.get("timestamp").and_then(Value::as_str) {
        if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
            return Some(dt.timestamp_millis());
        }
    }
    None
}

fn parse_event_local_date(root: &Value) -> Option<NaiveDate> {
    if let Some(ms) = root
        .pointer("/params/_meta/agentTimestampMs")
        .and_then(Value::as_i64)
    {
        return parse_unix_local_date(ms);
    }
    if let Some(secs) = root.get("timestamp").and_then(Value::as_i64) {
        return parse_unix_local_date(secs);
    }
    if let Some(s) = root.get("timestamp").and_then(Value::as_str) {
        if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
            return Some(dt.with_timezone(&Local).date_naive());
        }
    }
    None
}

fn val_u64(obj: &Value, key: &str) -> u64 {
    obj.get(key)
        .and_then(Value::as_u64)
        .filter(|&v| v <= MAX_SANITY_TOKENS)
        .unwrap_or(0)
}

#[derive(Debug, Default)]
pub(crate) struct GrokSessionMeta {
    pub(crate) default_model: Option<String>,
    #[allow(dead_code)]
    pub(crate) created_at: String,
    pub(crate) is_subagent_child: bool,
    pub(crate) inherited_prefix_len: usize,
}

pub(crate) fn read_session_meta(session_dir: &Path) -> GrokSessionMeta {
    let summary_path = session_dir.join("summary.json");
    let Ok(raw) = fs::read_to_string(summary_path) else {
        return GrokSessionMeta::default();
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return GrokSessionMeta::default();
    };
    let default_model = v
        .get("current_model_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let created_at = v
        .get("created_at")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let inherited_prefix_len = v
        .get("inherited_prefix_len")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    // Subagent child sessions roll up their usage into the parent session's `turn_completed.usage`
    // and carry explicit subagent lineage fields (distinct from `/fork` sessions which carry `forked_at`).
    let is_fork = v.get("forked_at").is_some() || inherited_prefix_len > 0;
    let is_subagent_child = !is_fork
        && (v.get("is_subagent").and_then(Value::as_bool) == Some(true)
            || v.get("parent_tool_call_id").and_then(Value::as_str).is_some()
            || v.get("subagent_kind").and_then(Value::as_str).is_some()
            || v.get("parent_prompt_id").and_then(Value::as_str).is_some());

    GrokSessionMeta {
        default_model,
        created_at,
        is_subagent_child,
        inherited_prefix_len,
    }
}

pub(crate) fn normalize_grok_usage_block(
    local_date: NaiveDate,
    model: String,
    block: &Value,
) -> Option<GrokUsageRecord> {
    let raw_input = val_u64(block, "inputTokens")
        .max(val_u64(block, "input_tokens"))
        .max(val_u64(block, "promptTokens"));
    let cached = val_u64(block, "cachedReadTokens")
        .max(val_u64(block, "cached_read_tokens"))
        .max(val_u64(block, "cachedInputTokens"))
        .max(val_u64(block, "cacheReadTokens"))
        .max(val_u64(block, "cacheReadInputTokens"))
        .max(val_u64(block, "cache_read_input_tokens"));
    let raw_output = val_u64(block, "outputTokens")
        .max(val_u64(block, "output_tokens"))
        .max(val_u64(block, "completionTokens"));
    let reasoning = val_u64(block, "reasoningTokens").max(val_u64(block, "reasoning_tokens"));

    // Grok `inputTokens` includes `cachedReadTokens` and `outputTokens` includes `reasoningTokens`.
    // Enforce the strict 4-part sum invariant (`input + cached + output + reasoning == total`).
    let clamped_cached = cached.min(raw_input);
    let uncached_input = raw_input.saturating_sub(clamped_cached);
    let clamped_reasoning = reasoning.min(raw_output);
    let text_output = raw_output.saturating_sub(clamped_reasoning);
    let computed_total = uncached_input
        .saturating_add(clamped_cached)
        .saturating_add(text_output)
        .saturating_add(clamped_reasoning);
    let total_tokens = computed_total;
    if total_tokens == 0 {
        return None;
    }

    let turns = val_u64(block, "modelCalls")
        .max(val_u64(block, "numTurns"))
        .max(1);

    Some(GrokUsageRecord {
        local_date,
        model,
        input_tokens: uncached_input,
        cached_input_tokens: clamped_cached,
        output_tokens: text_output,
        reasoning_tokens: clamped_reasoning,
        total_tokens,
        turns,
    })
}

fn parse_updates_jsonl_turns<R: BufRead>(
    mut reader: R,
    meta: &GrokSessionMeta,
    cutoff_date: NaiveDate,
) -> Vec<GrokParsedTurn> {
    let mut turns = Vec::new();
    let mut current_model = meta
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("grok")
        .to_string();

    let mut line_buf = Vec::new();
    let mut line_idx: usize = 0;

    loop {
        line_buf.clear();
        let Ok(n) = (&mut reader)
            .take((MAX_JSONL_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut line_buf)
        else {
            break;
        };
        if n == 0 {
            break;
        }
        let this_line_idx = line_idx;
        line_idx += 1;

        if line_buf.len() > MAX_JSONL_LINE_BYTES {
            while !line_buf.ends_with(b"\n") {
                line_buf.clear();
                match (&mut reader).take(64 * 1024).read_until(b'\n', &mut line_buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            continue;
        }

        if this_line_idx < meta.inherited_prefix_len {
            continue;
        }

        let Ok(line_str) = std::str::from_utf8(&line_buf) else {
            continue;
        };
        let trimmed = line_str.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !trimmed.contains("turn_completed") && !trimmed.contains("modelId") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        if let Some(m) = v
            .pointer("/params/update/_meta/modelId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            current_model = m.to_string();
        }

        let Some(update) = v.pointer("/params/update") else {
            continue;
        };
        if update.get("sessionUpdate").and_then(Value::as_str) != Some("turn_completed") {
            continue;
        }
        let Some(usage) = update.get("usage").filter(|u| u.is_object()) else {
            continue;
        };
        let Some(local_date) = parse_event_local_date(&v) else {
            continue;
        };
        if local_date < cutoff_date {
            continue;
        }

        let prompt_id = update
            .get("prompt_id")
            .or_else(|| update.get("promptId"))
            .and_then(Value::as_str)
            .or_else(|| v.pointer("/params/_meta/eventId").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let mut turn_records = Vec::new();
        if let Some(model_map) = usage.get("modelUsage").and_then(Value::as_object) {
            if !model_map.is_empty() {
                for (model_id, stats) in model_map {
                    let clean_model = model_id.trim();
                    let name = if clean_model.is_empty() {
                        current_model.clone()
                    } else {
                        clean_model.to_string()
                    };
                    if let Some(rec) = normalize_grok_usage_block(local_date, name, stats) {
                        turn_records.push(rec);
                    }
                }
                if !turn_records.is_empty() || prompt_id.is_some() {
                    turns.push(GrokParsedTurn {
                        local_date,
                        prompt_id,
                        records: turn_records,
                    });
                }
                continue;
            }
        }

        if let Some(rec) = normalize_grok_usage_block(local_date, current_model.clone(), usage) {
            turn_records.push(rec);
        }
        if !turn_records.is_empty() || prompt_id.is_some() {
            turns.push(GrokParsedTurn {
                local_date,
                prompt_id,
                records: turn_records,
            });
        }
    }

    turns
}

fn parse_updates_jsonl_reader<R: BufRead>(
    reader: R,
    meta: &GrokSessionMeta,
    cutoff_date: NaiveDate,
    seen_prompt_ids: &mut HashSet<String>,
    out: &mut Vec<GrokUsageRecord>,
) -> bool {
    let mut session_has_event = false;
    for turn in parse_updates_jsonl_turns(reader, meta, cutoff_date) {
        if let Some(pid) = turn.prompt_id {
            if !seen_prompt_ids.insert(pid) {
                continue;
            }
        }
        if !turn.records.is_empty() {
            session_has_event = true;
            out.extend(turn.records);
        }
    }
    session_has_event
}

pub(crate) fn collect_grok_session_candidates(
    roots: &[PathBuf],
    cutoff_sys: SystemTime,
) -> Vec<GrokCandidateSession> {
    let mut out = Vec::new();
    let mut seen_paths = HashSet::new();

    for root in roots {
        let Ok(project_dirs) = fs::read_dir(root) else {
            continue;
        };
        for proj_entry in project_dirs.flatten() {
            let proj_path = proj_entry.path();
            if !proj_path.is_dir() {
                continue;
            }
            let Ok(session_dirs) = fs::read_dir(&proj_path) else {
                continue;
            };
            for sess_entry in session_dirs.flatten() {
                let sess_path = sess_entry.path();
                if !sess_path.is_dir() {
                    continue;
                }
                let updates_path = sess_path.join("updates.jsonl");
                let summary_path = sess_path.join("summary.json");
                if !updates_path.is_file()
                    || (!file_recently_modified(&updates_path, cutoff_sys)
                        && !file_recently_modified(&summary_path, cutoff_sys))
                {
                    continue;
                }
                let canon =
                    fs::canonicalize(&updates_path).unwrap_or_else(|_| updates_path.clone());
                if !seen_paths.insert(canon) {
                    continue;
                }
                out.push(GrokCandidateSession {
                    session_dir: sess_path,
                    updates_path,
                    summary_path,
                });
            }
        }
    }

    out
}

pub(crate) fn parse_grok_session(
    cand: &GrokCandidateSession,
    cutoff_date: NaiveDate,
) -> GrokParsedSession {
    let meta = read_session_meta(&cand.session_dir);
    if meta.is_subagent_child {
        return GrokParsedSession {
            created_at: meta.created_at,
            is_subagent_child: true,
            turns: Vec::new(),
        };
    }
    let turns = match File::open(&cand.updates_path) {
        Ok(file) => parse_updates_jsonl_turns(BufReader::new(file), &meta, cutoff_date),
        Err(_) => Vec::new(),
    };
    GrokParsedSession {
        created_at: meta.created_at,
        is_subagent_child: false,
        turns,
    }
}

fn scan_sessions_roots(
    roots: &[PathBuf],
    cutoff_date: NaiveDate,
    cutoff_sys: SystemTime,
) -> (u64, Vec<GrokUsageRecord>) {
    let mut candidates: Vec<(String, PathBuf, GrokSessionMeta)> = Vec::new();
    for cand in collect_grok_session_candidates(roots, cutoff_sys) {
        if !file_recently_modified(&cand.updates_path, cutoff_sys) {
            continue;
        }
        let meta = read_session_meta(&cand.session_dir);
        if meta.is_subagent_child {
            continue;
        }
        candidates.push((meta.created_at.clone(), cand.updates_path, meta));
    }

    // Process older original sessions before newer forks so parent sessions claim `prompt_id`
    // with their original timestamps.
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut records = Vec::new();
    let mut sessions_counted = 0u64;
    let mut seen_prompt_ids = HashSet::new();

    for (_, updates_path, meta) in candidates {
        let Ok(file) = File::open(&updates_path) else {
            continue;
        };
        let reader = BufReader::new(file);
        if parse_updates_jsonl_reader(reader, &meta, cutoff_date, &mut seen_prompt_ids, &mut records)
        {
            sessions_counted += 1;
        }
    }

    (sessions_counted, records)
}

/// Pure offline scan of Grok Build local session logs (`~/.grok/{sessions,archived_sessions}/*/*/updates.jsonl`).
pub fn scan_local_usage(
    cutoff_date: NaiveDate,
    cutoff_sys: SystemTime,
) -> (u64, Vec<GrokUsageRecord>) {
    let roots = default_grok_session_roots();
    if roots.is_empty() {
        return (0, Vec::new());
    }
    scan_sessions_roots(&roots, cutoff_date, cutoff_sys)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parses_billing_response_with_omitted_zero_percent_and_partial_usage() {
        let now = DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let auth = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "_meta": {
                    "email": "dev@example.com",
                    "auth_mode": "Oidc",
                    "subscription_tier": "supergrok"
                }
            }
        });

        let zero_billing = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": {
                "config": {
                    "currentPeriod": {
                        "type": "USAGE_PERIOD_TYPE_WEEKLY",
                        "start": "2026-11-28T09:00:00+00:00",
                        "end": "2026-12-05T09:00:00+00:00"
                    }
                },
                "subscription_tier": "SuperGrok"
            }
        });
        let snap = build_grok_snapshot(
            "/usr/local/bin/grok",
            Some("1.0.98".to_string()),
            vec!["Grok 4.7".to_string(), "Grok 4.6".to_string()],
            false,
            &auth,
            &zero_billing,
            now,
        )
        .expect("should parse zero-used billing");
        assert_eq!(snap.provider, "grok");
        assert_eq!(snap.account.as_deref(), Some("dev@example.com"));
        assert_eq!(snap.plan.as_deref(), Some("SuperGrok"));
        assert_eq!(snap.groups.len(), 1);
        assert_eq!(snap.groups[0].name, "GROK");
        assert_eq!(snap.groups[0].models.len(), 2);
        let wk = snap.groups[0].weekly.as_ref().expect("weekly window");
        assert_eq!(wk.remaining_percent, 100.0);
        assert_eq!(wk.used_percent, 0.0);
        assert_eq!(wk.resets_in.as_deref(), Some("3d 23h"));

        // Reject missing currentPeriod rather than fabricating 100% Weekly quota
        let missing_period = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": { "config": {} }
        });
        assert!(build_grok_snapshot(
            "/usr/local/bin/grok",
            None,
            vec![],
            false,
            &auth,
            &missing_period,
            now
        )
        .is_err());

        // Non-zero usage
        let used_billing = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": {
                "config": {
                    "creditUsagePercent": 34.5,
                    "currentPeriod": {
                        "type": "USAGE_PERIOD_TYPE_WEEKLY",
                        "start": "2026-11-28T09:00:00+00:00",
                        "end": "2026-12-02T12:30:00+00:00"
                    }
                },
                "subscription_tier": "SuperGrok Heavy"
            }
        });
        let snap2 = build_grok_snapshot(
            "/usr/local/bin/grok",
            Some("1.0.98".to_string()),
            vec![],
            false,
            &auth,
            &used_billing,
            now,
        )
        .expect("should parse partial billing");
        assert_eq!(snap2.plan.as_deref(), Some("SuperGrok Heavy"));
        let wk2 = snap2.groups[0].weekly.as_ref().unwrap();
        assert_eq!(wk2.remaining_percent, 65.5);
        assert_eq!(wk2.used_percent, 34.5);
        assert_eq!(wk2.resets_in.as_deref(), Some("1d 2h"));
    }

    #[test]
    fn handles_real_api_key_init_and_authentication_required_billing_error() {
        let now = Utc::now();

        // Real grok v1.0.98 API key handshake signals via initialize._meta.defaultAuthMethodId
        let init_api = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "_meta": { "defaultAuthMethodId": "xai.api_key" } }
        });
        assert!(init_is_api_key_mode(&init_api));
        let api_snap =
            build_grok_snapshot("/bin/grok", None, vec![], true, &Value::Null, &Value::Null, now)
                .expect("api key mode");
        assert_eq!(api_snap.plan.as_deref(), Some("API Key"));
        assert!(api_snap.groups.is_empty());

        // Real grok v1.0.98 logged-out flow: authenticate returns `{}` and billing returns `Authentication required`
        let empty_auth = json!({ "jsonrpc": "2.0", "id": 2, "result": {} });
        let auth_req_billing = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "error": {
                "code": -32000,
                "message": "Authentication required",
                "data": "Authentication required to fetch billing data"
            }
        });
        let err = build_grok_snapshot(
            "/bin/grok",
            None,
            vec![],
            false,
            &empty_auth,
            &auth_req_billing,
            now,
        )
        .unwrap_err();
        assert!(err.contains("grok login"), "got: {err}");

        // Team account without personal quota formats tier cleanly
        let team_auth = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": { "_meta": { "email": "t@corp.com", "subscription_tier": "supergrok" } }
        });
        let team_billing = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "error": { "code": -32000, "message": "no personal team" }
        });
        let team_snap = build_grok_snapshot(
            "/bin/grok",
            None,
            vec![],
            false,
            &team_auth,
            &team_billing,
            now,
        )
        .expect("team snapshot");
        assert_eq!(team_snap.plan.as_deref(), Some("SuperGrok · Team"));
        assert!(team_snap.groups.is_empty());
    }

    #[test]
    fn wait_for_response_ignores_server_initiated_requests_with_same_id() {
        let (tx, rx) = mpsc::channel::<String>();
        tx.send(r#"{"jsonrpc":"2.0","id":1,"method":"x.ai/client/ping","params":{}}"#.to_string())
            .unwrap();
        tx.send(r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#.to_string())
            .unwrap();
        let resp = wait_for_response(&rx, 1, Instant::now() + Duration::from_secs(2))
            .expect("should skip server request");
        assert_eq!(resp.pointer("/result/ok").and_then(Value::as_bool), Some(true));
    }

    #[test]
    fn deduplicates_forked_sessions_and_handles_ms_timestamps() {
        let orig = r#"{"timestamp":1789912214000,"method":"_x.ai/session/update","params":{"sessionId":"orig-1","update":{"sessionUpdate":"turn_completed","prompt_id":"p-shared","usage":{"inputTokens":31467,"outputTokens":469,"totalTokens":31936,"cacheReadTokens":128,"reasoningTokens":349,"modelCalls":2,"modelUsage":{"grok-4.6-build":{"inputTokens":31467,"outputTokens":469,"totalTokens":31936,"cacheReadTokens":128,"reasoningTokens":349,"modelCalls":2}}}}}}"#;
        // Fork rewrites sessionId and outer timestamp to a much later date, keeping prompt_id
        let forked = r#"{"timestamp":1796196907,"method":"_x.ai/session/update","params":{"sessionId":"fork-2","update":{"sessionUpdate":"turn_completed","prompt_id":"p-shared","usage":{"inputTokens":31467,"outputTokens":469,"totalTokens":31936,"cachedReadTokens":128,"reasoningTokens":349,"modelCalls":2,"modelUsage":{"grok-4.6-build":{"inputTokens":31467,"outputTokens":469,"totalTokens":31936,"cachedReadTokens":128,"reasoningTokens":349,"modelCalls":2}}}}}}"#;

        let cutoff = NaiveDate::from_ymd_opt(2020, 1, 1).unwrap();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let meta = GrokSessionMeta::default();

        assert!(parse_updates_jsonl_reader(
            Cursor::new(orig),
            &meta,
            cutoff,
            &mut seen,
            &mut out
        ));
        assert!(!parse_updates_jsonl_reader(
            Cursor::new(forked),
            &meta,
            cutoff,
            &mut seen,
            &mut out
        ));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].model, "grok-4.6-build");
        assert_eq!(out[0].cached_input_tokens, 128);
        assert_eq!(out[0].input_tokens, 31467 - 128);
        assert_eq!(out[0].reasoning_tokens, 349);
        assert_eq!(out[0].output_tokens, 469 - 349);
        assert_eq!(out[0].total_tokens, 31936);
    }

    #[test]
    fn transport_error_mentioning_token_is_not_misclassified_as_logged_out() {
        let now = Utc::now();
        let transport_auth_err = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "error": {
                "code": -32000,
                "message": "transport_error: error sending request while refreshing cached token (connection reset by peer)"
            }
        });
        let err = build_grok_snapshot(
            "/bin/grok",
            None,
            vec![],
            false,
            &transport_auth_err,
            &Value::Null,
            now,
        )
        .unwrap_err();
        assert!(
            err.starts_with("Grok CLI network/auth request failed:"),
            "expected network/auth failure, got: {err}"
        );
        assert!(!err.contains("not logged in"), "got: {err}");

        // Genuine auth failure with no cached token still asks user to run `grok login`.
        let genuine_auth_err = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "error": {
                "code": -32000,
                "message": "No cached token found"
            }
        });
        let err2 = build_grok_snapshot(
            "/bin/grok",
            None,
            vec![],
            false,
            &genuine_auth_err,
            &Value::Null,
            now,
        )
        .unwrap_err();
        assert!(err2.contains("not logged in"), "got: {err2}");
    }

    #[test]
    fn accepts_prepaid_and_team_billing_configs_without_current_period() {
        let now = Utc::now();
        let auth = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "_meta": {
                    "email": "team@example.com",
                    "auth_mode": "Oidc",
                    "subscription_tier": "supergrok"
                }
            }
        });

        let prepaid = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": {
                "config": {
                    "prepaidBalance": { "amount": 2500 },
                    "onDemandCap": 10000
                }
            }
        });
        let snap1 =
            build_grok_snapshot("/bin/grok", None, vec![], false, &auth, &prepaid, now)
                .expect("prepaid config without currentPeriod should succeed");
        assert!(snap1.groups.is_empty());
        assert_eq!(snap1.plan.as_deref(), Some("SuperGrok · Prepaid"));

        let team_principal = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": {
                "is_team_principal": true,
                "config": {}
            }
        });
        let snap2 = build_grok_snapshot(
            "/bin/grok",
            None,
            vec![],
            false,
            &auth,
            &team_principal,
            now,
        )
        .expect("team principal config without currentPeriod should succeed");
        assert!(snap2.groups.is_empty());
        assert_eq!(snap2.plan.as_deref(), Some("SuperGrok · Team"));

        let backend_billed = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": {
                "backend_billed": true,
                "config": {}
            }
        });
        let snap3 = build_grok_snapshot(
            "/bin/grok",
            None,
            vec![],
            false,
            &auth,
            &backend_billed,
            now,
        )
        .expect("backend_billed config without currentPeriod should succeed");
        assert!(snap3.groups.is_empty());
        assert!(snap3.plan.is_some());
    }

    #[test]
    fn enforces_four_part_sum_invariant_in_grok_usage_block() {
        let block = json!({
            "inputTokens": 1000,
            "cachedReadTokens": 400,
            "outputTokens": 200,
            "reasoningTokens": 50,
            "totalTokens": 99999
        });
        let rec = normalize_grok_usage_block(
            NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
            "grok-4.6".to_string(),
            &block,
        )
        .expect("should normalize block");
        assert_eq!(rec.input_tokens, 600);
        assert_eq!(rec.cached_input_tokens, 400);
        assert_eq!(rec.output_tokens, 150);
        assert_eq!(rec.reasoning_tokens, 50);
        assert_eq!(rec.total_tokens, 1200);
        assert_eq!(
            rec.input_tokens + rec.cached_input_tokens + rec.output_tokens + rec.reasoning_tokens,
            rec.total_tokens
        );
    }

    #[test]
    #[ignore = "runs against real local `grok` CLI and `~/.grok/sessions`"]
    fn live_smoke_fetch_and_scan_grok() {
        let snap = fetch_grok_quota(None, Duration::from_secs(15)).expect("live grok quota");
        println!("GROK LIVE SNAPSHOT: {snap:#?}");
        assert_eq!(snap.provider, "grok");
        let cutoff_date = Local::now().date_naive() - chrono::Duration::days(365);
        let cutoff_sys = SystemTime::now()
            .checked_sub(Duration::from_secs(366 * 86_400))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let (sessions, recs) = scan_local_usage(cutoff_date, cutoff_sys);
        println!("GROK LOCAL SCAN: sessions={sessions}, records={}", recs.len());
    }
}
