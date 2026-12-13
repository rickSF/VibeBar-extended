//! Official Alibaba Qoder & Qoder CN CLI (`qodercli` / `qoderclicn` / `qodercn` / `qoder`)
//! detector & offline local JSONL token scanner.
//!
//! Zero-OAuth / zero-HTTP design:
//! - CLI status & version are verified strictly by invoking the user's unmodified local Qoder CLI
//!   binary (`qodercli --version` / `qoderclicn --version`), never reading auth tokens or calling
//!   provider APIs.
//! - Token analytics is scanned purely offline from:
//!   - `$QODERCN_CONFIG_DIR/projects/` and `~/.qoder-cn/projects/` (Qoder CN)
//!   - `$QODER_CONFIG_DIR/projects/` and `~/.qoder/projects/` (Qoder International)
//!   including nested subagent transcripts (`<sessionId>/subagents/agent-*.jsonl`).
//! - When using BYOK/custom models or `QODER_EXPOSE_TOKEN_USAGE=1` / `QODERCN_EXPOSE_TOKEN_USAGE=1`,
//!   authoritative token counts (`input_tokens`, `output_tokens`, `cache_read_input_tokens`,
//!   `cache_creation_input_tokens`) are recorded verbatim under VibeBar's 4-part sum invariant.
//! - When Qoder's managed models scrub usage fields to zero (or omit `usage` on older builds),
//!   this scanner falls back to content-based token estimation (~4 UTF-8 bytes/token, zero
//!   fabricated cache hits) while consulting Qoder Desktop's read-only `sessionMigration.sqlite`
//!   ledger so transcripts imported from external CLIs (e.g. Codex, Cursor, Kiro, WorkBuddy) are
//!   never double-counted.

use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::codebuddy_quota::{
    candidate_install_dirs, expand_tilde, find_in_path, is_executable_file, parse_timestamp_ms,
    probe_cli_version_with_env,
};
use crate::pty_quota::QuotaSnapshot;

const MAX_JSONL_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SANITY_TOKENS: u64 = 1_000_000_000;
const MAX_SCAN_DEPTH: usize = 6;
/// Cap accumulated context estimation at 2 MiB (~500K tokens) to avoid runaway estimates on huge tool logs.
const MAX_ESTIMATED_CONTEXT_BYTES: usize = 2 * 1024 * 1024;
const MIGRATION_SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(1500);

pub const QODER_LOCAL_SOURCE: &str = "official_qoder_cli_local";
const DEFAULT_MODEL_NAME: &str = "auto";

#[derive(Debug, Clone)]
pub struct QoderUsageRecord {
    pub local_date: NaiveDate,
    pub model: String,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub turns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QoderMigrationImport {
    imported_at_ms: i64,
    emitted_line_count: usize,
    is_final_imported: bool,
}

impl QoderMigrationImport {
    fn supersedes(&self, existing: &Self) -> bool {
        (
            self.is_final_imported,
            self.imported_at_ms,
            self.emitted_line_count,
        ) > (
            existing.is_final_imported,
            existing.imported_at_ms,
            existing.emitted_line_count,
        )
    }
}

/// Read-only index of external-client imports loaded from Qoder Desktop's
/// `sessionMigration.sqlite` (`migration_ledger` table).
#[derive(Debug, Clone, Default)]
pub struct QoderMigrationLedger {
    by_path: HashMap<String, QoderMigrationImport>,
    by_session_id: HashMap<String, QoderMigrationImport>,
}

impl QoderMigrationLedger {
    /// Strict read-only loader that surfaces transient SQLite lock/busy/I/O errors so callers
    /// (such as `TokenIndex` and `RequestMetrics`) can mark Qoder incomplete and preserve cached
    /// data instead of mistakenly double-counting migrated external sessions as native Qoder turns.
    pub fn try_load(db_paths: &[PathBuf]) -> Result<Self, String> {
        let mut ledger = Self::default();
        for db_path in db_paths {
            if !db_path.is_file() {
                continue;
            }
            let conn = Connection::open_with_flags(
                db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|e| format!("open {}: {e}", db_path.display()))?;
            let _ = conn.busy_timeout(MIGRATION_SQLITE_BUSY_TIMEOUT);
            let mut stmt = match conn.prepare(
                "SELECT source_product, target_session_id, target_jsonl_path, imported_at, status, emitted_line_count FROM migration_ledger",
            ) {
                Ok(s) => s,
                Err(e) => {
                    if e.to_string().to_ascii_lowercase().contains("no such table") {
                        continue;
                    }
                    return Err(format!("prepare {}: {e}", db_path.display()));
                }
            };
            let rows = stmt
                .query_map([], |row| {
                    let source_product: String = row.get(0)?;
                    let target_session_id: String = row.get(1)?;
                    let target_jsonl_path: String = row.get(2)?;
                    let imported_at: i64 = row.get(3).unwrap_or(0);
                    let status: String = row.get(4).unwrap_or_default();
                    let emitted_line_count: i64 = row.get(5).unwrap_or(0);
                    Ok((
                        source_product,
                        target_session_id,
                        target_jsonl_path,
                        imported_at,
                        status,
                        emitted_line_count,
                    ))
                })
                .map_err(|e| format!("query {}: {e}", db_path.display()))?;

            for row_res in rows {
                let (source_product, session_id, target_path, imported_at_raw, status, emitted_raw) =
                    row_res.map_err(|e| format!("read {}: {e}", db_path.display()))?;
                if !is_external_migration_source(&source_product) {
                    continue;
                }
                let status_lower = status.trim().to_ascii_lowercase();
                if matches!(
                    status_lower.as_str(),
                    "failed" | "skipped" | "cancelled" | "emptyhistory"
                ) {
                    continue;
                }
                let import = QoderMigrationImport {
                    imported_at_ms: normalize_migration_ts_ms(imported_at_raw),
                    emitted_line_count: emitted_raw.max(0) as usize,
                    is_final_imported: status_lower == "imported" || status_lower == "completed",
                };
                if let Some(norm_path) = normalize_path_key(&target_path) {
                    ledger.record_path(norm_path, import.clone());
                }
                let sid = session_id.trim();
                if !sid.is_empty() {
                    ledger.record_session_id(sid.to_string(), import);
                }
            }
        }
        Ok(ledger)
    }

    pub fn load(db_paths: &[PathBuf]) -> Self {
        Self::try_load(db_paths).unwrap_or_default()
    }

