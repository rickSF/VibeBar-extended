//! Official Command Code CLI (`command-code` / `cmdc` / `cmd`) detector & offline local JSONL
//! token scanner.
//!
//! Zero-OAuth / zero-HTTP design:
//! - CLI status & version are verified strictly by invoking the user's unmodified local
//!   `command-code` (or `commandcode` / `cmdc` / Unix `cmd`) binary with `--version` and
//!   `CMD_LOCAL_ONLY=1`, never reading auth tokens or calling provider APIs.
//!   Note: on Windows, `cmd` is the built-in Windows shell and is NEVER probed.
//! - Token analytics is scanned purely offline from `~/.commandcode/projects/<slug>/<session>.jsonl`
//!   (skipping sidecars `*.checkpoints.jsonl` and `*.prompts.jsonl`).
//! - Command Code v3 transcripts form an append-only tree (`id` -> `parentId`):
//!   - `/rewind` moves the active leaf pointer backward without deleting orphaned branches, so we
//!     reconstruct the active branch from the last entry to root (falling back to all entries if a
//!     parent chain is truncated/broken).
//!   - `/fork` and `/clone` copy entries with identical `id` and `timestamp`, which are deduplicated
//!     across files by `id:timestamp_ms`.
//! - Usage accounting matches `command-code` (`toAcpUsage` & `estimateCatalogCostUsd`, Vercel AI SDK
//!   v6 `totalUsage`): `inputTokens` is cache-inclusive (`totalTokens = inputTokens + outputTokens`),
//!   `cacheWriteTokens1h` is a subset of `cacheWriteTokens`, and we normalize cleanly to VibeBar's
//!   4-part sum invariant (`input_tokens = uncached + cache_write`, `cached_input_tokens = cache_read`,
//!   with a safe disjoint fallback if `inputTokens < cacheReadTokens + cacheWriteTokens`).

use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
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
const MAX_SCAN_DEPTH: usize = 5;

pub const COMMANDCODE_LOCAL_SOURCE: &str = "official_commandcode_cli_local";
const DEFAULT_MODEL_NAME: &str = "commandcode-unknown";

#[derive(Debug, Clone)]
pub struct CommandCodeUsageRecord {
    pub local_date: NaiveDate,
    pub model: String,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub turns: u64,
}

#[cfg(not(windows))]
fn looks_like_commandcode_cmd_alias(path: &Path) -> bool {
    if let Ok(canon) = fs::canonicalize(path) {
        let has_pkg_component = canon.components().any(|comp| {
            comp.as_os_str()
                .to_str()
                .map(|s| s.to_ascii_lowercase())
                .is_some_and(|s| {
                    matches!(
                        s.as_str(),
                        "command-code" | "commandcode" | "@commandcode" | "cmdc"
                    )
                })
        });
        if has_pkg_component {
            return true;
        }
    }
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() <= 4096 {
            if let Ok(bytes) = fs::read(path) {
                let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
                if text.contains("command-code") || text.contains("commandcode") {
                    return true;
                }
            }
        }
    }
    false
}

