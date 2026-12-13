use crate::pty_quota::{QuotaGroup, QuotaSnapshot, QuotaWindow};
use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_SANITY_TOKENS: u64 = 1_000_000_000;
const CLAUDE_PROJECTS_MAX_DEPTH: usize = 8;
const PIPE_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Cache writes are included in input_tokens. Preserve their TTL for local pricing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheWrites {
    pub total: u64,
    pub short: u64,
    pub long: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderTokenRecord {
    pub cache_writes: CacheWrites,
    pub local_date: chrono::NaiveDate,
    pub model: String,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub turns: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct AuthStatus {
    #[serde(rename = "loggedIn", default)]
    logged_in: Option<bool>,
    #[serde(rename = "authMethod", default)]
    auth_method: Option<String>,
    #[serde(rename = "apiProvider", default)]
    api_provider: Option<String>,
    #[serde(rename = "apiKeySource", default)]
    pub api_key_source: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(rename = "orgName", default)]
    org_name: Option<String>,
    #[serde(rename = "subscriptionType", default)]
    subscription_type: Option<String>,
    #[serde(rename = "planTier", default)]
    plan_tier: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct UsageCliResponse {
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    is_error: Option<bool>,
    #[serde(default)]
    local_command: Option<String>,
}

struct ClaudeRegexes {
    ansi: Regex,
    version: Regex,
    session_head: Regex,
    week_head: Regex,
    extra_head: Regex,
    percent: Regex,
    resets: Regex,
    tz_paren: Regex,
    month_day_time: Regex,
    time_only: Regex,
}

fn regexes() -> &'static ClaudeRegexes {
    static RE: OnceLock<ClaudeRegexes> = OnceLock::new();
    RE.get_or_init(|| ClaudeRegexes {
        ansi: Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").unwrap(),
        version: Regex::new(r"([0-9]+\.[0-9]+\.[0-9A-Za-z.\-]*)").unwrap(),
        session_head: Regex::new(r"(?i)^current\s+session(?:\s*\([^)]*\))?(?:\s*:\s*(.*))?$")
            .unwrap(),
        week_head: Regex::new(r"(?i)^current\s+week(?:\s*\(([^)]+)\))?(?:\s*:\s*(.*))?$").unwrap(),
        extra_head: Regex::new(r"(?i)^extra\s+usage\b").unwrap(),
        percent: Regex::new(r"(?i)(\d+(?:\.\d+)?)\s*%(?:\s*(used|left|remaining))?").unwrap(),
        resets: Regex::new(r"(?i)\bresets?\s+(.+)$").unwrap(),
        tz_paren: Regex::new(r"\s*\(([^()]+)\)\s*$").unwrap(),
        month_day_time: Regex::new(
            r"(?i)^([A-Za-z]{3,9})\s+(\d{1,2})(?:,)?(?:\s+at|\s*,)?\s+(\d{1,2})(?::(\d{2}))?\s*(am|pm)?$",
        )
        .unwrap(),
        time_only: Regex::new(r"(?i)^(\d{1,2})(?::(\d{2}))?\s*(am|pm)?$").unwrap(),
    })
}

fn non_empty_trimmed(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn strip_ansi(raw: &str) -> String {
    regexes().ansi.replace_all(raw, "").into_owned()
}

fn is_executable_file(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .map(|m| (m.permissions().mode() & 0o111) != 0)
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        matches!(
            path.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .as_deref(),
            Some("exe" | "cmd" | "bat" | "com")
        )
    }
}

fn search_in_path(binary_names: &[&str]) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        for name in binary_names {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    } else if raw == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    PathBuf::from(raw)
}

#[cfg(not(windows))]
fn sorted_version_bin_dirs(base_dir: &Path, sub_rel: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(base_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<(Vec<u64>, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let bin_dir = entry.path().join(sub_rel);
        if !bin_dir.is_dir() {
            continue;
        }
        let ver_parts: Vec<u64> = name
            .trim_start_matches('v')
            .split('.')
            .filter_map(|part| part.parse::<u64>().ok())
            .collect();
        dirs.push((ver_parts, name, bin_dir));
    }
    // Prefer newest Node version first.
    dirs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    dirs.into_iter().map(|(_, _, p)| p).collect()
}

#[cfg(not(windows))]
fn nvm_node_bin_dirs(home: &Path) -> Vec<PathBuf> {
    sorted_version_bin_dirs(&home.join(".nvm").join("versions").join("node"), "bin")
}

#[cfg(not(windows))]
fn fnm_node_bin_dirs(home: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for base in [
        home.join(".fnm").join("node-versions"),
        home.join(".local")
            .join("share")
            .join("fnm")
            .join("node-versions"),
    ] {
        out.extend(sorted_version_bin_dirs(&base, "installation/bin"));
    }
    out
}

/// Locate the unmodified official `claude` CLI binary across macOS, Linux, and Windows.
pub fn find_claude_binary(custom_path: Option<&str>) -> Result<PathBuf, String> {
    if let Some(explicit) = custom_path.map(str::trim).filter(|s| !s.is_empty()) {
        let expanded = expand_tilde(explicit);
        if is_executable_file(&expanded) {
            return Ok(expanded);
        }
        return Err(format!(
            "Custom `claude` path is not executable: {}",
            expanded.display()
        ));
    }

    #[cfg(windows)]
    let names = &["claude.exe", "claude.cmd", "claude.bat"];
    #[cfg(not(windows))]
    let names = &["claude"];

    if let Some(found) = search_in_path(names) {
        return Ok(found);
    }

    let mut fallbacks: Vec<PathBuf> = Vec::new();
    let home = dirs::home_dir();

    #[cfg(windows)]
    {
        if let Some(ref h) = home {
            fallbacks.push(h.join(".local").join("bin").join("claude.exe"));
            fallbacks.push(h.join(".claude").join("local").join("claude.exe"));
            fallbacks.push(h.join(".volta").join("bin").join("claude.exe"));
            fallbacks.push(h.join(".bun").join("bin").join("claude.exe"));
        }
        if let Ok(user_profile) = env::var("USERPROFILE") {
            let up = PathBuf::from(user_profile);
            let p = up.join(".local").join("bin").join("claude.exe");
            if !fallbacks.contains(&p) {
                fallbacks.push(p);
            }
        }
        if let Ok(app_data) = env::var("APPDATA") {
            let npm = PathBuf::from(app_data).join("npm");
            fallbacks.push(npm.join("claude.cmd"));
            fallbacks.push(npm.join("claude.exe"));
            fallbacks.push(npm.join("claude.bat"));
        }
        if let Ok(local_app_data) = env::var("LOCALAPPDATA") {
            let base = PathBuf::from(local_app_data);
            fallbacks.push(base.join("Programs").join("claude").join("claude.exe"));
            fallbacks.push(base.join("Volta").join("bin").join("claude.exe"));
        }
    }

    #[cfg(not(windows))]
    {
        if let Some(ref h) = home {
            fallbacks.push(h.join(".local").join("bin").join("claude"));
            fallbacks.push(h.join(".claude").join("local").join("claude"));
        }
        fallbacks.push(PathBuf::from("/opt/homebrew/bin/claude"));
        fallbacks.push(PathBuf::from("/usr/local/bin/claude"));
        if let Some(ref h) = home {
            fallbacks.push(h.join(".npm-global").join("bin").join("claude"));
            fallbacks.push(h.join(".volta").join("bin").join("claude"));
            fallbacks.push(h.join(".bun").join("bin").join("claude"));
            fallbacks.push(h.join(".asdf").join("shims").join("claude"));
            fallbacks.push(
                h.join(".local")
                    .join("share")
                    .join("mise")
                    .join("shims")
                    .join("claude"),
            );
            fallbacks.push(h.join(".mise").join("shims").join("claude"));
            fallbacks.push(h.join(".fnm").join("current").join("bin").join("claude"));
            for nvm_bin in nvm_node_bin_dirs(h) {
                fallbacks.push(nvm_bin.join("claude"));
            }
            for fnm_bin in fnm_node_bin_dirs(h) {
                fallbacks.push(fnm_bin.join("claude"));
            }
        }
    }

    for candidate in fallbacks {
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }

    Err(
        "Official `claude` CLI not found. Install Claude Code CLI or set the binary path in Settings."
            .to_string(),
    )
}

fn augmented_path_env(claude_path: &Path) -> String {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut push_unique = |dir: PathBuf| {
        if !dir.as_os_str().is_empty() && !paths.contains(&dir) {
            paths.push(dir);
        }
    };

    if let Some(parent) = claude_path.parent() {
        push_unique(parent.to_path_buf());
    }
    if let Ok(canon) = fs::canonicalize(claude_path) {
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
        for extra in ["/opt/homebrew/bin", "/usr/local/bin"] {
            push_unique(PathBuf::from(extra));
        }
        if let Some(home) = dirs::home_dir() {
            for rel in [
                ".local/bin",
                ".volta/bin",
                ".bun/bin",
                ".npm-global/bin",
                ".fnm/current/bin",
                ".asdf/shims",
                ".local/share/mise/shims",
                ".mise/shims",
            ] {
                let candidate = home.join(rel);
                if candidate.is_dir() {
                    push_unique(candidate);
                }
            }
            for nvm_bin in nvm_node_bin_dirs(&home) {
                push_unique(nvm_bin);
            }
            for fnm_bin in fnm_node_bin_dirs(&home) {
                push_unique(fnm_bin);
            }
        }
        for extra in ["/usr/bin", "/bin"] {
            push_unique(PathBuf::from(extra));
        }
    }

    #[cfg(windows)]
    {
        if let Ok(pf) = env::var("ProgramFiles") {
            push_unique(PathBuf::from(pf).join("nodejs"));
        }
        if let Ok(app_data) = env::var("APPDATA") {
            push_unique(PathBuf::from(app_data).join("npm"));
        }
        if let Ok(local_app_data) = env::var("LOCALAPPDATA") {
            let base = PathBuf::from(local_app_data);
            push_unique(base.join("Programs").join("nodejs"));
            push_unique(base.join("Volta").join("bin"));
        }
        if let Some(home) = dirs::home_dir() {
            push_unique(home.join(".local").join("bin"));
            push_unique(home.join(".volta").join("bin"));
            push_unique(home.join(".bun").join("bin"));
        }
    }

    env::join_paths(paths)
        .map(|os| os.to_string_lossy().into_owned())
        .unwrap_or_default()
}

struct ChildGuard {
    child: Child,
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
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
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
        if let Ok(None) = self.child.try_wait() {
            self.force_kill();
        }
    }
}

