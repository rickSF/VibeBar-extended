//! Official MiniMax CLI (`mmx`) quota fetcher & offline local SQLite token scanner.
//!
//! Zero-OAuth / zero-HTTP design:
//! - Live quota is fetched exclusively by invoking the user's unmodified local `mmx` CLI
//!   (`mmx quota show --output json --quiet --non-interactive` and `mmx auth status --output json`).
//!   All authentication and networking stay 100% inside the official `mmx` binary.
//! - Token analytics is scanned purely offline from MiniMax local SQLite stores:
//!   `~/.minimax/v2/sqlite/runtime-state.sqlite` (`local_runtime_token_usage`) and
//!   `~/.minimax/sqlite.db` (`token_usage`).

use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::HashSet;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::pty_quota::{QuotaGroup, QuotaSnapshot, QuotaWindow};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_SANITY_TOKENS: u64 = 1_000_000_000;
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const PIPE_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct MinimaxUsageRecord {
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
    } else if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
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
            for ext in ["cmd", "exe", "bat", "com"] {
                let with_ext = dir.join(format!("{binary_name}.{ext}"));
                if is_executable_file(&with_ext) {
                    return Some(with_ext);
                }
            }
        }
        let candidate = dir.join(binary_name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn parse_node_semver_key(dir_name: &str) -> (u64, u64, u64) {
    let mut parts = dir_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .split('.')
        .map(|part| {
            let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u64>().unwrap_or(0)
        });
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn sorted_version_bin_dirs(base_dir: &Path, sub_components: &[&str]) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(base_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<((u64, u64, u64), String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let mut bin_dir = entry.path();
        for comp in sub_components {
            bin_dir = bin_dir.join(comp);
        }
        if !bin_dir.is_dir() {
            continue;
        }
        dirs.push((parse_node_semver_key(&name), name, bin_dir));
    }
    // Prefer newest Node semver first (e.g. v22.14.0 before v9.0.0).
    dirs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    dirs.into_iter().map(|(_, _, p)| p).collect()
}

fn candidate_node_dirs() -> Vec<PathBuf> {
    let mut dirs_out = Vec::new();
    #[cfg(not(windows))]
    {
        dirs_out.push(PathBuf::from("/opt/homebrew/bin"));
        dirs_out.push(PathBuf::from("/usr/local/bin"));
    }
    if let Some(home) = dirs::home_dir() {
        dirs_out.push(home.join(".local").join("bin"));
        dirs_out.push(home.join(".npm-global").join("bin"));
        dirs_out.push(home.join(".volta").join("bin"));
        dirs_out.push(home.join(".bun").join("bin"));
        #[cfg(windows)]
        if let Some(appdata) = env::var_os("APPDATA") {
            let appdata = PathBuf::from(appdata);
            dirs_out.push(appdata.join("npm"));
            dirs_out.extend(sorted_version_bin_dirs(
                &appdata.join("fnm").join("node-versions"),
                &["installation"],
            ));
            dirs_out.extend(sorted_version_bin_dirs(&appdata.join("nvm"), &[]));
        }
        // Scan nvm / fnm installed node bins (newest semver first)
        #[cfg(windows)]
        {
            dirs_out.extend(sorted_version_bin_dirs(
                &home.join(".fnm").join("node-versions"),
                &["installation"],
            ));
        }
        #[cfg(not(windows))]
        {
            dirs_out.extend(sorted_version_bin_dirs(
                &home.join(".nvm").join("versions").join("node"),
                &["bin"],
            ));
            dirs_out.extend(sorted_version_bin_dirs(
                &home.join(".fnm").join("node-versions"),
                &["installation", "bin"],
            ));
            dirs_out.extend(sorted_version_bin_dirs(
                &home
                    .join(".local")
                    .join("share")
                    .join("fnm")
                    .join("node-versions"),
                &["installation", "bin"],
            ));
        }
    }
    dirs_out
}

/// Locate the user's official `mmx` CLI binary.
pub fn find_mmx_binary(custom_path: Option<&str>) -> Result<PathBuf, String> {
    if let Some(raw) = custom_path.map(str::trim).filter(|s| !s.is_empty()) {
        let p = expand_tilde(raw);
        if is_executable_file(&p) {
            return Ok(p);
        }
        return Err(format!(
            "Custom mmx path does not exist or is not executable: {}",
            p.display()
        ));
    }

    if let Some(found) = find_in_path("mmx") {
        return Ok(found);
    }

    for dir in candidate_node_dirs() {
        #[cfg(windows)]
        {
            for ext in ["cmd", "exe", "bat"] {
                let p = dir.join(format!("mmx.{ext}"));
                if is_executable_file(&p) {
                    return Ok(p);
                }
            }
        }
        let p = dir.join("mmx");
        if is_executable_file(&p) {
            return Ok(p);
        }
    }

    Err("Official MiniMax CLI (`mmx`) not found. Install via `npm i -g mmx-cli` or set its path in Settings.".to_string())
}

fn augmented_path_for(binary: &Path) -> OsString {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut push_unique = |dir: PathBuf| {
        if !dir.as_os_str().is_empty() && !paths.contains(&dir) {
            paths.push(dir);
        }
    };
    if let Some(parent) = binary.parent() {
        push_unique(parent.to_path_buf());
    }
    if let Ok(canon) = fs::canonicalize(binary) {
        if let Some(parent) = canon.parent() {
            push_unique(parent.to_path_buf());
        }
    }
    if let Some(existing) = env::var_os("PATH") {
        for dir in env::split_paths(&existing) {
            push_unique(dir);
        }
    }
    for dir in candidate_node_dirs() {
        push_unique(dir);
    }
    env::join_paths(paths).unwrap_or_else(|_| env::var_os("PATH").unwrap_or_default())
}

fn is_socks_proxy_value(raw: &str) -> bool {
    raw.trim().to_ascii_lowercase().starts_with("socks")
}

/// Strip any effective SOCKS proxy environment variables before invoking `mmx` (Node `undici`
/// crashes on `socks://` / `socks5://` / `socks5h://` values in `ALL_PROXY` / `HTTP_PROXY` / `HTTPS_PROXY`).
fn strip_socks_proxies_from_command(cmd: &mut Command) {
    const KEYS: [&str; 6] = [
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
    ];
    let mut keys_to_remove: Vec<&'static str> = Vec::new();
    for key in KEYS {
        let explicit = cmd
            .get_envs()
            .find(|(k, _)| {
                #[cfg(windows)]
                {
                    k.to_string_lossy().eq_ignore_ascii_case(key)
                }
                #[cfg(not(windows))]
                {
                    *k == key
                }
            })
            .map(|(_, v)| v.map(|os| os.to_string_lossy().into_owned()));
        let effective_is_socks = match explicit {
            Some(Some(val)) => is_socks_proxy_value(&val),
            Some(None) => false,
            None => env::var(key).ok().is_some_and(|v| is_socks_proxy_value(&v)),
        };
        if effective_is_socks {
            keys_to_remove.push(key);
        }
    }
    for key in keys_to_remove {
        cmd.env_remove(key);
    }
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

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }

    fn force_kill_process_group(&self) {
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
        #[cfg(unix)]
        if self.pid > 1 {
            unsafe {
                libc::kill(-(self.pid as i32), libc::SIGKILL);
            }
        }
    }

    fn force_kill(&mut self) {
        #[cfg(windows)]
        self.force_kill_process_group();
        let _ = self.child.kill();
        #[cfg(unix)]
        self.force_kill_process_group();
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

struct PipeCapture {
    buf: Arc<Mutex<Vec<u8>>>,
    eof_rx: mpsc::Receiver<()>,
}

impl PipeCapture {
    fn collect(self, timeout: Duration) -> (Vec<u8>, bool) {
        let eof_reached = self.eof_rx.recv_timeout(timeout).is_ok();
        let bytes = self.buf.lock().map(|g| g.clone()).unwrap_or_default();
        (bytes, eof_reached)
    }
}

fn spawn_pipe_reader<R: Read + Send + 'static>(mut pipe: R) -> PipeCapture {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let buf_clone = Arc::clone(&buf);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if let Ok(mut guard) = buf_clone.lock() {
                        if guard.len() < MAX_OUTPUT_BYTES {
                            let remaining = MAX_OUTPUT_BYTES - guard.len();
                            let take = n.min(remaining);
                            guard.extend_from_slice(&chunk[..take]);
                        }
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(());
    });
    PipeCapture { buf, eof_rx: rx }
}

