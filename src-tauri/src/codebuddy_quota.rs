//! Official Tencent CodeBuddy CLI (`codebuddy` / `cbc`) detector & offline local JSONL token scanner.
//!
//! Zero-OAuth / zero-HTTP design:
//! - CLI status & version are verified strictly by invoking the user's unmodified local `codebuddy`
//!   binary (`codebuddy --version`), never reading auth tokens or calling provider APIs.
//! - Token analytics is scanned purely offline from `~/.codebuddy/projects/` (or
//!   `$CODEBUDDY_CONFIG_DIR/projects/`), covering both `<projectKey>/<sessionId>.jsonl` and
//!   `<projectKey>/<sessionId>/subagents/<agentId>.jsonl`, aligned with CodeBuddy's `/cost`
//!   and `UsageUtils` accounting semantics.

use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::pty_quota::QuotaSnapshot;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_JSONL_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_PROBE_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const PIPE_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_SANITY_TOKENS: u64 = 1_000_000_000;
const MAX_SCAN_DEPTH: usize = 6;

pub const CODEBUDDY_LOCAL_SOURCE: &str = "official_codebuddy_cli_local";

#[derive(Debug, Clone)]
pub struct CodebuddyUsageRecord {
    pub local_date: NaiveDate,
    pub model: String,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub turns: u64,
}

pub(crate) fn expand_tilde(raw: &str) -> PathBuf {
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

pub(crate) fn is_executable_file(path: &Path) -> bool {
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

pub(crate) fn find_in_path(binary_name: &str) -> Option<PathBuf> {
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

pub(crate) fn candidate_install_dirs() -> Vec<PathBuf> {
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
        dirs_out.push(home.join(".pnpm-global").join("bin"));
        #[cfg(target_os = "macos")]
        dirs_out.push(home.join("Library").join("pnpm"));
        #[cfg(windows)]
        {
            if let Some(local_appdata) = env::var_os("LOCALAPPDATA") {
                dirs_out.push(PathBuf::from(local_appdata).join("codebuddy").join("bin"));
            }
            if let Some(appdata) = env::var_os("APPDATA") {
                let appdata = PathBuf::from(appdata);
                dirs_out.push(appdata.join("npm"));
                dirs_out.extend(sorted_version_bin_dirs(
                    &appdata.join("fnm").join("node-versions"),
                    &["installation"],
                ));
                dirs_out.extend(sorted_version_bin_dirs(&appdata.join("nvm"), &[]));
            }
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

/// Locate the user's official `codebuddy` (or `cbc` alias) CLI binary.
pub fn find_codebuddy_binary(custom_path: Option<&str>) -> Result<PathBuf, String> {
    if let Some(raw) = custom_path.map(str::trim).filter(|s| !s.is_empty()) {
        let p = expand_tilde(raw);
        if is_executable_file(&p) {
            return Ok(p);
        }
        return Err(format!(
            "Custom codebuddy path does not exist or is not executable: {}",
            p.display()
        ));
    }

    for name in ["codebuddy", "cbc"] {
        if let Some(found) = find_in_path(name) {
            return Ok(found);
        }
    }

    for dir in candidate_install_dirs() {
        for name in ["codebuddy", "cbc"] {
            #[cfg(windows)]
            {
                for ext in ["exe", "cmd", "bat"] {
                    let p = dir.join(format!("{name}.{ext}"));
                    if is_executable_file(&p) {
                        return Ok(p);
                    }
                }
            }
            let p = dir.join(name);
            if is_executable_file(&p) {
                return Ok(p);
            }
        }
    }

    Err(
        "Official CodeBuddy CLI (`codebuddy`) not found. Install via `npm install -g @tencent-ai/codebuddy-code` or set its path in Settings."
            .to_string(),
    )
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
    for dir in candidate_install_dirs() {
        push_unique(dir);
    }
    env::join_paths(paths).unwrap_or_else(|_| env::var_os("PATH").unwrap_or_default())
}

fn force_kill_probe_child(child: &mut std::process::Child) {
    let pid = child.id();
    #[cfg(windows)]
    if pid > 0 {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    let _ = child.kill();
    #[cfg(unix)]
    if pid > 1 {
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    let _ = child.wait();
}

pub(crate) fn probe_cli_raw_version_output_with_env(
    binary: &Path,
    timeout: Duration,
    extra_envs: &[(&str, &str)],
) -> Option<String> {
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
                &["--version"],
            );
            inner.args(["/D", "/S", "/C"]).raw_arg(raw_cmd);
            inner
        } else {
            let mut inner = Command::new(binary);
            inner.arg("--version");
            inner
        };
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };

    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new(binary);
        c.arg("--version");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }
        c
    };

    cmd.env("PATH", augmented_path_for(binary))
        .env("NO_COLOR", "1")
        .env("DISABLE_AUTOUPDATER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (k, v) in extra_envs {
        cmd.env(k, v);
    }
    #[cfg(target_os = "linux")]
    crate::linux_env::prepare_command(&mut cmd);

    let mut child = cmd.spawn().ok()?;
    let stdout_pipe = child.stdout.take();
    let buf = Arc::new(Mutex::new(Vec::new()));
    let buf_clone = Arc::clone(&buf);
    let (eof_tx, eof_rx) = mpsc::channel::<()>();
    if let Some(mut pipe) = stdout_pipe {
        thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(mut guard) = buf_clone.lock() {
                            if guard.len() < MAX_PROBE_OUTPUT_BYTES {
                                let take = n.min(MAX_PROBE_OUTPUT_BYTES - guard.len());
                                guard.extend_from_slice(&chunk[..take]);
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = eof_tx.send(());
        });
    } else {
        let _ = eof_tx.send(());
    }

    let deadline = Instant::now() + timeout.min(Duration::from_secs(6));
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                let eof_reached = eof_rx.recv_timeout(PIPE_JOIN_TIMEOUT).is_ok();
                if !eof_reached {
                    force_kill_probe_child(&mut child);
                }
                if !st.success() {
                    return None;
                }
                return Some(
                    buf.lock()
                        .map(|g| String::from_utf8_lossy(&g).into_owned())
                        .unwrap_or_default(),
                );
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    force_kill_probe_child(&mut child);
                    // Detach reader thread rather than blocking indefinitely if a grandchild kept stdout open.
                    drop(eof_rx);
                    return None;
                }
                thread::sleep(Duration::from_millis(30));
            }
            Err(_) => {
                force_kill_probe_child(&mut child);
                drop(eof_rx);
                return None;
            }
        }
    }
}