    /// Per-file migration ledger fingerprint `(imported_at_ms, emitted_line_count, is_final_imported)`
    /// so incremental indexes only invalidate the specific JSONL whose `migration_ledger` row changed,
    /// avoiding full-corpus cache thrashing when unrelated Qoder Desktop SQLite tables write to `-wal`.
    pub(crate) fn entry_fingerprint(&self, path: &Path) -> Option<(i64, u64, u64)> {
        self.lookup_for_path(path).map(|imp| {
            (
                imp.imported_at_ms,
                imp.emitted_line_count as u64,
                u64::from(imp.is_final_imported),
            )
        })
    }

    pub fn is_empty(&self) -> bool {
        self.by_path.is_empty() && self.by_session_id.is_empty()
    }

    fn record_path(&mut self, key: String, import: QoderMigrationImport) {
        match self.by_path.get_mut(&key) {
            Some(existing) => {
                if import.supersedes(existing) {
                    *existing = import;
                }
            }
            None => {
                self.by_path.insert(key, import);
            }
        }
    }

    fn record_session_id(&mut self, sid: String, import: QoderMigrationImport) {
        match self.by_session_id.get_mut(&sid) {
            Some(existing) => {
                if import.supersedes(existing) {
                    *existing = import;
                }
            }
            None => {
                self.by_session_id.insert(sid, import);
            }
        }
    }

    fn lookup_for_path(&self, path: &Path) -> Option<&QoderMigrationImport> {
        if self.is_empty() {
            return None;
        }
        if let Some(key) = normalize_path_key(&path.to_string_lossy()) {
            if let Some(rec) = self.by_path.get(&key) {
                return Some(rec);
            }
        }
        if let Ok(canon) = fs::canonicalize(path) {
            if let Some(key) = normalize_path_key(&canon.to_string_lossy()) {
                if let Some(rec) = self.by_path.get(&key) {
                    return Some(rec);
                }
            }
        }
        if !is_qoder_subagent_path(path) {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if let Some(rec) = self.by_session_id.get(stem) {
                    return Some(rec);
                }
            }
        }
        None
    }
}

fn is_external_migration_source(source_product: &str) -> bool {
    matches!(
        source_product.trim().to_ascii_lowercase().as_str(),
        "codex" | "cursor" | "kiroide" | "kiro" | "workbuddy" | "claude" | "claudecode"
    )
}

fn normalize_migration_ts_ms(raw: i64) -> i64 {
    if raw <= 0 {
        0
    } else if raw > 10_000_000_000 {
        raw
    } else {
        raw.saturating_mul(1000)
    }
}

fn normalize_path_key(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace('\\', "/");
    #[cfg(any(target_os = "macos", windows))]
    let normalized = normalized.to_ascii_lowercase();
    Some(normalized)
}

fn is_qoder_subagent_path(path: &Path) -> bool {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("subagents"))
        {
            return true;
        }
        cur = dir.parent();
    }
    false
}

/// Discover Qoder Desktop `sessionMigration.sqlite` ledgers across macOS, Windows, and Linux.
pub(crate) fn default_qoder_migration_dbs() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = dirs::home_dir() {
        #[cfg(target_os = "macos")]
        roots.push(home.join("Library").join("Application Support"));
        #[cfg(target_os = "linux")]
        {
            if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
                roots.push(PathBuf::from(xdg));
            }
            roots.push(home.join(".config"));
        }
        #[cfg(windows)]
        {
            if let Some(appdata) = env::var_os("APPDATA").filter(|v| !v.is_empty()) {
                roots.push(PathBuf::from(appdata));
            }
            let _ = home;
        }
    }
    discover_qoder_migration_dbs_in_roots(&roots)
}

pub(crate) fn discover_qoder_migration_dbs_in_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if !name.starts_with("com.qoder.") && !name.starts_with("com.qodercn.") {
                continue;
            }
            let db = entry.path().join("sessionMigration.sqlite");
            if db.is_file() {
                let key = fs::canonicalize(&db).unwrap_or_else(|_| db.clone());
                if seen.insert(key) {
                    out.push(db);
                }
            }
        }
    }
    out.sort();
    out
}

fn qoder_extra_bin_dirs() -> Vec<PathBuf> {
    let mut dirs_out = Vec::new();
    if let Some(home) = dirs::home_dir() {
        // Official Qoder / Qoder CN CLI private install directories (per Qoder's own
        // command dispatcher). Intentionally excludes `~/.qoder*/entry/` which holds the
        // Desktop IDE dispatcher scripts (`qodercn` / `qoder`) that exit 127 when CLI is absent.
        dirs_out.push(home.join(".qoder-cn").join("bin").join("qoderclicn"));
        dirs_out.push(home.join(".qoder").join("bin").join("qodercli"));
        dirs_out.push(home.join(".qoder-cn").join("bin"));
        dirs_out.push(home.join(".qoder").join("bin"));
        #[cfg(windows)]
        {
            if let Some(local_appdata) = env::var_os("LOCALAPPDATA") {
                let base = PathBuf::from(local_appdata);
                dirs_out.push(base.join("qoder-cn").join("bin").join("qoderclicn"));
                dirs_out.push(base.join("qoder").join("bin").join("qodercli"));
                dirs_out.push(base.join("qoder").join("bin"));
                dirs_out.push(base.join("qoder-cn").join("bin"));
            }
        }
    }
    dirs_out
}

/// Locate the user's official Qoder / Qoder CN CLI binary (`qodercli`, `qoderclicn`).
/// Bare `qoder` / `qodercn` names are excluded from auto-detection because Qoder Desktop IDE
/// installs dispatcher scripts under those names even when Qoder CLI is not installed.
pub fn find_qoder_binary(custom_path: Option<&str>) -> Result<PathBuf, String> {
    if let Some(raw) = custom_path.map(str::trim).filter(|s| !s.is_empty()) {
        let p = expand_tilde(raw);
        if is_executable_file(&p) {
            return Ok(p);
        }
        return Err(format!(
            "Custom qodercli path does not exist or is not executable: {}",
            p.display()
        ));
    }

    const NAMES: &[&str] = &["qodercli", "qoderclicn"];
    for name in NAMES {
        if let Some(found) = find_in_path(name) {
            return Ok(found);
        }
    }

    let mut search_dirs = qoder_extra_bin_dirs();
    search_dirs.extend(candidate_install_dirs());
    for dir in search_dirs {
        for name in NAMES {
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
        "Official Qoder CLI (`qodercli` / `qoderclicn`) not found. Install via `curl -fsSL https://qoder.com/install | bash` or set its path in Settings."
            .to_string(),
    )
}

#[cfg(test)]
pub fn parse_qoder_version(raw: &str) -> Option<String> {
    crate::codebuddy_quota::parse_codebuddy_version(raw)
}

/// Return all local Qoder & Qoder CN project session directories to scan
/// (`$QODERCN_CONFIG_DIR/projects`, `~/.qoder-cn/projects`, `$QODER_CONFIG_DIR/projects`,
/// `~/.qoder/projects`), deduplicated by canonical path.
pub(crate) fn default_qoder_projects_dirs() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();

    let mut push_root = |base: PathBuf| {
        let projects = base.join("projects");
        let key = fs::canonicalize(&projects).unwrap_or_else(|_| projects.clone());
        if seen.insert(key) {
            roots.push(projects);
        }
    };

    for env_key in ["QODERCN_CONFIG_DIR", "QODER_CONFIG_DIR"] {
        if let Ok(custom_dir) = env::var(env_key) {
            let trimmed = custom_dir.trim();
            if !trimmed.is_empty() {
                push_root(expand_tilde(trimmed));
            }
        }
    }

    if let Some(home) = dirs::home_dir() {
        push_root(home.join(".qoder-cn"));
        push_root(home.join(".qoder"));
    }

    roots
}