fn run_mmx_command(
    binary: &Path,
    args: &[&str],
    timeout: Duration,
    proxy_plan: &crate::cli_proxy::CliProxyPlan,
) -> Result<(i32, String, String), String> {
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let is_batch = matches!(
            binary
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
                &binary.to_string_lossy(),
                args,
            );
            inner.args(["/D", "/S", "/C"]).raw_arg(raw_cmd);
            inner
        } else {
            let mut inner = Command::new(binary);
            inner.args(args);
            inner
        };
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };

    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new(binary);
        c.args(args);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }
        c
    };

    cmd.env("PATH", augmented_path_for(binary))
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    proxy_plan.apply_to_std_command(&mut cmd);
    strip_socks_proxies_from_command(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn official mmx CLI: {e}"))?;

    let stdout_cap = child.stdout.take().map(spawn_pipe_reader);
    let stderr_cap = child.stderr.take().map(spawn_pipe_reader);
    let mut guard = ChildGuard::new(child);

    let deadline = Instant::now() + timeout;
    let status = loop {
        match guard.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    guard.force_kill();
                    drop(stdout_cap);
                    drop(stderr_cap);
                    return Err("Timed out waiting for official mmx CLI.".to_string());
                }
                thread::sleep(Duration::from_millis(30));
            }
            Err(e) => {
                guard.force_kill();
                drop(stdout_cap);
                drop(stderr_cap);
                return Err(format!("Failed waiting for mmx CLI: {e}"));
            }
        }
    };

    let (stdout_bytes, stdout_eof) = stdout_cap
        .map(|c| c.collect(PIPE_JOIN_TIMEOUT))
        .unwrap_or_else(|| (Vec::new(), true));
    let (stderr_bytes, stderr_eof) = stderr_cap
        .map(|c| c.collect(PIPE_JOIN_TIMEOUT))
        .unwrap_or_else(|| (Vec::new(), true));
    if !stdout_eof || !stderr_eof {
        guard.force_kill_process_group();
    }

    Ok((
        status.code().unwrap_or(-1),
        String::from_utf8_lossy(&stdout_bytes).into_owned(),
        String::from_utf8_lossy(&stderr_bytes).into_owned(),
    ))
}

fn extract_json_object(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Some(v);
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str::<Value>(&trimmed[start..=end]).ok()
}

pub fn format_duration_ms(ms: u64) -> Option<String> {
    let total_secs = ms / 1000;
    if total_secs == 0 {
        return None;
    }
    let days = total_secs / 86_400;
    let hours = (total_secs % 86_400) / 3600;
    let mins = (total_secs % 3600) / 60;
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
        Some(format!("{}m", mins.max(1)))
    }
}