pub(crate) fn probe_cli_version_with_env(
    binary: &Path,
    timeout: Duration,
    extra_envs: &[(&str, &str)],
) -> Option<String> {
    probe_cli_raw_version_output_with_env(binary, timeout, extra_envs)
        .and_then(|raw| parse_codebuddy_version(&raw))
}

fn probe_codebuddy_version(binary: &Path, timeout: Duration) -> Option<String> {
    probe_cli_version_with_env(binary, timeout, &[])
}

pub fn parse_codebuddy_version(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        for tok in trimmed.split_whitespace() {
            let clean = tok.trim_start_matches('v').trim_matches(|c: char| {
                !c.is_ascii_alphanumeric() && c != '.' && c != '-'
            });
            let mut parts = clean.split('.');
            let major_ok = parts
                .next()
                .map(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
                .unwrap_or(false);
            let minor_ok = parts
                .next()
                .map(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
                .unwrap_or(false);
            if major_ok && minor_ok {
                return Some(clean.to_string());
            }
        }
    }
    None
}

/// Probe the official `codebuddy` binary locally (zero network, zero OAuth) and return a
/// Local Token Mode snapshot. CodeBuddy CLI tracks session token consumption locally in
/// `~/.codebuddy/projects/` (aligned with `/cost`) rather than exposing a personal quota pool.
pub fn fetch_codebuddy_quota(
    custom_path: Option<&str>,
    timeout: Duration,
) -> Result<QuotaSnapshot, String> {
    let binary = find_codebuddy_binary(custom_path)?;
    let binary_display = binary.to_string_lossy().into_owned();
    let Some(cli_version) = probe_codebuddy_version(&binary, timeout) else {
        return Err(
            "CodeBuddy CLI failed to execute (`codebuddy --version`). Check your Node.js version or installation."
                .to_string(),
        );
    };

    Ok(QuotaSnapshot {
        provider: "codebuddy".to_string(),
        source: CODEBUDDY_LOCAL_SOURCE.to_string(),
        agy_binary: binary_display,
        cli_version: Some(cli_version),
        account: None,
        plan: Some("Local Tokens".to_string()),
        fetched_at: Utc::now().to_rfc3339(),
        cached: false,
        groups: Vec::new(),
    })
}

/// Return all local CodeBuddy project session directories to scan (`$CODEBUDDY_CONFIG_DIR/projects`
/// if configured, plus `~/.codebuddy/projects`), deduplicated by canonical path.
pub(crate) fn default_codebuddy_projects_dirs() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();

    let mut push_root = |base: PathBuf| {
        let projects = base.join("projects");
        let key = fs::canonicalize(&projects).unwrap_or_else(|_| projects.clone());
        if seen.insert(key) {
            roots.push(projects);
        }
    };

    if let Ok(custom_dir) = env::var("CODEBUDDY_CONFIG_DIR") {
        let trimmed = custom_dir.trim();
        if !trimmed.is_empty() {
            push_root(expand_tilde(trimmed));
        }
    }

    if let Some(home) = dirs::home_dir() {
        push_root(home.join(".codebuddy"));
    }

    roots
}

fn collect_jsonl_in_dir(
    dir: &Path,
    depth: usize,
    cutoff_mtime: SystemTime,
    out: &mut Vec<PathBuf>,
) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            let name = entry.file_name();
            let name_lossy = name.to_string_lossy();
            if matches!(
                name_lossy.as_ref(),
                "tool-results" | "blobs" | "logs" | "node_modules" | ".git" | "tmp"
            ) {
                continue;
            }
            collect_jsonl_in_dir(&path, depth + 1, cutoff_mtime, out);
        } else if ft.is_file() {
            let is_jsonl = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("jsonl"))
                .unwrap_or(false);
            if !is_jsonl {
                continue;
            }
            let modified_ok = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .map(|m| m >= cutoff_mtime)
                .unwrap_or(true);
            if modified_ok {
                out.push(path);
            }
        }
    }
}

pub(crate) fn collect_codebuddy_jsonl_candidates(
    roots: &[PathBuf],
    cutoff_mtime: SystemTime,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        let mut part = Vec::new();
        collect_jsonl_in_dir(root, 0, cutoff_mtime, &mut part);
        for path in part {
            let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if seen.insert(key) {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn sane_tok(v: Option<u64>) -> u64 {
    v.filter(|&n| n <= MAX_SANITY_TOKENS).unwrap_or(0)
}

fn value_as_u64(v: &Value) -> Option<u64> {
    if let Some(u) = v.as_u64() {
        return Some(u);
    }
    if let Some(i) = v.as_i64() {
        return (i >= 0).then_some(i as u64);
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f >= 0.0 && f <= (MAX_SANITY_TOKENS as f64) {
            return Some(f.round() as u64);
        }
    }
    None
}

pub(crate) fn parse_timestamp_ms(v: &Value) -> Option<i64> {
    if let Some(ms) = v.as_i64() {
        return if ms > 10_000_000_000 {
            Some(ms)
        } else if ms > 1_000_000_000 {
            Some(ms.saturating_mul(1000))
        } else {
            None
        };
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f > 1_000_000_000.0 {
            let ms = if f > 10_000_000_000.0 {
                f.round() as i64
            } else {
                (f * 1000.0).round() as i64
            };
            return Some(ms);
        }
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
            return Some(dt.timestamp_millis());
        }
        if let Ok(n) = trimmed.parse::<i64>() {
            return parse_timestamp_ms(&Value::from(n));
        }
    }
    None
}

fn extract_input_details_cached(obj: &serde_json::Map<String, Value>) -> u64 {
    let extract_val = |val: Option<&Value>| match val {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_object())
            .map(|m| {
                sane_tok(
                    m.get("cached_tokens")
                        .or_else(|| m.get("cachedTokens"))
                        .and_then(value_as_u64),
                )
            })
            .fold(0u64, u64::saturating_add),
        Some(Value::Object(m)) => sane_tok(
            m.get("cached_tokens")
                .or_else(|| m.get("cachedTokens"))
                .and_then(value_as_u64),
        ),
        _ => 0,
    };
    let a = extract_val(obj.get("inputTokensDetails"));
    if a > 0 {
        a
    } else {
        extract_val(obj.get("input_tokens_details"))
    }
}

fn has_non_empty_input_details(obj: &serde_json::Map<String, Value>) -> bool {
    let is_non_empty = |val: Option<&Value>| match val {
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_object)
            .any(|m| !m.is_empty()),
        _ => false,
    };
    is_non_empty(obj.get("inputTokensDetails")) || is_non_empty(obj.get("input_tokens_details"))
}