struct CommandOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

fn build_claude_command(
    claude_path: &Path,
    sandbox_dir: &Path,
    args: &[&str],
    proxy_plan: &crate::cli_proxy::CliProxyPlan,
) -> Command {
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let is_batch = matches!(
            claude_path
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
                &claude_path.to_string_lossy(),
                args,
            );
            inner.args(["/D", "/S", "/C"]).raw_arg(raw_cmd);
            inner
        } else {
            let mut inner = Command::new(claude_path);
            inner.args(args);
            inner
        };
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };

    #[cfg(not(windows))]
    let mut cmd = {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new(claude_path);
        // Run in its own process group so timeout/drop cleanup terminates any child tree cleanly.
        c.process_group(0);
        c.args(args);
        c
    };

    cmd.current_dir(sandbox_dir)
        // Always unset CLAUDECODE / remote session env vars so nested invocation succeeds cleanly.
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_REMOTE_SESSION_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let path_env = augmented_path_env(claude_path);
    if !path_env.is_empty() {
        cmd.env("PATH", path_env);
    }
    proxy_plan.apply_to_std_command(&mut cmd);

    cmd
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

fn run_claude_command(
    claude_path: &Path,
    sandbox_dir: &Path,
    args: &[&str],
    timeout: Duration,
    label: &str,
    proxy_plan: &crate::cli_proxy::CliProxyPlan,
) -> Result<CommandOutput, String> {
    let mut cmd = build_claude_command(claude_path, sandbox_dir, args, proxy_plan);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to launch official `claude` CLI ({label}): {e}"))?;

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
                    // Detach pipe readers on timeout so a surviving grandchild holding a pipe FD
                    // can never block this worker thread indefinitely.
                    drop(stdout_cap);
                    drop(stderr_cap);
                    return Err(format!(
                        "Timed out waiting for official `claude` CLI ({label}) after {}s.",
                        timeout.as_secs().max(1)
                    ));
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                guard.force_kill();
                return Err(format!("Failed while waiting for `claude` ({label}): {e}"));
            }
        }
    };

    let (stdout_bytes, stdout_eof) = stdout_cap
        .map(|c| c.collect(PIPE_JOIN_TIMEOUT))
        .unwrap_or_else(|| (Vec::new(), true));
    let (stderr_bytes, stderr_eof) = stderr_cap
        .map(|c| c.collect(PIPE_JOIN_TIMEOUT))
        .unwrap_or_else(|| (Vec::new(), true));

    // If a lingering grandchild kept stdout/stderr open after `claude` exited, terminate the
    // process group so reader threads and file descriptors are released promptly while keeping
    // all bytes already captured from `claude`.
    if !stdout_eof || !stderr_eof {
        guard.force_kill_process_group();
    }

    Ok(CommandOutput {
        success: status.success(),
        stdout: String::from_utf8_lossy(&stdout_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
    })
}

/// Extract a validated JSON object from potentially noisy CLI stdout (handles `\r\n`, ANSI codes,
/// unrelated debug JSON lines, and stray trailing terminal bytes such as `B ` after `}`).
fn extract_json_object<T, F>(raw: &str, is_valid: F) -> Option<T>
where
    T: for<'de> Deserialize<'de>,
    F: Fn(&T) -> bool,
{
    let cleaned = strip_ansi(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Ok(parsed) = serde_json::from_str::<T>(trimmed) {
        if is_valid(&parsed) {
            return Some(parsed);
        }
    }

    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if start < end {
            if let Ok(parsed) = serde_json::from_str::<T>(&trimmed[start..=end]) {
                if is_valid(&parsed) {
                    return Some(parsed);
                }
            }
        }
    }

    // Try reverse line-by-line (handles log lines emitted before/after a JSON line).
    for line in trimmed.lines().rev() {
        let l = line.trim();
        if let (Some(start), Some(end)) = (l.find('{'), l.rfind('}')) {
            if start < end {
                if let Ok(parsed) = serde_json::from_str::<T>(&l[start..=end]) {
                    if is_valid(&parsed) {
                        return Some(parsed);
                    }
                }
            }
        }
    }

    // Fallback: scan each `{` offset with streaming JSON deserialization (handles multi-line JSON
    // mixed with unrelated trailing `{}` / `{"debug":true}` payloads or non-JSON text).
    let mut skip_until = 0usize;
    for (idx, _) in trimmed.match_indices('{') {
        if idx < skip_until {
            continue;
        }
        let mut stream = serde_json::Deserializer::from_str(&trimmed[idx..]).into_iter::<Value>();
        if let Some(Ok(val)) = stream.next() {
            let consumed = stream.byte_offset();
            if consumed > 0 {
                skip_until = idx + consumed;
            }
            if val.is_object() {
                if let Ok(parsed) = serde_json::from_value::<T>(val) {
                    if is_valid(&parsed) {
                        return Some(parsed);
                    }
                }
            }
        }
    }

    None
}

fn is_valid_auth_status(auth: &AuthStatus) -> bool {
    auth.logged_in.is_some()
        || auth.auth_method.is_some()
        || auth.api_provider.is_some()
        || auth.api_key_source.is_some()
        || auth.email.is_some()
        || auth.org_name.is_some()
        || auth.subscription_type.is_some()
        || auth.plan_tier.is_some()
}

fn is_valid_usage_cli_response(resp: &UsageCliResponse) -> bool {
    resp.result.is_some() || resp.is_error.is_some() || resp.local_command.is_some()
}

fn parse_auth_status(raw: &str) -> Option<AuthStatus> {
    extract_json_object(raw, is_valid_auth_status)
}

fn parse_usage_cli_response(raw: &str) -> Option<UsageCliResponse> {
    extract_json_object(raw, is_valid_usage_cli_response)
}

fn parse_cli_version(raw: &str) -> Option<String> {
    let cleaned = strip_ansi(raw);
    regexes()
        .version
        .captures(&cleaned)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string())
}

fn is_api_key_auth(auth: &AuthStatus) -> bool {
    let method = auth
        .auth_method
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let provider = auth
        .api_provider
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let has_api_key_source = auth
        .api_key_source
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"));

    if matches!(
        method.as_str(),
        "apikey"
            | "api_key"
            | "api-key"
            | "anthropic_api_key"
            | "oauth_token"
            | "console"
            | "bedrock"
            | "vertex"
            | "foundry"
            | "gateway"
    ) || method.contains("apikey")
        || method.contains("api_key")
    {
        return true;
    }

    if provider == "gateway" || has_api_key_source {
        return true;
    }

    if !method.contains("claude.ai")
        && !method.contains("oauth")
        && matches!(provider.as_str(), "bedrock" | "vertex" | "foundry")
    {
        return true;
    }

    false
}

fn format_plan_label(auth: &AuthStatus) -> Option<String> {
    if is_api_key_auth(auth) {
        let provider = auth
            .api_provider
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let method = auth
            .auth_method
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if provider == "gateway" || method == "gateway" {
            return Some("Gateway".to_string());
        }
        return Some(match provider.as_str() {
            "bedrock" => "AWS Bedrock".to_string(),
            "vertex" => "Google Vertex".to_string(),
            "foundry" => "Azure Foundry".to_string(),
            _ => "API Key".to_string(),
        });
    }

    let raw = non_empty_trimmed(auth.plan_tier.as_deref())
        .or_else(|| non_empty_trimmed(auth.subscription_type.as_deref()))?;
    let lower = raw.to_ascii_lowercase();

    if lower.contains("max") && lower.contains("20x") {
        return Some("Claude Max 20x".to_string());
    }
    if lower.contains("max") && lower.contains("5x") {
        return Some("Claude Max 5x".to_string());
    }
    if lower == "max" || lower == "claude_max" || lower == "claude max" || lower.ends_with("_max") {
        return Some("Claude Max".to_string());
    }
    if lower == "pro" || lower == "claude_pro" || lower == "claude pro" || lower.ends_with("_pro") {
        return Some("Claude Pro".to_string());
    }
    if lower == "team" || lower == "claude_team" || lower == "claude team" || lower.contains("team")
    {
        return Some("Claude Team".to_string());
    }
    if lower == "enterprise"
        || lower == "claude_enterprise"
        || lower == "claude enterprise"
        || lower.contains("enterprise")
    {
        return Some("Claude Enterprise".to_string());
    }
    if lower == "free" || lower == "claude_free" {
        return Some("Claude Free".to_string());
    }

    let cleaned = raw.replace(['_', '-'], " ");
    let titled: String = cleaned
        .split_whitespace()
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ");

    if titled.to_ascii_lowercase().starts_with("claude") {
        Some(titled)
    } else {
        Some(format!("Claude {titled}"))
    }
}

fn detect_local_iana_tz() -> Option<String> {
    if let Ok(tz) = env::var("TZ") {
        let cleaned = tz.trim().trim_start_matches(':');
        if !cleaned.is_empty() && cleaned.contains('/') {
            return Some(cleaned.to_string());
        }
    }
    #[cfg(unix)]
    {
        if let Ok(target) = fs::read_link("/etc/localtime") {
            let s = target.to_string_lossy();
            if let Some(idx) = s.find("zoneinfo/") {
                let tz = s[idx + "zoneinfo/".len()..].trim();
                if !tz.is_empty() {
                    return Some(tz.to_string());
                }
            }
        }
        if let Ok(contents) = fs::read_to_string("/etc/timezone") {
            let tz = contents.trim();
            if !tz.is_empty() {
                return Some(tz.to_string());
            }
        }
    }
    None
}