fn dir_has_any_jsonl(dir: &Path, depth: usize) -> bool {
    if depth > 3 {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_file() {
            if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"))
            {
                return true;
            }
        } else if ft.is_dir() && dir_has_any_jsonl(&path, depth + 1) {
            return true;
        }
    }
    false
}

/// Fast check for whether local Qoder / Qoder CN session logs exist on disk.
pub fn has_local_qoder_logs() -> bool {
    default_qoder_projects_dirs()
        .iter()
        .any(|root| root.is_dir() && dir_has_any_jsonl(root, 0))
}

/// Probe the official Qoder / Qoder CN CLI locally (zero network, zero OAuth) and return a
/// Local Token Mode snapshot. If no custom path is set and the CLI binary isn't in GUI PATH,
/// still returns a Local Token Mode snapshot when local `~/.qoder*` transcripts already exist.
pub fn fetch_qoder_quota(
    custom_path: Option<&str>,
    timeout: Duration,
) -> Result<QuotaSnapshot, String> {
    let has_custom = custom_path.map(str::trim).is_some_and(|s| !s.is_empty());
    match find_qoder_binary(custom_path) {
        Ok(binary) => {
            let binary_display = binary.to_string_lossy().into_owned();
            let Some(cli_version) = probe_cli_version_with_env(&binary, timeout, &[]) else {
                return Err(format!(
                    "Qoder CLI failed to execute (`{binary_display} --version`). Verify the installed CLI binary or custom path in Settings."
                ));
            };
            Ok(QuotaSnapshot {
                provider: "qoder".to_string(),
                source: QODER_LOCAL_SOURCE.to_string(),
                agy_binary: binary_display,
                cli_version: Some(cli_version),
                account: None,
                plan: Some("Local Tokens".to_string()),
                fetched_at: Utc::now().to_rfc3339(),
                cached: false,
                groups: Vec::new(),
            })
        }
        Err(err) => {
            if !has_custom && has_local_qoder_logs() {
                return Ok(QuotaSnapshot {
                    provider: "qoder".to_string(),
                    source: QODER_LOCAL_SOURCE.to_string(),
                    agy_binary: String::new(),
                    cli_version: None,
                    account: None,
                    plan: Some("Local Tokens".to_string()),
                    fetched_at: Utc::now().to_rfc3339(),
                    cached: false,
                    groups: Vec::new(),
                });
            }
            Err(err)
        }
    }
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
                .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));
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