fn pretty_pool_name(model_name: &str) -> String {
    match model_name.trim().to_ascii_lowercase().as_str() {
        "general" => "MiniMax General".to_string(),
        "video" => "MiniMax Video".to_string(),
        "speech" | "audio" => "MiniMax Speech".to_string(),
        "music" => "MiniMax Music".to_string(),
        "image" => "MiniMax Image".to_string(),
        other if !other.is_empty() => format!("MiniMax {other}"),
        _ => "MiniMax".to_string(),
    }
}

fn format_balance_value(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    } else if let Some(n) = v.as_f64() {
        if n.is_finite() {
            return Some(format!("{n:.2}"));
        }
    }
    None
}

/// Disambiguate MiniMax's `*_usage_count` field (which can represent either remaining count or
/// used count depending on API version/endpoint), matching `Oi()` from official `mmx.mjs`.
fn disambiguate_used_count(
    usage_cnt: u64,
    total_cnt: u64,
    remaining_percent: f64,
) -> Option<u64> {
    if total_cnt == 0 || usage_cnt > total_cnt || !remaining_percent.is_finite() {
        return None;
    }
    let pct_if_remaining = (usage_cnt as f64) / (total_cnt as f64) * 100.0;
    let pct_if_used = ((total_cnt - usage_cnt) as f64) / (total_cnt as f64) * 100.0;
    let err_if_remaining = (pct_if_remaining - remaining_percent).abs();
    let err_if_used = (pct_if_used - remaining_percent).abs();
    if err_if_remaining.min(err_if_used) > 1.5 {
        return None;
    }
    if err_if_used <= err_if_remaining {
        Some(usage_cnt)
    } else {
        Some(total_cnt - usage_cnt)
    }
}

fn build_minimax_window(
    remaining_pct_raw: Option<f64>,
    status: Option<i64>,
    usage_cnt: u64,
    total_cnt: u64,
    remains_time_ms: Option<u64>,
) -> Option<QuotaWindow> {
    // `status == 3` signals unlimited / no limit for this window (`Lg(status)` in `mmx.mjs`).
    if status == Some(3) {
        return None;
    }

    let rem = match remaining_pct_raw.filter(|v| v.is_finite()) {
        Some(v) => v.clamp(0.0, 100.0),
        None if total_cnt > 0 => {
            // Fallback percent (`Dg` in `mmx.mjs`) when remaining_percent is absent/null.
            ((usage_cnt.min(total_cnt) as f64) / (total_cnt as f64) * 100.0).clamp(0.0, 100.0)
        }
        None => return None,
    };
    let used = (100.0 - rem).clamp(0.0, 100.0);
    let resets_in = remains_time_ms.and_then(format_duration_ms);
    let resolved_used = disambiguate_used_count(usage_cnt, total_cnt, rem);

    let status_text = match (&resets_in, resolved_used) {
        (Some(r), Some(u)) => format!("{u}/{total_cnt} used · Resets in {r}"),
        (Some(r), None) => format!("Resets in {r}"),
        (None, Some(u)) => format!("{u}/{total_cnt} used"),
        (None, None) => format!("{used:.0}% used"),
    };

    Some(QuotaWindow {
        remaining_percent: rem,
        used_percent: used,
        status_text,
        resets_in,
    })
}