fn parse_month_name(m: &str) -> Option<u32> {
    match m.to_ascii_lowercase().as_str() {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

fn parse_hour_min(hour_raw: u32, min_raw: u32, ampm: Option<&str>) -> Option<NaiveTime> {
    if min_raw >= 60 {
        return None;
    }
    let hour24 = match ampm.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("am") => {
            if hour_raw == 0 || hour_raw > 12 {
                return None;
            }
            if hour_raw == 12 {
                0
            } else {
                hour_raw
            }
        }
        Some("pm") => {
            if hour_raw == 0 || hour_raw > 12 {
                return None;
            }
            if hour_raw == 12 {
                12
            } else {
                hour_raw + 12
            }
        }
        None => {
            if hour_raw >= 24 {
                return None;
            }
            hour_raw
        }
        _ => return None,
    };
    NaiveTime::from_hms_opt(hour24, min_raw, 0)
}

fn format_countdown_secs(secs: i64) -> String {
    if secs <= 60 {
        return "< 1m".to_string();
    }
    let total_mins = (secs + 30) / 60;
    let days = total_mins / (24 * 60);
    let hours = (total_mins % (24 * 60)) / 60;
    let mins = total_mins % 60;

    if days > 0 {
        if hours > 0 {
            format!("{days}d {hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        if mins > 0 {
            format!("{hours}h {mins}m")
        } else {
            format!("{hours}h")
        }
    } else {
        format!("{mins}m")
    }
}

fn resolve_local_datetime(naive: NaiveDateTime) -> Option<DateTime<Local>> {
    match Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => Some(dt),
        chrono::LocalResult::Ambiguous(dt, _) => Some(dt),
        chrono::LocalResult::None => None,
    }
}

fn parse_naive_reset_datetime(label: &str, ref_date: NaiveDate, ref_time: NaiveTime) -> Option<NaiveDateTime> {
    let re = regexes();
    if let Some(caps) = re.month_day_time.captures(label) {
        let month = parse_month_name(caps.get(1)?.as_str())?;
        let day: u32 = caps.get(2)?.as_str().parse().ok()?;
        let hour: u32 = caps.get(3)?.as_str().parse().ok()?;
        let min: u32 = caps
            .get(4)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        let ampm = caps.get(5).map(|m| m.as_str());
        let time = parse_hour_min(hour, min, ampm)?;

        let ref_dt = NaiveDateTime::new(ref_date, ref_time);
        // Try current year first; handle Dec -> Jan year boundary rollover cleanly.
        for year in [ref_date.year(), ref_date.year() + 1] {
            if let Some(date) = NaiveDate::from_ymd_opt(year, month, day) {
                let candidate = NaiveDateTime::new(date, time);
                if candidate >= ref_dt - chrono::Duration::minutes(10) {
                    return Some(candidate);
                }
            }
        }
        return None;
    }

    if let Some(caps) = re.time_only.captures(label) {
        let hour: u32 = caps.get(1)?.as_str().parse().ok()?;
        let min: u32 = caps
            .get(2)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        let ampm = caps.get(3).map(|m| m.as_str());
        let time = parse_hour_min(hour, min, ampm)?;

        let ref_dt = NaiveDateTime::new(ref_date, ref_time);
        let today_dt = NaiveDateTime::new(ref_date, time);
        if today_dt >= ref_dt - chrono::Duration::minutes(5) {
            return Some(today_dt);
        }
        return ref_date
            .succ_opt()
            .map(|tomorrow| NaiveDateTime::new(tomorrow, time));
    }

    None
}

/// Parse a reset phrase such as `Dec 1 at 12:39pm (America/Los_Angeles)` or `in 2h 15m`
/// into `(resets_in, status_text)`.
fn parse_reset_info_with_now(
    raw_reset: &str,
    now_local: DateTime<Local>,
    local_iana_tz: Option<&str>,
) -> (Option<String>, String) {
    let trimmed = raw_reset
        .trim()
        .trim_end_matches('.')
        .trim();
    if trimmed.is_empty() {
        return (None, String::new());
    }

    // Already a relative duration like "in 2h 15m" or "in 3d 4h".
    if trimmed.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("in ")) {
        let rel = trimmed[3..].trim();
        if !rel.is_empty() {
            return (Some(rel.to_string()), format!("Resets in {rel}"));
        }
    }

    let re = regexes();
    let tz_name = re
        .tz_paren
        .captures(trimmed)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string());
    let clean_label = re.tz_paren.replace(trimmed, "").trim().to_string();
    let status_text = format!("Resets {clean_label}");

    let is_utc = tz_name
        .as_deref()
        .map(|z| matches!(z.to_ascii_uppercase().as_str(), "UTC" | "ETC/UTC" | "GMT"))
        .unwrap_or(false);

    if is_utc {
        let now_utc = now_local.with_timezone(&Utc);
        if let Some(target_naive) =
            parse_naive_reset_datetime(&clean_label, now_utc.date_naive(), now_utc.time())
        {
            let target_utc = Utc.from_utc_datetime(&target_naive);
            let diff_secs = (target_utc - now_utc).num_seconds();
            if (-300..=35 * 86_400).contains(&diff_secs) {
                return (Some(format_countdown_secs(diff_secs)), status_text);
            }
        }
        return (None, status_text);
    }

    let tz_matches_local = match (tz_name.as_deref(), local_iana_tz) {
        (None, _) => true,
        (Some(tz), Some(local_tz)) => tz.eq_ignore_ascii_case(local_tz),
        (Some(_), None) => false,
    };

    if tz_matches_local {
        if let Some(target_naive) =
            parse_naive_reset_datetime(&clean_label, now_local.date_naive(), now_local.time())
        {
            if let Some(target_local) = resolve_local_datetime(target_naive) {
                let diff_secs = (target_local - now_local).num_seconds();
                if (-300..=35 * 86_400).contains(&diff_secs) {
                    return (Some(format_countdown_secs(diff_secs)), status_text);
                }
            }
        }
    }

    // Keep `resets_in` strictly for relative countdown durations; put absolute timestamps in `status_text`.
    (None, status_text)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PoolKind {
    Session,
    WeeklyPrimary,
    WeeklyModel(String),
    Ignore,
}

#[derive(Debug, Clone)]
struct PendingWindow {
    kind: PoolKind,
    used_percent: Option<f64>,
    raw_reset: Option<String>,
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn extract_used_percent(text: &str) -> Option<f64> {
    let caps = regexes().percent.captures(text)?;
    let val: f64 = caps.get(1)?.as_str().parse().ok()?;
    let qualifier = caps
        .get(2)
        .map(|m| m.as_str().to_ascii_lowercase())
        .unwrap_or_default();
    let used = if qualifier == "left" || qualifier == "remaining" {
        100.0 - val
    } else {
        val
    };
    Some(round2(used.clamp(0.0, 100.0)))
}

fn extract_reset_clause(text: &str) -> Option<String> {
    regexes()
        .resets
        .captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string())
        .filter(|s| !s.is_empty())
}

fn classify_weekly_qualifier(qualifier: Option<&str>) -> PoolKind {
    let Some(raw) = qualifier.map(str::trim).filter(|s| !s.is_empty()) else {
        return PoolKind::WeeklyPrimary;
    };
    let lower = raw.to_ascii_lowercase();
    if lower == "all" || lower == "all models" || lower == "all claude models" {
        return PoolKind::WeeklyPrimary;
    }

    // Strip trailing " only" (e.g. "Sonnet only" -> "Sonnet").
    let stripped = if lower.ends_with(" only") {
        raw[..raw.len() - 5].trim()
    } else {
        raw
    };
    if stripped.is_empty() {
        PoolKind::WeeklyPrimary
    } else {
        PoolKind::WeeklyModel(stripped.to_string())
    }
}

fn format_model_group_meta(label: &str) -> (String, Vec<String>) {
    let cleaned = label.trim();
    let upper = cleaned.to_ascii_uppercase();
    let group_name = if upper.ends_with("MODELS") {
        upper
    } else {
        format!("{upper} MODELS")
    };

    let model_display = if cleaned.to_ascii_lowercase().starts_with("claude") {
        cleaned.to_string()
    } else {
        format!("Claude {cleaned}")
    };

    (group_name, vec![model_display])
}

fn is_non_quota_section_start(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.starts_with("what's contributing")
        || lower.starts_with("whats contributing")
        || lower.starts_with("last 24h")
        || lower.starts_with("last 7d")
        || lower.starts_with("top skills:")
        || lower.starts_with("top subagents:")
}

fn is_logged_out_message(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("not logged in")
        || lower.contains("not signed in")
        || lower.contains("please run /login")
        || lower.contains("claude auth login")
        || lower.contains("authentication required")
}

fn is_api_key_usage_message(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("invalid api key")
        || lower.contains("unauthorized")
        || lower.contains("authentication")
        || lower.contains("401")
        || lower.contains("not logged in")
        || lower.contains("not signed in")
        || lower.contains("expired")
    {
        return false;
    }
    lower.contains("estimated cost:")
        || lower.contains("spend (utc):")
        || lower.contains("spend limit:")
        || lower.contains("only available for")
        || lower.contains("only available with a claude")
        || lower.contains("not available for api")
        || lower.contains("api billing")
        || lower.contains("console account")
        || lower.contains("pay-as-you-go")
        || lower.contains("aws bedrock")
        || lower.contains("google vertex")
        || lower.contains("azure foundry")
}