/// Locate the user's official Command Code CLI binary (`command-code`, `commandcode`, `cmdc`, and
/// verified `cmd` symlinks/wrappers on non-Windows Unix only).
pub fn find_commandcode_binary(custom_path: Option<&str>) -> Result<PathBuf, String> {
    if let Some(raw) = custom_path.map(str::trim).filter(|s| !s.is_empty()) {
        let p = expand_tilde(raw);
        if is_executable_file(&p) {
            return Ok(p);
        }
        return Err(format!(
            "Custom command-code path does not exist or is not executable: {}",
            p.display()
        ));
    }

    const PRIMARY_NAMES: &[&str] = &["command-code", "commandcode", "cmdc"];

    for name in PRIMARY_NAMES {
        if let Some(found) = find_in_path(name) {
            return Ok(found);
        }
    }

    let install_dirs = candidate_install_dirs();
    for dir in &install_dirs {
        for name in PRIMARY_NAMES {
            #[cfg(windows)]
            {
                for ext in ["cmd", "exe", "bat"] {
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

    // Only accept bare `cmd` on non-Windows Unix when its canonical target or wrapper script
    // explicitly points to Command Code, avoiding false positives on unrelated `cmd` binaries.
    #[cfg(not(windows))]
    {
        if let Some(found) = find_in_path("cmd") {
            if looks_like_commandcode_cmd_alias(&found) {
                return Ok(found);
            }
        }
        for dir in &install_dirs {
            let p = dir.join("cmd");
            if is_executable_file(&p) && looks_like_commandcode_cmd_alias(&p) {
                return Ok(p);
            }
        }
    }

    Err(
        "Official Command Code CLI (`command-code`) not found. Install via `npm i -g command-code` or set its path in Settings."
            .to_string(),
    )
}

#[cfg(test)]
pub fn parse_commandcode_version(raw: &str) -> Option<String> {
    crate::codebuddy_quota::parse_codebuddy_version(raw)
}

/// Return all local Command Code project session directories to scan
/// (`$COMMAND_CODE_HOME/projects`, `$COMMANDCODE_HOME/projects`, `~/.commandcode/projects`),
/// deduplicated by canonical path.
pub(crate) fn default_commandcode_projects_dirs() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();

    let mut push_root = |base: PathBuf| {
        let projects = base.join("projects");
        let key = fs::canonicalize(&projects).unwrap_or_else(|_| projects.clone());
        if seen.insert(key) {
            roots.push(projects);
        }
    };

    for env_key in ["COMMAND_CODE_HOME", "COMMANDCODE_HOME"] {
        if let Ok(custom_dir) = env::var(env_key) {
            let trimmed = custom_dir.trim();
            if !trimmed.is_empty() {
                push_root(expand_tilde(trimmed));
            }
        }
    }

    if let Some(home) = dirs::home_dir() {
        push_root(home.join(".commandcode"));
    }

    roots
}

fn is_commandcode_session_jsonl(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".jsonl")
        && !lower.ends_with(".checkpoints.jsonl")
        && !lower.ends_with(".prompts.jsonl")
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
        } else if ft.is_file() && is_commandcode_session_jsonl(&path) {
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

pub(crate) fn collect_commandcode_jsonl_candidates(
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

pub fn has_local_commandcode_logs() -> bool {
    let roots = default_commandcode_projects_dirs();
    !collect_commandcode_jsonl_candidates(&roots, SystemTime::UNIX_EPOCH).is_empty()
}

/// Probe the official `command-code` binary locally (zero network, zero OAuth,
/// `CMD_LOCAL_ONLY=1` + `COMMANDCODE_SKIP_UPDATES=1` + `CI=1` + `DO_NOT_TRACK=1` so `--version`
/// never triggers background npm self-updates, IDE extension installs, or stdout update banners)
/// and return a Local Token Mode snapshot.
pub fn fetch_commandcode_quota(
    custom_path: Option<&str>,
    timeout: Duration,
) -> Result<QuotaSnapshot, String> {
    let has_custom = custom_path.map(str::trim).is_some_and(|s| !s.is_empty());
    match find_commandcode_binary(custom_path) {
        Ok(binary) => {
            let binary_display = binary.to_string_lossy().into_owned();
            let Some(cli_version) = probe_cli_version_with_env(
                &binary,
                timeout,
                &[
                    ("CMD_LOCAL_ONLY", "1"),
                    ("COMMANDCODE_SKIP_UPDATES", "1"),
                    ("CI", "1"),
                    ("DO_NOT_TRACK", "1"),
                ],
            ) else {
                return Err(format!(
                    "Command Code CLI failed to execute (`{binary_display} --version`). Verify the installed CLI binary or custom path in Settings."
                ));
            };
            Ok(QuotaSnapshot {
                provider: "commandcode".to_string(),
                source: COMMANDCODE_LOCAL_SOURCE.to_string(),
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
            if !has_custom && has_local_commandcode_logs() {
                return Ok(QuotaSnapshot {
                    provider: "commandcode".to_string(),
                    source: COMMANDCODE_LOCAL_SOURCE.to_string(),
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

fn normalize_commandcode_model(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("unknown") {
        return String::new();
    }
    trimmed.to_string()
}

fn default_configured_model(path: &Path) -> Option<String> {
    // Prefer the sibling `<session>.meta.json` sidecar written by Command Code when present.
    let meta_path = path.with_extension("meta.json");
    if let Ok(raw) = fs::read_to_string(&meta_path) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            if let Some(m) = non_empty_str(val.get("model")).map(normalize_commandcode_model) {
                if !m.is_empty() {
                    return Some(m);
                }
            }
        }
    }
    // Walk up from `<base>/projects/<slug>/<session>.jsonl` to `<base>` and read `settings.json`
    // or `config.json` if present (pure local read-only fallback).
    let base = path.parent()?.parent()?.parent()?;
    for name in ["settings.json", "config.json"] {
        let cfg = base.join(name);
        let Ok(raw) = fs::read_to_string(&cfg) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(m) = non_empty_str(val.get("model")).map(normalize_commandcode_model) {
            if !m.is_empty() {
                return Some(m);
            }
        }
    }
    None
}

/// Normalize a Command Code `usage` object into VibeBar's 4-part invariant:
/// `(input_tokens, cached_input_tokens, output_tokens, reasoning_tokens)`.
///
/// Verified against `command-code` `toAcpUsage` & `estimateCatalogCostUsd` (Vercel AI SDK v6):
/// - `inputTokens` includes `cacheReadTokens` and `cacheWriteTokens`
///   (`totalTokens = inputTokens + outputTokens`).
/// - `cacheWriteTokens1h` is a subset of `cacheWriteTokens`.
/// - When `raw_input >= cache_read + cache_write`, `input_tokens = raw_input - cache_read`
///   (equals `net_uncached + cache_write`) and `cached_input_tokens = cache_read`, avoiding double
///   counting. If a custom provider ever emits disjoint counts (`raw_input < cache_read + cache_write`),
///   we safely treat `raw_input` as uncached and add `cache_write`.
fn extract_commandcode_usage(usage: &Value) -> Option<(u64, u64, u64, u64)> {
    let obj = usage.as_object()?;
    let inp_opt = obj
        .get("inputTokens")
        .or_else(|| obj.get("input_tokens"))
        .and_then(value_as_u64);
    let out_opt = obj
        .get("outputTokens")
        .or_else(|| obj.get("output_tokens"))
        .and_then(value_as_u64);
    let cr_opt = obj
        .get("cacheReadTokens")
        .or_else(|| obj.get("cache_read_tokens"))
        .or_else(|| obj.get("cache_read_input_tokens"))
        .and_then(value_as_u64);
    let cw_opt = obj
        .get("cacheWriteTokens")
        .or_else(|| obj.get("cache_write_tokens"))
        .or_else(|| obj.get("cache_creation_input_tokens"))
        .and_then(value_as_u64);
    let cw1h_opt = obj
        .get("cacheWriteTokens1h")
        .or_else(|| obj.get("cache_write_tokens_1h"))
        .and_then(value_as_u64);
    let reason_opt = obj
        .get("reasoningTokens")
        .or_else(|| obj.get("reasoning_tokens"))
        .and_then(value_as_u64);

    if inp_opt.is_none()
        && out_opt.is_none()
        && cr_opt.is_none()
        && cw_opt.is_none()
        && cw1h_opt.is_none()
        && reason_opt.is_none()
    {
        return None;
    }

    let raw_input = sane_tok(inp_opt);
    let raw_output = sane_tok(out_opt);
    let cache_read = sane_tok(cr_opt);
    let cache_write = sane_tok(cw_opt).max(sane_tok(cw1h_opt));
    let raw_reasoning = sane_tok(reason_opt);

    let input_tokens = if raw_input >= cache_read.saturating_add(cache_write) {
        // Inclusive inputTokens (standard Vercel AI SDK v6 in Command Code):
        // net_uncached = raw_input - cache_read - cache_write;
        // input_tokens = net_uncached + cache_write = raw_input - cache_read.
        raw_input.saturating_sub(cache_read)
    } else {
        // Disjoint fallback: raw_input is already net uncached.
        raw_input.saturating_add(cache_write)
    };
    let reasoning_tokens = raw_reasoning.min(raw_output);
    let output_tokens = raw_output.saturating_sub(reasoning_tokens);

    let total = input_tokens
        .saturating_add(cache_read)
        .saturating_add(output_tokens)
        .saturating_add(reasoning_tokens);
    if total == 0 {
        return None;
    }

    Some((input_tokens, cache_read, output_tokens, reasoning_tokens))
}

pub(crate) fn commandcode_record_wins(
    candidate: &CommandCodeUsageRecord,
    existing: &CommandCodeUsageRecord,
) -> bool {
    let new_out = candidate
        .output_tokens
        .saturating_add(candidate.reasoning_tokens);
    let old_out = existing
        .output_tokens
        .saturating_add(existing.reasoning_tokens);
    new_out > old_out || (new_out == old_out && candidate.total_tokens > existing.total_tokens)
}

/// Reconstruct the active branch from `last_entry_id` back to a root (`None`).
/// Returns `Some(active_set)` only if the chain cleanly reaches a root without missing ancestors;
/// returns `None` when the tree is incomplete/broken so we never silently drop valid entries.
fn resolve_active_branch(
    parent_map: &HashMap<String, Option<String>>,
    last_entry_id: Option<&str>,
) -> Option<HashSet<String>> {
    let mut current = last_entry_id?.to_string();
    let mut active = HashSet::new();
    loop {
        if !active.insert(current.clone()) {
            // Cycle detected — treat chain as broken and disable branch filtering.
            return None;
        }
        match parent_map.get(&current) {
            Some(Some(parent_id)) => current = parent_id.clone(),
            Some(None) => return Some(active),
            None => return None,
        }
    }
}

/// Resolve the effective model for `entry_id` by walking `id -> parentId` up to the root so that
/// `model_change` entries on abandoned `/rewind` branches cannot leak into later active branches.
fn resolve_ancestor_model(
    entry_id: &str,
    parent_map: &HashMap<String, Option<String>>,
    node_model: &HashMap<String, String>,
    fallback_model: &str,
) -> String {
    let mut visited = HashSet::new();
    let mut current = Some(entry_id);
    while let Some(id) = current {
        if !visited.insert(id) {
            break;
        }
        if let Some(m) = node_model.get(id) {
            return m.clone();
        }
        current = parent_map.get(id).and_then(|p| p.as_deref());
    }
    fallback_model.to_string()
}

struct PendingEntryRecord {
    entry_id: Option<String>,
    dedup_key: Option<String>,
    ts_ms: i64,
    record: CommandCodeUsageRecord,
}

/// Parse a single Command Code v3 JSONL session file into active-branch records with timestamps.
pub(crate) fn parse_commandcode_jsonl_file_with_ts(
    path: &Path,
    cutoff_date: Option<NaiveDate>,
    cutoff_ms: Option<i64>,
) -> Vec<(Option<String>, i64, CommandCodeUsageRecord)> {
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    let fallback_ts_ms = fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|st| st.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or_else(|| Utc::now().timestamp_millis());
    let fallback_model = default_configured_model(path).unwrap_or_else(|| DEFAULT_MODEL_NAME.to_string());

    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut raw_line = Vec::new();

    let mut linear_model = fallback_model.clone();
    let mut parent_map: HashMap<String, Option<String>> = HashMap::new();
    let mut node_model: HashMap<String, String> = HashMap::new();
    let mut last_entry_id: Option<String> = None;
    let mut pending: Vec<PendingEntryRecord> = Vec::new();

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

        let record_type = obj.get("type").and_then(Value::as_str);
        if record_type == Some("session") {
            continue;
        }

        // Record tree edge for `/rewind` active-branch filtering and ancestor model inheritance.
        let entry_id = non_empty_str(obj.get("id")).map(str::to_string);
        if let Some(ref id) = entry_id {
            let parent = non_empty_str(obj.get("parentId")).map(str::to_string);
            parent_map.insert(id.clone(), parent);
            last_entry_id = Some(id.clone());
        }

        let msg_obj = obj.get("message").and_then(Value::as_object);
        if let Some(m) = non_empty_str(obj.get("model"))
            .or_else(|| msg_obj.and_then(|m| non_empty_str(m.get("model"))))
            .map(normalize_commandcode_model)
            .filter(|m| !m.is_empty())
        {
            linear_model = m.clone();
            if let Some(ref id) = entry_id {
                node_model.insert(id.clone(), m);
            }
        }

        if record_type == Some("model_change") {
            continue;
        }

        let role = msg_obj
            .and_then(|m| non_empty_str(m.get("role")))
            .or_else(|| non_empty_str(obj.get("role")));
        if role != Some("assistant") {
            continue;
        }

        let usage_val = obj
            .get("usage")
            .filter(|u| !u.is_null())
            .or_else(|| msg_obj.and_then(|m| m.get("usage")).filter(|u| !u.is_null()));
        let Some((input_tokens, cached_input_tokens, output_tokens, reasoning_tokens)) =
            usage_val.and_then(extract_commandcode_usage)
        else {
            continue;
        };

        let ts_ms = obj
            .get("timestamp")
            .and_then(parse_timestamp_ms)
            .unwrap_or(fallback_ts_ms);
        let Some(local_date) = Utc
            .timestamp_millis_opt(ts_ms)
            .single()
            .map(|dt: DateTime<Utc>| dt.with_timezone(&Local).date_naive())
        else {
            continue;
        };

        let total_tokens = input_tokens
            .saturating_add(cached_input_tokens)
            .saturating_add(output_tokens)
            .saturating_add(reasoning_tokens);
        if total_tokens == 0 {
            continue;
        }

        let dedup_key = entry_id
            .as_ref()
            .map(|id| format!("{id}:{ts_ms}"));

        pending.push(PendingEntryRecord {
            entry_id,
            dedup_key,
            ts_ms,
            record: CommandCodeUsageRecord {
                local_date,
                model: linear_model.clone(),
                input_tokens,
                cached_input_tokens,
                output_tokens,
                reasoning_tokens,
                total_tokens,
                turns: 1,
            },
        });
    }

    let active_branch = resolve_active_branch(&parent_map, last_entry_id.as_deref());

    let mut out = Vec::with_capacity(pending.len());
    for mut item in pending {
        if let (Some(ref active), Some(ref eid)) = (&active_branch, &item.entry_id) {
            if !active.contains(eid) {
                continue;
            }
        }
        // Resolve model along the `id -> parentId` ancestor chain so model changes on abandoned
        // `/rewind` branches never pollute later active branches.
        if let Some(ref eid) = item.entry_id {
            item.record.model = resolve_ancestor_model(
                eid,
                &parent_map,
                &node_model,
                &fallback_model,
            );
        }
        if let Some(min_date) = cutoff_date {
            if item.record.local_date < min_date {
                continue;
            }
        }
        if let Some(min_ms) = cutoff_ms {
            if item.ts_ms < min_ms {
                continue;
            }
        }
        out.push((item.dedup_key, item.ts_ms, item.record));
    }

    out
}

pub(crate) fn parse_commandcode_jsonl_file(
    path: &Path,
    cutoff_date: NaiveDate,
) -> Vec<(Option<String>, CommandCodeUsageRecord)> {
    parse_commandcode_jsonl_file_with_ts(path, Some(cutoff_date), None)
        .into_iter()
        .map(|(id, _ts, rec)| (id, rec))
        .collect()
}

pub fn scan_local_usage_in_dirs(
    roots: &[PathBuf],
    cutoff_date: NaiveDate,
    cutoff_mtime: SystemTime,
) -> (u64, Vec<CommandCodeUsageRecord>) {
    let files = collect_commandcode_jsonl_candidates(roots, cutoff_mtime);
    if files.is_empty() {
        return (0, Vec::new());
    }

    let mut sessions_counted: u64 = 0;
    let mut records: Vec<CommandCodeUsageRecord> = Vec::new();
    let mut id_to_idx: HashMap<String, usize> = HashMap::new();

    for path in files {
        let parsed = parse_commandcode_jsonl_file(&path, cutoff_date);
        let mut file_has_usage = false;
        for (dedup_id, record) in parsed {
            if let Some(id) = dedup_id {
                if let Some(&idx) = id_to_idx.get(&id) {
                    if commandcode_record_wins(&record, &records[idx]) {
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
            sessions_counted += 1;
        }
    }

    (sessions_counted, records)
}

pub fn scan_local_usage(
    cutoff_date: NaiveDate,
    cutoff_mtime: SystemTime,
) -> (u64, Vec<CommandCodeUsageRecord>) {
    let roots = default_commandcode_projects_dirs();
    scan_local_usage_in_dirs(&roots, cutoff_date, cutoff_mtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_test_dir(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "vibebar-commandcode-test-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_v3_transcript_inclusive_usage_and_ignores_sidecars() {
        let dir = temp_test_dir("v3");
        let proj = dir.join(".commandcode/projects/my-repo");
        fs::create_dir_all(&proj).unwrap();

        let ts = Utc::now().to_rfc3339();
        let sess = proj.join("sess-1.jsonl");
        let content = format!(
            concat!(
                r#"{{"type":"session","version":3,"id":"sess-1","timestamp":"{ts}","cwd":"/work/my-repo"}}"#,
                "\n",
                r#"{{"type":"message","id":"e1","parentId":null,"timestamp":"{ts}","message":{{"role":"user","content":[{{"type":"text","text":"hello"}}]}}}}"#,
                "\n",
                r#"{{"type":"message","id":"e2","parentId":"e1","timestamp":"{ts}","message":{{"role":"assistant","content":[{{"type":"text","text":"world"}}]}},"model":"MiniMaxAI/MiniMax-M2.5","usage":{{"inputTokens":10000,"outputTokens":500,"cacheReadTokens":7000,"cacheWriteTokens":1200,"cacheWriteTokens1h":400,"costUsd":0.01}}}}"#,
                "\n",
                r#"{{"type":"model_change","id":"e3","parentId":"e2","timestamp":"{ts}","model":"anthropic/claude-sonnet-4-6"}}"#,
                "\n",
                r#"{{"type":"message","id":"e4","parentId":"e3","timestamp":"{ts}","message":{{"role":"assistant","content":[{{"type":"text","text":"zero"}}]}},"usage":{{"inputTokens":0,"outputTokens":0,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                "\n"
            ),
            ts = ts
        );
        fs::write(&sess, content).unwrap();
        // Sidecars must be skipped.
        fs::write(
            proj.join("sess-1.checkpoints.jsonl"),
            r#"{"type":"message","id":"cp1","parentId":null,"timestamp":"2026-12-09T00:00:00Z","message":{"role":"assistant","content":"x"},"usage":{"inputTokens":99999,"outputTokens":999}}"#,
        )
        .unwrap();
        fs::write(proj.join("sess-1.prompts.jsonl"), r#"{"prompt":"hi"}"#).unwrap();

        let cutoff_date = Local::now().date_naive() - chrono::Duration::days(7);
        let cutoff_mtime = SystemTime::now() - Duration::from_secs(3600);
        let (sessions, records) = scan_local_usage_in_dirs(
            &[dir.join(".commandcode/projects")],
            cutoff_date,
            cutoff_mtime,
        );

        assert_eq!(sessions, 1);
        assert_eq!(records.len(), 1, "all-zero usage turn and sidecars must be excluded");
        let rec = &records[0];
        assert_eq!(rec.model, "MiniMaxAI/MiniMax-M2.5");
        // Inclusive inputTokens=10000 (net=1800 + cache_read=7000 + cache_write=1200):
        // VibeBar stores input_tokens = net + cache_write = 3000, cached_input_tokens = 7000
        assert_eq!(rec.input_tokens, 3000);
        assert_eq!(rec.cached_input_tokens, 7000);
        assert_eq!(rec.output_tokens, 500);
        assert_eq!(rec.total_tokens, 10500);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filters_abandoned_rewind_branch_and_dedups_forked_sessions() {
        let dir = temp_test_dir("rewind-fork");
        let proj = dir.join(".commandcode/projects/repo");
        fs::create_dir_all(&proj).unwrap();

        let ts1 = "2026-12-09T10:00:00.000Z";
        let ts2 = "2026-12-09T10:01:00.000Z";
        let ts3 = "2026-12-09T10:02:00.000Z";

        // Original session: e1 -> e2 (shared) -> e3_old (rewound away!), then e2 -> e4_new (active leaf)
        let orig = proj.join("orig.jsonl");
        let orig_content = format!(
            concat!(
                r#"{{"type":"session","version":3,"id":"orig","timestamp":"{ts1}","cwd":"/repo"}}"#,
                "\n",
                r#"{{"type":"message","id":"e1","parentId":null,"timestamp":"{ts1}","message":{{"role":"user","content":"start"}}}}"#,
                "\n",
                r#"{{"type":"message","id":"e2","parentId":"e1","timestamp":"{ts1}","message":{{"role":"assistant","content":"ok"}},"model":"deepseek/deepseek-v4","usage":{{"inputTokens":2000,"outputTokens":400,"cacheReadTokens":1000,"cacheWriteTokens":0}}}}"#,
                "\n",
                r#"{{"type":"message","id":"e3_old","parentId":"e2","timestamp":"{ts2}","message":{{"role":"assistant","content":"abandoned"}},"model":"deepseek/deepseek-v4","usage":{{"inputTokens":99999,"outputTokens":9999,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                "\n",
                r#"{{"type":"message","id":"e4_new","parentId":"e2","timestamp":"{ts3}","message":{{"role":"assistant","content":"kept"}},"model":"deepseek/deepseek-v4","usage":{{"inputTokens":3000,"outputTokens":600,"cacheReadTokens":2000,"cacheWriteTokens":0}}}}"#,
                "\n"
            ),
            ts1 = ts1,
            ts2 = ts2,
            ts3 = ts3
        );
        fs::write(&orig, orig_content).unwrap();

        // Forked session copies e1 -> e2 with identical ids & timestamps, then adds e5_fork
        let fork = proj.join("fork.jsonl");
        let fork_content = format!(
            concat!(
                r#"{{"type":"session","version":3,"id":"fork","timestamp":"{ts3}","cwd":"/repo","parentSession":"orig.jsonl"}}"#,
                "\n",
                r#"{{"type":"message","id":"e1","parentId":null,"timestamp":"{ts1}","message":{{"role":"user","content":"start"}}}}"#,
                "\n",
                r#"{{"type":"message","id":"e2","parentId":"e1","timestamp":"{ts1}","message":{{"role":"assistant","content":"ok"}},"model":"deepseek/deepseek-v4","usage":{{"inputTokens":2000,"outputTokens":400,"cacheReadTokens":1000,"cacheWriteTokens":0}}}}"#,
                "\n",
                r#"{{"type":"message","id":"e5_fork","parentId":"e2","timestamp":"{ts3}","message":{{"role":"assistant","content":"fork branch"}},"model":"deepseek/deepseek-v4","usage":{{"inputTokens":1500,"outputTokens":250,"cacheReadTokens":500,"cacheWriteTokens":0}}}}"#,
                "\n"
            ),
            ts1 = ts1,
            ts3 = ts3
        );
        fs::write(&fork, fork_content).unwrap();

        let cutoff_date = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let cutoff_mtime = SystemTime::UNIX_EPOCH;
        let (sessions, records) = scan_local_usage_in_dirs(
            &[dir.join(".commandcode/projects")],
            cutoff_date,
            cutoff_mtime,
        );

        assert_eq!(sessions, 2);
        // e2 (deduped across orig+fork) + e4_new + e5_fork = 3 records (e3_old dropped!)
        assert_eq!(records.len(), 3);
        let total: u64 = records.iter().map(|r| r.total_tokens).sum();
        assert_eq!(total, (2000 + 400) + (3000 + 600) + (1500 + 250));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_commandcode_version() {
        assert_eq!(parse_commandcode_version("1.96.1\n"), Some("1.96.1".into()));
        assert_eq!(
            parse_commandcode_version("command-code v1.96.1\n"),
            Some("1.96.1".into())
        );
        assert_eq!(parse_commandcode_version(""), None);
    }

    #[test]
    fn rewind_abandoned_model_change_does_not_pollute_active_branch() {
        let dir = temp_test_dir("rewind-model");
        let proj = dir.join(".commandcode/projects/proj-m");
        fs::create_dir_all(&proj).unwrap();

        let ts1 = "2026-12-09T10:00:00Z";
        let ts2 = "2026-12-09T10:01:00Z";
        let ts3 = "2026-12-09T10:02:00Z";
        let ts4 = "2026-12-09T10:03:00Z";
        let file = proj.join("sess.jsonl");
        // Tree:
        // mc1 (claude-sonnet-4-5) -> a1
        //   ├─ mc2_abandoned (gpt-5) -> a_abandoned
        //   └─ a2 (no inline model -> must inherit claude-sonnet-4-5, NOT gpt-5!)
        //        └─ a3 (inline message.model = deepseek/deepseek-r1)
        let content = format!(
            concat!(
                r#"{{"type":"session","version":3,"id":"s1","timestamp":"{ts1}"}}"#,
                "\n",
                r#"{{"type":"model_change","id":"mc1","parentId":null,"model":"anthropic/claude-sonnet-4-5","timestamp":"{ts1}"}}"#,
                "\n",
                r#"{{"type":"message","id":"a1","parentId":"mc1","timestamp":"{ts1}","message":{{"role":"assistant","content":"ok"}},"usage":{{"inputTokens":1000,"outputTokens":200,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                "\n",
                r#"{{"type":"model_change","id":"mc2_abandoned","parentId":"a1","model":"openai/gpt-5","timestamp":"{ts2}"}}"#,
                "\n",
                r#"{{"type":"message","id":"a_abandoned","parentId":"mc2_abandoned","timestamp":"{ts2}","message":{{"role":"assistant","content":"bad"}},"usage":{{"inputTokens":9999,"outputTokens":999,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                "\n",
                r#"{{"type":"message","id":"a2","parentId":"a1","timestamp":"{ts3}","message":{{"role":"assistant","content":"rewound branch"}},"usage":{{"inputTokens":800,"outputTokens":100,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                "\n",
                r#"{{"type":"message","id":"a3","parentId":"a2","timestamp":"{ts4}","message":{{"role":"assistant","model":"deepseek/deepseek-r1","content":"inline model"}},"usage":{{"inputTokens":600,"outputTokens":150,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                "\n"
            ),
            ts1 = ts1,
            ts2 = ts2,
            ts3 = ts3,
            ts4 = ts4
        );
        fs::write(&file, content).unwrap();

        let cutoff_date = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let records = parse_commandcode_jsonl_file(&file, cutoff_date);
        assert_eq!(records.len(), 3, "a1, a2, a3 active; a_abandoned dropped");
        assert_eq!(records[0].1.model, "anthropic/claude-sonnet-4-5");
        assert_eq!(
            records[1].1.model, "anthropic/claude-sonnet-4-5",
            "a2 after /rewind must inherit ancestor mc1, not abandoned mc2_abandoned"
        );
        assert_eq!(
            records[2].1.model, "deepseek/deepseek-r1",
            "a3 should honor inline message.model"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn cmd_alias_guard_rejects_unrelated_binary_and_accepts_commandcode_symlink() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = temp_test_dir("cmd-alias");
        let unrelated = dir.join("cmd");
        fs::write(&unrelated, "#!/bin/sh\necho 'unrelated tool'\n").unwrap();
        fs::set_permissions(&unrelated, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            !looks_like_commandcode_cmd_alias(&unrelated),
            "unrelated `cmd` executable must not be mistaken for Command Code"
        );

        let pkg_target = dir.join("node_modules/command-code/dist/index.mjs");
        fs::create_dir_all(pkg_target.parent().unwrap()).unwrap();
        fs::write(&pkg_target, "#!/usr/bin/env node\n").unwrap();
        fs::set_permissions(&pkg_target, fs::Permissions::from_mode(0o755)).unwrap();
        let valid_link = dir.join("bin/cmd");
        fs::create_dir_all(valid_link.parent().unwrap()).unwrap();
        symlink(&pkg_target, &valid_link).unwrap();
        assert!(
            looks_like_commandcode_cmd_alias(&valid_link),
            "symlink targeting command-code package must be recognized"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn fetch_commandcode_quota_sets_no_update_env_and_parser_reads_meta_json_model() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_test_dir("env-and-meta");
        let fake_cli = dir.join("command-code");
        fs::write(
            &fake_cli,
            "#!/bin/sh\nif [ \"$CMD_LOCAL_ONLY\" != \"1\" ] || [ \"$COMMANDCODE_SKIP_UPDATES\" != \"1\" ] || [ \"$CI\" != \"1\" ] || [ \"$DO_NOT_TRACK\" != \"1\" ]; then\n  echo 'missing isolation env' >&2\n  exit 2\nfi\necho '1.96.0'\n",
        )
        .unwrap();
        fs::set_permissions(&fake_cli, fs::Permissions::from_mode(0o755)).unwrap();

        let snap = fetch_commandcode_quota(
            Some(fake_cli.to_string_lossy().as_ref()),
            Duration::from_secs(3),
        )
        .expect("probe should pass all anti-update/CI env vars");
        assert_eq!(snap.cli_version.as_deref(), Some("1.96.0"));

        // Verify sibling `<stem>.meta.json` model fallback takes precedence over settings.json.
        let proj = dir.join(".commandcode/projects/proj-meta");
        fs::create_dir_all(&proj).unwrap();
        fs::write(
            dir.join(".commandcode/settings.json"),
            r#"{"model":"fallback-settings-model"}"#,
        )
        .unwrap();
        let sess = proj.join("s-meta.jsonl");
        fs::write(
            proj.join("s-meta.meta.json"),
            r#"{"model":"anthropic/claude-opus-4-6"}"#,
        )
        .unwrap();
        fs::write(
            &sess,
            concat!(
                r#"{"type":"session","version":3,"id":"s-meta","timestamp":"2026-12-09T10:00:00Z"}"#,
                "\n",
                r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-12-09T10:00:01Z","message":{"role":"assistant","content":"hi"},"usage":{"inputTokens":1200,"outputTokens":300,"cacheReadTokens":200,"cacheWriteTokens":0}}"#,
                "\n"
            ),
        )
        .unwrap();

        let cutoff = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let parsed = parse_commandcode_jsonl_file(&sess, cutoff);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].1.model, "anthropic/claude-opus-4-6");

        let _ = fs::remove_dir_all(&dir);
    }
}