fn parse_quota_payload(
    val: &Value,
    binary: &Path,
    cli_version: Option<String>,
    account: Option<String>,
) -> Result<QuotaSnapshot, String> {
    if let Some(base) = val.get("base_resp") {
        let code = base.get("status_code").and_then(Value::as_i64).unwrap_or(0);
        if code != 0 {
            let msg = base
                .get("status_msg")
                .and_then(Value::as_str)
                .unwrap_or("Unknown MiniMax quota error");
            return Err(format!("MiniMax quota error ({code}): {msg}"));
        }
    }

    // Pay-as-you-go / API Key Account Balance (`sk-api-*`) payload has no `model_remains`
    // and instead exposes `available_amount` / `cash_balance` / `owed_amount`.
    let Some(items) = val.get("model_remains").and_then(Value::as_array) else {
        let is_balance_payload = val.get("available_amount").is_some()
            || val.get("cash_balance").is_some()
            || val.get("owed_amount").is_some();
        if is_balance_payload {
            let avail = val
                .get("available_amount")
                .and_then(format_balance_value)
                .or_else(|| val.get("cash_balance").and_then(format_balance_value));
            let owed = val
                .get("owed_amount")
                .and_then(format_balance_value)
                .filter(|s| s.parse::<f64>().map(|n| n > 0.0).unwrap_or(false));
            let plan_label = match (avail, owed) {
                (Some(a), _) => format!("API Balance · {a}"),
                (None, Some(o)) => format!("API Balance · -{o}"),
                (None, None) => "API Balance".to_string(),
            };
            return Ok(QuotaSnapshot {
                provider: "minimax".to_string(),
                source: "official-mmx-cli".to_string(),
                agy_binary: binary.to_string_lossy().into_owned(),
                cli_version,
                account,
                plan: Some(plan_label),
                fetched_at: Utc::now().to_rfc3339(),
                cached: false,
                groups: Vec::new(),
            });
        }
        return Err("Unexpected mmx quota JSON: missing `model_remains`.".to_string());
    };

    let mut groups: Vec<QuotaGroup> = Vec::new();
    let mut boost_note: Option<String> = None;

    for item in items {
        let interval_total = item
            .get("current_interval_total_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let interval_usage = item
            .get("current_interval_usage_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let interval_status = item.get("current_interval_status").and_then(Value::as_i64);

        let weekly_total = item
            .get("current_weekly_total_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let weekly_usage = item
            .get("current_weekly_usage_count")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let weekly_status = item.get("current_weekly_status").and_then(Value::as_i64);

        // `Fg(w)` from `mmx.mjs`: skip "not in current plan" pools so they never render as 0%
        // or trigger false Critical quota alerts.
        if interval_total == 0
            && weekly_total == 0
            && interval_status == Some(3)
            && weekly_status == Some(3)
        {
            continue;
        }

        let raw_name = item
            .get("model_name")
            .and_then(Value::as_str)
            .unwrap_or("general");
        let name = pretty_pool_name(raw_name);

        let five_h = build_minimax_window(
            item.get("current_interval_remaining_percent")
                .and_then(Value::as_f64),
            interval_status,
            interval_usage,
            interval_total,
            item.get("remains_time").and_then(Value::as_u64),
        );

        let mut weekly = build_minimax_window(
            item.get("current_weekly_remaining_percent")
                .and_then(Value::as_f64),
            weekly_status,
            weekly_usage,
            weekly_total,
            item.get("weekly_remains_time").and_then(Value::as_u64),
        );

        // If BOTH windows are explicitly unlimited (`status == 3`) while a non-zero pool total
        // exists, preserve the pool cleanly rather than dropping it silently.
        if five_h.is_none()
            && weekly.is_none()
            && interval_status == Some(3)
            && weekly_status == Some(3)
            && (interval_total > 0 || weekly_total > 0)
        {
            weekly = Some(QuotaWindow {
                remaining_percent: 100.0,
                used_percent: 0.0,
                status_text: "Unlimited".to_string(),
                resets_in: None,
            });
        }

        if raw_name.eq_ignore_ascii_case("general") {
            if let Some(permille) = item.get("weekly_boost_permille").and_then(Value::as_u64) {
                if permille > 1000 {
                    let mult = (permille as f64) / 1000.0;
                    boost_note = Some(format!("Token Plan · {mult:.1}x"));
                }
            }
        }

        if five_h.is_some() || weekly.is_some() {
            groups.push(QuotaGroup {
                name,
                models: vec![raw_name.to_string()],
                weekly,
                five_hour: five_h,
            });
        }
    }

    // Ensure "MiniMax General" is always first (primary pool).
    groups.sort_by_key(|g| {
        if g.name.eq_ignore_ascii_case("MiniMax General") {
            0
        } else {
            1
        }
    });

    let plan = if groups.is_empty() {
        Some("API Key".to_string())
    } else {
        Some(boost_note.unwrap_or_else(|| "Token Plan".to_string()))
    };

    Ok(QuotaSnapshot {
        provider: "minimax".to_string(),
        source: "official-mmx-cli".to_string(),
        agy_binary: binary.to_string_lossy().into_owned(),
        cli_version,
        account,
        plan,
        fetched_at: Utc::now().to_rfc3339(),
        cached: false,
        groups,
    })
}

/// Fetch live MiniMax Token Plan quota via official `mmx` CLI (zero OAuth).
pub fn fetch_minimax_quota(
    custom_path: Option<&str>,
    timeout: Duration,
) -> Result<QuotaSnapshot, String> {
    let binary = find_mmx_binary(custom_path)?;
    let proxy_plan = crate::cli_proxy::resolve_cli_proxy_plan();
    let overall_deadline = Instant::now() + timeout;

    let cli_version = run_mmx_command(
        &binary,
        &["--version"],
        timeout.min(Duration::from_secs(4)),
        &proxy_plan,
    )
    .ok()
    .filter(|(code, _, _)| *code == 0)
    .and_then(|(_, out, _)| {
        out.trim()
            .strip_prefix("mmx ")
            .or_else(|| out.trim().strip_prefix("v"))
            .or(Some(out.trim()))
            .map(|s| s.split_whitespace().next().unwrap_or("").to_string())
    })
    .filter(|s| !s.is_empty());

    let auth_timeout = overall_deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_secs(12));
    let mut account: Option<String> = None;

    if !auth_timeout.is_zero() {
        if let Ok((auth_code, auth_out, _)) = run_mmx_command(
            &binary,
            &[
                "auth",
                "status",
                "--output",
                "json",
                "--quiet",
                "--non-interactive",
            ],
            auth_timeout,
            &proxy_plan,
        ) {
            if auth_code == 3 {
                return Err(
                    "MiniMax CLI (`mmx`) is not signed in. Run `mmx auth login` in your terminal."
                        .to_string(),
                );
            }
            if auth_code == 0 {
                if let Some(v) = extract_json_object(&auth_out) {
                    account = v
                        .get("email")
                        .or_else(|| v.get("account"))
                        .or_else(|| v.get("key"))
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());

                    // In API key mode, `mmx auth status --output json` already fetched and embedded
                    // the live `"usage"` object — parse it directly to avoid a duplicate HTTP call.
                    if let Some(usage) = v.get("usage").filter(|u| u.is_object()) {
                        match parse_quota_payload(
                            usage,
                            &binary,
                            cli_version.clone(),
                            account.clone(),
                        ) {
                            Ok(snap) => return Ok(snap),
                            Err(err) if err.starts_with("MiniMax quota error (") => {
                                return Err(err);
                            }
                            Err(_) => {}
                        }
                    }
                }
            }
        }
    }

    let quota_timeout = overall_deadline.saturating_duration_since(Instant::now());
    if quota_timeout.is_zero() {
        return Err("Timed out waiting for official mmx CLI.".to_string());
    }

    let (code, stdout, stderr) = run_mmx_command(
        &binary,
        &[
            "quota",
            "show",
            "--output",
            "json",
            "--quiet",
            "--non-interactive",
        ],
        quota_timeout,
        &proxy_plan,
    )?;

    if code == 3 {
        return Err(
            "MiniMax CLI (`mmx`) is not signed in. Run `mmx auth login` in your terminal."
                .to_string(),
        );
    }

    if code != 0 {
        let combined = format!("{stderr}\n{stdout}");
        let lower = combined.to_ascii_lowercase();
        if lower.contains("not authenticated")
            || lower.contains("not logged in")
            || lower.contains("no credentials")
            || lower.contains("unauthorized")
            || lower.contains("api key") && lower.contains("missing")
        {
            return Err(
                "MiniMax CLI (`mmx`) is not signed in. Run `mmx auth login` in your terminal."
                    .to_string(),
            );
        }
        let first_line = combined
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("mmx quota show failed");
        return Err(format!("MiniMax CLI error: {first_line}"));
    }

    let val = extract_json_object(&stdout)
        .ok_or_else(|| "Failed to parse JSON output from `mmx quota show`.".to_string())?;
    parse_quota_payload(&val, &binary, cli_version, account)
}

fn any_recently_modified(paths: &[PathBuf], cutoff: SystemTime) -> bool {
    paths.iter().any(|p| {
        fs::metadata(p)
            .and_then(|m| m.modified())
            .map(|mtime| mtime >= cutoff)
            .unwrap_or(false)
    })
}

fn parse_epoch_ms_local_date(ms: i64) -> Option<NaiveDate> {
    let secs = ms.div_euclid(1000);
    let nanos = (ms.rem_euclid(1000) as u32) * 1_000_000;
    Utc.timestamp_opt(secs, nanos)
        .single()
        .map(|dt: DateTime<Utc>| dt.with_timezone(&Local).date_naive())
}

pub(crate) fn normalize_minimax_model(raw: Option<&str>) -> String {
    let trimmed = raw.unwrap_or("").trim();
    let stripped = trimmed
        .strip_prefix("minimax/")
        .or_else(|| trimmed.strip_prefix("MiniMax/"))
        .unwrap_or(trimmed);
    if stripped.is_empty() {
        "MiniMax".to_string()
    } else {
        stripped.to_string()
    }
}

fn sane_i64(v: i64) -> u64 {
    if v <= 0 {
        0
    } else {
        (v as u64).min(MAX_SANITY_TOKENS)
    }
}

fn cutoff_epoch_ms(cutoff_date: NaiveDate) -> i64 {
    cutoff_date
        .and_hms_opt(0, 0, 0)
        .and_then(|naive| Local.from_local_datetime(&naive).earliest())
        .map(|dt| dt.with_timezone(&Utc).timestamp_millis().saturating_sub(3_600_000))
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub(crate) struct MinimaxDbPaths {
    pub v2_db: PathBuf,
    pub v2_wal: PathBuf,
    pub legacy_db: PathBuf,
    pub legacy_wal: PathBuf,
}

#[derive(Debug, Clone)]
pub(crate) struct MinimaxParsedRow {
    pub local_date: NaiveDate,
    pub session_id: String,
    pub record: MinimaxUsageRecord,
}

fn wal_sibling(db_path: &Path) -> PathBuf {
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    PathBuf::from(wal_os)
}

pub(crate) fn minimax_db_paths_under(minimax_dir: &Path) -> MinimaxDbPaths {
    let v2_db = minimax_dir
        .join("v2")
        .join("sqlite")
        .join("runtime-state.sqlite");
    let legacy_db = minimax_dir.join("sqlite.db");
    MinimaxDbPaths {
        v2_wal: wal_sibling(&v2_db),
        v2_db,
        legacy_wal: wal_sibling(&legacy_db),
        legacy_db,
    }
}

pub(crate) fn default_minimax_db_paths() -> Option<MinimaxDbPaths> {
    dirs::home_dir().map(|home| minimax_db_paths_under(&home.join(".minimax")))
}

fn shm_sibling(db_path: &Path) -> PathBuf {
    let mut shm_os = db_path.as_os_str().to_os_string();
    shm_os.push("-shm");
    PathBuf::from(shm_os)
}

fn has_active_wal_or_shm(db_path: &Path, wal_path: &Path) -> bool {
    let wal_or_shm_active = |db: &Path, wal: &Path| {
        fs::metadata(wal).map(|m| m.len() > 0).unwrap_or(false)
            || fs::metadata(shm_sibling(db)).is_ok()
    };
    if wal_or_shm_active(db_path, wal_path) {
        return true;
    }
    db_path
        .canonicalize()
        .ok()
        .filter(|canonical| canonical != db_path)
        .is_some_and(|canonical| wal_or_shm_active(&canonical, &wal_sibling(&canonical)))
}

fn encode_sqlite_immutable_ro_uri(abs_path: &Path) -> Option<String> {
    let raw = abs_path.to_str()?;
    let normalized = raw.replace('\\', "/");
    let mut uri = String::from("file://");
    if !normalized.starts_with('/') {
        uri.push('/');
    }
    for byte in normalized.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | b'/'
            | b':' => uri.push(byte as char),
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    Some(uri)
}

fn open_minimax_db_readonly_normal(db_path: &Path) -> Result<Connection, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags)
        .map_err(|e| format!("Failed to open MiniMax SQLite DB {}: {e}", db_path.display()))?;
    let _ = conn.busy_timeout(Duration::from_millis(800));
    Ok(conn)
}