/// Mirrors CodeBuddy's `UsageUtils.getCacheReadTokens(u)` precedence.
fn extract_cache_read_tokens(obj: &serde_json::Map<String, Value>) -> u64 {
    let candidates = [
        sane_tok(obj.get("cache_read_input_tokens").and_then(value_as_u64)),
        sane_tok(obj.get("cacheReadInputTokens").and_then(value_as_u64)),
        extract_input_details_cached(obj),
        sane_tok(
            obj.get("prompt_tokens_details")
                .and_then(Value::as_object)
                .and_then(|d| d.get("cached_tokens"))
                .and_then(value_as_u64),
        ),
        sane_tok(obj.get("prompt_cache_hit_tokens").and_then(value_as_u64)),
    ];
    candidates.into_iter().find(|&n| n > 0).unwrap_or(0)
}

/// Mirrors CodeBuddy's `UsageUtils.getCacheCreationTokens(u)` precedence.
fn extract_cache_creation_tokens(obj: &serde_json::Map<String, Value>) -> u64 {
    let candidates = [
        sane_tok(obj.get("cache_creation_input_tokens").and_then(value_as_u64)),
        sane_tok(obj.get("cacheCreationInputTokens").and_then(value_as_u64)),
        sane_tok(obj.get("prompt_cache_write_tokens").and_then(value_as_u64)),
    ];
    candidates.into_iter().find(|&n| n > 0).unwrap_or(0)
}

fn extract_reasoning_tokens(obj: &serde_json::Map<String, Value>) -> u64 {
    let from_details = |val: Option<&Value>| -> u64 {
        let extract_one = |m: &serde_json::Map<String, Value>| -> u64 {
            for k in [
                "reasoning_tokens",
                "reasoningTokens",
                "thought_tokens",
                "thoughtTokens",
                "thinking_tokens",
                "thinkingTokens",
            ] {
                let n = sane_tok(m.get(k).and_then(value_as_u64));
                if n > 0 {
                    return n;
                }
            }
            0
        };
        match val {
            Some(Value::Object(m)) => extract_one(m),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(Value::as_object)
                .map(extract_one)
                .fold(0u64, u64::saturating_add),
            _ => 0,
        }
    };

    let candidates = [
        from_details(obj.get("output_tokens_details")),
        from_details(obj.get("completion_tokens_details")),
        from_details(obj.get("outputTokensDetails")),
        sane_tok(obj.get("reasoning_tokens").and_then(value_as_u64)),
        sane_tok(obj.get("reasoningTokens").and_then(value_as_u64)),
        sane_tok(obj.get("completion_thinking_tokens").and_then(value_as_u64)),
        sane_tok(obj.get("completionThinkingTokens").and_then(value_as_u64)),
        sane_tok(obj.get("thought_tokens").and_then(value_as_u64)),
        sane_tok(obj.get("thoughtTokens").and_then(value_as_u64)),
        sane_tok(obj.get("thinking_tokens").and_then(value_as_u64)),
        sane_tok(obj.get("thinkingTokens").and_then(value_as_u64)),
    ];
    candidates.into_iter().find(|&n| n > 0).unwrap_or(0)
}

fn extract_raw_input(obj: &serde_json::Map<String, Value>) -> u64 {
    for k in ["prompt_tokens", "input_tokens", "inputTokens"] {
        if let Some(v) = obj.get(k) {
            if let Some(n) = value_as_u64(v) {
                return sane_tok(Some(n));
            }
        }
    }
    0
}

fn extract_raw_output(obj: &serde_json::Map<String, Value>) -> u64 {
    for k in ["completion_tokens", "output_tokens", "outputTokens"] {
        if let Some(v) = obj.get(k) {
            if let Some(n) = value_as_u64(v) {
                return sane_tok(Some(n));
            }
        }
    }
    0
}

/// Mirrors CodeBuddy's `getCurrentContextUsage`: only treat input tokens as cache-inclusive
/// when OpenAI/DeepSeek-style inclusive schema markers are present. Anthropic normalized
/// `providerData.usage` carries net uncached `inputTokens` with an empty `inputTokensDetails: []`
/// and MUST NOT have cache tokens subtracted a second time.
fn is_inclusive_input_schema(obj: &serde_json::Map<String, Value>) -> bool {
    obj.contains_key("prompt_tokens")
        || obj.contains_key("prompt_tokens_details")
        || obj.contains_key("prompt_cache_hit_tokens")
        || obj.contains_key("prompt_cache_miss_tokens")
        || has_non_empty_input_details(obj)
}

fn normalize_codebuddy_model(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("unknown") {
        return String::new();
    }
    trimmed.to_string()
}