fn parse_usage_text_with_now(
    raw_text: &str,
    now_local: DateTime<Local>,
    local_iana_tz: Option<&str>,
) -> Vec<QuotaGroup> {
    let cleaned = strip_ansi(raw_text);
    let re = regexes();

    let mut primary_five_hour: Option<QuotaWindow> = None;
    let mut primary_weekly: Option<QuotaWindow> = None;
    let mut extra_groups: Vec<QuotaGroup> = Vec::new();
    let mut current: Option<PendingWindow> = None;

    let finalize = |pending: Option<PendingWindow>,
                    primary_five_hour: &mut Option<QuotaWindow>,
                    primary_weekly: &mut Option<QuotaWindow>,
                    extra_groups: &mut Vec<QuotaGroup>| {
        let Some(item) = pending else {
            return;
        };
        if item.kind == PoolKind::Ignore {
            return;
        }
        let Some(used_percent) = item.used_percent else {
            return;
        };
        let remaining_percent = round2((100.0 - used_percent).clamp(0.0, 100.0));
        let (resets_in, status_text) = match item.raw_reset.as_deref() {
            Some(r) => parse_reset_info_with_now(r, now_local, local_iana_tz),
            None => (None, format!("{used_percent:.0}% used")),
        };
        let window = QuotaWindow {
            remaining_percent,
            used_percent,
            status_text,
            resets_in,
        };

        match item.kind {
            PoolKind::Session => {
                *primary_five_hour = Some(window);
            }
            PoolKind::WeeklyPrimary => {
                *primary_weekly = Some(window);
            }
            PoolKind::WeeklyModel(label) => {
                let (group_name, models) = format_model_group_meta(&label);
                if let Some(existing) = extra_groups.iter_mut().find(|g| g.name == group_name) {
                    existing.weekly = Some(window);
                } else {
                    extra_groups.push(QuotaGroup {
                        name: group_name,
                        models,
                        weekly: Some(window),
                        five_hour: None,
                    });
                }
            }
            PoolKind::Ignore => {}
        }
    };

    for raw_line in cleaned.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            finalize(
                current.take(),
                &mut primary_five_hour,
                &mut primary_weekly,
                &mut extra_groups,
            );
            continue;
        }
        if is_non_quota_section_start(line) {
            finalize(
                current.take(),
                &mut primary_five_hour,
                &mut primary_weekly,
                &mut extra_groups,
            );
            break;
        }

        if let Some(caps) = re.session_head.captures(line) {
            finalize(
                current.take(),
                &mut primary_five_hour,
                &mut primary_weekly,
                &mut extra_groups,
            );
            let rest = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            current = Some(PendingWindow {
                kind: PoolKind::Session,
                used_percent: extract_used_percent(rest),
                raw_reset: extract_reset_clause(rest),
            });
            continue;
        }

        if let Some(caps) = re.week_head.captures(line) {
            finalize(
                current.take(),
                &mut primary_five_hour,
                &mut primary_weekly,
                &mut extra_groups,
            );
            let kind = classify_weekly_qualifier(caps.get(1).map(|m| m.as_str()));
            let rest = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            current = Some(PendingWindow {
                kind,
                used_percent: extract_used_percent(rest),
                raw_reset: extract_reset_clause(rest),
            });
            continue;
        }

        if re.extra_head.is_match(line) {
            finalize(
                current.take(),
                &mut primary_five_hour,
                &mut primary_weekly,
                &mut extra_groups,
            );
            current = Some(PendingWindow {
                kind: PoolKind::Ignore,
                used_percent: None,
                raw_reset: None,
            });
            continue;
        }

        if let Some(ref mut pending) = current {
            if pending.kind == PoolKind::Ignore {
                continue;
            }
            if pending.used_percent.is_none() {
                pending.used_percent = extract_used_percent(line);
            }
            if pending.raw_reset.is_none() {
                pending.raw_reset = extract_reset_clause(line);
            }
        }
    }

    finalize(
        current.take(),
        &mut primary_five_hour,
        &mut primary_weekly,
        &mut extra_groups,
    );

    let mut groups = Vec::new();
    if primary_five_hour.is_some() || primary_weekly.is_some() {
        groups.push(QuotaGroup {
            name: "CLAUDE MODELS".to_string(),
            models: vec!["All Models".to_string()],
            weekly: primary_weekly,
            five_hour: primary_five_hour,
        });
    }
    groups.extend(extra_groups);
    groups
}

fn build_snapshot(
    claude_display: &str,
    cli_version: Option<String>,
    account: Option<String>,
    plan: Option<String>,
    groups: Vec<QuotaGroup>,
) -> QuotaSnapshot {
    QuotaSnapshot {
        provider: "claude".to_string(),
        source: "official-claude-cli".to_string(),
        agy_binary: claude_display.to_string(),
        cli_version,
        account,
        plan,
        fetched_at: Utc::now().to_rfc3339(),
        cached: false,
        groups,
    }
}

struct QuotaAssemblyInput<'a> {
    claude_display: &'a str,
    cli_version: Option<String>,
    auth: Option<&'a AuthStatus>,
    usage_raw_stdout: &'a str,
    usage_stderr: &'a str,
    usage_success: bool,
    now_local: DateTime<Local>,
    local_iana_tz: Option<&'a str>,
}

fn assemble_quota_snapshot_from_outputs(
    input: QuotaAssemblyInput<'_>,
) -> Result<QuotaSnapshot, String> {
    let QuotaAssemblyInput {
        claude_display,
        cli_version,
        auth,
        usage_raw_stdout,
        usage_stderr,
        usage_success,
        now_local,
        local_iana_tz,
    } = input;

    if let Some(a) = auth {
        if a.logged_in == Some(false) {
            return Err(
                "Not logged in to Claude Code CLI. Run `claude auth login`.".to_string(),
            );
        }
    }

    let account = auth.and_then(|a| {
        non_empty_trimmed(a.email.as_deref())
            .or_else(|| non_empty_trimmed(a.org_name.as_deref()))
    });
    let plan = auth.and_then(format_plan_label);

    if auth.map(is_api_key_auth).unwrap_or(false) {
        return Ok(build_snapshot(
            claude_display,
            cli_version,
            account,
            plan.or_else(|| Some("API Key".to_string())),
            Vec::new(),
        ));
    }

    let parsed_resp = parse_usage_cli_response(usage_raw_stdout);
    let result_text = parsed_resp
        .as_ref()
        .and_then(|r| r.result.as_deref())
        .unwrap_or(usage_raw_stdout);

    if is_logged_out_message(result_text) || is_logged_out_message(usage_stderr) {
        return Err("Not logged in to Claude Code CLI. Run `claude auth login`.".to_string());
    }

    let groups = parse_usage_text_with_now(result_text, now_local, local_iana_tz);
    if !groups.is_empty() {
        return Ok(build_snapshot(
            claude_display,
            cli_version,
            account,
            plan,
            groups,
        ));
    }

    if result_text
        .to_ascii_lowercase()
        .contains("currently using your subscription")
    {
        return Err(
            "Claude CLI could not fetch live subscription usage (network or rate-limit API error). Please retry."
                .to_string(),
        );
    }

    if is_api_key_usage_message(result_text) || is_api_key_usage_message(usage_stderr) {
        return Ok(build_snapshot(
            claude_display,
            cli_version,
            account,
            plan.or_else(|| Some("API Key".to_string())),
            Vec::new(),
        ));
    }

    let is_error = parsed_resp
        .as_ref()
        .and_then(|r| r.is_error)
        .unwrap_or(!usage_success);
    let cmd_label = parsed_resp
        .as_ref()
        .and_then(|r| r.local_command.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("usage");
    let snippet = non_empty_trimmed(Some(result_text))
        .or_else(|| non_empty_trimmed(Some(usage_stderr)))
        .map(|s| {
            let one_line = s.lines().next().unwrap_or("").trim();
            one_line.chars().take(180).collect::<String>()
        })
        .unwrap_or_default();

    if is_error && !snippet.is_empty() {
        return Err(format!(
            "Official `claude /{cmd_label}` returned an error: {snippet}"
        ));
    }

    if snippet.is_empty() {
        Err(
            "Could not parse quota windows from official `claude /usage` output. Please verify `claude` is signed in."
                .to_string(),
        )
    } else {
        Err(format!(
            "Could not parse quota windows from official `claude /usage` output: {snippet}"
        ))
    }
}

/// Fetch live quota using strictly the unmodified official `claude` CLI binary:
/// - Step A: `claude auth status` (+ concurrent `claude --version`)
/// - Step B: `claude -p "/usage" --output-format json --no-session-persistence --strict-mcp-config --setting-sources ""`
///
/// Zero HTTP libraries, zero PTY, zero direct credential reads, zero API token cost.
pub fn fetch_live_quota(
    custom_path: Option<&str>,
    timeout: Duration,
) -> Result<QuotaSnapshot, String> {
    let claude_path = find_claude_binary(custom_path)?;
    let claude_display = claude_path.to_string_lossy().into_owned();

    let sandbox_dir = dirs::config_dir()
        .unwrap_or_else(env::temp_dir)
        .join("vibebar")
        .join("pty-sandbox");
    let sandbox_dir = if fs::create_dir_all(&sandbox_dir).is_ok() {
        sandbox_dir
    } else {
        env::temp_dir()
    };

    let overall_deadline = Instant::now() + timeout;
    let proxy_plan = crate::cli_proxy::resolve_cli_proxy_plan();

    // Run `claude --version` concurrently with Step A so it adds zero wall-clock latency.
    let ver_path = claude_path.clone();
    let ver_sandbox = sandbox_dir.clone();
    let ver_timeout = timeout.min(Duration::from_secs(4));
    let ver_proxy_plan = proxy_plan.clone();
    let version_handle = thread::spawn(move || {
        run_claude_command(
            &ver_path,
            &ver_sandbox,
            &["--version"],
            ver_timeout,
            "--version",
            &ver_proxy_plan,
        )
        .ok()
        .and_then(|out| parse_cli_version(&out.stdout))
    });

    // Step A: `claude auth status` (~0.14s)
    let step_a_timeout = overall_deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_secs(10));
    if step_a_timeout.is_zero() {
        return Err("Timed out before starting `claude auth status`.".to_string());
    }
    let auth_out = run_claude_command(
        &claude_path,
        &sandbox_dir,
        &["auth", "status"],
        step_a_timeout,
        "auth status",
        &proxy_plan,
    )?;

    let auth_status = parse_auth_status(&auth_out.stdout)
        .or_else(|| parse_auth_status(&auth_out.stderr));

    if let Some(ref auth) = auth_status {
        if auth.logged_in == Some(false) {
            let _ = version_handle.join();
            return Err("Not logged in to Claude Code CLI. Run `claude auth login`.".to_string());
        }
        if is_api_key_auth(auth) {
            let cli_version = version_handle.join().ok().flatten();
            let account = non_empty_trimmed(auth.email.as_deref())
                .or_else(|| non_empty_trimmed(auth.org_name.as_deref()));
            let plan = format_plan_label(auth).or_else(|| Some("API Key".to_string()));
            return Ok(build_snapshot(
                &claude_display,
                cli_version,
                account,
                plan,
                Vec::new(),
            ));
        }
    } else if !auth_out.success {
        let combined = strip_ansi(&format!("{} {}", auth_out.stdout, auth_out.stderr));
        if is_logged_out_message(&combined) {
            return Err("Not logged in to Claude Code CLI. Run `claude auth login`.".to_string());
        }
        // If an older CLI doesn't support `auth status`, fall through gracefully to `/usage`.
        let lower = combined.to_ascii_lowercase();
        let unknown_subcmd = lower.contains("unknown command")
            || lower.contains("not a command")
            || lower.contains("unexpected argument");
        if !unknown_subcmd {
            let raw_snippet = combined
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("unknown error");
            let snippet: String = raw_snippet.chars().take(180).collect();
            return Err(format!("`claude auth status` failed: {snippet}"));
        }
    }

    // Step B: `claude -p "/usage" --output-format json --no-session-persistence --strict-mcp-config --setting-sources ""`
    // Note: intentionally NEVER passes `--bare`, which disables built-in CLI login session loading.
    let step_b_timeout = overall_deadline.saturating_duration_since(Instant::now());
    if step_b_timeout.is_zero() {
        return Err("Timed out before starting `claude /usage`.".to_string());
    }

    let usage_out = run_claude_command(
        &claude_path,
        &sandbox_dir,
        &[
            "-p",
            "/usage",
            "--output-format",
            "json",
            "--no-session-persistence",
            "--strict-mcp-config",
            "--setting-sources",
            "",
        ],
        step_b_timeout,
        "/usage",
        &proxy_plan,
    )?;

    let cli_version = version_handle.join().ok().flatten();
    let local_tz = detect_local_iana_tz();

    assemble_quota_snapshot_from_outputs(QuotaAssemblyInput {
        claude_display: &claude_display,
        cli_version,
        auth: auth_status.as_ref(),
        usage_raw_stdout: &usage_out.stdout,
        usage_stderr: &usage_out.stderr,
        usage_success: usage_out.success,
        now_local: Local::now(),
        local_iana_tz: local_tz.as_deref(),
    })
}