fn open_minimax_db_readonly(db_path: &Path, wal_path: &Path) -> Result<(Connection, bool), String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;

    // Fast, side-effect-free path: when no active `-wal` or `-shm` sibling exists, open with
    // `mode=ro&immutable=1` so SQLite never creates/touches `-shm` or `-wal` files on read.
    if !has_active_wal_or_shm(db_path, wal_path) {
        let abs = if db_path.is_absolute() {
            Some(db_path.to_path_buf())
        } else {
            env::current_dir().ok().map(|cwd| cwd.join(db_path))
        };
        if let Some(uri) = abs.as_deref().and_then(encode_sqlite_immutable_ro_uri) {
            if let Ok(conn) = Connection::open_with_flags(&uri, flags | OpenFlags::SQLITE_OPEN_URI)
            {
                let _ = conn.busy_timeout(Duration::ZERO);
                if conn.prepare("SELECT 1 FROM sqlite_master LIMIT 1").is_ok() {
                    return Ok((conn, true));
                }
            }
        }
    }

    Ok((open_minimax_db_readonly_normal(db_path)?, false))
}

fn is_sqlite_corrupt_err(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _) if e.code == rusqlite::ErrorCode::DatabaseCorrupt
    )
}

fn query_minimax_token_rows(
    conn: &Connection,
    table_name: &str,
    cutoff_date: NaiveDate,
) -> Result<Vec<(String, MinimaxParsedRow)>, rusqlite::Error> {
    let sql = format!(
        "SELECT session_id, turn_id, model, ts, input_tokens, output_tokens, reasoning_tokens, cache_read_tokens, cache_write_tokens \
         FROM {table_name} WHERE ts >= ?1"
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(stmt) => stmt,
        Err(e) => {
            if e.to_string().to_ascii_lowercase().contains("no such table") {
                return Ok(Vec::new());
            }
            return Err(e);
        }
    };
    let min_ms = cutoff_epoch_ms(cutoff_date);
    let rows = stmt.query_map([min_ms], |row| {
        Ok((
            row.get::<_, String>(0).unwrap_or_default(),
            row.get::<_, Option<String>>(1).unwrap_or(None),
            row.get::<_, Option<String>>(2).unwrap_or(None),
            row.get::<_, i64>(3).unwrap_or(0),
            row.get::<_, i64>(4).unwrap_or(0),
            row.get::<_, i64>(5).unwrap_or(0),
            row.get::<_, i64>(6).unwrap_or(0),
            row.get::<_, i64>(7).unwrap_or(0),
            row.get::<_, i64>(8).unwrap_or(0),
        ))
    })?;

    let mut parsed = Vec::new();
    for row_res in rows {
        let (session_id, turn_id, model_raw, ts, inp, outp, reas, cache_r, cache_w) = row_res?;
        let Some(local_date) = parse_epoch_ms_local_date(ts) else {
            continue;
        };
        if local_date < cutoff_date {
            continue;
        }
        let dedup_key = format!(
            "{}:{}:{}:{}:{}",
            session_id,
            turn_id.as_deref().unwrap_or(""),
            ts,
            inp,
            outp
        );

        let input_tokens = sane_i64(inp).saturating_add(sane_i64(cache_w));
        let cached_input_tokens = sane_i64(cache_r);
        let output_tokens = sane_i64(outp);
        let reasoning_tokens = sane_i64(reas);
        let total_tokens = input_tokens
            .saturating_add(cached_input_tokens)
            .saturating_add(output_tokens)
            .saturating_add(reasoning_tokens);
        if total_tokens == 0 {
            continue;
        }

        parsed.push((
            dedup_key,
            MinimaxParsedRow {
                local_date,
                session_id,
                record: MinimaxUsageRecord {
                    local_date,
                    model: normalize_minimax_model(model_raw.as_deref()),
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                    reasoning_tokens,
                    total_tokens,
                    turns: 1,
                },
            },
        ));
    }
    Ok(parsed)
}

