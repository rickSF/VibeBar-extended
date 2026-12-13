use chrono::{DateTime, Datelike, Utc};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child as StdChild, Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Disables `agy`'s detached background auto-updater during VibeBar quota probes.
/// Upstream `agy` (`google-antigravity/antigravity-cli` #942 / #1866 / #1046) strictly checks
/// for the lowercase literal `"true"` (`"1"` and `"TRUE"` are ignored); without it, every
/// probe >=15m after the previous check spawns a detached `--bg-updater` on Windows whose
/// `agy --version` child allocates a visible console window even when VibeBar passes
/// `CREATE_NO_WINDOW`.
const AGY_DISABLE_AUTO_UPDATE_ENV: &str = "AGY_CLI_DISABLE_AUTO_UPDATE";
const AGY_DISABLE_AUTO_UPDATE_VALUE: &str = "true";

const PTY_ROWS: u16 = 55;
const PTY_COLS: u16 = 180;
const USAGE_AUTOCOMPLETE_RETRY_MS: u64 = 1800;
const MAX_HEADLESS_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const PIPE_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
const SIGNED_OUT_MIN_UPTIME: Duration = Duration::from_secs(3);
const SIGNED_OUT_CONFIRM_GRACE: Duration = Duration::from_millis(2500);
const STATUSLINE_CAPTURE_FLAG: &str = "--capture-statusline";
static CAPTURE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaWindow {
    pub remaining_percent: f64,
    pub used_percent: f64,
    pub status_text: String,
    pub resets_in: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaGroup {
    pub name: String,
    pub models: Vec<String>,
    pub weekly: Option<QuotaWindow>,
    pub five_hour: Option<QuotaWindow>,
}

fn default_provider_id() -> String {
    "antigravity".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaSnapshot {
    #[serde(default = "default_provider_id")]
    pub provider: String,
    pub source: String,
    pub agy_binary: String,
    pub cli_version: Option<String>,
    pub account: Option<String>,
    pub plan: Option<String>,
    pub fetched_at: String,
    pub cached: bool,
    pub groups: Vec<QuotaGroup>,
}

struct ParserRegexes {
    ver: Regex,
    plan: Regex,
    ws: Regex,
    account: Regex,
    header: Regex,
    models: Regex,
    pct_and_status: Regex,
    pct_only: Regex,
    refreshes: Regex,
}

fn parser_regexes() -> &'static ParserRegexes {
    static RE: OnceLock<ParserRegexes> = OnceLock::new();
    RE.get_or_init(|| ParserRegexes {
        ver: Regex::new(r"Antigravity CLI\s+([0-9]+\.[0-9]+\.[0-9A-Za-z.\-]*)").unwrap(),
        // Word-bounded tier names so strings like "(Project)" or "(Profile)" never match.
        plan: Regex::new(
            r"\(\s*((?:Google AI|Gemini Enterprise)[^)\n]*|(?:Free|Plus|Pro|Ultra(?:\s+(?:Light|Lite|5x|20x))?)(?:\s+[^)\n]*)?)\s*\)",
        )
        .unwrap(),
        ws: Regex::new(r"\s+").unwrap(),
        account: Regex::new(r"Account:\s*([^\s\n]+)").unwrap(),
        header: Regex::new(r"(?m)^\s*([A-Z][A-Z0-9 &/\-]{2,}\s+MODELS)\s*$").unwrap(),
        models: Regex::new(r"Models within this group:\s*([^\n]+)").unwrap(),
        pct_and_status: Regex::new(r"(\d+(?:\.\d+)?)%(?:[^\n]*\n\s*([^\n]+))?").unwrap(),
        pct_only: Regex::new(r"\d+(?:\.\d+)?%").unwrap(),
        refreshes: Regex::new(r"(?i)Refreshes in\s+(.+)$").unwrap(),
    })
}

fn new_vt_parser() -> vt100::Parser {
    vt100::Parser::new(
        std::num::NonZeroU16::new(PTY_ROWS).unwrap(),
        std::num::NonZeroU16::new(PTY_COLS).unwrap(),
        0,
    )
}

/// Render raw terminal byte stream through a real VT100 emulator so ConPTY cursor positioning
/// (`\x1b[row;colH`), inline SGR color codes (`\x1b[32m93.82\x1b[0m%`), and TUI redraws
/// resolve into a clean 2D grid of logical lines.
#[cfg(test)]
pub fn render_vt_screen(raw: &[u8]) -> String {
    let mut parser = new_vt_parser();
    parser.process(raw);
    parser.screen().contents()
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

/// Locate the unmodified official `agy` binary across macOS, Linux, and Windows.
pub fn find_agy_binary(custom_path: Option<&str>) -> Result<PathBuf, String> {
    if let Some(explicit) = custom_path.map(str::trim).filter(|s| !s.is_empty()) {
        let expanded = if let Some(rest) = explicit.strip_prefix("~/") {
            dirs::home_dir()
                .map(|h| h.join(rest))
                .unwrap_or_else(|| PathBuf::from(explicit))
        } else {
            PathBuf::from(explicit)
        };
        if is_executable_file(&expanded) {
            return Ok(expanded);
        }
        return Err(format!(
            "Custom `agy` path is not executable: {}",
            expanded.display()
        ));
    }

    #[cfg(windows)]
    let names = &["agy.exe", "agy.cmd", "agy.bat"];
    #[cfg(not(windows))]
    let names = &["agy"];

    if let Some(found) = search_in_path(names) {
        return Ok(found);
    }

    let mut fallbacks: Vec<PathBuf> = Vec::new();
    if let Some(home) = dirs::home_dir() {
        #[cfg(windows)]
        {
            fallbacks.push(home.join(".local").join("bin").join("agy.exe"));
            fallbacks.push(home.join(".local").join("bin").join("agy.cmd"));
            fallbacks.push(home.join(".antigravity").join("bin").join("agy.exe"));
            if let Ok(local_app_data) = env::var("LOCALAPPDATA") {
                fallbacks.push(
                    PathBuf::from(&local_app_data)
                        .join("Programs")
                        .join("antigravity")
                        .join("agy.exe"),
                );
                fallbacks.push(
                    PathBuf::from(&local_app_data)
                        .join("Antigravity")
                        .join("agy.exe"),
                );
            }
        }
        #[cfg(not(windows))]
        {
            fallbacks.push(home.join(".local").join("bin").join("agy"));
            fallbacks.push(home.join(".antigravity").join("bin").join("agy"));
        }
    }

    #[cfg(not(windows))]
    {
        fallbacks.push(PathBuf::from("/opt/homebrew/bin/agy"));
        fallbacks.push(PathBuf::from("/usr/local/bin/agy"));
    }

    for candidate in fallbacks {
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }

    Err(
        "Official `agy` CLI not found. Install Antigravity CLI or set the binary path in Settings."
            .to_string(),
    )
}

fn augmented_path_env(agy_path: &Path) -> String {
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(parent) = agy_path.parent() {
        paths.push(parent.to_path_buf());
    }
    if let Some(existing) = env::var_os("PATH") {
        paths.extend(env::split_paths(&existing));
    }
    #[cfg(not(windows))]
    {
        for extra in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
            let p = PathBuf::from(extra);
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
    }
    env::join_paths(paths)
        .map(|os| os.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct StatuslineMeta {
    plan_tier: Option<String>,
    email: Option<String>,
    version: Option<String>,
}

fn non_empty_trimmed(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_statusline_stream(raw: &str) -> StatuslineMeta {
    let mut merged = StatuslineMeta::default();
    let stream = serde_json::Deserializer::from_str(raw).into_iter::<Value>();
    for item in stream.flatten() {
        if let Some(plan) = non_empty_trimmed(item.get("plan_tier").and_then(Value::as_str)) {
            merged.plan_tier = Some(plan);
        }
        if let Some(email) = non_empty_trimmed(item.get("email").and_then(Value::as_str)) {
            merged.email = Some(email);
        }
        if let Some(ver) = non_empty_trimmed(item.get("version").and_then(Value::as_str)) {
            merged.version = Some(ver);
        }
    }
    merged
}

/// Fast headless helper invoked by official `agy --settings` `statusLine.command`
/// to capture the official JSON `plan_tier` field without mutating user settings.
pub fn run_statusline_capture_if_requested() -> bool {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(STATUSLINE_CAPTURE_FLAG)) {
        return false;
    }
    let Some(out_path) = args.next().map(PathBuf::from) else {
        return true;
    };

    let mut stdin_buf = Vec::new();
    let _ = std::io::stdin()
        .take(256 * 1024)
        .read_to_end(&mut stdin_buf);
    let incoming = parse_statusline_stream(&String::from_utf8_lossy(&stdin_buf));

    // Preserve any previously captured non-empty `plan_tier` if a subsequent state tick omits it.
    let mut merged = fs::read_to_string(&out_path)
        .ok()
        .map(|existing| parse_statusline_stream(&existing))
        .unwrap_or_default();

    if incoming.plan_tier.is_some() {
        merged.plan_tier = incoming.plan_tier;
    }
    if incoming.email.is_some() {
        merged.email = incoming.email;
    }
    if incoming.version.is_some() {
        merged.version = incoming.version;
    }

    if let Ok(json) = serde_json::to_string(&merged) {
        let tmp = out_path.with_extension(format!("tmp.{}", std::process::id()));
        if fs::write(&tmp, &json).is_ok() && fs::rename(&tmp, &out_path).is_err() {
            let _ = fs::write(&out_path, &json);
            let _ = fs::remove_file(&tmp);
        }
    }
    true
}

#[cfg(not(windows))]
fn shell_quote_posix(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn build_statusline_settings_json(capture_path: &Path) -> Option<String> {
    let capture_str = capture_path.to_str()?;
    let exe_is_app = env::current_exe().ok().and_then(|p| {
        let stem = p.file_stem()?.to_str()?.to_ascii_lowercase();
        if stem == "vibebar" || stem == "agy-usage" {
            p.to_str().map(ToOwned::to_owned)
        } else {
            None
        }
    });

    #[cfg(windows)]
    let command = if let Some(exe) = exe_is_app {
        // Extra outer quotes satisfy `cmd /c` quote-stripping rules when paths contain spaces.
        format!("\"\"{exe}\" {STATUSLINE_CAPTURE_FLAG} \"{capture_str}\"\"")
    } else {
        format!("more >> \"{capture_str}\"")
    };

    #[cfg(not(windows))]
    let command = {
        let _ = exe_is_app;
        // `/bin/cat` is always present on macOS/Linux and avoids spawning the full GUI binary per tick.
        format!("cat >> {}; echo ''", shell_quote_posix(capture_str))
    };

    serde_json::to_string(&serde_json::json!({
        "statusLine": {
            "type": "command",
            "command": command,
            "enabled": true
        }
    }))
    .ok()
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn build_agy_command(
    agy_path: &Path,
    sandbox_dir: &Path,
    settings_path: Option<&Path>,
) -> CommandBuilder {
    #[cfg(windows)]
    let mut cmd = {
        let is_batch = matches!(
            agy_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .as_deref(),
            Some("cmd" | "bat")
        );
        if is_batch {
            let comspec = env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
            let mut c = CommandBuilder::new(comspec);
            // Pass batch and settings file paths via environment variables so `cmd.exe`
            // never splits `&`/`(`/`)` paths or mangles inline JSON quotes.
            c.env("VIBEBAR_PTY_BIN", agy_path);
            c.arg("/D");
            c.arg("/C");
            if let Some(settings_file) = settings_path {
                c.env("VIBEBAR_AGY_SETTINGS", settings_file);
                c.arg("call \"%VIBEBAR_PTY_BIN%\" --settings \"%VIBEBAR_AGY_SETTINGS%\"");
            } else {
                c.arg("call \"%VIBEBAR_PTY_BIN%\"");
            }
            c
        } else {
            let mut c = CommandBuilder::new(agy_path);
            if let Some(settings_file) = settings_path {
                c.arg("--settings");
                c.arg(settings_file);
            }
            c
        }
    };

    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = CommandBuilder::new(agy_path);
        if let Some(settings_file) = settings_path {
            c.arg("--settings");
            c.arg(settings_file);
        }
        c
    };

    cmd.cwd(sandbox_dir);
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLUMNS", PTY_COLS.to_string());
    cmd.env("LINES", PTY_ROWS.to_string());
    cmd.env(AGY_DISABLE_AUTO_UPDATE_ENV, AGY_DISABLE_AUTO_UPDATE_VALUE);
    let path_env = augmented_path_env(agy_path);
    if !path_env.is_empty() {
        cmd.env("PATH", path_env);
    }
    crate::cli_proxy::resolve_cli_proxy_plan().apply_to_pty_command(&mut cmd);
    cmd
}

/// Extract a single window block without allowing regexes to bleed across sibling headings.
fn extract_bounded_window(section: &str, heading: &str, stop_heading: &str) -> Option<QuotaWindow> {
    let re = parser_regexes();
    let start = section.find(heading)? + heading.len();
    let after = &section[start..];
    let bounded = match after.find(stop_heading) {
        Some(stop_idx) => &after[..stop_idx],
        None => after,
    };

    let caps = re.pct_and_status.captures(bounded)?;
    let remaining_raw: f64 = caps.get(1)?.as_str().parse().ok()?;
    let remaining_percent = (remaining_raw * 100.0).round() / 100.0;
    let used_percent = (((100.0 - remaining_percent).clamp(0.0, 100.0)) * 100.0).round() / 100.0;

    let raw_status = caps
        .get(2)
        .map(|m| re.ws.replace_all(m.as_str(), " ").trim().to_string())
        .unwrap_or_default();
    // Ignore status text if the next line was actually another section label or box border
    let status_text = if raw_status.is_empty()
        || raw_status.starts_with('│')
        || raw_status.contains("Limit Remaining")
    {
        String::new()
    } else {
        raw_status
    };

    let resets_in = re
        .refreshes
        .captures(&status_text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string());

    Some(QuotaWindow {
        remaining_percent,
        used_percent,
        status_text,
        resets_in,
    })
}

pub fn parse_usage_screen(
    screen_text: &str,
    banner_text: Option<&str>,
    agy_binary: &str,
) -> Result<QuotaSnapshot, String> {
    let re = parser_regexes();
    let combined_meta = match banner_text {
        Some(banner) if !banner.is_empty() => format!("{banner}\n{screen_text}"),
        _ => screen_text.to_string(),
    };

    let cli_version = re
        .ver
        .captures(&combined_meta)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string());

    let plan = re
        .plan
        .captures(&combined_meta)
        .and_then(|c| c.get(1))
        .map(|m| re.ws.replace_all(m.as_str(), " ").trim().to_string());

    // Prefer the last complete "Models & Quota" block if multiple appear
    let mut block: Option<&str> = None;
    for (idx, _) in screen_text.rmatch_indices("Models & Quota") {
        let candidate = &screen_text[idx..];
        let trimmed = match candidate.find("Within each group,") {
            Some(footer_idx) => &candidate[..footer_idx],
            None => candidate,
        };
        if re.header.is_match(trimmed) && re.pct_only.is_match(trimmed) {
            block = Some(trimmed);
            break;
        }
    }

    let block = block.ok_or_else(|| {
        "Could not capture 'Models & Quota' view from `agy` output. Please verify `agy` is signed in."
            .to_string()
    })?;

    let account = re
        .account
        .captures(block)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string());

    let headers: Vec<_> = re.header.find_iter(block).collect();
    if headers.is_empty() {
        return Err("Opened 'Models & Quota', but no model quota groups were found.".to_string());
    }

    let mut groups = Vec::with_capacity(headers.len());
    for (i, h) in headers.iter().enumerate() {
        let name = re.ws.replace_all(h.as_str(), " ").trim().to_string();
        let start = h.end();
        let end = headers
            .get(i + 1)
            .map(|next| next.start())
            .unwrap_or(block.len());
        let section = &block[start..end];

        let models = re
            .models
            .captures(section)
            .and_then(|c| c.get(1))
            .map(|m| {
                m.as_str()
                    .split(',')
                    .map(|s| re.ws.replace_all(s, " ").trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let weekly = extract_bounded_window(
            section,
            "Weekly Limit Remaining",
            "Five Hour Limit Remaining",
        );
        let five_hour = extract_bounded_window(
            section,
            "Five Hour Limit Remaining",
            "Weekly Limit Remaining",
        );

        groups.push(QuotaGroup {
            name,
            models,
            weekly,
            five_hour,
        });
    }

    let has_any_window = groups
        .iter()
        .any(|g| g.weekly.is_some() || g.five_hour.is_some());
    if !has_any_window {
        return Err(
            "Opened 'Models & Quota', but no valid percentage windows could be parsed.".to_string(),
        );
    }

    Ok(QuotaSnapshot {
        provider: "antigravity".to_string(),
        source: "official_agy_cli_usage".to_string(),
        agy_binary: agy_binary.to_string(),
        cli_version,
        account,
        plan,
        fetched_at: Utc::now().to_rfc3339(),
        cached: false,
        groups,
    })
}

fn quota_output_ready(screen_text: &str) -> bool {
    let re = parser_regexes();
    let Some(idx) = screen_text.rfind("Models & Quota") else {
        return false;
    };
    let tail = &screen_text[idx..];
    if !tail.contains("Weekly Limit Remaining")
        || !tail.contains("Five Hour Limit Remaining")
        || !tail.contains("Within each group,")
    {
        return false;
    }
    re.pct_only.find_iter(tail).count() >= 2
}

fn looks_like_usage_autocomplete_open(screen_text: &str) -> bool {
    if screen_text.contains("Models & Quota") {
        return false;
    }
    let lower = screen_text.to_ascii_lowercase();
    if lower.contains("loading quota") {
        return false;
    }
    let has_nav_hint = screen_text.contains("↑/↓ Navigate")
        || (lower.contains("enter select") && lower.contains("tab complete"));
    has_nav_hint && lower.contains("/usage")
}

fn format_usage_timeout_error(screen_text: &str) -> String {
    let lower = screen_text.to_ascii_lowercase();
    if (lower.contains("not signed in") || lower.contains("sign in to"))
        && !lower.contains("signing in")
    {
        return "`agy` is not signed in. Open Terminal and run `agy` to complete official sign-in."
            .to_string();
    }
    if lower.contains("loading quota") {
        return "Sent `/usage` to `agy`, but timed out while `agy` was stuck on 'Loading quota summary...'. Check network or proxy settings."
            .to_string();
    }
    if looks_like_usage_autocomplete_open(screen_text) {
        return "Sent `/usage` to `agy`, but timed out with the `/usage` command menu still open. Try running `agy` and `/usage` in Terminal once."
            .to_string();
    }
    if screen_text.contains("Models & Quota") {
        return "Opened `agy` 'Models & Quota' view, but timed out waiting for complete quota data. Check network or proxy settings."
            .to_string();
    }
    if screen_text.contains("? for shortcuts")
        || (screen_text.contains("Antigravity CLI") && screen_text.contains("────────"))
    {
        return "Sent `/usage` to `agy`, but timed out while `agy` remained at the prompt. Try running `agy` and `/usage` in Terminal once."
            .to_string();
    }
    "Sent `/usage` to `agy`, but timed out waiting for quota data. Check network or proxy settings."
        .to_string()
}

fn check_dsr_and_reply(chunk: &[u8], dsr_tail: &mut Vec<u8>, writer: &mut dyn Write) {
    // Combine up to 3 trailing bytes from the previous chunk so split `\x1b[6n` sequences match.
    let mut scan = Vec::with_capacity(dsr_tail.len() + chunk.len());
    scan.extend_from_slice(dsr_tail);
    scan.extend_from_slice(chunk);

    if scan.windows(4).any(|w| w == b"\x1b[6n") {
        let _ = writer.write_all(b"\x1b[1;1R");
        let _ = writer.flush();
    }

    dsr_tail.clear();
    let keep = scan.len().min(3);
    dsr_tail.extend_from_slice(&scan[scan.len() - keep..]);
}

fn pump_vt_until<F>(
    rx: &mpsc::Receiver<Vec<u8>>,
    writer: &mut dyn Write,
    vt: &mut vt100::Parser,
    dsr_tail: &mut Vec<u8>,
    deadline: Instant,
    mut predicate: F,
) -> bool
where
    F: FnMut(&str) -> bool,
{
    while Instant::now() < deadline {
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(60));
        match rx.recv_timeout(wait) {
            Ok(bytes) => {
                check_dsr_and_reply(&bytes, dsr_tail, writer);
                vt.process(&bytes);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let screen = vt.screen().contents();
        if predicate(&screen) {
            return true;
        }
    }
    predicate(&vt.screen().contents())
}

/// Guard against `agy` startup race where "You are currently not signed in" briefly flashes
/// before "Signing in..." or the interactive prompt renders.
fn should_confirm_signed_out(
    screen: &str,
    started_at: Instant,
    now: Instant,
    first_seen: &mut Option<Instant>,
) -> bool {
    let looks_signed_out =
        screen.contains("You are currently not signed in") && !screen.contains("Signing in");
    if !looks_signed_out {
        *first_seen = None;
        return false;
    }
    let seen_at = *first_seen.get_or_insert(now);
    now.saturating_duration_since(started_at) >= SIGNED_OUT_MIN_UPTIME
        && now.saturating_duration_since(seen_at) >= SIGNED_OUT_CONFIRM_GRACE
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn parse_agy_cli_version(raw: &str) -> Option<String> {
    static RE_VER_NUM: OnceLock<Regex> = OnceLock::new();
    let re = RE_VER_NUM
        .get_or_init(|| Regex::new(r"\b([0-9]+\.[0-9]+\.[0-9A-Za-z.\-]*)\b").unwrap());
    re.captures(raw)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string())
        .filter(|s| !s.is_empty())
}

fn format_agy_reset_time(raw: &str, now_utc: DateTime<Utc>) -> Option<String> {
    let dt = DateTime::parse_from_rfc3339(raw.trim())
        .ok()?
        .with_timezone(&Utc);
    if dt.year() <= 1970 || dt <= now_utc {
        return None;
    }
    let secs = (dt - now_utc).num_seconds();
    if secs < 60 {
        return Some("< 1m".to_string());
    }
    let total_mins = (secs + 30) / 60;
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

fn extract_json_value(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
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

pub(crate) fn parse_agy_usage_json(
    raw_stdout: &str,
    agy_binary: &str,
    cli_version: Option<String>,
    now_utc: DateTime<Utc>,
) -> Result<QuotaSnapshot, String> {
    let val = extract_json_value(raw_stdout)
        .ok_or_else(|| "Unable to parse JSON from `agy usage --json`.".to_string())?;
    let status = val
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !status.eq_ignore_ascii_case("SUCCESS") {
        let detail = val
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| val.get("response").and_then(Value::as_str))
            .unwrap_or("non-success status");
        return Err(format!("`agy usage --json` returned status {status}: {detail}"));
    }

    let data = val
        .pointer("/command/data")
        .filter(|v| v.is_object())
        .ok_or_else(|| "`agy usage --json` missing `command.data`.".to_string())?;
    let raw_groups = data
        .get("groups")
        .and_then(Value::as_array)
        .ok_or_else(|| "`agy usage --json` missing `command.data.groups`.".to_string())?;

    let re = parser_regexes();
    let mut groups = Vec::with_capacity(raw_groups.len());

    for grp in raw_groups {
        let Some(name) = grp
            .get("name")
            .and_then(Value::as_str)
            .map(|s| re.ws.replace_all(s, " ").trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let models = grp
            .get("description")
            .and_then(Value::as_str)
            .and_then(|desc| {
                desc.find("Models within this group:")
                    .map(|idx| &desc[idx + "Models within this group:".len()..])
            })
            .map(|rest| {
                rest.lines()
                    .next()
                    .unwrap_or("")
                    .split(',')
                    .map(|s| re.ws.replace_all(s, " ").trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .or_else(|| {
                grp.get("models").and_then(Value::as_array).map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(|s| re.ws.replace_all(s, " ").trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
            })
            .unwrap_or_default();

        let mut weekly: Option<QuotaWindow> = None;
        let mut five_hour: Option<QuotaWindow> = None;

        if let Some(buckets) = grp.get("buckets").and_then(Value::as_array) {
            for bucket in buckets {
                let Some(frac) = bucket
                    .get("remaining_fraction")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite())
                else {
                    continue;
                };
                let remaining_percent = round2((frac * 100.0).clamp(0.0, 100.0));
                let used_percent = round2((100.0 - remaining_percent).clamp(0.0, 100.0));
                let resets_in = bucket
                    .get("reset_time")
                    .and_then(Value::as_str)
                    .and_then(|s| format_agy_reset_time(s, now_utc));
                let status_text = match &resets_in {
                    Some(r) => format!("Refreshes in {r}"),
                    None => "Quota available".to_string(),
                };
                let win = QuotaWindow {
                    remaining_percent,
                    used_percent,
                    status_text,
                    resets_in,
                };

                let window_tag = bucket
                    .get("window")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let id_tag = bucket
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let name_tag = bucket
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();

                if window_tag == "weekly"
                    || (window_tag.is_empty()
                        && (id_tag.contains("weekly") || name_tag.contains("weekly")))
                {
                    weekly = Some(win);
                } else if matches!(window_tag.as_str(), "5h" | "5-hour" | "five_hour")
                    || (window_tag.is_empty()
                        && (id_tag.contains("5h")
                            || name_tag.contains("five hour")
                            || name_tag.contains("5-hour")))
                {
                    five_hour = Some(win);
                }
            }
        }

        if weekly.is_some() || five_hour.is_some() {
            groups.push(QuotaGroup {
                name,
                models,
                weekly,
                five_hour,
            });
        }
    }

    if groups.is_empty() {
        return Err("`agy usage --json` contained no valid quota windows.".to_string());
    }

    let account = non_empty_trimmed(
        data.get("account")
            .or_else(|| data.get("email"))
            .and_then(Value::as_str),
    );
    let plan = non_empty_trimmed(
        data.get("plan_tier")
            .or_else(|| data.get("plan"))
            .and_then(Value::as_str),
    );

    Ok(QuotaSnapshot {
        provider: "antigravity".to_string(),
        source: "official_agy_cli_usage".to_string(),
        agy_binary: agy_binary.to_string(),
        cli_version,
        account,
        plan,
        fetched_at: now_utc.to_rfc3339(),
        cached: false,
        groups,
    })
}

struct StdChildGuard {
    child: StdChild,
    #[cfg_attr(not(any(unix, windows)), allow(dead_code))]
    pid: u32,
}

impl StdChildGuard {
    fn new(child: StdChild) -> Self {
        let pid = child.id();
        Self { child, pid }
    }

    fn force_kill_process_group(&self) {
        #[cfg(windows)]
        if self.pid > 0 {
            use std::os::windows::process::CommandExt;
            let _ = StdCommand::new("taskkill")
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

impl Drop for StdChildGuard {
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
                        if guard.len() < MAX_HEADLESS_OUTPUT_BYTES {
                            let take = n.min(MAX_HEADLESS_OUTPUT_BYTES - guard.len());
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

fn build_agy_headless_command(
    agy_path: &Path,
    sandbox_dir: &Path,
    args: &[&str],
    proxy_plan: &crate::cli_proxy::CliProxyPlan,
) -> StdCommand {
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let is_batch = matches!(
            agy_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .as_deref(),
            Some("cmd" | "bat")
        );
        let mut c = if is_batch {
            let comspec = env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
            let mut inner = StdCommand::new(comspec);
            let raw_cmd = format_windows_cmd_c_raw_arg(&agy_path.to_string_lossy(), args);
            inner.args(["/D", "/S", "/C"]).raw_arg(raw_cmd);
            inner
        } else {
            let mut inner = StdCommand::new(agy_path);
            inner.args(args);
            inner
        };
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };

    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = StdCommand::new(agy_path);
        c.args(args);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }
        c
    };

    cmd.current_dir(sandbox_dir)
        .env("NO_COLOR", "1")
        .env(AGY_DISABLE_AUTO_UPDATE_ENV, AGY_DISABLE_AUTO_UPDATE_VALUE)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let path_env = augmented_path_env(agy_path);
    if !path_env.is_empty() {
        cmd.env("PATH", path_env);
    }
    proxy_plan.apply_to_std_command(&mut cmd);
    cmd
}

fn run_agy_headless_command(
    agy_path: &Path,
    sandbox_dir: &Path,
    args: &[&str],
    timeout: Duration,
    proxy_plan: &crate::cli_proxy::CliProxyPlan,
) -> Result<(bool, String, String), String> {
    let mut cmd = build_agy_headless_command(agy_path, sandbox_dir, args, proxy_plan);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn `agy` headless command: {e}"))?;
    let stdout_cap = child.stdout.take().map(spawn_pipe_reader);
    let stderr_cap = child.stderr.take().map(spawn_pipe_reader);
    let mut guard = StdChildGuard::new(child);

    let deadline = Instant::now() + timeout;
    let status = loop {
        match guard.child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    guard.force_kill();
                    drop(stdout_cap);
                    drop(stderr_cap);
                    return Err("Timed out waiting for headless `agy` CLI.".to_string());
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                guard.force_kill();
                drop(stdout_cap);
                drop(stderr_cap);
                return Err(format!("Failed waiting for headless `agy` CLI: {e}"));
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
        status.success(),
        String::from_utf8_lossy(&stdout_bytes).into_owned(),
        String::from_utf8_lossy(&stderr_bytes).into_owned(),
    ))
}

enum HeadlessUsageOutcome {
    Snapshot(QuotaSnapshot),
    AuthError(String),
    FallbackToPty,
}

fn is_headless_auth_error(combined: &str) -> bool {
    let lower = combined.to_ascii_lowercase();
    if lower.contains("signing in")
        || lower.contains("unknown command")
        || lower.contains("unknown flag")
        || lower.contains("flag provided but not defined")
        || lower.contains("unrecognized")
        || lower.contains("unexpected argument")
    {
        return false;
    }
    lower.contains("not signed in")
        || lower.contains("please sign in")
        || lower.contains("sign in to")
        || lower.contains("not authenticated")
        || lower.contains("unauthenticated")
        || lower.contains("authentication required")
        || lower.contains("not logged in")
}

fn try_fetch_headless_usage(
    agy_path: &Path,
    agy_display: &str,
    sandbox_dir: &Path,
    timeout: Duration,
) -> HeadlessUsageOutcome {
    let proxy_plan = crate::cli_proxy::resolve_cli_proxy_plan();

    // Run `agy --version` concurrently with `agy usage --json` so version detection adds 0ms.
    let ver_path = agy_path.to_path_buf();
    let ver_sandbox = sandbox_dir.to_path_buf();
    let ver_proxy = proxy_plan.clone();
    let ver_timeout = timeout.min(Duration::from_secs(3));
    let version_handle = thread::spawn(move || {
        run_agy_headless_command(
            &ver_path,
            &ver_sandbox,
            &["--version"],
            ver_timeout,
            &ver_proxy,
        )
        .ok()
        .filter(|(ok, _, _)| *ok)
        .and_then(|(_, out, _)| parse_agy_cli_version(&out))
    });

    let usage_timeout = timeout.min(Duration::from_secs(15));
    let Ok((_ok, stdout, stderr)) = run_agy_headless_command(
        agy_path,
        sandbox_dir,
        &["usage", "--json"],
        usage_timeout,
        &proxy_plan,
    ) else {
        return HeadlessUsageOutcome::FallbackToPty;
    };

    let cli_version = version_handle.join().ok().flatten();
    if let Ok(snap) = parse_agy_usage_json(&stdout, agy_display, cli_version, Utc::now()) {
        return HeadlessUsageOutcome::Snapshot(snap);
    }

    let combined = format!("{stdout}\n{stderr}");
    if is_headless_auth_error(&combined) {
        return HeadlessUsageOutcome::AuthError(
            "`agy` is not signed in. Open Terminal and run `agy` to complete official sign-in."
                .to_string(),
        );
    }

    HeadlessUsageOutcome::FallbackToPty
}

/// Format a `cmd.exe /D /S /C` raw command line for invoking a `.cmd`/`.bat` wrapper on Windows.
///
/// With `/S`, `cmd.exe` always strips strictly the single outer leading and trailing `"` pair,
/// leaving the quoted batch path and any quoted/empty arguments (such as `--setting-sources ""`)
/// intact even when the path contains spaces or shell metacharacters (`&`, `(`, `)`, `^`, `@`).
#[cfg(any(windows, test))]
pub(crate) fn format_windows_cmd_c_raw_arg(batch_path: &str, args: &[&str]) -> String {
    let mut inner = String::with_capacity(batch_path.len() + 64);
    inner.push('"');
    for ch in batch_path.chars() {
        match ch {
            '"' | '\r' | '\n' => {}
            _ => inner.push(ch),
        }
    }
    inner.push('"');

    for arg in args {
        inner.push(' ');
        let needs_quotes = arg.is_empty()
            || arg.chars().any(|c| {
                c.is_whitespace() || matches!(c, '"' | '&' | '<' | '>' | '|' | '^' | '(' | ')' | '%' | '!')
            });
        if !needs_quotes {
            inner.push_str(arg);
        } else {
            inner.push('"');
            let mut backslashes = 0usize;
            for ch in arg.chars() {
                match ch {
                    '\\' => {
                        backslashes += 1;
                        inner.push('\\');
                    }
                    '"' => {
                        for _ in 0..backslashes {
                            inner.push('\\');
                        }
                        backslashes = 0;
                        inner.push_str("\\\"");
                    }
                    '\r' | '\n' => {
                        backslashes = 0;
                    }
                    _ => {
                        backslashes = 0;
                        inner.push(ch);
                    }
                }
            }
            for _ in 0..backslashes {
                inner.push('\\');
            }
            inner.push('"');
        }
    }

    format!("\"{inner}\"")
}

/// RAII child guard guarantees master PTY FD closes before reaping child (preventing macOS XNU
/// `tty_close()` deadlocks) and ensures cleanup even on early `?` returns or panics.
struct ChildGuard {
    master: Option<Box<dyn MasterPty + Send>>,
    child: Box<dyn Child + Send + Sync>,
    pid: Option<u32>,
}

impl ChildGuard {
    fn new(master: Box<dyn MasterPty + Send>, child: Box<dyn Child + Send + Sync>) -> Self {
        let pid = child.process_id();
        Self {
            master: Some(master),
            child,
            pid,
        }
    }

    fn shutdown(mut self, mut writer: Box<dyn Write + Send>) {
        // Attempt graceful TUI exit first
        let _ = writer.write_all(b"\x1b");
        let _ = writer.flush();
        thread::sleep(Duration::from_millis(50));

        #[cfg(windows)]
        {
            let _ = writer.write_all(b"/exit\r");
            let _ = writer.flush();
            thread::sleep(Duration::from_millis(120));
            let _ = writer.write_all(b"\x03");
            let _ = writer.flush();
        }
        #[cfg(not(windows))]
        {
            let _ = writer.write_all(b"\x04");
            let _ = writer.flush();
            thread::sleep(Duration::from_millis(120));
            let _ = writer.write_all(b"\x04");
            let _ = writer.flush();
        }

        // Release writer and master PTY FD before waiting/killing so XNU `tty_close()` never blocks.
        drop(writer);
        let _ = self.master.take();

        let exit_deadline = Instant::now() + Duration::from_millis(450);
        while Instant::now() < exit_deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(40));
        }

        self.force_kill();
    }

    fn force_kill(&mut self) {
        let _ = self.master.take();

        #[cfg(windows)]
        if let Some(pid) = self.pid {
            if pid > 0 {
                use std::os::windows::process::CommandExt;
                let _ = StdCommand::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(CREATE_NO_WINDOW)
                    .status();
            }
        }
        let _ = self.child.kill();
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            // portable-pty runs child in its own session (`setsid`), so killing `-pid` and `pid`
            // guarantees immediate teardown even if the TUI traps SIGHUP/SIGTERM.
            if pid > 1 {
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGKILL);
                    libc::kill(pid as i32, libc::SIGKILL);
                }
            }
        }
        let reap_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < reap_deadline {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) => thread::sleep(Duration::from_millis(15)),
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.master.take();
        if let Ok(None) = self.child.try_wait() {
            self.force_kill();
        }
    }
}

/// Fetch live quota via official `agy` CLI:
/// 1. Fast headless channel (`agy usage --json`, supported on modern `agy` builds).
/// 2. Automatic fallback to cross-platform PTY `/usage` (+ `statusLine` metadata) on older `agy`
///    versions that do not support `usage --json`.
pub fn fetch_live_quota(
    custom_agy_path: Option<&str>,
    timeout: Duration,
) -> Result<QuotaSnapshot, String> {
    let agy_path = find_agy_binary(custom_agy_path)?;
    let agy_display = agy_path.to_string_lossy().into_owned();
    let sandbox_dir = dirs::config_dir()
        .unwrap_or_else(env::temp_dir)
        .join("vibebar")
        .join("pty-sandbox");
    let _ = fs::create_dir_all(&sandbox_dir);

    let overall_deadline = Instant::now() + timeout;
    match try_fetch_headless_usage(&agy_path, &agy_display, &sandbox_dir, timeout) {
        HeadlessUsageOutcome::Snapshot(snap) => return Ok(snap),
        HeadlessUsageOutcome::AuthError(err) => return Err(err),
        HeadlessUsageOutcome::FallbackToPty => {}
    }

    let pty_timeout = overall_deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_secs(6).min(timeout));

    match fetch_live_quota_once(&agy_path, &agy_display, &sandbox_dir, pty_timeout, true) {
        Ok(snap) => Ok(snap),
        Err(err) if err.contains("SETTINGS_FLAG_UNSUPPORTED") => {
            fetch_live_quota_once(&agy_path, &agy_display, &sandbox_dir, pty_timeout, false)
        }
        Err(err) => Err(err),
    }
}

fn fetch_live_quota_once(
    agy_path: &Path,
    agy_display: &str,
    sandbox_dir: &Path,
    timeout: Duration,
    with_statusline_capture: bool,
) -> Result<QuotaSnapshot, String> {
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: PTY_ROWS,
            cols: PTY_COLS,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("Failed to open PTY: {e}"))?;

    let seq = CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
    let capture_path = sandbox_dir.join(format!("sl-{}-{}.json", std::process::id(), seq));
    let _capture_guard = TempFileGuard(capture_path.clone());
    let settings_file_path = sandbox_dir.join(format!("sl-cfg-{}-{}.json", std::process::id(), seq));
    let _settings_guard = if with_statusline_capture {
        if let Some(json) = build_statusline_settings_json(&capture_path) {
            if fs::write(&settings_file_path, json).is_ok() {
                Some(TempFileGuard(settings_file_path.clone()))
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let cmd = build_agy_command(
        agy_path,
        sandbox_dir,
        _settings_guard.as_ref().map(|g| g.0.as_path()),
    );
    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| format!("Failed to launch official `agy` CLI: {e}"))?;
    // Close slave side in parent so EOF propagates cleanly on exit
    drop(pair.slave);

    let reader_res = pair.master.try_clone_reader();
    let writer_res = pair.master.take_writer();
    let child_guard = ChildGuard::new(pair.master, child);
    // Unwrap after `child_guard` owns `master` and `child` so `reader`/`writer` always drop
    // before `child_guard` on every normal, error, or panic path.
    let mut reader = reader_res.map_err(|e| format!("Failed to clone PTY reader: {e}"))?;
    let mut writer = writer_res.map_err(|e| format!("Failed to open PTY writer: {e}"))?;

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(chunk[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let started_at = Instant::now();
    let overall_deadline = started_at + timeout;
    let mut vt = new_vt_parser();
    let mut dsr_tail: Vec<u8> = Vec::with_capacity(4);
    let mut signed_out_first_seen: Option<Instant> = None;

    let is_prompt_ready = |screen: &str| {
        screen.contains("? for shortcuts")
            || (screen.contains("Antigravity CLI")
                && screen.contains("────────")
                && !screen.contains("Signing in")
                && !screen.contains("not signed in"))
    };
    let is_settings_flag_error = |screen: &str| {
        screen.contains("flag provided but not defined: -settings")
            || screen.contains("unknown flag: --settings")
    };

    let result = (|| -> Result<QuotaSnapshot, String> {
        let startup_deadline = (Instant::now() + Duration::from_secs(12)).min(overall_deadline);
        let first_screen = pump_vt_until(
            &rx,
            writer.as_mut(),
            &mut vt,
            &mut dsr_tail,
            startup_deadline,
            |screen| {
                is_prompt_ready(screen)
                    || screen.contains("Do you trust the contents")
                    || should_confirm_signed_out(
                        screen,
                        started_at,
                        Instant::now(),
                        &mut signed_out_first_seen,
                    )
                    || is_settings_flag_error(screen)
            },
        );

        let initial_contents = vt.screen().contents();
        if with_statusline_capture && is_settings_flag_error(&initial_contents) {
            return Err("SETTINGS_FLAG_UNSUPPORTED".to_string());
        }

        if !first_screen {
            return Err(
                "Timed out waiting for official `agy` CLI to start. Try launching `agy` in Terminal once."
                    .to_string(),
            );
        }

        // Auto-confirm first-run trust prompt for our empty pty-sandbox directory
        if initial_contents.contains("Do you trust the contents") {
            thread::sleep(Duration::from_millis(120));
            let _ = writer.write_all(b"\r");
            let _ = writer.flush();

            signed_out_first_seen = None;
            let trust_deadline = (Instant::now() + Duration::from_secs(10)).min(overall_deadline);
            let ready_after_trust = pump_vt_until(
                &rx,
                writer.as_mut(),
                &mut vt,
                &mut dsr_tail,
                trust_deadline,
                |screen| {
                    is_prompt_ready(screen)
                        || should_confirm_signed_out(
                            screen,
                            started_at,
                            Instant::now(),
                            &mut signed_out_first_seen,
                        )
                },
            );
            if !ready_after_trust {
                return Err(
                    "Timed out waiting for official `agy` CLI after confirming sandbox directory."
                        .to_string(),
                );
            }
        }

        let banner_screen = vt.screen().contents();
        if !is_prompt_ready(&banner_screen)
            && banner_screen.to_lowercase().contains("not signed in")
        {
            return Err(
                "`agy` is not signed in. Open Terminal and run `agy` to complete official sign-in."
                    .to_string(),
            );
        }

        // Wait briefly for startup banner to settle, then invoke `/usage`
        thread::sleep(Duration::from_millis(220));
        writer
            .write_all(b"/usage")
            .map_err(|e| format!("Failed to write `/usage`: {e}"))?;
        let _ = writer.flush();
        thread::sleep(Duration::from_millis(220));
        writer
            .write_all(b"\r")
            .map_err(|e| format!("Failed to submit `/usage`: {e}"))?;
        let _ = writer.flush();

        // Guarantee at least 8s for `/usage` even if first-run trust dialog ate into overall budget.
        let usage_deadline = overall_deadline.max(Instant::now() + Duration::from_secs(8));
        let retry_deadline =
            (Instant::now() + Duration::from_millis(USAGE_AUTOCOMPLETE_RETRY_MS)).min(usage_deadline);
        let mut loaded = pump_vt_until(
            &rx,
            writer.as_mut(),
            &mut vt,
            &mut dsr_tail,
            retry_deadline,
            quota_output_ready,
        );
        if !loaded && Instant::now() < usage_deadline {
            // If the first `\r` was absorbed by `/usage` autocomplete, send one safe retry `\r`.
            let mid_screen = vt.screen().contents();
            if looks_like_usage_autocomplete_open(&mid_screen) {
                let _ = writer.write_all(b"\r");
                let _ = writer.flush();
            }
            loaded = pump_vt_until(
                &rx,
                writer.as_mut(),
                &mut vt,
                &mut dsr_tail,
                usage_deadline,
                quota_output_ready,
            );
        }
        if !loaded {
            let timeout_screen = vt.screen().contents();
            return Err(format_usage_timeout_error(&timeout_screen));
        }

        // Capture a known-good snapshot before the short tail drain so a mid-frame redraw cannot break parsing.
        // Also wait briefly (up to 2200ms, exiting immediately once `plan_tier` lands — typically ~350ms)
        // for official statusLine metadata.
        let ready_screen = vt.screen().contents();
        let has_statusline = _settings_guard.is_some();
        let meta_deadline = Instant::now()
            + Duration::from_millis(if has_statusline { 2200 } else { 180 });
        let min_drain_until = Instant::now() + Duration::from_millis(180);
        pump_vt_until(
            &rx,
            writer.as_mut(),
            &mut vt,
            &mut dsr_tail,
            meta_deadline,
            |_| {
                if Instant::now() < min_drain_until {
                    return false;
                }
                if has_statusline {
                    fs::read_to_string(&capture_path)
                        .ok()
                        .map(|raw| parse_statusline_stream(&raw).plan_tier.is_some())
                        .unwrap_or(false)
                } else {
                    true
                }
            },
        );
        let final_screen = vt.screen().contents();

        let mut snap = parse_usage_screen(&final_screen, Some(&banner_screen), agy_display)
            .or_else(|_| parse_usage_screen(&ready_screen, Some(&banner_screen), agy_display))?;

        if has_statusline {
            if let Ok(raw) = fs::read_to_string(&capture_path) {
                let meta = parse_statusline_stream(&raw);
                if meta.plan_tier.is_some() {
                    snap.plan = meta.plan_tier;
                }
                if snap.account.is_none() && meta.email.is_some() {
                    snap.account = meta.email;
                }
                if snap.cli_version.is_none() && meta.version.is_some() {
                    snap.cli_version = meta.version;
                }
            }
        }

        Ok(snap)
    })();

    drop(rx);
    child_guard.shutdown(writer);

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_RAW: &str = "\
\x1b[32mAntigravity CLI 1.5.21\x1b[0m\r\n\
Gemini 4 Neon · medium (Google AI Ultra)\r\n\
Models & Quota\r\n\r\n\
  Account: developer@example.com\r\n\r\n\
 GEMINI MODELS\r\n\
   Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Hydrogen\r\n\r\n\
   Weekly Limit Remaining\r\n\
 [ ███████████████████████████████████████████████░░░ ] \x1b[32m93.82\x1b[0m%\r\n\
  Refreshes in 6d 20h 9m\r\n\r\n\
   Five Hour Limit Remaining\r\n\
 [ ███████████████████████████████████████░░░░░░░░░░░ ] \x1b[32m78.29\x1b[0m%\r\n\
  Refreshes in 1h 9m\r\n\r\n\
 CLAUDE AND GPT MODELS\r\n\
   Models within this group: Claude Opus 5.5, Claude Sonnet 5.5\r\n\r\n\
   Weekly Limit Remaining\r\n\
 [ ██████████████████████████████████████████████████ ] 100.00%\r\n\
  Quota available\r\n\r\n\
   Five Hour Limit Remaining\r\n\
 [ ██████████████████████████████████████████████████ ] 100.00%\r\n\
  Quota available\r\n\r\n\
   │ Within each group, models share a weekly limit and a 5-hour limit.\r\n\
";

    #[test]
    fn parses_inline_sgr_and_two_groups_via_vt100() {
        let screen = render_vt_screen(SAMPLE_RAW.as_bytes());
        assert!(quota_output_ready(&screen));

        let snap =
            parse_usage_screen(&screen, None, "/usr/local/bin/agy").expect("parse should succeed");
        assert_eq!(snap.provider, "antigravity");
        assert_eq!(snap.cli_version.as_deref(), Some("1.5.21"));
        assert_eq!(snap.account.as_deref(), Some("developer@example.com"));
        assert_eq!(snap.plan.as_deref(), Some("Google AI Ultra"));
        assert_eq!(snap.groups.len(), 2);

        let gemini = &snap.groups[0];
        assert_eq!(gemini.name, "GEMINI MODELS");
        assert_eq!(gemini.models.len(), 3);
        let g_weekly = gemini.weekly.as_ref().unwrap();
        assert_eq!(g_weekly.remaining_percent, 93.82);
        assert_eq!(g_weekly.used_percent, 6.18);
        assert_eq!(g_weekly.resets_in.as_deref(), Some("6d 20h 9m"));

        let g_5h = gemini.five_hour.as_ref().unwrap();
        assert_eq!(g_5h.remaining_percent, 78.29);
        assert_eq!(g_5h.resets_in.as_deref(), Some("1h 9m"));

        let claude = &snap.groups[1];
        assert_eq!(claude.name, "CLAUDE AND GPT MODELS");
        let c_5h = claude.five_hour.as_ref().unwrap();
        assert_eq!(c_5h.remaining_percent, 100.0);
        assert_eq!(c_5h.status_text, "Quota available");
        assert_eq!(c_5h.resets_in, None);
    }

    #[test]
    fn parses_conpty_cursor_positioned_rows() {
        // Simulates Windows ConPTY positioning rows via CSI H without literal \r\n.
        let conpty_stream = concat!(
            "\x1b[1;1HModels & Quota",
            "\x1b[2;1HAccount: winuser@example.com",
            "\x1b[4;1HGEMINI MODELS",
            "\x1b[5;1HModels within this group: Gemini 4 Neon",
            "\x1b[6;1HWeekly Limit Remaining",
            "\x1b[7;1H[██████████] 81.50%",
            "\x1b[8;1HRefreshes in 3d 2h",
            "\x1b[10;1HFive Hour Limit Remaining",
            "\x1b[11;1H[█████░░░░░] 52.00%",
            "\x1b[12;1HRefreshes in 40m",
            "\x1b[14;1HWithin each group, models share limits."
        );
        let screen = render_vt_screen(conpty_stream.as_bytes());
        assert!(quota_output_ready(&screen));
        let snap = parse_usage_screen(&screen, None, "C:\\agy.exe").expect("ConPTY parse failed");
        assert_eq!(snap.groups[0].weekly.as_ref().unwrap().remaining_percent, 81.5);
        assert_eq!(snap.groups[0].five_hour.as_ref().unwrap().remaining_percent, 52.0);
    }

    #[test]
    fn weekly_missing_percent_does_not_bleed_into_five_hour() {
        let text = "\
Models & Quota
Account: dev@example.com
GEMINI MODELS
Weekly Limit Remaining
Unavailable
Five Hour Limit Remaining
[████] 44.00%
Refreshes in 20m
Within each group,
";
        let snap = parse_usage_screen(text, None, "/bin/agy").expect("should parse 5h only");
        assert!(snap.groups[0].weekly.is_none());
        assert_eq!(snap.groups[0].five_hour.as_ref().unwrap().remaining_percent, 44.0);
    }

    #[test]
    fn plan_regex_ignores_project_or_profile_parentheticals() {
        let text = "\
Starting workspace (Project) with (Profile)
Models & Quota
Account: dev@example.com
GEMINI MODELS
Weekly Limit Remaining
[████] 90.00%
Quota available
Within each group,
";
        let snap = parse_usage_screen(text, None, "/bin/agy").unwrap();
        assert_eq!(snap.plan, None);
    }

    #[test]
    fn rejects_empty_window_groups_and_missing_panel() {
        let err = parse_usage_screen("Welcome to Antigravity CLI", None, "/usr/local/bin/agy")
            .expect_err("should fail when panel missing");
        assert!(err.contains("Models & Quota"));

        let empty_windows = "Models & Quota\nGEMINI MODELS\nWeekly Limit Remaining\nWithin each group,\n";
        assert!(parse_usage_screen(empty_windows, None, "/bin/agy").is_err());
    }

    #[test]
    fn split_dsr_reply_triggers_across_chunks() {
        let mut out: Vec<u8> = Vec::new();
        let mut tail: Vec<u8> = Vec::new();
        check_dsr_and_reply(b"hello\x1b[", &mut tail, &mut out);
        assert!(out.is_empty());
        check_dsr_and_reply(b"6nworld", &mut tail, &mut out);
        assert_eq!(out, b"\x1b[1;1R");
    }

    #[test]
    fn parses_statusline_stream_and_preserves_plan_tier() {
        let raw = r#"
{"agent_state":"authenticating","version":"1.5.21","email":"dev@example.com"}
{"agent_state":"idle","plan_tier":"Google AI Ultra 5x","version":"1.5.21"}
{"agent_state":"idle","version":"1.5.21"}
"#;
        let meta = parse_statusline_stream(raw);
        assert_eq!(meta.plan_tier.as_deref(), Some("Google AI Ultra 5x"));
        assert_eq!(meta.email.as_deref(), Some("dev@example.com"));
        assert_eq!(meta.version.as_deref(), Some("1.5.21"));
    }

    #[test]
    fn plan_regex_recognizes_pro_ultra_light_and_ultra() {
        for (banner, expected) in [
            ("auto · (Google AI Pro)", "Google AI Pro"),
            ("auto · (Google AI Ultra Light)", "Google AI Ultra Light"),
            ("auto · (Google AI Ultra 5x)", "Google AI Ultra 5x"),
            ("auto · (Google AI Ultra)", "Google AI Ultra"),
            ("auto · (Ultra Light)", "Ultra Light"),
        ] {
            let screen = format!(
                "{banner}\nModels & Quota\nGEMINI MODELS\nWeekly Limit Remaining\n[████] 90%\nWithin each group,\n"
            );
            let snap = parse_usage_screen(&screen, None, "/bin/agy").unwrap();
            assert_eq!(snap.plan.as_deref(), Some(expected));
        }
    }

    #[test]
    fn deserializes_legacy_snapshot_without_provider_as_antigravity() {
        let raw = r#"{
            "source": "official_agy_cli_usage",
            "agy_binary": "/usr/local/bin/agy",
            "cli_version": "1.5.21",
            "account": "dev@example.com",
            "plan": "Google AI Pro",
            "fetched_at": "2026-12-01T00:00:00Z",
            "cached": false,
            "groups": []
        }"#;
        let snap: QuotaSnapshot =
            serde_json::from_str(raw).expect("legacy snapshot JSON should deserialize");
        assert_eq!(snap.provider, "antigravity");
    }

    #[test]
    fn windows_cmd_c_raw_arg_preserves_spaces_empty_arg_and_metachars() {
        let cmdline = format_windows_cmd_c_raw_arg(
            r"C:\Users\John Doe (R&D)\AppData\Roaming\npm\claude.cmd",
            &[
                "-p",
                "/usage",
                "--output-format",
                "json",
                "--setting-sources",
                "",
            ],
        );
        // Outer quotes for `cmd.exe /D /S /C` wrap `"<path>" ... ""` (so 3 trailing quotes total).
        assert_eq!(
            cmdline,
            r#"""C:\Users\John Doe (R&D)\AppData\Roaming\npm\claude.cmd" -p /usage --output-format json --setting-sources """"#
        );
        let stripped = &cmdline[1..cmdline.len() - 1];
        assert_eq!(
            stripped,
            r#""C:\Users\John Doe (R&D)\AppData\Roaming\npm\claude.cmd" -p /usage --output-format json --setting-sources """#
        );
    }

    #[test]
    fn detects_usage_autocomplete_popup_only_when_models_and_loading_absent() {
        let popup = "\
Antigravity CLI 1.5.21
────────────────────────────────
> /usage
  /usage   View model quota and limits
↑/↓ Navigate · enter Select · tab Complete
";
        assert!(looks_like_usage_autocomplete_open(popup));

        let loading = "\
Antigravity CLI 1.5.21
Loading quota summary...
↑/↓ Navigate · enter Select · tab Complete
/usage
";
        assert!(!looks_like_usage_autocomplete_open(loading));

        let models_open = "\
Models & Quota
/usage
↑/↓ Navigate · enter Select · tab Complete
";
        assert!(!looks_like_usage_autocomplete_open(models_open));

        let idle_prompt = "\
Antigravity CLI 1.5.21
────────────────────────────────
? for shortcuts
";
        assert!(!looks_like_usage_autocomplete_open(idle_prompt));
    }

    #[test]
    fn timeout_diagnostics_distinguish_loading_network_vs_autocomplete_vs_prompt() {
        let loading_err = format_usage_timeout_error(
            "Antigravity CLI 1.5.21\nModels & Quota\nLoading quota summary...\n",
        );
        assert!(loading_err.contains("Loading quota summary..."));
        assert!(loading_err.contains("network or proxy"));

        let autocomplete_err = format_usage_timeout_error(
            "> /usage\n↑/↓ Navigate · enter Select · tab Complete\n",
        );
        assert!(autocomplete_err.contains("command menu still open"));
        assert!(!autocomplete_err.contains("Loading quota summary"));

        let prompt_err = format_usage_timeout_error(
            "Antigravity CLI 1.5.21\n────────────────\n? for shortcuts\n",
        );
        assert!(prompt_err.contains("remained at the prompt"));

        let signed_out_err = format_usage_timeout_error("You are currently not signed in.");
        assert!(signed_out_err.contains("not signed in"));

        let generic_err = format_usage_timeout_error("");
        assert!(generic_err.contains("Check network or proxy settings"));
    }

    #[test]
    fn parses_real_agy_usage_json_with_epoch_reset_fallback() {
        let raw = r#"{
            "conversation_id": "",
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "description": "Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Hydrogen",
                            "buckets": [
                                {
                                    "id": "gemini-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0.28491348,
                                    "reset_time": "2026-12-08T06:05:21Z"
                                },
                                {
                                    "id": "gemini-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 0.77281618,
                                    "reset_time": "2026-12-04T08:06:54Z"
                                }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "description": "Models within this group: Claude Opus 5.5, Claude Sonnet 5.5",
                            "buckets": [
                                {
                                    "id": "3p-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 1,
                                    "reset_time": "1970-01-01T00:00:00Z"
                                },
                                {
                                    "id": "3p-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 1,
                                    "reset_time": "1970-01-01T00:00:00Z"
                                }
                            ]
                        }
                    ]
                }
            }
        }"#;

        let now = DateTime::parse_from_rfc3339("2026-12-04T07:05:21Z")
            .unwrap()
            .with_timezone(&Utc);
        let snap = parse_agy_usage_json(
            raw,
            "/Users/test/.local/bin/agy",
            Some("1.5.23".to_string()),
            now,
        )
        .expect("should parse agy usage --json");

        assert_eq!(snap.provider, "antigravity");
        assert_eq!(snap.source, "official_agy_cli_usage");
        assert_eq!(snap.cli_version.as_deref(), Some("1.5.23"));
        assert_eq!(snap.groups.len(), 2);

        let gem = &snap.groups[0];
        assert_eq!(gem.name, "Gemini Models");
        assert_eq!(
            gem.models,
            vec!["Gemini 4 Neon", "Gemini 4 Carbon", "Gemini 4 Hydrogen"]
        );
        let gem_wk = gem.weekly.as_ref().expect("weekly window");
        assert_eq!(gem_wk.remaining_percent, 28.49);
        assert_eq!(gem_wk.used_percent, 71.51);
        assert_eq!(gem_wk.resets_in.as_deref(), Some("3d 23h"));
        assert_eq!(gem_wk.status_text, "Refreshes in 3d 23h");

        let gem_5h = gem.five_hour.as_ref().expect("5h window");
        assert_eq!(gem_5h.remaining_percent, 77.28);
        assert_eq!(gem_5h.resets_in.as_deref(), Some("1h 2m"));

        let third_party = &snap.groups[1];
        assert_eq!(third_party.name, "Claude and GPT models");
        assert_eq!(
            third_party.models,
            vec!["Claude Opus 5.5", "Claude Sonnet 5.5"]
        );
        let tp_wk = third_party.weekly.as_ref().expect("3p weekly");
        assert_eq!(tp_wk.remaining_percent, 100.0);
        assert_eq!(tp_wk.resets_in, None);
        assert_eq!(tp_wk.status_text, "Quota available");
    }

    #[test]
    fn signed_out_confirmation_waits_past_startup_grace_and_resets_on_signing_in() {
        let start = Instant::now();
        let mut first_seen: Option<Instant> = None;

        // First flash at +200ms must NOT confirm signed out.
        assert!(!should_confirm_signed_out(
            "You are currently not signed in",
            start,
            start + Duration::from_millis(200),
            &mut first_seen
        ));
        assert!(first_seen.is_some());

        // Still inside 3s startup uptime / 2.5s confirm grace at +2000ms.
        assert!(!should_confirm_signed_out(
            "You are currently not signed in",
            start,
            start + Duration::from_millis(2000),
            &mut first_seen
        ));

        // Transitioning to "Signing in..." clears the timer.
        assert!(!should_confirm_signed_out(
            "You are currently not signed in\nSigning in...",
            start,
            start + Duration::from_millis(3200),
            &mut first_seen
        ));
        assert!(first_seen.is_none());

        // Persistent signed-out screen after startup confirms once 2.5s grace elapses.
        assert!(!should_confirm_signed_out(
            "You are currently not signed in",
            start,
            start + Duration::from_secs(4),
            &mut first_seen
        ));
        assert!(should_confirm_signed_out(
            "You are currently not signed in",
            start,
            start + Duration::from_millis(6600),
            &mut first_seen
        ));
    }

    #[test]
    fn windows_cmd_c_raw_arg_preserves_literal_percent_and_quotes_metachars() {
        let cmdline = format_windows_cmd_c_raw_arg(
            r"C:\Users\100%Dev\R&D\agy.cmd",
            &["--note", "50% used (test)", ""],
        );
        assert_eq!(
            cmdline,
            "\"\"C:\\Users\\100%Dev\\R&D\\agy.cmd\" --note \"50% used (test)\" \"\"\""
        );
    }

    #[test]
    fn agy_commands_disable_cli_auto_updater_with_exact_lowercase_true() {
        let proxy_plan = crate::cli_proxy::CliProxyPlan {
            action: crate::cli_proxy::CliProxyAction::KeepInherited,
        };
        let sandbox = Path::new("/tmp/vibebar-sandbox");
        let settings_file = Path::new("/tmp/vibebar-sandbox/sl-cfg.json");

        for bin in [
            Path::new("/usr/local/bin/agy"),
            Path::new(r"C:\Users\dev\.local\bin\agy.exe"),
            Path::new(r"C:\Users\dev\.local\bin\agy.cmd"),
        ] {
            for args in [&["usage", "--json"][..], &["--version"][..]] {
                let headless = build_agy_headless_command(bin, sandbox, args, &proxy_plan);
                let headless_val = headless.get_envs().find_map(|(k, v)| {
                    if k == OsStr::new(AGY_DISABLE_AUTO_UPDATE_ENV) {
                        Some(v)
                    } else {
                        None
                    }
                });
                assert_eq!(
                    headless_val,
                    Some(Some(OsStr::new("true"))),
                    "headless agy command ({args:?}) for {} must set AGY_CLI_DISABLE_AUTO_UPDATE=true",
                    bin.display()
                );
            }

            for settings in [None, Some(settings_file)] {
                let pty = crate::cli_proxy::with_proxy_plan_override(proxy_plan.clone(), || {
                    build_agy_command(bin, sandbox, settings)
                });
                assert_eq!(
                    pty.get_env(AGY_DISABLE_AUTO_UPDATE_ENV),
                    Some(OsStr::new("true")),
                    "PTY agy command (settings={settings:?}) for {} must set AGY_CLI_DISABLE_AUTO_UPDATE=true",
                    bin.display()
                );
            }
        }
    }

    #[test]
    #[ignore = "invokes local official agy CLI"]
    fn live_pty_usage_smoke() {
        let snap = fetch_live_quota(None, Duration::from_secs(22)).expect("live agy /usage failed");
        println!("{}", serde_json::to_string_pretty(&snap).unwrap());
        assert!(!snap.groups.is_empty());
    }
}