pub(crate) fn collect_qoder_jsonl_candidates(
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

fn non_empty_str(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn normalize_qoder_model(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("<synthetic>")
        || trimmed.eq_ignore_ascii_case("unknown")
    {
        return String::new();
    }
    if let Some((prefix, rest)) = trimmed.split_once('/') {
        if prefix.eq_ignore_ascii_case("qoder") || prefix.eq_ignore_ascii_case("qoder-cn") {
            let bare = rest.trim();
            if !bare.is_empty() {
                return bare.to_string();
            }
        }
    }
    trimmed.to_string()
}

/// Estimate tokens from UTF-8 byte length (~4 bytes per token: ~4 ASCII chars or ~1.33 CJK chars).
fn estimate_tokens_from_bytes(bytes: usize) -> u64 {
    if bytes == 0 {
        0
    } else {
        (bytes as u64).div_ceil(4)
    }
}

/// Count UTF-8 bytes in a message `content` field, returning `(regular_bytes, reasoning_bytes)`.
fn count_content_bytes(content: Option<&Value>) -> (usize, usize) {
    let Some(content) = content else {
        return (0, 0);
    };
    match content {
        Value::String(s) => (s.len(), 0),
        Value::Array(items) => {
            let mut regular = 0usize;
            let mut reasoning = 0usize;
            for item in items {
                let Some(obj) = item.as_object() else {
                    if let Some(s) = item.as_str() {
                        regular = regular.saturating_add(s.len());
                    }
                    continue;
                };
                match obj.get("type").and_then(Value::as_str).unwrap_or("") {
                    "thinking" | "reasoning" => {
                        if let Some(t) = obj
                            .get("thinking")
                            .or_else(|| obj.get("text"))
                            .and_then(Value::as_str)
                        {
                            reasoning = reasoning.saturating_add(t.len());
                        }
                    }
                    "text" | "output_text" | "input_text" => {
                        if let Some(t) = obj.get("text").and_then(Value::as_str) {
                            regular = regular.saturating_add(t.len());
                        }
                    }
                    "tool_use" => {
                        if let Some(name) = obj.get("name").and_then(Value::as_str) {
                            regular = regular.saturating_add(name.len());
                        }
                        if let Some(input) = obj.get("input") {
                            let serialized_len = match input {
                                Value::String(s) => s.len(),
                                other => other.to_string().len(),
                            };
                            regular = regular.saturating_add(serialized_len);
                        }
                    }
                    "tool_result" => {
                        let (r, th) = count_content_bytes(obj.get("content"));
                        regular = regular.saturating_add(r);
                        reasoning = reasoning.saturating_add(th);
                    }
                    _ => {
                        if let Some(t) = obj.get("text").and_then(Value::as_str) {
                            regular = regular.saturating_add(t.len());
                        }
                    }
                }
            }
            (regular, reasoning)
        }
        Value::Object(_) => (content.to_string().len(), 0),
        _ => (0, 0),
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct AuthoritativeUsage {
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
}

impl AuthoritativeUsage {
    fn total(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cached_input_tokens)
            .saturating_add(self.output_tokens)
            .saturating_add(self.reasoning_tokens)
    }

    fn merge_max(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.max(other.input_tokens);
        self.cached_input_tokens = self.cached_input_tokens.max(other.cached_input_tokens);
        self.output_tokens = self.output_tokens.max(other.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.max(other.reasoning_tokens);
    }
}

fn extract_authoritative_usage(usage: &Value) -> Option<AuthoritativeUsage> {
    let obj = usage.as_object()?;

    // 1. Gemini / Qwen-style usageMetadata
    if obj.contains_key("promptTokenCount") || obj.contains_key("candidatesTokenCount") {
        let prompt = sane_tok(obj.get("promptTokenCount").and_then(value_as_u64));
        let candidates = sane_tok(obj.get("candidatesTokenCount").and_then(value_as_u64));
        let thoughts = sane_tok(obj.get("thoughtsTokenCount").and_then(value_as_u64));
        let cache_read = sane_tok(obj.get("cachedContentTokenCount").and_then(value_as_u64));
        let total_hint = obj.get("totalTokenCount").and_then(value_as_u64);

        if prompt == 0 && candidates == 0 && thoughts == 0 && cache_read == 0 {
            return None;
        }
        let input_tokens = prompt.saturating_sub(cache_read.min(prompt));
        let thoughts_in_candidates = thoughts > 0
            && match total_hint {
                Some(t) if t > 0 => t == prompt.saturating_add(candidates),
                _ => false,
            };
        let (output_tokens, reasoning_tokens) = if thoughts_in_candidates {
            let r = thoughts.min(candidates);
            (candidates.saturating_sub(r), r)
        } else {
            (candidates, thoughts)
        };
        let parsed = AuthoritativeUsage {
            input_tokens,
            cached_input_tokens: cache_read,
            output_tokens,
            reasoning_tokens,
        };
        return (parsed.total() > 0).then_some(parsed);
    }

    // 2. Anthropic / OpenAI / Qoder standard usage object
    let raw_input = [
        "input_tokens",
        "inputTokens",
        "prompt_tokens",
        "promptTokens",
    ]
    .iter()
    .find_map(|k| obj.get(*k).and_then(value_as_u64))
    .map(|n| sane_tok(Some(n)))
    .unwrap_or(0);

    let raw_output = [
        "output_tokens",
        "outputTokens",
        "completion_tokens",
        "completionTokens",
    ]
    .iter()
    .find_map(|k| obj.get(*k).and_then(value_as_u64))
    .map(|n| sane_tok(Some(n)))
    .unwrap_or(0);

    let cache_read = [
        sane_tok(obj.get("cache_read_input_tokens").and_then(value_as_u64)),
        sane_tok(obj.get("cacheReadInputTokens").and_then(value_as_u64)),
        sane_tok(obj.get("cache_read_tokens").and_then(value_as_u64)),
        sane_tok(
            obj.get("prompt_tokens_details")
                .and_then(Value::as_object)
                .and_then(|d| d.get("cached_tokens"))
                .and_then(value_as_u64),
        ),
        sane_tok(
            obj.get("input_tokens_details")
                .and_then(Value::as_object)
                .and_then(|d| d.get("cached_tokens"))
                .and_then(value_as_u64),
        ),
        sane_tok(obj.get("prompt_cache_hit_tokens").and_then(value_as_u64)),
    ]
    .into_iter()
    .find(|&n| n > 0)
    .unwrap_or(0);

    let cache_write_nested = obj
        .get("cache_creation")
        .and_then(Value::as_object)
        .map(|cc| {
            let w5 = sane_tok(cc.get("ephemeral_5m_input_tokens").and_then(value_as_u64));
            let w1 = sane_tok(cc.get("ephemeral_1h_input_tokens").and_then(value_as_u64));
            w5.saturating_add(w1)
        })
        .unwrap_or(0);

    let cache_write_top = [
        sane_tok(
            obj.get("cache_creation_input_tokens")
                .and_then(value_as_u64),
        ),
        sane_tok(obj.get("cacheCreationInputTokens").and_then(value_as_u64)),
        sane_tok(obj.get("cache_write_tokens").and_then(value_as_u64)),
        sane_tok(obj.get("prompt_cache_write_tokens").and_then(value_as_u64)),
    ]
    .into_iter()
    .find(|&n| n > 0)
    .unwrap_or(0);
    let cache_write = cache_write_top.max(cache_write_nested);

    let raw_reasoning = [
        sane_tok(
            obj.get("output_tokens_details")
                .and_then(Value::as_object)
                .and_then(|d| d.get("reasoning_tokens"))
                .and_then(value_as_u64),
        ),
        sane_tok(
            obj.get("completion_tokens_details")
                .and_then(Value::as_object)
                .and_then(|d| d.get("reasoning_tokens"))
                .and_then(value_as_u64),
        ),
        sane_tok(obj.get("reasoning_tokens").and_then(value_as_u64)),
        sane_tok(obj.get("reasoningTokens").and_then(value_as_u64)),
        sane_tok(obj.get("thinking_tokens").and_then(value_as_u64)),
    ]
    .into_iter()
    .find(|&n| n > 0)
    .unwrap_or(0);

    let is_inclusive_input = obj.contains_key("prompt_tokens")
        || obj.contains_key("prompt_tokens_details")
        || obj.contains_key("prompt_cache_hit_tokens")
        || obj.contains_key("prompt_cache_miss_tokens");

    let net_input = if is_inclusive_input {
        raw_input.saturating_sub(cache_read.saturating_add(cache_write))
    } else {
        raw_input
    };
    let input_tokens = net_input.saturating_add(cache_write);
    let reasoning_tokens = raw_reasoning.min(raw_output);
    let output_tokens = raw_output.saturating_sub(reasoning_tokens);

    let parsed = AuthoritativeUsage {
        input_tokens,
        cached_input_tokens: cache_read,
        output_tokens,
        reasoning_tokens,
    };
    (parsed.total() > 0).then_some(parsed)
}

pub(crate) fn qoder_record_wins(candidate: &QoderUsageRecord, existing: &QoderUsageRecord) -> bool {
    let new_combined_out = candidate
        .output_tokens
        .saturating_add(candidate.reasoning_tokens);
    let old_combined_out = existing
        .output_tokens
        .saturating_add(existing.reasoning_tokens);
    new_combined_out > old_combined_out
        || (new_combined_out == old_combined_out && candidate.total_tokens > existing.total_tokens)
}

struct AssembledQoderTurn {
    dedup_key: Option<String>,
    ts_ms: i64,
    local_date: NaiveDate,
    model: String,
    authoritative: Option<AuthoritativeUsage>,
    context_bytes_at_turn: usize,
    output_bytes: usize,
    reasoning_bytes: usize,
}

impl AssembledQoderTurn {
    fn into_record(self) -> Option<(Option<String>, i64, QoderUsageRecord)> {
        let (input_tokens, cached_input_tokens, output_tokens, reasoning_tokens) =
            if let Some(auth) = self.authoritative {
                (
                    auth.input_tokens,
                    auth.cached_input_tokens,
                    auth.output_tokens,
                    auth.reasoning_tokens,
                )
            } else {
                let est_in = estimate_tokens_from_bytes(self.context_bytes_at_turn);
                let est_out = estimate_tokens_from_bytes(self.output_bytes);
                let est_reason = estimate_tokens_from_bytes(self.reasoning_bytes);
                (est_in, 0, est_out, est_reason)
            };

        let total_tokens = input_tokens
            .saturating_add(cached_input_tokens)
            .saturating_add(output_tokens)
            .saturating_add(reasoning_tokens);
        if total_tokens == 0 {
            return None;
        }

        Some((
            self.dedup_key,
            self.ts_ms,
            QoderUsageRecord {
                local_date: self.local_date,
                model: self.model,
                input_tokens,
                cached_input_tokens,
                output_tokens,
                reasoning_tokens,
                total_tokens,
                turns: 1,
            },
        ))
    }
}

/// Core per-file parser for Qoder & Qoder CN JSONL transcripts, returning
/// `(dedup_key, ts_ms, QoderUsageRecord)` records for both incremental token indexing and
/// per-request telemetry.
pub(crate) fn parse_qoder_jsonl_file_with_ts(
    path: &Path,
    cutoff_date: Option<NaiveDate>,
    cutoff_ms: Option<i64>,
    ledger: &QoderMigrationLedger,
) -> Vec<(Option<String>, i64, QoderUsageRecord)> {
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    let migration_import = ledger.lookup_for_path(path);
    let fallback_ts_ms = fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|st| st.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(|| Utc::now().timestamp_millis());

    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut raw_line = Vec::new();

    let mut current_model = DEFAULT_MODEL_NAME.to_string();
    let mut accumulated_context_bytes: usize = 0;
    let mut emitted_message_lines: usize = 0;
    let mut exited_migration_prefix = migration_import.is_none();

    let mut turns: Vec<AssembledQoderTurn> = Vec::new();
    let mut turn_idx_by_key: HashMap<String, usize> = HashMap::new();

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
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(obj) = v.as_object() else {
            continue;
        };

        let entry_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
        let ts_ms = obj
            .get("timestamp")
            .or_else(|| obj.get("ts"))
            .or_else(|| obj.get("createdAt"))
            .and_then(parse_timestamp_ms);

        // Always keep track of runtime-config model hints even inside migrated prefix.
        if entry_type == "runtime-config" {
            if let Some(m) = non_empty_str(obj.get("model")).map(normalize_qoder_model) {
                if !m.is_empty() {
                    current_model = m;
                }
            }
            continue;
        }

        // Skip API error stub lines (no inference usage occurred).
        if obj
            .get("isApiErrorMessage")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }

        let is_msg_line = entry_type == "user" || entry_type == "assistant";
        if is_msg_line {
            emitted_message_lines = emitted_message_lines.saturating_add(1);
        }

        // Skip imported external-client prefix lines recorded in Qoder Desktop's
        // `sessionMigration.sqlite`, while preserving any native Qoder turns appended after import.
        if !exited_migration_prefix {
            if let Some(import) = migration_import {
                let past_timestamp = import.imported_at_ms > 0
                    && ts_ms.is_some_and(|t| t > import.imported_at_ms.saturating_add(60_000));
                let past_count =
                    import.emitted_line_count > 0 && emitted_message_lines > import.emitted_line_count;
                if past_timestamp || past_count {
                    exited_migration_prefix = true;
                } else {
                    // Still accumulate context bytes so native Qoder turns appended later
                    // have realistic prompt context size.
                    if let Some(msg) = obj.get("message").and_then(Value::as_object) {
                        let (reg, reason) = count_content_bytes(msg.get("content"));
                        accumulated_context_bytes = accumulated_context_bytes
                            .saturating_add(reg)
                            .saturating_add(reason)
                            .min(MAX_ESTIMATED_CONTEXT_BYTES);
                    }
                    continue;
                }
            }
        }

        match entry_type {
            "user" => {
                if let Some(msg) = obj.get("message").and_then(Value::as_object) {
                    let (reg, reason) = count_content_bytes(msg.get("content"));
                    accumulated_context_bytes = accumulated_context_bytes
                        .saturating_add(reg)
                        .saturating_add(reason)
                        .min(MAX_ESTIMATED_CONTEXT_BYTES);
                } else {
                    let (reg, reason) = count_content_bytes(obj.get("content"));
                    accumulated_context_bytes = accumulated_context_bytes
                        .saturating_add(reg)
                        .saturating_add(reason)
                        .min(MAX_ESTIMATED_CONTEXT_BYTES);
                }
            }
            "summary" | "compaction" => {
                let summary_len = obj
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(str::len)
                    .unwrap_or(0);
                accumulated_context_bytes = summary_len.min(MAX_ESTIMATED_CONTEXT_BYTES);
            }
            "system" => {
                if obj.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
                    let post_tokens = obj
                        .get("compact_metadata")
                        .or_else(|| obj.get("compactMetadata"))
                        .and_then(Value::as_object)
                        .and_then(|meta| {
                            meta.get("post_tokens")
                                .or_else(|| meta.get("postTokens"))
                                .and_then(Value::as_u64)
                        })
                        .unwrap_or(0);
                    accumulated_context_bytes = (post_tokens as usize)
                        .saturating_mul(4)
                        .min(MAX_ESTIMATED_CONTEXT_BYTES);
                }
            }
            "assistant" => {
                let msg = obj.get("message").and_then(Value::as_object);
                let line_model = msg
                    .and_then(|m| non_empty_str(m.get("model")))
                    .or_else(|| non_empty_str(obj.get("model")))
                    .map(normalize_qoder_model)
                    .filter(|s| !s.is_empty());
                if let Some(ref m) = line_model {
                    current_model = m.clone();
                }

                let usage_val = msg
                    .and_then(|m| m.get("usage"))
                    .filter(|u| !u.is_null())
                    .or_else(|| obj.get("usage").filter(|u| !u.is_null()));
                let auth_usage = usage_val.and_then(extract_authoritative_usage);

                let (out_bytes, reason_bytes) =
                    count_content_bytes(msg.and_then(|m| m.get("content")).or_else(|| obj.get("content")));

                // Skip empty assistant shells that carry neither authoritative usage nor content.
                if auth_usage.is_none() && out_bytes == 0 && reason_bytes == 0 {
                    continue;
                }

                let effective_ts = ts_ms.unwrap_or(fallback_ts_ms);
                let Some(local_date) = Utc
                    .timestamp_millis_opt(effective_ts)
                    .single()
                    .map(|dt: DateTime<Utc>| dt.with_timezone(&Local).date_naive())
                else {
                    continue;
                };

                // Turn grouping key: Qoder splits thinking / text / tool_use chunks across multiple
                // `assistant` lines sharing the same `message.id` or `requestTokenAnchor.requestId`.
                let req_anchor_id = obj
                    .get("requestTokenAnchor")
                    .and_then(Value::as_object)
                    .and_then(|a| non_empty_str(a.get("requestId")));
                let usage_req_id = usage_val
                    .and_then(Value::as_object)
                    .and_then(|u| non_empty_str(u.get("request_id")));
                let msg_id = msg.and_then(|m| non_empty_str(m.get("id")));
                let uuid = non_empty_str(obj.get("uuid"));

                let dedup_key = msg_id
                    .or(req_anchor_id)
                    .or(usage_req_id)
                    .or(uuid)
                    .map(str::to_string);

                let model_for_turn = line_model.unwrap_or_else(|| current_model.clone());

                if let Some(ref key) = dedup_key {
                    if let Some(&idx) = turn_idx_by_key.get(key) {
                        let turn = &mut turns[idx];
                        if effective_ts > turn.ts_ms {
                            turn.ts_ms = effective_ts;
                            turn.local_date = local_date;
                        }
                        if turn.model == DEFAULT_MODEL_NAME && model_for_turn != DEFAULT_MODEL_NAME {
                            turn.model = model_for_turn;
                        }
                        if let Some(auth) = auth_usage {
                            match turn.authoritative.as_mut() {
                                Some(existing) => existing.merge_max(&auth),
                                None => turn.authoritative = Some(auth),
                            }
                        }
                        turn.output_bytes = turn.output_bytes.saturating_add(out_bytes);
                        turn.reasoning_bytes = turn.reasoning_bytes.saturating_add(reason_bytes);
                    } else {
                        turn_idx_by_key.insert(key.clone(), turns.len());
                        turns.push(AssembledQoderTurn {
                            dedup_key: Some(key.clone()),
                            ts_ms: effective_ts,
                            local_date,
                            model: model_for_turn,
                            authoritative: auth_usage,
                            context_bytes_at_turn: accumulated_context_bytes,
                            output_bytes: out_bytes,
                            reasoning_bytes: reason_bytes,
                        });
                    }
                } else {
                    turns.push(AssembledQoderTurn {
                        dedup_key: None,
                        ts_ms: effective_ts,
                        local_date,
                        model: model_for_turn,
                        authoritative: auth_usage,
                        context_bytes_at_turn: accumulated_context_bytes,
                        output_bytes: out_bytes,
                        reasoning_bytes: reason_bytes,
                    });
                }

                // Append assistant output into accumulated context for subsequent turns in this session.
                accumulated_context_bytes = accumulated_context_bytes
                    .saturating_add(out_bytes)
                    .min(MAX_ESTIMATED_CONTEXT_BYTES);
            }
            _ => {}
        }
    }

    let mut out = Vec::with_capacity(turns.len());
    for turn in turns {
        if let Some(min_date) = cutoff_date {
            if turn.local_date < min_date {
                continue;
            }
        }
        if let Some(min_ms) = cutoff_ms {
            if turn.ts_ms < min_ms {
                continue;
            }
        }
        if let Some(rec) = turn.into_record() {
            out.push(rec);
        }
    }
    out
}

pub(crate) fn parse_qoder_jsonl_file(
    path: &Path,
    cutoff_date: NaiveDate,
    ledger: &QoderMigrationLedger,
) -> Vec<(Option<String>, QoderUsageRecord)> {
    parse_qoder_jsonl_file_with_ts(path, Some(cutoff_date), None, ledger)
        .into_iter()
        .map(|(id, _ts, rec)| (id, rec))
        .collect()
}

/// Collapse `<project>/<sessionId>.jsonl` and `<project>/<sessionId>/subagents/agent-*.jsonl`
/// into a single logical session key.
pub(crate) fn qoder_session_key(path: &Path) -> PathBuf {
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
    migration_dbs: &[PathBuf],
    cutoff_date: NaiveDate,
    cutoff_mtime: SystemTime,
) -> (u64, Vec<QoderUsageRecord>) {
    let files = collect_qoder_jsonl_candidates(roots, cutoff_mtime);
    if files.is_empty() {
        return (0, Vec::new());
    }
    let ledger = QoderMigrationLedger::load(migration_dbs);

    let mut seen_sessions: HashSet<PathBuf> = HashSet::new();
    let mut records: Vec<QoderUsageRecord> = Vec::new();
    let mut id_to_idx: HashMap<String, usize> = HashMap::new();

    for path in files {
        let parsed = parse_qoder_jsonl_file(&path, cutoff_date, &ledger);
        let mut file_has_usage = false;
        for (msg_id, record) in parsed {
            if let Some(id) = msg_id {
                if let Some(&idx) = id_to_idx.get(&id) {
                    if qoder_record_wins(&record, &records[idx]) {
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
            seen_sessions.insert(qoder_session_key(&path));
        }
    }

    (seen_sessions.len() as u64, records)
}

pub fn scan_local_usage(
    cutoff_date: NaiveDate,
    cutoff_mtime: SystemTime,
) -> (u64, Vec<QoderUsageRecord>) {
    let roots = default_qoder_projects_dirs();
    let dbs = default_qoder_migration_dbs();
    scan_local_usage_in_dirs(&roots, &dbs, cutoff_date, cutoff_mtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_test_dir(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "vibebar-qoder-test-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_authoritative_qoder_cn_usage_with_cache_and_subagents() {
        let dir = temp_test_dir("auth");
        let proj = dir.join(".qoder-cn/projects/demo");
        let sub = proj.join("sess-1/subagents");
        fs::create_dir_all(&sub).unwrap();

        let ts = Utc::now().to_rfc3339();
        let main_file = proj.join("sess-1.jsonl");
        let main_content = format!(
            concat!(
                r#"{{"type":"assistant","uuid":"u1","timestamp":"{ts}","message":{{"id":"msg_1","role":"assistant","model":"qoder-cn/qwen3.8-max","content":[{{"type":"text","text":"hi"}}],"usage":{{"input_tokens":1200,"cache_creation_input_tokens":300,"cache_read_input_tokens":4500,"output_tokens":500}}}}}}"#,
                "\n",
                r#"{{"type":"assistant","uuid":"u2","timestamp":"{ts}","message":{{"id":"msg_1","role":"assistant","model":"qoder-cn/qwen3.8-max","content":[{{"type":"text","text":"hi done"}}],"usage":{{"input_tokens":1200,"cache_creation_input_tokens":300,"cache_read_input_tokens":4500,"output_tokens":800}}}}}}"#,
                "\n"
            ),
            ts = ts
        );
        fs::write(&main_file, main_content).unwrap();

        let sub_file = sub.join("agent-a.jsonl");
        let sub_content = format!(
            r#"{{"type":"assistant","uuid":"u3","timestamp":"{ts}","message":{{"id":"msg_sub_1","role":"assistant","model":"claude-sonnet-4-5","content":[{{"type":"text","text":"sub"}}],"usage":{{"input_tokens":400,"cache_creation_input_tokens":100,"cache_read_input_tokens":1000,"output_tokens":200}}}}}}"#,
            ts = ts
        );
        fs::write(&sub_file, sub_content).unwrap();

        let cutoff_date = Local::now().date_naive() - chrono::Duration::days(7);
        let cutoff_mtime = SystemTime::now() - Duration::from_secs(3600);
        let (sessions, records) =
            scan_local_usage_in_dirs(&[dir.join(".qoder-cn/projects")], &[], cutoff_date, cutoff_mtime);

        assert_eq!(sessions, 1, "main + subagent must collapse to 1 session");
        assert_eq!(records.len(), 2);

        let main_rec = records.iter().find(|r| r.model == "qwen3.8-max").unwrap();
        assert_eq!(main_rec.input_tokens, 1500); // 1200 + 300 cache_creation
        assert_eq!(main_rec.cached_input_tokens, 4500);
        assert_eq!(main_rec.output_tokens, 800);
        assert_eq!(main_rec.total_tokens, 6800);

        let sub_rec = records
            .iter()
            .find(|r| r.model == "claude-sonnet-4-5")
            .unwrap();
        assert_eq!(sub_rec.input_tokens, 500);
        assert_eq!(sub_rec.cached_input_tokens, 1000);
        assert_eq!(sub_rec.output_tokens, 200);
        assert_eq!(sub_rec.total_tokens, 1700);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn falls_back_to_content_estimation_when_qoder_scrubs_managed_usage_to_zero() {
        let dir = temp_test_dir("scrubbed");
        let proj = dir.join(".qoder-cn/projects/managed");
        fs::create_dir_all(&proj).unwrap();

        let ts = Utc::now().to_rfc3339();
        let prompt = "a".repeat(400); // 100 est input tokens
        let thinking = "b".repeat(200); // 50 est reasoning tokens
        let reply = "c".repeat(600); // 150 est output tokens
        let file = proj.join("sess-scrub.jsonl");
        let content = format!(
            concat!(
                r#"{{"type":"runtime-config","model":"lmodel"}}"#,
                "\n",
                r#"{{"type":"user","uuid":"u-1","timestamp":"{ts}","message":{{"role":"user","content":"{prompt}"}}}}"#,
                "\n",
                r#"{{"type":"assistant","uuid":"a-1","timestamp":"{ts}","requestTokenAnchor":{{"requestId":"req-1"}},"message":{{"id":"msg-1","role":"assistant","model":"lmodel","content":[{{"type":"thinking","thinking":"{thinking}"}}]}}}}"#,
                "\n",
                r#"{{"type":"assistant","uuid":"a-2","timestamp":"{ts}","requestTokenAnchor":{{"requestId":"req-1"}},"message":{{"id":"msg-1","role":"assistant","model":"lmodel","content":[{{"type":"text","text":"{reply}"}}],"usage":{{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"credits":12.5,"billable":true}}}}}}"#,
                "\n"
            ),
            ts = ts,
            prompt = prompt,
            thinking = thinking,
            reply = reply
        );
        fs::write(&file, content).unwrap();

        let cutoff_date = Local::now().date_naive() - chrono::Duration::days(7);
        let records = parse_qoder_jsonl_file(&file, cutoff_date, &QoderMigrationLedger::default());
        assert_eq!(records.len(), 1, "multi-block assistant turn should merge");
        let (_, rec) = &records[0];
        assert_eq!(rec.model, "lmodel");
        assert_eq!(rec.input_tokens, 100);
        assert_eq!(rec.cached_input_tokens, 0);
        assert_eq!(rec.output_tokens, 150);
        assert_eq!(rec.reasoning_tokens, 50);
        assert_eq!(rec.total_tokens, 300);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skips_migrated_codex_prefix_using_session_migration_sqlite_and_keeps_native_append() {
        let dir = temp_test_dir("migration");
        let proj = dir.join(".qoder/projects/migrated");
        let app_dir = dir.join("com.qoder.app.stable");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&app_dir).unwrap();

        let session_file = proj.join("migrated-sess.jsonl");
        let imported_at_ms = (Utc::now() - chrono::Duration::hours(2)).timestamp_millis();
        let old_ts = (Utc::now() - chrono::Duration::hours(3)).to_rfc3339();
        let new_ts = Utc::now().to_rfc3339();

        // 2 imported message lines (user + assistant from codex) followed by 2 native Qoder lines
        let content = format!(
            concat!(
                r#"{{"type":"user","uuid":"imp-u","timestamp":"{old_ts}","message":{{"role":"user","content":"imported codex prompt text that should be skipped"}}}}"#,
                "\n",
                r#"{{"type":"assistant","uuid":"imp-a","timestamp":"{old_ts}","message":{{"id":"imp_msg","role":"assistant","model":"auto","content":[{{"type":"text","text":"imported codex reply that must NOT be double counted"}}]}}}}"#,
                "\n",
                r#"{{"type":"user","uuid":"nat-u","timestamp":"{new_ts}","message":{{"role":"user","content":"native follow-up"}}}}"#,
                "\n",
                r#"{{"type":"assistant","uuid":"nat-a","timestamp":"{new_ts}","message":{{"id":"nat_msg","role":"assistant","model":"cmodel","content":[{{"type":"text","text":"native qoder reply"}}],"usage":{{"input_tokens":900,"output_tokens":300,"cache_read_input_tokens":100,"cache_creation_input_tokens":0}}}}}}"#,
                "\n"
            ),
            old_ts = old_ts,
            new_ts = new_ts
        );
        fs::write(&session_file, content).unwrap();

        let db_path = app_dir.join("sessionMigration.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE migration_ledger (
                source_product TEXT NOT NULL,
                source_ref TEXT NOT NULL,
                target_session_id TEXT NOT NULL,
                target_jsonl_path TEXT NOT NULL,
                imported_at INTEGER NOT NULL,
                status TEXT NOT NULL,
                emitted_line_count INTEGER NOT NULL DEFAULT 0
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('codex', 'src-1', 'migrated-sess', ?1, ?2, 'imported', 2)",
            rusqlite::params![session_file.to_string_lossy().as_ref(), imported_at_ms],
        )
        .unwrap();
        drop(conn);

        let cutoff_date = Local::now().date_naive() - chrono::Duration::days(7);
        let cutoff_mtime = SystemTime::now() - Duration::from_secs(3600);
        let (sessions, records) = scan_local_usage_in_dirs(
            &[dir.join(".qoder/projects")],
            &[db_path],
            cutoff_date,
            cutoff_mtime,
        );

        assert_eq!(sessions, 1);
        assert_eq!(records.len(), 1, "imported codex turn must be skipped");
        assert_eq!(records[0].model, "cmodel");
        assert_eq!(records[0].total_tokens, 1300);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_qoder_version_strings() {
        assert_eq!(parse_qoder_version("qodercli 1.1.109\n"), Some("1.1.109".into()));
        assert_eq!(parse_qoder_version("v1.1.79-hotfix.19\n"), Some("1.1.79-hotfix.19".into()));
        assert_eq!(parse_qoder_version(""), None);
    }

    #[test]
    fn qoder_extra_bin_dirs_excludes_ide_entry_and_includes_nested_cli_bins() {
        let dirs_out = qoder_extra_bin_dirs();
        assert!(
            dirs_out.iter().all(|d| d.file_name().and_then(|s| s.to_str()) != Some("entry")),
            "qoder_extra_bin_dirs must never include IDE entry/ dispatcher dirs"
        );
        assert!(
            dirs_out.iter().any(|d| d.ends_with(".qoder-cn/bin/qoderclicn")),
            "expected nested ~/.qoder-cn/bin/qoderclicn install directory"
        );
        assert!(
            dirs_out.iter().any(|d| d.ends_with(".qoder/bin/qodercli")),
            "expected nested ~/.qoder/bin/qodercli install directory"
        );
    }

    #[cfg(unix)]
    #[test]
    fn fetch_qoder_quota_rejects_failing_dispatcher_script() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_test_dir("bad-dispatcher");
        let fake_dispatcher = dir.join("qodercn");
        fs::write(
            &fake_dispatcher,
            "#!/bin/sh\necho 'QoderCN CLI is not installed.'\nexit 127\n",
        )
        .unwrap();
        fs::set_permissions(&fake_dispatcher, fs::Permissions::from_mode(0o755)).unwrap();

        let res = fetch_qoder_quota(
            Some(fake_dispatcher.to_string_lossy().as_ref()),
            Duration::from_secs(3),
        );
        assert!(
            res.is_err(),
            "failing --version probe on dispatcher/broken binary must return Err, not fake Ok"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_ledger_ignores_emptyhistory_and_compact_boundary_resets_context() {
        let dir = temp_test_dir("emptyhistory-compact");
        let proj = dir.join(".qoder/projects/proj-c");
        fs::create_dir_all(&proj).unwrap();

        let now = Utc::now();
        let ts = now.to_rfc3339();
        let imported_at_ms = now.timestamp_millis();

        let big_user = "x".repeat(4000); // ~1000 estimated input tokens if not compacted
        let file = proj.join("sess-compact.jsonl");
        let body = format!(
            concat!(
                r#"{{"type":"user","uuid":"u1","timestamp":"{ts}","message":{{"role":"user","content":"{big_user}"}}}}"#,
                "\n",
                r#"{{"type":"system","subtype":"compact_boundary","uuid":"cb1","timestamp":"{ts}","compactMetadata":{{"postTokens":50}}}}"#,
                "\n",
                r#"{{"type":"assistant","uuid":"a1","timestamp":"{ts}","message":{{"id":"m1","role":"assistant","model":"auto","content":[{{"type":"text","text":"short answer"}}],"usage":{{"input_tokens":0,"output_tokens":0}}}}}}"#,
                "\n"
            ),
            ts = ts,
            big_user = big_user
        );
        fs::write(&file, body).unwrap();

        let db_path = dir.join("sessionMigration.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE migration_ledger (
                source_product TEXT NOT NULL,
                source_ref TEXT NOT NULL,
                target_session_id TEXT NOT NULL,
                target_jsonl_path TEXT NOT NULL,
                imported_at INTEGER NOT NULL,
                status TEXT NOT NULL,
                emitted_line_count INTEGER NOT NULL DEFAULT 0
            )",
            [],
        )
        .unwrap();
        // `emptyHistory` is a real Qoder Desktop status for empty sessions and must NOT suppress native turns.
        conn.execute(
            "INSERT INTO migration_ledger VALUES ('codex', 's-empty', 'sess-compact', ?1, ?2, 'emptyHistory', 0)",
            rusqlite::params![file.to_string_lossy().as_ref(), imported_at_ms],
        )
        .unwrap();
        drop(conn);

        let ledger = QoderMigrationLedger::try_load(&[db_path]).expect("try_load should succeed");
        assert!(
            ledger.entry_fingerprint(&file).is_none(),
            "emptyHistory rows must be ignored by QoderMigrationLedger"
        );

        let cutoff_date = Local::now().date_naive() - chrono::Duration::days(7);
        let records = parse_qoder_jsonl_file(&file, cutoff_date, &ledger);
        assert_eq!(records.len(), 1, "native turn must be counted");
        // After compact_boundary(postTokens=50 -> 200 bytes), estimated input should be ~50 tokens,
        // NOT ~1000 tokens from the 4000-byte pre-compaction user prompt.
        assert!(
            records[0].1.input_tokens <= 60,
            "compact_boundary must reset accumulated_context_bytes (got input_tokens={})",
            records[0].1.input_tokens
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_ledger_try_load_errors_on_corrupt_or_locked_db_and_ok_when_missing() {
        let dir = temp_test_dir("try-load-err");
        let missing = dir.join("does-not-exist.sqlite");
        assert!(QoderMigrationLedger::try_load(&[missing]).unwrap().is_empty());

        // DB without `migration_ledger` table -> Ok(empty)
        let empty_db = dir.join("empty.sqlite");
        {
            let conn = Connection::open(&empty_db).unwrap();
            conn.execute("CREATE TABLE unrelated (id INTEGER)", []).unwrap();
        }
        assert!(QoderMigrationLedger::try_load(&[empty_db]).unwrap().is_empty());

        // Corrupt/non-SQLite file -> Err
        let corrupt = dir.join("corrupt.sqlite");
        fs::write(&corrupt, b"not a valid sqlite file at all").unwrap();
        assert!(
            QoderMigrationLedger::try_load(&[corrupt]).is_err(),
            "corrupt SQLite migration DB must return Err, never silently default to empty"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