pub(crate) fn codebuddy_record_wins(
    candidate: &CodebuddyUsageRecord,
    existing: &CodebuddyUsageRecord,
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

fn parse_codebuddy_line_core(
    line: &str,
) -> Option<(Option<String>, i64, CodebuddyUsageRecord)> {
    if line.len() > MAX_JSONL_LINE_BYTES {
        return None;
    }
    if !line.contains("\"usage\"") && !line.contains("\"rawUsage\"") {
        return None;
    }

    let v: Value = serde_json::from_str(line).ok()?;
    let obj = v.as_object()?;

    if let Some(rec_type) = obj.get("type").and_then(Value::as_str) {
        // Align with CodeBuddy's `StatsServiceImpl::isValidMessage` ignored non-conversation types
        // (including `model-usage` late-billing / stream-finalizer audit records that duplicate
        // usage already attached to `message` / `function_call` items).
        if matches!(
            rec_type,
            "session-meta"
                | "custom-title"
                | "ai-title"
                | "file-history-snapshot"
                | "summary"
                | "topic"
                | "goal-result"
                | "goal-progress"
                | "goal-state"
                | "turn-metrics"
                | "resend-fork-notice"
                | "acp-terminal-state"
                | "request-recovery"
                | "model-usage"
                | "credit-usage"
                | "context-usage"
                | "checkpoint-restore"
                | "turn-stats"
        ) {
            return None;
        }
    }

    let provider_data = obj.get("providerData").and_then(Value::as_object);
    let message = obj.get("message").and_then(Value::as_object);

    // Resolve timestamp (epoch ms or RFC3339 string).
    let ts_val = obj
        .get("timestamp")
        .or_else(|| obj.get("createdAt"))
        .or_else(|| provider_data.and_then(|pd| pd.get("timestamp")))?;
    let ts_ms = parse_timestamp_ms(ts_val)?;
    let local_date = Utc.timestamp_millis_opt(ts_ms).single()?.with_timezone(&Local).date_naive();

    // Resolve usage objects: prefer `providerData.rawUsage`, fall back to `providerData.usage`,
    // then `message.usage` (Claude/stream-json compatibility).
    let raw_usage_obj = provider_data
        .and_then(|pd| pd.get("rawUsage"))
        .and_then(Value::as_object);
    let norm_usage_obj = provider_data
        .and_then(|pd| pd.get("usage"))
        .and_then(Value::as_object);
    let msg_usage_obj = message
        .and_then(|m| m.get("usage"))
        .and_then(Value::as_object);

    let (primary_usage, fallback_usage) = match (raw_usage_obj, norm_usage_obj) {
        (Some(raw), norm) => (raw, norm),
        (None, Some(norm)) => (norm, None),
        (None, None) => (msg_usage_obj?, None),
    };

    // Resolve executed model ID (matches `StatsServiceImpl` & `UsageUtils.readExecutedModelId`).
    let model = provider_data
        .and_then(|pd| {
            pd.get("requestModelId")
                .or_else(|| pd.get("model"))
                .and_then(Value::as_str)
        })
        .or_else(|| message.and_then(|m| m.get("model")).and_then(Value::as_str))
        .or_else(|| obj.get("model").and_then(Value::as_str))
        .map(normalize_codebuddy_model)
        .filter(|s| !s.is_empty())?;

    let cache_read = {
        let a = extract_cache_read_tokens(primary_usage);
        if a > 0 {
            a
        } else {
            fallback_usage.map(extract_cache_read_tokens).unwrap_or(0)
        }
    };
    let cache_create = {
        let a = extract_cache_creation_tokens(primary_usage);
        if a > 0 {
            a
        } else {
            fallback_usage
                .map(extract_cache_creation_tokens)
                .unwrap_or(0)
        }
    };

    let (raw_input, raw_input_source) = {
        let a = extract_raw_input(primary_usage);
        if a > 0 {
            (a, primary_usage)
        } else if let Some(fb) = fallback_usage {
            let b = extract_raw_input(fb);
            if b > 0 {
                (b, fb)
            } else {
                (0, primary_usage)
            }
        } else {
            (0, primary_usage)
        }
    };
    let raw_output = {
        let a = extract_raw_output(primary_usage);
        if a > 0 {
            a
        } else {
            fallback_usage.map(extract_raw_output).unwrap_or(0)
        }
    };
    let raw_reasoning = {
        let a = extract_reasoning_tokens(primary_usage);
        if a > 0 {
            a
        } else {
            fallback_usage.map(extract_reasoning_tokens).unwrap_or(0)
        }
    };

    // Align with CodeBuddy `/cost` & VibeBar invariant:
    // `input_tokens + cached_input_tokens + output_tokens + reasoning_tokens == total_tokens`
    // where `input_tokens = net_uncached_input + cache_creation` and `cached_input_tokens = cache_read`.
    // Only test inclusivity on the specific usage object `raw_input` was read from so an Anthropic
    // net `rawUsage` paired with an inclusive normalized `usage` never double-subtracts cache tokens.
    let inclusive = is_inclusive_input_schema(raw_input_source);
    let net_input = if inclusive {
        raw_input.saturating_sub(cache_read.saturating_add(cache_create))
    } else {
        raw_input
    };
    let input_tokens = net_input.saturating_add(cache_create);
    let cached_input_tokens = cache_read;
    let reasoning_tokens = raw_reasoning.min(raw_output);
    let output_tokens = raw_output.saturating_sub(reasoning_tokens);
    let total_tokens = input_tokens
        .saturating_add(cached_input_tokens)
        .saturating_add(output_tokens)
        .saturating_add(reasoning_tokens);
    if total_tokens == 0 {
        return None;
    }

    // Deduplication key: prefer non-empty `providerData.messageId` (shared across multi-block
    // items from one API response), then `message.id`, then the top-level JSONL item `id`.
    fn non_empty_str(val: Option<&Value>) -> Option<&str> {
        val.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
    let msg_id = non_empty_str(provider_data.and_then(|pd| pd.get("messageId")))
        .or_else(|| non_empty_str(message.and_then(|m| m.get("id"))))
        .or_else(|| non_empty_str(obj.get("id")))
        .map(str::to_string);

    Some((
        msg_id,
        ts_ms,
        CodebuddyUsageRecord {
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

fn parse_codebuddy_line(
    line: &str,
    cutoff_date: NaiveDate,
) -> Option<(Option<String>, CodebuddyUsageRecord)> {
    let (msg_id, _ts_ms, rec) = parse_codebuddy_line_core(line)?;
    if rec.local_date < cutoff_date {
        return None;
    }
    Some((msg_id, rec))
}

pub(crate) fn parse_codebuddy_line_with_ts(
    line: &str,
    cutoff_ms: i64,
) -> Option<(Option<String>, i64, CodebuddyUsageRecord)> {
    let (msg_id, ts_ms, rec) = parse_codebuddy_line_core(line)?;
    if ts_ms < cutoff_ms {
        return None;
    }
    Some((msg_id, ts_ms, rec))
}

/// Parse a single CodeBuddy JSONL file into compact per-file records for incremental indexing.
/// Deduplicates multi-item updates of the same `messageId` within the file (even across local
/// midnight) using `codebuddy_record_wins` and aggregates unkeyed (`None`) records by
/// `(local_date, model)`.
pub(crate) fn parse_codebuddy_jsonl_file(
    path: &Path,
    cutoff_date: NaiveDate,
) -> Vec<(Option<String>, CodebuddyUsageRecord)> {
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut raw_line = Vec::new();
    let mut out: Vec<(Option<String>, CodebuddyUsageRecord)> = Vec::new();
    let mut keyed_idx: HashMap<String, usize> = HashMap::new();
    let mut unkeyed_idx: HashMap<(NaiveDate, String), usize> = HashMap::new();

    loop {
        raw_line.clear();
        let Ok(n) = (&mut reader)
            .take((MAX_JSONL_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut raw_line)
        else {
            break;
        };
        if n == 0 {
            break;
        }
        if raw_line.len() > MAX_JSONL_LINE_BYTES {
            while !raw_line.ends_with(b"\n") {
                raw_line.clear();
                match (&mut reader).take(64 * 1024).read_until(b'\n', &mut raw_line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            continue;
        }
        let Ok(line) = std::str::from_utf8(&raw_line) else {
            continue;
        };
        let Some((msg_id, record)) = parse_codebuddy_line(line, cutoff_date) else {
            continue;
        };

        if let Some(id) = msg_id {
            if let Some(&idx) = keyed_idx.get(&id) {
                if codebuddy_record_wins(&record, &out[idx].1) {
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

/// Resolve the canonical parent session key for a CodeBuddy JSONL transcript so that
/// `<project>/<sessionId>.jsonl` and `<project>/<sessionId>/subagents/<agentId>.jsonl`
/// collapse to the same logical session (matching CodeBuddy's `StatsServiceImpl` which
/// excludes subagent files from separate `sessionCount` while still aggregating their tokens).
pub(crate) fn codebuddy_session_key(path: &Path) -> PathBuf {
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

pub fn scan_local_usage_in_dirs(
    roots: &[PathBuf],
    cutoff_date: NaiveDate,
    cutoff_mtime: SystemTime,
) -> (u64, Vec<CodebuddyUsageRecord>) {
    let files = collect_codebuddy_jsonl_candidates(roots, cutoff_mtime);
    if files.is_empty() {
        return (0, Vec::new());
    }

    let mut seen_sessions: HashSet<PathBuf> = HashSet::new();
    let mut records: Vec<CodebuddyUsageRecord> = Vec::new();
    let mut id_to_idx: HashMap<String, usize> = HashMap::new();

    for path in files {
        let parsed = parse_codebuddy_jsonl_file(&path, cutoff_date);
        let mut file_has_usage = false;
        for (msg_id, record) in parsed {
            if let Some(id) = msg_id {
                if let Some(&idx) = id_to_idx.get(&id) {
                    if codebuddy_record_wins(&record, &records[idx]) {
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
            seen_sessions.insert(codebuddy_session_key(&path));
        }
    }

    (seen_sessions.len() as u64, records)
}

pub fn scan_local_usage(
    cutoff_date: NaiveDate,
    cutoff_mtime: SystemTime,
) -> (u64, Vec<CodebuddyUsageRecord>) {
    let roots = default_codebuddy_projects_dirs();
    scan_local_usage_in_dirs(&roots, cutoff_date, cutoff_mtime)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "vibebar-codebuddy-test-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_version_output_variants() {
        assert_eq!(parse_codebuddy_version("2.188.1\n"), Some("2.188.1".into()));
        assert_eq!(
            parse_codebuddy_version("codebuddy v2.188.1-beta.1\n"),
            Some("2.188.1-beta.1".into())
        );
        assert_eq!(parse_codebuddy_version(""), None);
    }

    #[test]
    fn parses_openai_style_and_anthropic_style_and_deduplicates_message_id() {
        let dir = temp_test_dir("jsonl");
        let proj = dir.join("Users-demo-repo");
        fs::create_dir_all(&proj).unwrap();
        let session = proj.join("sess-001.jsonl");
        let sub_dir = proj.join("sess-001").join("subagents");
        fs::create_dir_all(&sub_dir).unwrap();
        let sub_session = sub_dir.join("agent-a.jsonl");

        let today_ms = Utc::now().timestamp_millis();

        // Line 1: session-meta (must be skipped)
        // Line 2: OpenAI-style rawUsage (prompt_tokens=10000 includes cached_tokens=7000; completion=1200 includes reasoning=300)
        // Line 3: Duplicate messageId with smaller output (must lose to line 2)
        // Line 4: Anthropic-style rawUsage (input_tokens=500 excludes cache_read=2000 & cache_creation=300; output=400)
        // Line 5: OpenAI Responses normalized usage (`inputTokens=4000` with non-empty `inputTokensDetails` cached=1500)
        // Line 6: Unknown model (must be skipped)
        let main_lines = format!(
            concat!(
                "{{\"type\":\"session-meta\",\"timestamp\":{ts},\"meta\":{{\"cwd\":\"/tmp\"}}}}\n",
                "{{\"id\":\"item-1\",\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"msg-1\",\"requestModelId\":\"glm-5.3\",\"rawUsage\":{{\"prompt_tokens\":10000,\"completion_tokens\":1200,\"prompt_tokens_details\":{{\"cached_tokens\":7000}},\"completion_tokens_details\":{{\"reasoning_tokens\":300}}}}}}}}\n",
                "{{\"id\":\"item-2\",\"type\":\"function_call\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"msg-1\",\"requestModelId\":\"glm-5.3\",\"rawUsage\":{{\"prompt_tokens\":10000,\"completion_tokens\":400,\"prompt_tokens_details\":{{\"cached_tokens\":7000}}}}}}}}\n",
                "{{\"id\":\"item-3\",\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"msg-2\",\"model\":\"claude-sonnet-4\",\"rawUsage\":{{\"input_tokens\":500,\"output_tokens\":400,\"cache_read_input_tokens\":2000,\"cache_creation_input_tokens\":300}}}}}}\n",
                "{{\"id\":\"item-4\",\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"msg-3\",\"requestModelId\":\"deepseek-v4.1-flash\",\"usage\":{{\"inputTokens\":4000,\"outputTokens\":600,\"inputTokensDetails\":[{{\"cached_tokens\":1500}}],\"cacheCreationInputTokens\":500}}}}}}\n",
                "{{\"id\":\"item-5\",\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"msg-4\",\"model\":\"unknown\",\"rawUsage\":{{\"input_tokens\":100,\"output_tokens\":50}}}}}}\n"
            ),
            ts = today_ms
        );
        fs::write(&session, main_lines).unwrap();

        // Subagent session file under `sess-001/subagents/` collapses into parent session count
        // while its tokens are still aggregated.
        let sub_lines = format!(
            "{{\"id\":\"sub-1\",\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"msg-sub-1\",\"requestModelId\":\"kimi-k3\",\"rawUsage\":{{\"prompt_tokens\":2000,\"completion_tokens\":300,\"prompt_cache_hit_tokens\":800,\"prompt_cache_write_tokens\":200}}}}}}\n",
            ts = today_ms
        );
        fs::write(&sub_session, sub_lines).unwrap();

        let cutoff = Local::now().date_naive() - chrono::Duration::days(7);
        let (sessions, recs) =
            scan_local_usage_in_dirs(std::slice::from_ref(&dir), cutoff, SystemTime::UNIX_EPOCH);
        assert_eq!(sessions, 1);
        assert_eq!(recs.len(), 4);

        let by_model: HashMap<&str, &CodebuddyUsageRecord> =
            recs.iter().map(|r| (r.model.as_str(), r)).collect();

        // OpenAI-style: net_input=3000, cached=7000, output=900, reasoning=300, total=11200
        let glm = by_model["glm-5.3"];
        assert_eq!(glm.input_tokens, 3000);
        assert_eq!(glm.cached_input_tokens, 7000);
        assert_eq!(glm.output_tokens, 900);
        assert_eq!(glm.reasoning_tokens, 300);
        assert_eq!(glm.total_tokens, 11_200);
        assert_eq!(glm.turns, 1);

        // Anthropic-style: input = 500 + 300(cache_create) = 800, cached=2000, output=400, total=3200
        let claude = by_model["claude-sonnet-4"];
        assert_eq!(claude.input_tokens, 800);
        assert_eq!(claude.cached_input_tokens, 2000);
        assert_eq!(claude.output_tokens, 400);
        assert_eq!(claude.reasoning_tokens, 0);
        assert_eq!(claude.total_tokens, 3200);

        // Normalized OpenAI Responses usage: net = 4000 - 1500 - 500 = 2000; input = 2000 + 500(cache_create) = 2500; cached = 1500; output = 600; total = 4600
        let ds = by_model["deepseek-v4.1-flash"];
        assert_eq!(ds.input_tokens, 2500);
        assert_eq!(ds.cached_input_tokens, 1500);
        assert_eq!(ds.output_tokens, 600);
        assert_eq!(ds.total_tokens, 4600);

        // Subagent OpenAI-cache-hit/write: net = 2000 - 800 - 200 = 1000; input = 1000 + 200 = 1200; cached = 800; output = 300; total = 2300
        let kimi = by_model["kimi-k3"];
        assert_eq!(kimi.input_tokens, 1200);
        assert_eq!(kimi.cached_input_tokens, 800);
        assert_eq!(kimi.output_tokens, 300);
        assert_eq!(kimi.total_tokens, 2300);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn avoids_model_usage_double_count_preserves_anthropic_normalized_input_and_extracts_thinking()
    {
        let dir = temp_test_dir("accounting-regression");
        let proj = dir.join("Users-demo-repo");
        fs::create_dir_all(&proj).unwrap();
        let session1 = proj.join("sess-a.jsonl");
        let session2 = proj.join("sess-b.jsonl");
        let sub_dir = proj.join("sess-a").join("subagents");
        fs::create_dir_all(&sub_dir).unwrap();
        let sub1 = sub_dir.join("agent-1.jsonl");
        let sub2 = sub_dir.join("agent-2.jsonl");

        let today_ms = Utc::now().timestamp_millis();

        // 1) Message with empty `providerData.messageId: ""` followed by late `type: "model-usage"`
        //    and other non-conversation metadata types (`summary`, `turn-metrics`, `credit-usage`, `context-usage`).
        //    Must count ONLY once!
        // 2) Anthropic normalized `usage` ONLY (from `createUsageFallback`: `inputTokens` is ALREADY net uncached
        //    input and `inputTokensDetails: []` is empty). Must NOT subtract cache tokens from `inputTokens`!
        // 3) `completion_thinking_tokens` must be counted as reasoning tokens.
        let s1_lines = format!(
            concat!(
                "{{\"id\":\"item-10\",\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"\",\"requestModelId\":\"claude-sonnet-4\",\"usage\":{{\"inputTokens\":500,\"outputTokens\":400,\"inputTokensDetails\":[],\"outputTokensDetails\":[],\"cacheReadInputTokens\":2000,\"cacheCreationInputTokens\":300}}}}}}\n",
                "{{\"id\":\"late-10\",\"type\":\"model-usage\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"item-10\",\"requestModelId\":\"claude-sonnet-4\",\"rawUsage\":{{\"input_tokens\":500,\"output_tokens\":400,\"cache_read_input_tokens\":2000,\"cache_creation_input_tokens\":300,\"credit\":1}}}}}}\n",
                "{{\"id\":\"final-10\",\"type\":\"model-usage\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"\",\"requestModelId\":\"claude-sonnet-4\",\"rawUsage\":{{\"input_tokens\":500,\"output_tokens\":400,\"cache_read_input_tokens\":2000,\"cache_creation_input_tokens\":300}}}}}}\n",
                "{{\"id\":\"meta-1\",\"type\":\"summary\",\"timestamp\":{ts},\"providerData\":{{\"model\":\"claude-sonnet-4\",\"rawUsage\":{{\"input_tokens\":999,\"output_tokens\":999}}}}}}\n",
                "{{\"id\":\"meta-2\",\"type\":\"turn-metrics\",\"timestamp\":{ts},\"providerData\":{{\"model\":\"claude-sonnet-4\",\"rawUsage\":{{\"input_tokens\":999,\"output_tokens\":999}}}}}}\n",
                "{{\"id\":\"meta-3\",\"type\":\"credit-usage\",\"timestamp\":{ts},\"providerData\":{{\"model\":\"claude-sonnet-4\",\"rawUsage\":{{\"input_tokens\":999,\"output_tokens\":999}}}}}}\n",
                "{{\"id\":\"meta-4\",\"type\":\"context-usage\",\"timestamp\":{ts},\"providerData\":{{\"model\":\"claude-sonnet-4\",\"rawUsage\":{{\"input_tokens\":999,\"output_tokens\":999}}}}}}\n"
            ),
            ts = today_ms
        );
        fs::write(&session1, s1_lines).unwrap();

        // Second distinct parent session with `completion_thinking_tokens`
        let s2_lines = format!(
            "{{\"id\":\"item-20\",\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"msg-think-1\",\"requestModelId\":\"deepseek-r2\",\"rawUsage\":{{\"prompt_tokens\":1000,\"completion_tokens\":800,\"completion_thinking_tokens\":500}}}}}}\n",
            ts = today_ms
        );
        fs::write(&session2, s2_lines).unwrap();

        // Two subagents under sess-a -> must NOT inflate session count beyond 2 total parent sessions
        fs::write(
            &sub1,
            format!(
                "{{\"id\":\"sub-a1\",\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"msg-sub-a1\",\"requestModelId\":\"glm-5.3\",\"rawUsage\":{{\"prompt_tokens\":300,\"completion_tokens\":100}}}}}}\n",
                ts = today_ms
            ),
        )
        .unwrap();
        fs::write(
            &sub2,
            format!(
                "{{\"id\":\"sub-a2\",\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"msg-sub-a2\",\"requestModelId\":\"kimi-k3\",\"rawUsage\":{{\"prompt_tokens\":200,\"completion_tokens\":50}}}}}}\n",
                ts = today_ms
            ),
        )
        .unwrap();

        let cutoff = Local::now().date_naive() - chrono::Duration::days(7);
        let (sessions, recs) =
            scan_local_usage_in_dirs(std::slice::from_ref(&dir), cutoff, SystemTime::UNIX_EPOCH);
        assert_eq!(sessions, 2, "subagents must collapse into parent session");
        assert_eq!(recs.len(), 4);

        let by_model: HashMap<&str, &CodebuddyUsageRecord> =
            recs.iter().map(|r| (r.model.as_str(), r)).collect();

        // Anthropic normalized usage: net=500 (NOT clamped to 0), input=500+300=800, cached=2000, output=400, total=3200, turns=1
        let claude = by_model["claude-sonnet-4"];
        assert_eq!(claude.input_tokens, 800);
        assert_eq!(claude.cached_input_tokens, 2000);
        assert_eq!(claude.output_tokens, 400);
        assert_eq!(claude.total_tokens, 3200);
        assert_eq!(claude.turns, 1);

        // `completion_thinking_tokens`: reasoning=500, output=800-500=300, input=1000, total=1800
        let ds = by_model["deepseek-r2"];
        assert_eq!(ds.input_tokens, 1000);
        assert_eq!(ds.reasoning_tokens, 500);
        assert_eq!(ds.output_tokens, 300);
        assert_eq!(ds.total_tokens, 1800);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_malformed_lines_and_old_dates() {
        let dir = temp_test_dir("edge");
        let session = dir.join("proj").join("s.jsonl");
        fs::create_dir_all(session.parent().unwrap()).unwrap();
        let old_ts = "2020-01-01T00:00:00Z";
        let today_ts = Utc::now().to_rfc3339();
        let content = format!(
            "not valid json\n\
             {{\"type\":\"turn-stats\",\"timestamp\":\"{today_ts}\",\"providerData\":{{\"model\":\"glm-5.3\",\"rawUsage\":{{\"prompt_tokens\":999,\"completion_tokens\":999}}}}}}\n\
             {{\"type\":\"message\",\"timestamp\":\"{old_ts}\",\"providerData\":{{\"model\":\"glm-5.3\",\"rawUsage\":{{\"prompt_tokens\":500,\"completion_tokens\":100}}}}}}\n\
             {{\"type\":\"message\",\"timestamp\":\"{today_ts}\",\"providerData\":{{\"model\":\"glm-5.3\",\"rawUsage\":{{\"prompt_tokens\":500,\"completion_tokens\":100}}}}}}\n"
        );
        fs::write(&session, content).unwrap();

        let cutoff = Local::now().date_naive() - chrono::Duration::days(7);
        let (sessions, recs) =
            scan_local_usage_in_dirs(std::slice::from_ref(&dir), cutoff, SystemTime::UNIX_EPOCH);
        assert_eq!(sessions, 1);
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].total_tokens, 600);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserves_anthropic_net_raw_usage_when_paired_with_inclusive_normalized_usage() {
        let today_ms = Utc::now().timestamp_millis();
        // `rawUsage` has Anthropic net `input_tokens: 500`, while `usage` carries inclusive
        // `inputTokensDetails: [{"cached_tokens": 2000}]`. Because `raw_input` came from
        // `rawUsage`, cache tokens MUST NOT be subtracted from 500!
        let line = format!(
            "{{\"id\":\"item-cross\",\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":{today_ms},\"providerData\":{{\"messageId\":\"msg-cross\",\"requestModelId\":\"claude-sonnet-4\",\"rawUsage\":{{\"input_tokens\":500,\"output_tokens\":400,\"cache_read_input_tokens\":2000,\"cache_creation_input_tokens\":300}},\"usage\":{{\"inputTokens\":2800,\"outputTokens\":400,\"inputTokensDetails\":[{{\"cached_tokens\":2000}}]}}}}}}"
        );
        let cutoff = Local::now().date_naive() - chrono::Duration::days(1);
        let (msg_id, rec) = parse_codebuddy_line(&line, cutoff).expect("should parse line");
        assert_eq!(msg_id.as_deref(), Some("msg-cross"));
        assert_eq!(rec.input_tokens, 800); // 500 net + 300 cache_create
        assert_eq!(rec.cached_input_tokens, 2000);
        assert_eq!(rec.output_tokens, 400);
        assert_eq!(rec.total_tokens, 3200);
    }

    #[test]
    fn codebuddy_record_wins_includes_reasoning_tokens_and_dedups_cross_midnight() {
        let d1 = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();

        let existing = CodebuddyUsageRecord {
            local_date: d1,
            model: "deepseek-r2".to_string(),
            input_tokens: 1000,
            cached_input_tokens: 0,
            output_tokens: 300,
            reasoning_tokens: 0,
            total_tokens: 1300,
            turns: 1,
        };
        let candidate = CodebuddyUsageRecord {
            local_date: d1,
            model: "deepseek-r2".to_string(),
            input_tokens: 1000,
            cached_input_tokens: 0,
            output_tokens: 150,
            reasoning_tokens: 400,
            total_tokens: 1550,
            turns: 1,
        };
        // Combined output (150 + 400 = 550) beats existing (300 + 0 = 300).
        assert!(codebuddy_record_wins(&candidate, &existing));
        assert!(!codebuddy_record_wins(&existing, &candidate));

        // Cross-midnight same messageId in one file must deduplicate to 1 record.
        let dir = temp_test_dir("cross-midnight");
        let file_path = dir.join("sess-mid.jsonl");
        let ts1 = Local
            .from_local_datetime(&d1.and_hms_opt(23, 59, 58).unwrap())
            .earliest()
            .unwrap()
            .to_rfc3339();
        let ts2 = Local
            .from_local_datetime(&d2.and_hms_opt(0, 0, 2).unwrap())
            .earliest()
            .unwrap()
            .to_rfc3339();
        let content = format!(
            concat!(
                "{{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":\"{ts1}\",\"providerData\":{{\"messageId\":\"msg-mid\",\"requestModelId\":\"deepseek-r2\",\"rawUsage\":{{\"prompt_tokens\":1000,\"completion_tokens\":200,\"completion_thinking_tokens\":50}}}}}}\n",
                "{{\"id\":\"m2\",\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":\"{ts2}\",\"providerData\":{{\"messageId\":\"msg-mid\",\"requestModelId\":\"deepseek-r2\",\"rawUsage\":{{\"prompt_tokens\":1000,\"completion_tokens\":500,\"completion_thinking_tokens\":350}}}}}}\n"
            ),
            ts1 = ts1,
            ts2 = ts2
        );
        fs::write(&file_path, content).unwrap();

        let parsed = parse_codebuddy_jsonl_file(&file_path, NaiveDate::from_ymd_opt(2026, 11, 1).unwrap());
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(parsed.len(), 1, "cross-midnight messageId must produce 1 record");
        assert_eq!(parsed[0].1.output_tokens, 150);
        assert_eq!(parsed[0].1.reasoning_tokens, 350);
        assert_eq!(parsed[0].1.total_tokens, 1500);
    }

    #[test]
    #[ignore = "runs against real local `codebuddy` CLI and `~/.codebuddy/projects`"]
    fn live_smoke_fetch_and_scan_codebuddy() {
        let snap =
            fetch_codebuddy_quota(None, Duration::from_secs(10)).expect("live codebuddy probe");
        println!("CODEBUDDY LIVE SNAPSHOT: {snap:#?}");
        assert_eq!(snap.provider, "codebuddy");
        assert_eq!(snap.source, CODEBUDDY_LOCAL_SOURCE);
        assert!(snap.cli_version.is_some());
        let cutoff = Local::now().date_naive() - chrono::Duration::days(30);
        let cutoff_sys = SystemTime::now()
            .checked_sub(Duration::from_secs(31 * 86_400))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let (sessions, recs) = scan_local_usage(cutoff, cutoff_sys);
        let total: u64 = recs.iter().map(|r| r.total_tokens).sum();
        println!(
            "CODEBUDDY LOCAL SCAN: sessions={sessions}, records={}, total={total}",
            recs.len()
        );
    }
}