fn try_scan_sqlite_token_table(
    db_path: &Path,
    wal_path: &Path,
    table_name: &str,
    cutoff_date: NaiveDate,
    cutoff_sys: SystemTime,
    seen_keys: &mut HashSet<String>,
    out: &mut Vec<MinimaxParsedRow>,
) -> Result<(), String> {
    if !db_path.is_file() {
        return Ok(());
    }
    if !any_recently_modified(&[db_path.to_path_buf(), wal_path.to_path_buf()], cutoff_sys) {
        return Ok(());
    }

    let (conn, is_immutable) = open_minimax_db_readonly(db_path, wal_path)?;
    let rows = match query_minimax_token_rows(&conn, table_name, cutoff_date) {
        Ok(rows) => rows,
        Err(e) if is_immutable && is_sqlite_corrupt_err(&e) => {
            drop(conn);
            let normal = open_minimax_db_readonly_normal(db_path)?;
            query_minimax_token_rows(&normal, table_name, cutoff_date).map_err(|e2| {
                format!(
                    "Failed querying MiniMax SQLite DB {} after fallback: {e2}",
                    db_path.display()
                )
            })?
        }
        Err(e) => {
            return Err(format!(
                "Failed querying MiniMax SQLite DB {}: {e}",
                db_path.display()
            ));
        }
    };

    for (dedup_key, row) in rows {
        if !seen_keys.insert(dedup_key) {
            continue;
        }
        out.push(row);
    }
    Ok(())
}

pub(crate) fn try_scan_minimax_dbs_rows(
    db_paths: &MinimaxDbPaths,
    cutoff_date: NaiveDate,
    cutoff_mtime: SystemTime,
) -> Result<Vec<MinimaxParsedRow>, String> {
    let mut seen_keys = HashSet::new();
    let mut rows = Vec::new();
    try_scan_sqlite_token_table(
        &db_paths.v2_db,
        &db_paths.v2_wal,
        "local_runtime_token_usage",
        cutoff_date,
        cutoff_mtime,
        &mut seen_keys,
        &mut rows,
    )?;
    try_scan_sqlite_token_table(
        &db_paths.legacy_db,
        &db_paths.legacy_wal,
        "token_usage",
        cutoff_date,
        cutoff_mtime,
        &mut seen_keys,
        &mut rows,
    )?;
    Ok(rows)
}