#[derive(Deserialize)]
struct JsonlAssistantLine {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(rename = "requestedModel", default)]
    requested_model: Option<String>,
    #[serde(default)]
    message: Option<JsonlMessage>,
}

#[derive(Deserialize)]
struct JsonlMessage {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    usage: Option<JsonlUsage>,
}

#[derive(Deserialize)]
struct JsonlUsage {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    cache_creation: Option<serde_json::Value>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    output_tokens_details: Option<JsonlOutputDetails>,
}

#[derive(Deserialize)]
struct JsonlOutputDetails {
    #[serde(default)]
    thinking_tokens: Option<u64>,
}

fn sane_tok(v: Option<u64>) -> u64 {
    v.filter(|&x| x <= MAX_SANITY_TOKENS).unwrap_or(0)
}

fn parse_rfc3339_local_date(ts: &str) -> Option<NaiveDate> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.with_timezone(&Local).date_naive())
}

fn file_recently_modified(path: &Path, cutoff_mtime: SystemTime) -> bool {
    path.metadata()
        .and_then(|m| m.modified())
        .map(|mt| mt >= cutoff_mtime)
        .unwrap_or(false)
}

fn collect_jsonl_files(dir: &Path, depth: usize, cutoff_mtime: SystemTime, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_file() {
            let is_jsonl = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("jsonl"))
                .unwrap_or(false);
            if is_jsonl && file_recently_modified(&path, cutoff_mtime) {
                out.push(path);
            }
        } else if ft.is_dir() && depth < CLAUDE_PROJECTS_MAX_DEPTH {
            collect_jsonl_files(&path, depth + 1, cutoff_mtime, out);
        }
    }
}

pub(crate) fn default_claude_projects_dir() -> Option<PathBuf> {
    let config_dir = env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".claude")));
    config_dir.map(|base| base.join("projects"))
}

pub(crate) fn collect_claude_jsonl_candidates(
    projects_dir: &Path,
    cutoff_mtime: SystemTime,
) -> Vec<PathBuf> {
    if !projects_dir.is_dir() {
        return Vec::new();
    }
    let mut files = Vec::new();
    collect_jsonl_files(projects_dir, 0, cutoff_mtime, &mut files);
    files.sort();
    files
}

pub(crate) fn claude_record_wins(
    candidate: &ProviderTokenRecord,
    existing: &ProviderTokenRecord,
) -> bool {
    let new_combined_out = candidate
        .output_tokens
        .saturating_add(candidate.reasoning_tokens);
    let old_combined_out = existing
        .output_tokens
        .saturating_add(existing.reasoning_tokens);
    new_combined_out > old_combined_out
        || (new_combined_out == old_combined_out && candidate.total_tokens > existing.total_tokens)
}

fn parse_claude_assistant_line(
    line: &str,
    cutoff_date: NaiveDate,
) -> Option<(Option<String>, ProviderTokenRecord)> {
    // Fast substring pre-filter skips non-assistant lines without JSON parsing.
    if !line.contains("\"assistant\"") || !line.contains("\"usage\"") {
        return None;
    }

    // Typed deserialization skips large `message.content` payloads with zero allocations.
    let entry = serde_json::from_str::<JsonlAssistantLine>(line).ok()?;
    if entry.kind.as_deref() != Some("assistant") {
        return None;
    }
    let message = entry.message?;
    let usage = message.usage?;

    let raw_msg_model = message.model.as_deref().map(str::trim).unwrap_or("");
    if raw_msg_model.eq_ignore_ascii_case("<synthetic>") {
        return None;
    }
    let raw_req_model = entry.requested_model.as_deref().map(str::trim).unwrap_or("");
    if raw_msg_model.is_empty() && raw_req_model.eq_ignore_ascii_case("<synthetic>") {
        return None;
    }

    let model = if !raw_msg_model.is_empty() {
        raw_msg_model.to_string()
    } else if !raw_req_model.is_empty() {
        raw_req_model.to_string()
    } else {
        "claude".to_string()
    };

    let ts = entry.timestamp.as_deref()?;
    let local_date = parse_rfc3339_local_date(ts)?;
    if local_date < cutoff_date {
        return None;
    }

    let raw_input = sane_tok(usage.input_tokens);
    let cache_create = sane_tok(usage.cache_creation_input_tokens);
    let write_count = |field: &str| {
        sane_tok(
            usage
                .cache_creation
                .as_ref()
                .and_then(|v| v.get(field))
                .and_then(serde_json::Value::as_u64),
        )
    };
    let cache_writes = CacheWrites {
        total: cache_create,
        short: write_count("ephemeral_5m_input_tokens"),
        long: write_count("ephemeral_1h_input_tokens"),
    };
    let cache_read = sane_tok(usage.cache_read_input_tokens);
    let raw_output = sane_tok(usage.output_tokens);
    let raw_reasoning = usage
        .output_tokens_details
        .as_ref()
        .map(|d| sane_tok(d.thinking_tokens))
        .unwrap_or(0);

    let input_tokens = raw_input.saturating_add(cache_create);
    let cached_input_tokens = cache_read;
    // In Anthropic API usage, `output_tokens` already includes thinking tokens.
    // Store visible output exclusive of `reasoning_tokens` so all providers satisfy
    // `input_tokens + cached_input_tokens + output_tokens + reasoning_tokens == total_tokens`
    // and UI breakdowns (`output + reasoning`) never double-count thinking tokens.
    let reasoning_tokens = raw_reasoning.min(raw_output);
    let output_tokens = raw_output.saturating_sub(reasoning_tokens);
    let total_tokens = raw_input
        .saturating_add(cache_create)
        .saturating_add(cache_read)
        .saturating_add(raw_output);
    if total_tokens == 0 {
        return None;
    }

    let msg_id = message
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    Some((
        msg_id,
        ProviderTokenRecord {
            cache_writes,
            local_date,
            model,
            input_tokens,
            cached_input_tokens,
            output_tokens,
            reasoning_tokens,
            total_tokens,
            turns: 1,
        },
    ))
}

/// Resolve the canonical parent session key for a Claude JSONL transcript so that
/// `<project>/<sessionId>.jsonl` and `<project>/<sessionId>/subagents/**/*.jsonl`
/// collapse to the same logical session.
pub(crate) fn claude_session_key(path: &Path) -> PathBuf {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("subagents"))
        {
            if let Some(parent_session_dir) = dir.parent() {
                return parent_session_dir.to_path_buf();
            }
        }
        cur = dir.parent();
    }
    path.with_extension("")
}