pub(crate) fn scan_minimax_dbs_rows(
    paths: &MinimaxDbPaths,
    cutoff_date: NaiveDate,
    cutoff_sys: SystemTime,
) -> Vec<MinimaxParsedRow> {
    try_scan_minimax_dbs_rows(paths, cutoff_date, cutoff_sys).unwrap_or_default()
}

/// Pure offline read-only scan of MiniMax local SQLite token usage databases.
pub fn scan_local_usage(
    cutoff_date: NaiveDate,
    cutoff_sys: SystemTime,
) -> (u64, Vec<MinimaxUsageRecord>) {
    let Some(paths) = default_minimax_db_paths() else {
        return (0, Vec::new());
    };
    let rows = scan_minimax_dbs_rows(&paths, cutoff_date, cutoff_sys);
    let mut seen_sessions = HashSet::new();
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        if !row.session_id.is_empty() {
            seen_sessions.insert(row.session_id);
        }
        records.push(row.record);
    }
    (seen_sessions.len() as u64, records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_mmx_quota_json_payload() {
        let raw = r#"{
            "model_remains": [
                {
                    "remains_time": 5303495,
                    "current_interval_total_count": 0,
                    "current_interval_usage_count": 0,
                    "model_name": "general",
                    "current_weekly_total_count": 0,
                    "current_weekly_usage_count": 0,
                    "weekly_remains_time": 314903495,
                    "current_interval_remaining_percent": 99,
                    "current_weekly_remaining_percent": 99,
                    "weekly_boost_permille": 1500
                },
                {
                    "remains_time": 55703495,
                    "current_interval_total_count": 5,
                    "current_interval_usage_count": 1,
                    "model_name": "video",
                    "current_weekly_total_count": 35,
                    "current_weekly_usage_count": 2,
                    "weekly_remains_time": 314903495,
                    "current_interval_remaining_percent": 80,
                    "current_weekly_remaining_percent": 94
                }
            ],
            "base_resp": {
                "status_code": 0,
                "status_msg": "success"
            }
        }"#;
        let val: Value = serde_json::from_str(raw).unwrap();
        let snap = parse_quota_payload(
            &val,
            Path::new("/opt/homebrew/bin/mmx"),
            Some("1.0.19".to_string()),
            Some("sk-a...zSiQ".to_string()),
        )
        .expect("should parse mmx quota");

        assert_eq!(snap.provider, "minimax");
        assert_eq!(snap.plan.as_deref(), Some("Token Plan · 1.5x"));
        assert_eq!(snap.groups.len(), 2);
        assert_eq!(snap.groups[0].name, "MiniMax General");
        let w5 = snap.groups[0].five_hour.as_ref().unwrap();
        assert!((w5.remaining_percent - 99.0).abs() < 0.01);
        assert_eq!(w5.resets_in.as_deref(), Some("1h 28m"));
        let w7 = snap.groups[0].weekly.as_ref().unwrap();
        assert!((w7.remaining_percent - 99.0).abs() < 0.01);
        assert_eq!(w7.resets_in.as_deref(), Some("3d 15h"));

        assert_eq!(snap.groups[1].name, "MiniMax Video");
        assert!(snap.groups[1]
            .five_hour
            .as_ref()
            .unwrap()
            .status_text
            .contains("1/5 used"));
    }

    #[test]
    fn parses_sk_api_account_balance_payload() {
        let raw = r#"{
            "available_amount": "-0.06",
            "cash_balance": "0.00",
            "voucher_balance": "0.00",
            "credit_balance": "0.00",
            "owed_amount": "0.06",
            "base_resp": { "status_code": 0, "status_msg": "success" }
        }"#;
        let val: Value = serde_json::from_str(raw).unwrap();
        let snap = parse_quota_payload(
            &val,
            Path::new("/opt/homebrew/bin/mmx"),
            Some("1.0.20".to_string()),
            Some("sk-api-...1234".to_string()),
        )
        .expect("sk-api balance payload should succeed without model_remains");
        assert_eq!(snap.provider, "minimax");
        assert_eq!(snap.plan.as_deref(), Some("API Balance · -0.06"));
        assert!(snap.groups.is_empty());

        let positive = serde_json::json!({
            "available_amount": 12.5,
            "owed_amount": 0,
            "base_resp": { "status_code": 0, "status_msg": "success" }
        });
        let snap2 = parse_quota_payload(&positive, Path::new("/bin/mmx"), None, None).unwrap();
        assert_eq!(snap2.plan.as_deref(), Some("API Balance · 12.50"));
        assert!(snap2.groups.is_empty());
    }

    #[test]
    fn parses_weekly_only_no_5h_limit_and_skips_not_in_plan_pools() {
        let raw = r#"{
            "model_remains": [
                {
                    "model_name": "general",
                    "current_interval_status": 3,
                    "current_interval_total_count": 0,
                    "current_interval_usage_count": 0,
                    "current_weekly_status": 1,
                    "current_weekly_total_count": 1000,
                    "current_weekly_usage_count": 250,
                    "current_weekly_remaining_percent": 75,
                    "weekly_remains_time": 172800000
                },
                {
                    "model_name": "video",
                    "current_interval_status": 3,
                    "current_interval_total_count": 0,
                    "current_interval_usage_count": 0,
                    "current_weekly_status": 3,
                    "current_weekly_total_count": 0,
                    "current_weekly_usage_count": 0,
                    "current_interval_remaining_percent": 0,
                    "current_weekly_remaining_percent": 0
                }
            ],
            "base_resp": { "status_code": 0, "status_msg": "success" }
        }"#;
        let val: Value = serde_json::from_str(raw).unwrap();
        let snap = parse_quota_payload(&val, Path::new("/bin/mmx"), None, None).unwrap();

        // Video pool (`notInPlan` Fg) MUST be skipped; General pool emits Weekly-only with five_hour=None.
        assert_eq!(snap.groups.len(), 1);
        let gen = &snap.groups[0];
        assert_eq!(gen.name, "MiniMax General");
        assert!(gen.five_hour.is_none());
        let wk = gen.weekly.as_ref().expect("weekly window should be present");
        assert!((wk.remaining_percent - 75.0).abs() < 0.01);
        assert!(wk.status_text.contains("250/1000 used"));
    }

    #[test]
    fn disambiguates_remaining_vs_used_count_and_computes_fallback_percent() {
        // Case 1: API sends REMAINING count (4 of 5) with remaining_percent = 80 -> 1/5 used.
        assert_eq!(disambiguate_used_count(4, 5, 80.0), Some(1));
        // Case 2: API sends USED count (1 of 5) with remaining_percent = 80 -> 1/5 used.
        assert_eq!(disambiguate_used_count(1, 5, 80.0), Some(1));
        // Case 3: API sends REMAINING count (33 of 35) with remaining_percent = 94 -> 2/35 used.
        assert_eq!(disambiguate_used_count(33, 35, 94.0), Some(2));
        // Case 4: Mismatched count outside 1.5% tolerance -> None (avoid bogus count text).
        assert_eq!(disambiguate_used_count(2, 10, 50.0), None);

        // Fallback percent (`Dg`): remaining_percent absent while total_count > 0.
        let payload = serde_json::json!({
            "model_remains": [{
                "model_name": "speech",
                "current_interval_status": 1,
                "current_interval_total_count": 20,
                "current_interval_usage_count": 15,
                "current_interval_remaining_percent": null,
                "current_weekly_status": 3,
                "current_weekly_total_count": 0,
                "current_weekly_usage_count": 0
            }],
            "base_resp": { "status_code": 0 }
        });
        let snap = parse_quota_payload(&payload, Path::new("/bin/mmx"), None, None).unwrap();
        assert_eq!(snap.groups.len(), 1);
        let fh = snap.groups[0].five_hour.as_ref().expect("5h fallback window");
        assert!((fh.remaining_percent - 75.0).abs() < 0.01);
        assert!(fh.status_text.contains("5/20 used"));
        assert!(snap.groups[0].weekly.is_none());
    }

    #[test]
    fn sorts_node_versions_by_semver_descending_not_lexicographical() {
        let base = env::temp_dir().join(format!(
            "vibebar-mmx-semver-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        for v in ["v9.11.2", "v18.20.1", "v22.2.0", "v22.14.0", "v20.10.0"] {
            fs::create_dir_all(base.join(v).join("bin")).unwrap();
        }
        let sorted = sorted_version_bin_dirs(&base, &["bin"]);
        let names: Vec<String> = sorted
            .iter()
            .map(|p| {
                p.parent()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        let _ = fs::remove_dir_all(&base);

        assert_eq!(
            names,
            vec!["v22.14.0", "v22.2.0", "v20.10.0", "v18.20.1", "v9.11.2"]
        );
    }

    #[test]
    fn strip_socks_proxies_removes_socks_while_preserving_http_proxy() {
        let mut cmd = Command::new("mmx");
        // Insert lowercase first, matching `CliProxyPlan::apply_to_std_command` ordering on Windows.
        cmd.env("all_proxy", "socks5h://127.0.0.1:7897");
        cmd.env("ALL_PROXY", "socks5h://127.0.0.1:7897");
        cmd.env("https_proxy", "http://127.0.0.1:7897");
        cmd.env("HTTPS_PROXY", "http://127.0.0.1:7897");
        strip_socks_proxies_from_command(&mut cmd);

        let lookup = |target: &str| {
            cmd.get_envs()
                .find(|(k, _)| {
                    #[cfg(windows)]
                    {
                        k.to_string_lossy().eq_ignore_ascii_case(target)
                    }
                    #[cfg(not(windows))]
                    {
                        *k == target
                    }
                })
                .map(|(_, v)| v)
        };
        assert_eq!(lookup("ALL_PROXY"), Some(None));
        assert_eq!(
            lookup("HTTPS_PROXY"),
            Some(Some(std::ffi::OsStr::new("http://127.0.0.1:7897")))
        );
    }

    #[test]
    #[ignore = "runs against real local `mmx` CLI and `~/.minimax` SQLite databases"]
    fn live_smoke_fetch_and_scan_minimax() {
        let snap = fetch_minimax_quota(None, Duration::from_secs(15)).expect("live mmx quota");
        println!("MINIMAX LIVE SNAPSHOT: {snap:#?}");
        assert_eq!(snap.provider, "minimax");
        let cutoff = Local::now().date_naive() - chrono::Duration::days(30);
        let cutoff_sys = SystemTime::now()
            .checked_sub(Duration::from_secs(31 * 86_400))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let (sessions, recs) = scan_local_usage(cutoff, cutoff_sys);
        let total: u64 = recs.iter().map(|r| r.total_tokens).sum();
        println!(
            "MINIMAX LOCAL SCAN: sessions={sessions}, records={}, total={total}",
            recs.len()
        );
    }
}