/// Parse a single Claude JSONL file into compact per-file records for incremental indexing.
/// Deduplicates streaming updates of the same `message.id` within the file (even across local
/// midnight) using `claude_record_wins` and aggregates unkeyed (`None`) lines by
/// `(local_date, model)`, preserving exact cross-file deduplication semantics for any
/// `query_cutoff_date >= cutoff_date`.
pub(crate) fn parse_claude_jsonl_file(
    path: &Path,
    cutoff_date: NaiveDate,
) -> Vec<(Option<String>, ProviderTokenRecord)> {
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut raw_line = Vec::new();
    let mut out: Vec<(Option<String>, ProviderTokenRecord)> = Vec::new();
    let mut keyed_idx: HashMap<String, usize> = HashMap::new();
    let mut unkeyed_idx: HashMap<(NaiveDate, String), usize> = HashMap::new();

    loop {
        raw_line.clear();
        match reader.read_until(b'\n', &mut raw_line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let Ok(line) = std::str::from_utf8(&raw_line) else {
            continue;
        };
        let Some((msg_id, record)) = parse_claude_assistant_line(line, cutoff_date) else {
            continue;
        };

        if let Some(id) = msg_id {
            if let Some(&idx) = keyed_idx.get(&id) {
                if claude_record_wins(&record, &out[idx].1) {
                    out[idx].1 = record;
                }
            } else {
                keyed_idx.insert(id.clone(), out.len());
                out.push((Some(id), record));
            }
        } else {
            let key = (record.local_date, record.model.clone());
            if let Some(&idx) = unkeyed_idx.get(&key) {
                let dst = &mut out[idx].1;
                dst.cache_writes.total = dst
                    .cache_writes
                    .total
                    .saturating_add(record.cache_writes.total);
                dst.cache_writes.short = dst
                    .cache_writes
                    .short
                    .saturating_add(record.cache_writes.short);
                dst.cache_writes.long = dst
                    .cache_writes
                    .long
                    .saturating_add(record.cache_writes.long);
                dst.input_tokens = dst.input_tokens.saturating_add(record.input_tokens);
                dst.cached_input_tokens = dst
                    .cached_input_tokens
                    .saturating_add(record.cached_input_tokens);
                dst.output_tokens = dst.output_tokens.saturating_add(record.output_tokens);
                dst.reasoning_tokens = dst.reasoning_tokens.saturating_add(record.reasoning_tokens);
                dst.total_tokens = dst.total_tokens.saturating_add(record.total_tokens);
                dst.turns = dst.turns.saturating_add(record.turns);
            } else {
                unkeyed_idx.insert(key, out.len());
                out.push((None, record));
            }
        }
    }

    out
}

/// Scan `projects_dir` recursively (up to depth 8, covering `subagents/` and nested
/// `subagents/workflows/<wf_id>/*.jsonl`), deduplicating `message.id` globally across all files
/// (keeping highest `output_tokens`, tie-breaking on highest `total_tokens`).
///
/// Returned `sessions_with_usage` counts unique JSONL files that contained at least one valid
/// usage record in the requested date range.
fn scan_local_usage_in_dir(
    projects_dir: &Path,
    cutoff_date: NaiveDate,
    cutoff_mtime: SystemTime,
) -> (u64, Vec<ProviderTokenRecord>) {
    let files = collect_claude_jsonl_candidates(projects_dir, cutoff_mtime);
    if files.is_empty() {
        return (0, Vec::new());
    }

    let worker_count = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 4)
        .min(files.len());

    let per_file: Vec<Vec<(Option<String>, ProviderTokenRecord)>> =
        if worker_count <= 1 || files.len() < 8 {
            files
                .iter()
                .map(|p| parse_claude_jsonl_file(p, cutoff_date))
                .collect()
        } else {
            let chunk_size = files.len().div_ceil(worker_count);
            thread::scope(|s| {
                let handles: Vec<_> = files
                    .chunks(chunk_size)
                    .map(|chunk| {
                        s.spawn(move || {
                            chunk
                                .iter()
                                .map(|p| parse_claude_jsonl_file(p, cutoff_date))
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                let mut merged = Vec::with_capacity(files.len());
                for h in handles {
                    if let Ok(part) = h.join() {
                        merged.extend(part);
                    }
                }
                merged
            })
        };

    let mut seen_sessions: HashSet<PathBuf> = HashSet::new();
    let mut records: Vec<ProviderTokenRecord> = Vec::new();
    let mut id_to_idx: HashMap<String, usize> = HashMap::new();

    for (path, parsed) in files.iter().zip(per_file) {
        let mut file_has_usage = false;
        for (msg_id, record) in parsed {
            if let Some(id) = msg_id {
                if let Some(&idx) = id_to_idx.get(&id) {
                    if claude_record_wins(&record, &records[idx]) {
                        records[idx] = record;
                    }
                } else {
                    id_to_idx.insert(id, records.len());
                    records.push(record);
                    file_has_usage = true;
                }
            } else {
                records.push(record);
                file_has_usage = true;
            }
        }
        if file_has_usage {
            seen_sessions.insert(claude_session_key(path));
        }
    }

    (seen_sessions.len() as u64, records)
}

/// Pure offline read-only scan of `~/.claude/projects` (including `subagents/*.jsonl` and nested
/// `subagents/workflows/<wf_id>/*.jsonl` up to depth 8).
///
/// Deduplicates streaming assistant events by `message.id` globally across all files so tokens
/// are never double-counted even when subagent/compaction logs mirror parent messages.
pub fn scan_local_usage(
    cutoff_date: chrono::NaiveDate,
    cutoff_mtime: std::time::SystemTime,
) -> (u64, Vec<ProviderTokenRecord>) {
    let Some(projects_dir) = default_claude_projects_dir() else {
        return (0, Vec::new());
    };
    scan_local_usage_in_dir(&projects_dir, cutoff_date, cutoff_mtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn fixed_local_now(year: i32, month: u32, day: u32, hour: u32, min: u32) -> DateTime<Local> {
        let naive = NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(hour, min, 0)
            .unwrap();
        resolve_local_datetime(naive).unwrap()
    }

    #[test]
    fn parses_auth_status_with_crlf_and_stray_trailing_bytes() {
        let raw = "\x1b[?25h{\r\n  \"loggedIn\": true,\r\n  \"authMethod\": \"claude.ai\",\r\n  \"apiProvider\": \"firstParty\",\r\n  \"email\": \"dev@example.com\",\r\n  \"orgName\": \"Dev Org\",\r\n  \"subscriptionType\": \"pro\",\r\n  \"planTier\": \"pro\"\r\n}B \r\n";
        let auth = parse_auth_status(raw).expect("should parse auth status with trailing noise");
        assert_eq!(auth.logged_in, Some(true));
        assert_eq!(auth.auth_method.as_deref(), Some("claude.ai"));
        assert_eq!(auth.email.as_deref(), Some("dev@example.com"));
        assert_eq!(auth.org_name.as_deref(), Some("Dev Org"));
        assert_eq!(format_plan_label(&auth).as_deref(), Some("Claude Pro"));
        assert!(!is_api_key_auth(&auth));
    }

    #[test]
    fn formats_plan_tiers_accurately() {
        let max_20x = AuthStatus {
            logged_in: Some(true),
            auth_method: Some("claude.ai".into()),
            subscription_type: Some("max".into()),
            plan_tier: Some("default_claude_max_20x".into()),
            ..Default::default()
        };
        assert_eq!(
            format_plan_label(&max_20x).as_deref(),
            Some("Claude Max 20x")
        );

        let team = AuthStatus {
            logged_in: Some(true),
            auth_method: Some("claude.ai".into()),
            subscription_type: Some("team".into()),
            ..Default::default()
        };
        assert_eq!(format_plan_label(&team).as_deref(), Some("Claude Team"));

        let api_key = AuthStatus {
            logged_in: Some(true),
            auth_method: Some("apiKey".into()),
            api_provider: Some("firstParty".into()),
            ..Default::default()
        };
        assert!(is_api_key_auth(&api_key));
        assert_eq!(format_plan_label(&api_key).as_deref(), Some("API Key"));
    }

    #[test]
    fn parses_live_single_pool_usage_json_and_ignores_contributors() {
        let usage_json = serde_json::json!({
            "is_error": false,
            "local_command": "usage",
            "type": "result",
            "result": "You are currently using your subscription to power your Claude Code usage\n\nCurrent session: 0% used · resets Dec 1 at 12:39pm (America/Los_Angeles)\nCurrent week (all models): 18.5% used · resets Dec 4 at 12:59am (America/Los_Angeles)\n\nWhat's contributing to your usage?\nLast 24h · 1 request · 1 session\n  99%  Trim AGENTS.md"
        })
        .to_string();

        let auth = AuthStatus {
            logged_in: Some(true),
            auth_method: Some("claude.ai".into()),
            email: Some("dev@example.com".into()),
            subscription_type: Some("pro".into()),
            plan_tier: Some("pro".into()),
            ..Default::default()
        };

        let now = fixed_local_now(2026, 12, 1, 7, 55);
        let snap = assemble_quota_snapshot_from_outputs(QuotaAssemblyInput {
            claude_display: "/Users/test/.local/bin/claude",
            cli_version: Some("2.1.332".into()),
            auth: Some(&auth),
            usage_raw_stdout: &usage_json,
            usage_stderr: "",
            usage_success: true,
            now_local: now,
            local_iana_tz: Some("America/Los_Angeles"),
        })
        .expect("should build snapshot");

        assert_eq!(snap.provider, "claude");
        assert_eq!(snap.source, "official-claude-cli");
        assert_eq!(snap.account.as_deref(), Some("dev@example.com"));
        assert_eq!(snap.plan.as_deref(), Some("Claude Pro"));
        assert_eq!(snap.cli_version.as_deref(), Some("2.1.332"));
        assert!(!snap.cached);
        assert_eq!(snap.groups.len(), 1);

        let g = &snap.groups[0];
        assert_eq!(g.name, "CLAUDE MODELS");

        let fh = g.five_hour.as_ref().expect("five_hour present");
        assert_eq!(fh.used_percent, 0.0);
        assert_eq!(fh.remaining_percent, 100.0);
        assert_eq!(fh.resets_in.as_deref(), Some("4h 44m"));
        assert_eq!(fh.status_text, "Resets Dec 1 at 12:39pm");

        let wk = g.weekly.as_ref().expect("weekly present");
        assert_eq!(wk.used_percent, 18.5);
        assert_eq!(wk.remaining_percent, 81.5);
        assert_eq!(wk.resets_in.as_deref(), Some("2d 17h"));
        assert_eq!(wk.status_text, "Resets Dec 4 at 12:59am");
    }

    #[test]
    fn parses_sonnet_and_opus_model_specific_pools_and_multiline_format() {
        let text = "\
Current session
12% used
Resets in 3h 20m

Current week (all models)
40% used
Resets Dec 4 at 12:59am (Europe/London)

Current week (Sonnet only): 15% used · resets Dec 4 at 12:59am (America/Los_Angeles)
Current week (Opus): 62.5% used · resets Dec 4 at 12:59am (America/Los_Angeles)
Extra usage: 50% used ($25.00 / $50.00) · resets Jan 1
";
        let now = fixed_local_now(2026, 12, 1, 8, 0);
        let groups = parse_usage_text_with_now(text, now, Some("America/Los_Angeles"));
        assert_eq!(groups.len(), 3);

        assert_eq!(groups[0].name, "CLAUDE MODELS");
        let fh = groups[0].five_hour.as_ref().unwrap();
        assert_eq!(fh.used_percent, 12.0);
        assert_eq!(fh.remaining_percent, 88.0);
        assert_eq!(fh.resets_in.as_deref(), Some("3h 20m"));
        assert_eq!(fh.status_text, "Resets in 3h 20m");

        // Different timezone keeps `resets_in` as None and preserves the absolute timestamp in `status_text`.
        let wk = groups[0].weekly.as_ref().unwrap();
        assert_eq!(wk.used_percent, 40.0);
        assert_eq!(wk.remaining_percent, 60.0);
        assert_eq!(wk.resets_in, None);
        assert_eq!(wk.status_text, "Resets Dec 4 at 12:59am");

        assert_eq!(groups[1].name, "SONNET MODELS");
        assert_eq!(groups[1].models, vec!["Claude Sonnet"]);
        assert!(groups[1].five_hour.is_none());
        let sonnet_wk = groups[1].weekly.as_ref().unwrap();
        assert_eq!(sonnet_wk.used_percent, 15.0);
        assert_eq!(sonnet_wk.remaining_percent, 85.0);
        assert_eq!(sonnet_wk.resets_in.as_deref(), Some("2d 16h"));

        assert_eq!(groups[2].name, "OPUS MODELS");
        assert_eq!(groups[2].models, vec!["Claude Opus"]);
        let opus_wk = groups[2].weekly.as_ref().unwrap();
        assert_eq!(opus_wk.used_percent, 62.5);
        assert_eq!(opus_wk.remaining_percent, 37.5);
    }

    #[test]
    fn handles_utf8_and_absolute_reset_fallback_without_panicking() {
        let now = fixed_local_now(2026, 12, 1, 8, 0);

        // Multi-byte UTF-8 where byte index 3 falls inside a character must never panic.
        let (resets_in_1, status_1) = parse_reset_info_with_now("·—重置", now, None);
        assert_eq!(resets_in_1, None);
        assert_eq!(status_1, "Resets ·—重置");

        let (resets_in_2, status_2) = parse_reset_info_with_now("中文重置", now, None);
        assert_eq!(resets_in_2, None);
        assert_eq!(status_2, "Resets 中文重置");

        // Unknown local IANA TZ (e.g. Windows) keeps `resets_in` None for IANA-qualified timestamps.
        let (resets_in_win, status_win) =
            parse_reset_info_with_now("Dec 4 at 12:59am (America/Los_Angeles)", now, None);
        assert_eq!(resets_in_win, None);
        assert_eq!(status_win, "Resets Dec 4 at 12:59am");
    }

    #[test]
    fn rejects_unrelated_json_and_extracts_valid_payload_with_trailing_noise() {
        // Pure unrelated / empty JSON objects must not match AuthStatus or UsageCliResponse.
        assert!(parse_auth_status("{}").is_none());
        assert!(parse_auth_status("{\"debug\":true}\n{}\n").is_none());
        assert!(parse_usage_cli_response("{}").is_none());
        assert!(parse_usage_cli_response("{\"debug\":true}\n{}\n").is_none());

        // Valid multi-line AuthStatus followed by trailing unrelated debug JSON lines.
        let noisy_auth = "booting...\n{\n  \"loggedIn\": true,\n  \"authMethod\": \"claude.ai\",\n  \"email\": \"noise@example.com\",\n  \"planTier\": \"pro\"\n}\n{\"debug\":true}\n{}\n";
        let auth = parse_auth_status(noisy_auth).expect("should extract valid AuthStatus");
        assert_eq!(auth.logged_in, Some(true));
        assert_eq!(auth.email.as_deref(), Some("noise@example.com"));

        // Valid UsageCliResponse followed by trailing unrelated JSON lines.
        let noisy_usage = "{\"is_error\":false,\"local_command\":\"usage\",\"result\":\"Current session: 10% used · resets in 2h\"}\n{\"debug\":true}\n{}\n";
        let usage =
            parse_usage_cli_response(noisy_usage).expect("should extract valid UsageCliResponse");
        assert_eq!(usage.is_error, Some(false));
        assert_eq!(usage.local_command.as_deref(), Some("usage"));
        assert!(usage.result.as_deref().unwrap_or("").contains("10% used"));
    }

    #[test]
    fn handles_api_key_user_gracefully() {
        let auth = AuthStatus {
            logged_in: Some(true),
            auth_method: Some("apiKey".into()),
            api_provider: Some("firstParty".into()),
            email: Some("api@example.com".into()),
            ..Default::default()
        };
        let now = fixed_local_now(2026, 12, 1, 8, 0);
        let snap = assemble_quota_snapshot_from_outputs(QuotaAssemblyInput {
            claude_display: "/usr/local/bin/claude",
            cli_version: Some("2.1.332".into()),
            auth: Some(&auth),
            usage_raw_stdout: "",
            usage_stderr: "",
            usage_success: true,
            now_local: now,
            local_iana_tz: None,
        })
        .expect("API key user should succeed with empty groups");

        assert_eq!(snap.provider, "claude");
        assert_eq!(snap.plan.as_deref(), Some("API Key"));
        assert!(snap.groups.is_empty());

        // Also test fallback when auth status was absent but /usage reports API key mode.
        let usage_json = serde_json::json!({
            "is_error": false,
            "result": "/usage is only available for subscription users, not API key accounts."
        })
        .to_string();
        let snap2 = assemble_quota_snapshot_from_outputs(QuotaAssemblyInput {
            claude_display: "/usr/local/bin/claude",
            cli_version: None,
            auth: None,
            usage_raw_stdout: &usage_json,
            usage_stderr: "",
            usage_success: true,
            now_local: now,
            local_iana_tz: None,
        })
        .expect("API key /usage message should succeed with empty groups");
        assert_eq!(snap2.plan.as_deref(), Some("API Key"));
        assert!(snap2.groups.is_empty());
    }

    #[test]
    fn returns_clear_error_for_logged_out_user() {
        let auth = AuthStatus {
            logged_in: Some(false),
            ..Default::default()
        };
        let now = fixed_local_now(2026, 12, 1, 8, 0);
        let err = assemble_quota_snapshot_from_outputs(QuotaAssemblyInput {
            claude_display: "/usr/local/bin/claude",
            cli_version: None,
            auth: Some(&auth),
            usage_raw_stdout: "",
            usage_stderr: "",
            usage_success: false,
            now_local: now,
            local_iana_tz: None,
        })
        .expect_err("logged out user should return error");
        assert!(err.contains("claude auth login"));
    }

    #[test]
    fn parses_cli_version_output() {
        assert_eq!(
            parse_cli_version("2.1.332 (Claude Code)\n").as_deref(),
            Some("2.1.332")
        );
        assert_eq!(
            parse_cli_version("\x1b[32m2.2.0-beta.1\x1b[0m (Claude Code)").as_deref(),
            Some("2.2.0-beta.1")
        );
    }

    #[test]
    fn deduplicates_streaming_jsonl_by_message_id_and_filters_synthetic() {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!(
            "agy-usage-claude-test-{}-{}",
            std::process::id(),
            seq
        ));
        let proj_dir = root.join("proj-a");
        let subagent_dir = proj_dir.join("sess-1").join("subagents");
        fs::create_dir_all(&subagent_dir).unwrap();

        let main_jsonl = proj_dir.join("sess-1.jsonl");
        let main_content = [
            // Non-assistant line ignored
            r#"{"type":"user","timestamp":"2026-12-01T10:00:00Z","message":{"role":"user","content":"hi"}}"#,
            // Streaming chunk 1 of msg_dup (lower output_tokens)
            r#"{"type":"assistant","timestamp":"2026-12-01T10:00:01Z","message":{"id":"msg_dup","model":"claude-sonnet-4-5","usage":{"input_tokens":100,"cache_creation_input_tokens":200,"cache_read_input_tokens":500,"output_tokens":20,"output_tokens_details":{"thinking_tokens":10}}}}"#,
            // Streaming chunk 2 of msg_dup (final higher output_tokens - MUST win)
            r#"{"type":"assistant","timestamp":"2026-12-01T10:00:02Z","message":{"id":"msg_dup","model":"claude-sonnet-4-5","usage":{"input_tokens":100,"cache_creation_input_tokens":200,"cache_read_input_tokens":500,"output_tokens":85,"output_tokens_details":{"thinking_tokens":30}}}}"#,
            // Duplicate chunk 3 with identical output_tokens (must NOT double count)
            r#"{"type":"assistant","timestamp":"2026-12-01T10:00:03Z","message":{"id":"msg_dup","model":"claude-sonnet-4-5","usage":{"input_tokens":100,"cache_creation_input_tokens":200,"cache_read_input_tokens":500,"output_tokens":85,"output_tokens_details":{"thinking_tokens":30}}}}"#,
            // Synthetic model must be filtered out
            r#"{"type":"assistant","timestamp":"2026-12-01T10:00:04Z","message":{"id":"msg_syn","model":"<synthetic>","usage":{"input_tokens":50,"output_tokens":50}}}"#,
            // Zero-token entry must be filtered out
            r#"{"type":"assistant","timestamp":"2026-12-01T10:00:05Z","message":{"id":"msg_zero","model":"claude-opus-4-5","usage":{"input_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":0}}}"#,
            // Empty message.model falls back to requestedModel
            r#"{"type":"assistant","timestamp":"2026-12-01T10:00:06Z","requestedModel":"claude-opus-4-6","message":{"id":"msg_req","model":"","usage":{"input_tokens":10,"cache_creation_input_tokens":40,"cache_read_input_tokens":100,"output_tokens":50,"output_tokens_details":null}}}"#,
            // Entry before cutoff date must be skipped
            r#"{"type":"assistant","timestamp":"2026-10-01T10:00:00Z","message":{"id":"msg_old","model":"claude-sonnet-4-5","usage":{"input_tokens":500,"output_tokens":500}}}"#,
        ]
        .join("\n");
        fs::write(&main_jsonl, main_content).unwrap();

        let sub_jsonl = subagent_dir.join("agent-1.jsonl");
        let sub_content = r#"{"type":"assistant","timestamp":"2026-12-01T11:00:00Z","message":{"id":"msg_sub","model":"claude-haiku-4-5","usage":{"input_tokens":25,"cache_creation_input_tokens":0,"cache_read_input_tokens":75,"output_tokens":40}}}"#;
        fs::write(&sub_jsonl, sub_content).unwrap();

        let cutoff_date = NaiveDate::from_ymd_opt(2026, 11, 15).unwrap();
        let cutoff_mtime = SystemTime::UNIX_EPOCH;
        let (sessions, records) = scan_local_usage_in_dir(&root, cutoff_date, cutoff_mtime);

        let _ = fs::remove_dir_all(&root);

        // `sess-1.jsonl` and `sess-1/subagents/agent-1.jsonl` collapse to 1 logical session.
        assert_eq!(sessions, 1);
        assert_eq!(records.len(), 3);

        let dup_rec = records
            .iter()
            .find(|r| r.model == "claude-sonnet-4-5")
            .expect("deduped sonnet record");
        assert_eq!(dup_rec.input_tokens, 300); // 100 raw + 200 cache_create
        assert_eq!(dup_rec.cached_input_tokens, 500);
        // Output stored exclusive of thinking tokens (85 - 30 = 55) so input + cached + output + reasoning == total.
        assert_eq!(dup_rec.output_tokens, 55);
        assert_eq!(dup_rec.reasoning_tokens, 30);
        assert_eq!(dup_rec.total_tokens, 885);
        assert_eq!(
            dup_rec.input_tokens
                + dup_rec.cached_input_tokens
                + dup_rec.output_tokens
                + dup_rec.reasoning_tokens,
            dup_rec.total_tokens
        );
        assert_eq!(dup_rec.turns, 1);

        let req_rec = records
            .iter()
            .find(|r| r.model == "claude-opus-4-6")
            .expect("requestedModel fallback record");
        assert_eq!(req_rec.input_tokens, 50);
        assert_eq!(req_rec.cached_input_tokens, 100);
        assert_eq!(req_rec.output_tokens, 50);
        assert_eq!(req_rec.total_tokens, 200);

        let sub_rec = records
            .iter()
            .find(|r| r.model == "claude-haiku-4-5")
            .expect("subagent record");
        assert_eq!(sub_rec.input_tokens, 25);
        assert_eq!(sub_rec.cached_input_tokens, 75);
        assert_eq!(sub_rec.output_tokens, 40);
        assert_eq!(sub_rec.total_tokens, 140);
    }

    #[test]
    fn deduplicates_message_id_across_files_and_scans_depth_5_workflow_subagents() {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!(
            "agy-usage-claude-crossfile-test-{}-{}",
            std::process::id(),
            seq
        ));
        let proj_dir = root.join("proj-wf");
        let subagents_dir = proj_dir.join("sess-main").join("subagents");
        let workflow_dir = subagents_dir.join("workflows").join("wf-42");
        fs::create_dir_all(&workflow_dir).unwrap();

        // Main session writes a partial usage line for msg_shared (output_tokens=30).
        let main_jsonl = proj_dir.join("sess-main.jsonl");
        let main_line = r#"{"type":"assistant","timestamp":"2026-12-01T12:00:00Z","message":{"id":"msg_shared","model":"claude-sonnet-4-5","usage":{"input_tokens":100,"cache_creation_input_tokens":0,"cache_read_input_tokens":200,"output_tokens":30}}}"#;
        fs::write(&main_jsonl, main_line).unwrap();

        // Compaction subagent mirrors the same msg_shared with higher output_tokens=90 (must win & not double count).
        let acompact_jsonl = subagents_dir.join("agent-acompact-01.jsonl");
        let acompact_line = r#"{"type":"assistant","timestamp":"2026-12-01T12:00:01Z","message":{"id":"msg_shared","model":"claude-sonnet-4-5","usage":{"input_tokens":100,"cache_creation_input_tokens":0,"cache_read_input_tokens":200,"output_tokens":90}}}"#;
        fs::write(&acompact_jsonl, acompact_line).unwrap();

        // Depth-5 workflow subagent file: root(0)/proj-wf(1)/sess-main(2)/subagents(3)/workflows(4)/wf-42(5)/agent-wf.jsonl
        let wf_jsonl = workflow_dir.join("agent-wf.jsonl");
        let wf_line = r#"{"type":"assistant","timestamp":"2026-12-01T12:05:00Z","message":{"id":"msg_wf_deep","model":"claude-opus-4-6","usage":{"input_tokens":40,"cache_creation_input_tokens":60,"cache_read_input_tokens":300,"output_tokens":120}}}"#;
        fs::write(&wf_jsonl, wf_line).unwrap();

        let cutoff_date = NaiveDate::from_ymd_opt(2026, 11, 15).unwrap();
        let (sessions, records) = scan_local_usage_in_dir(&root, cutoff_date, SystemTime::UNIX_EPOCH);

        let _ = fs::remove_dir_all(&root);

        // Global dedup collapses msg_shared into 1 record and all subagent files under `sess-main`
        // collapse into 1 logical parent session.
        assert_eq!(sessions, 1);
        assert_eq!(records.len(), 2);

        let shared = records
            .iter()
            .find(|r| r.model == "claude-sonnet-4-5")
            .expect("globally deduped shared message");
        assert_eq!(shared.output_tokens, 90);
        assert_eq!(shared.total_tokens, 390);
        assert_eq!(shared.turns, 1);

        let deep = records
            .iter()
            .find(|r| r.model == "claude-opus-4-6")
            .expect("depth-5 workflow subagent record");
        assert_eq!(deep.input_tokens, 100);
        assert_eq!(deep.cached_input_tokens, 300);
        assert_eq!(deep.output_tokens, 120);
        assert_eq!(deep.total_tokens, 520);
    }

    #[test]
    fn recognizes_oauth_token_gateway_and_api_key_source_auth_modes() {
        let oauth_token = AuthStatus {
            logged_in: Some(true),
            auth_method: Some("oauth_token".into()),
            api_provider: Some("firstParty".into()),
            ..Default::default()
        };
        assert!(is_api_key_auth(&oauth_token));
        assert_eq!(format_plan_label(&oauth_token).as_deref(), Some("API Key"));

        let gateway = AuthStatus {
            logged_in: Some(true),
            auth_method: Some("claude.ai".into()),
            api_provider: Some("gateway".into()),
            ..Default::default()
        };
        assert!(is_api_key_auth(&gateway));
        assert_eq!(format_plan_label(&gateway).as_deref(), Some("Gateway"));

        let from_source = AuthStatus {
            logged_in: Some(true),
            auth_method: Some("none".into()),
            api_key_source: Some("ANTHROPIC_API_KEY".into()),
            ..Default::default()
        };
        assert!(is_api_key_auth(&from_source));
        assert_eq!(format_plan_label(&from_source).as_deref(), Some("API Key"));

        let source_none = AuthStatus {
            logged_in: Some(true),
            auth_method: Some("claude.ai".into()),
            api_key_source: Some("none".into()),
            subscription_type: Some("pro".into()),
            ..Default::default()
        };
        assert!(!is_api_key_auth(&source_none));
        assert_eq!(
            format_plan_label(&source_none).as_deref(),
            Some("Claude Pro")
        );
    }

    #[test]
    fn rejects_invalid_api_key_and_handles_transient_subscription_usage_error() {
        let now = fixed_local_now(2026, 12, 1, 8, 0);

        // "Invalid API key" must NOT be misclassified as a healthy API Key snapshot!
        assert!(!is_api_key_usage_message("Invalid API key · Please run /login"));
        assert!(!is_api_key_usage_message("Error 401 Unauthorized: API key expired"));
        assert!(is_api_key_usage_message("Estimated cost: $1.24\nSpend (UTC): $3.50"));
        assert!(is_api_key_usage_message("Spend limit: $100.00"));
        assert!(is_api_key_usage_message("API billing is managed in Console."));

        let invalid_key_json = serde_json::json!({
            "is_error": true,
            "result": "Invalid API key"
        })
        .to_string();
        let err1 = assemble_quota_snapshot_from_outputs(QuotaAssemblyInput {
            claude_display: "/usr/local/bin/claude",
            cli_version: None,
            auth: None,
            usage_raw_stdout: &invalid_key_json,
            usage_stderr: "",
            usage_success: false,
            now_local: now,
            local_iana_tz: None,
        })
        .expect_err("Invalid API key must return Err");
        assert!(err1.contains("Invalid API key"), "got: {err1}");

        // Subscription header without quota windows => transient network/rate-limit API error.
        let sub_no_windows = serde_json::json!({
            "is_error": false,
            "local_command": "usage",
            "result": "You are currently using your subscription to power your Claude Code usage\n"
        })
        .to_string();
        let err2 = assemble_quota_snapshot_from_outputs(QuotaAssemblyInput {
            claude_display: "/usr/local/bin/claude",
            cli_version: None,
            auth: None,
            usage_raw_stdout: &sub_no_windows,
            usage_stderr: "",
            usage_success: true,
            now_local: now,
            local_iana_tz: None,
        })
        .expect_err("subscription without quota windows must return transient fetch error");
        assert!(
            err2.contains("could not fetch live subscription usage"),
            "got: {err2}"
        );
    }

    #[test]
    fn deduplicates_cross_midnight_message_id_and_collapses_claude_session_key() {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!(
            "agy-usage-claude-midnight-test-{}-{}",
            std::process::id(),
            seq
        ));
        fs::create_dir_all(&root).unwrap();

        // Build two timestamps guaranteed to land on two different local calendar dates (24h apart).
        let day1 = resolve_local_datetime(
            NaiveDate::from_ymd_opt(2026, 12, 1)
                .unwrap()
                .and_hms_opt(23, 59, 58)
                .unwrap(),
        )
        .unwrap()
        .to_rfc3339();
        let day2 = resolve_local_datetime(
            NaiveDate::from_ymd_opt(2026, 12, 2)
                .unwrap()
                .and_hms_opt(0, 0, 2)
                .unwrap(),
        )
        .unwrap()
        .to_rfc3339();

        let file_path = root.join("sess-midnight.jsonl");
        let content = format!(
            concat!(
                "{{\"type\":\"assistant\",\"timestamp\":\"{d1}\",\"message\":{{\"id\":\"msg_xmid\",\"model\":\"claude-sonnet-4-5\",\"usage\":{{\"input_tokens\":100,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":20}}}}}}\n",
                "{{\"type\":\"assistant\",\"timestamp\":\"{d2}\",\"message\":{{\"id\":\"msg_xmid\",\"model\":\"claude-sonnet-4-5\",\"usage\":{{\"input_tokens\":100,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":90}}}}}}\n"
            ),
            d1 = day1,
            d2 = day2
        );
        fs::write(&file_path, content).unwrap();

        let parsed = parse_claude_jsonl_file(
            &file_path,
            NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
        );
        let _ = fs::remove_dir_all(&root);

        assert_eq!(parsed.len(), 1, "cross-midnight message.id must produce 1 record");
        assert_eq!(parsed[0].1.output_tokens, 90);
        assert_eq!(parsed[0].1.total_tokens, 190);

        // Verify claude_session_key collapses subagents and nested workflow subagents to parent session.
        let main_path = Path::new("/tmp/proj/sess-abc.jsonl");
        let sub_path = Path::new("/tmp/proj/sess-abc/subagents/agent-1.jsonl");
        let wf_path = Path::new("/tmp/proj/sess-abc/subagents/workflows/wf-1/agent-2.jsonl");
        assert_eq!(claude_session_key(main_path), PathBuf::from("/tmp/proj/sess-abc"));
        assert_eq!(claude_session_key(sub_path), PathBuf::from("/tmp/proj/sess-abc"));
        assert_eq!(claude_session_key(wf_path), PathBuf::from("/tmp/proj/sess-abc"));
    }

    #[test]
    #[ignore = "runs against real local `claude` CLI and `~/.claude/projects`"]
    fn live_smoke_claude_cli_and_local_scan() {
        let bin = find_claude_binary(None).expect("local claude binary should be found");
        println!("Found claude binary: {}", bin.display());

        let snap = fetch_live_quota(None, Duration::from_secs(20))
            .expect("live fetch_live_quota should succeed");
        println!(
            "Live snapshot: provider={}, source={}, version={:?}, plan={:?}, groups={}",
            snap.provider,
            snap.source,
            snap.cli_version,
            snap.plan,
            snap.groups.len()
        );
        for g in &snap.groups {
            println!("  group={} 5h={:?} weekly={:?}", g.name, g.five_hour, g.weekly);
        }
        assert_eq!(snap.provider, "claude");
        assert_eq!(snap.source, "official-claude-cli");
        assert!(snap.cli_version.is_some());

        let started = Instant::now();
        let cutoff_date = Local::now().date_naive() - chrono::Duration::days(29);
        let cutoff_mtime = SystemTime::now()
            .checked_sub(Duration::from_secs(30 * 86_400))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let (sessions, records) = scan_local_usage(cutoff_date, cutoff_mtime);
        let total_tokens: u64 = records.iter().map(|r| r.total_tokens).sum();
        println!(
            "Local scan: {} sessions, {} deduped records, {} total tokens in {}ms",
            sessions,
            records.len(),
            total_tokens,
            started.elapsed().as_millis()
        );
    }
}
