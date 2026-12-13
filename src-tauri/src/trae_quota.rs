//! Official ByteDance TRAE CLI (`traecli` / `traex`) detector & offline local rollout token scanner.
//!
//! Zero-OAuth / zero-HTTP design:
//! - CLI status & version are verified strictly by invoking the user's unmodified local `traecli`
//!   (or `trae-cli` / `traex`) binary with `--version`, never reading auth tokens or calling APIs.
//!   Note: intentionally does NOT match bare `trae`, which is the TRAE Desktop IDE launcher.
//! - TRAE CLI 2.0 is built on `codex-rs` and persists session transcripts under `$TRAECLI_HOME`
//!   (falling back to `$TRAE_HOME/cli`, `$TRAEX_HOME/cli`, then `~/.trae/cli`) inside `sessions/`
//!   (`YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl` & `.jsonl.zst`) and `archived_sessions/`.
//! - Reuses VibeBar's Codex rollout parser (`codex_quota`) so cumulative vs per-turn `token_count`,
//!   `token_usage_record`, prompt cache reads, reasoning tokens, and cross-file `response_id` dedup
//!   all uphold VibeBar's exact 4-part sum invariant.

use chrono::{NaiveDate, Utc};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::codebuddy_quota::{
    candidate_install_dirs, expand_tilde, find_in_path, is_executable_file,
    parse_codebuddy_version, probe_cli_raw_version_output_with_env,
};
use crate::codex_quota::{
    self, collect_codex_rollout_candidates, is_zstd_rollout_file, logical_rollout_name,
    ProviderTokenRecord,
};
use crate::pty_quota::QuotaSnapshot;

pub const TRAE_LOCAL_SOURCE: &str = "official_trae_cli_local";
pub(crate) const TRAE_DEFAULT_MODEL: &str = "trae-unknown";

fn trae_extra_bin_dirs() -> Vec<PathBuf> {
    let mut dirs_out = Vec::new();
    for env_key in ["TRAECLI_INSTALL_DIR", "XDG_BIN_HOME"] {
        if let Ok(val) = env::var(env_key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                dirs_out.push(expand_tilde(trimmed));
            }
        }
    }
    if let Ok(state_dir) = env::var("TRAECLI_STATE_DIR") {
        let trimmed = state_dir.trim();
        if !trimmed.is_empty() {
            let base = expand_tilde(trimmed);
            dirs_out.push(base.join("current"));
            dirs_out.push(base.join("current").join("bin"));
        }
    }
    if let Some(home) = dirs::home_dir() {
        let local_share = env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local").join("share"));
        dirs_out.push(local_share.join("traecli").join("current"));
        dirs_out.push(local_share.join("traecli").join("current").join("bin"));
        dirs_out.push(local_share.join("traex").join("current"));
        dirs_out.push(local_share.join("traex").join("current").join("bin"));
        #[cfg(windows)]
        {
            if let Some(local_appdata) = env::var_os("LOCALAPPDATA") {
                let base = PathBuf::from(local_appdata);
                dirs_out.push(base.join("Programs").join("TraeCLI").join("bin"));
                dirs_out.push(base.join("Programs").join("TraeX").join("bin"));
                dirs_out.push(base.join("TraeCLI").join("current").join("bin"));
                dirs_out.push(base.join("trae-cli").join("bin"));
                dirs_out.push(base.join("traecli"));
                dirs_out.push(base.join("traecli").join("current"));
                dirs_out.push(base.join("traecli").join("bin"));
                dirs_out.push(base.join("traex").join("current"));
            }
            let trae_cli_pkgs = home.join(".trae").join("cli").join("packages");
            dirs_out.push(trae_cli_pkgs.join("standalone").join("current"));
            dirs_out.push(
                trae_cli_pkgs
                    .join("app-server-daemon")
                    .join("current")
                    .join("bin"),
            );
        }
    }
    dirs_out
}

fn trae_not_found_message() -> String {
    #[cfg(windows)]
    {
        "Official TRAE CLI (`traecli`) not found. Install via `irm https://lf-cdn.trae.com.cn/obj/trae-com-cn/trae-cli/install_v2.ps1 | iex` or set its path in Settings."
            .to_string()
    }
    #[cfg(not(windows))]
    {
        "Official TRAE CLI (`traecli`) not found. Install via `curl -fsSL https://lf-cdn.trae.com.cn/obj/trae-com-cn/trae-cli/install_v2.sh | sh` or set its path in Settings."
            .to_string()
    }
}

fn find_trae_binary_candidates(custom_path: Option<&str>) -> Result<Vec<PathBuf>, String> {
    if let Some(raw) = custom_path.map(str::trim).filter(|s| !s.is_empty()) {
        let p = expand_tilde(raw);
        if is_executable_file(&p) {
            return Ok(vec![p]);
        }
        return Err(format!(
            "Custom traecli path does not exist or is not executable: {}",
            p.display()
        ));
    }

    // Prefer official `traecli` and `traex` over `trae-cli` (which can collide with Python
    // `bytedance/trae-agent` on machines where both are installed).
    const NAMES: &[&str] = &["traecli", "traex", "trae-cli"];
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    let mut push_unique = |p: PathBuf| {
        let key = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if seen.insert(key) {
            candidates.push(p);
        }
    };

    for name in NAMES {
        if let Some(found) = find_in_path(name) {
            push_unique(found);
        }
    }

    // Search standard install dirs (`~/.local/bin`, Homebrew, etc.) before state/extra dirs so
    // the official `install_v2.sh` symlink is found first.
    let mut search_dirs = candidate_install_dirs();
    search_dirs.extend(trae_extra_bin_dirs());
    for dir in search_dirs {
        for name in NAMES {
            #[cfg(windows)]
            {
                for ext in ["exe", "cmd", "bat"] {
                    let p = dir.join(format!("{name}.{ext}"));
                    if is_executable_file(&p) {
                        push_unique(p);
                    }
                }
            }
            let p = dir.join(name);
            if is_executable_file(&p) {
                push_unique(p);
            }
        }
    }

    if candidates.is_empty() {
        Err(trae_not_found_message())
    } else {
        Ok(candidates)
    }
}

/// Locate the user's official TRAE CLI binary (`traecli`, `traex`, or `trae-cli`).
/// Deliberately excludes bare `trae` so the TRAE Desktop IDE launcher is never misdetected.
pub fn find_trae_binary(custom_path: Option<&str>) -> Result<PathBuf, String> {
    find_trae_binary_candidates(custom_path).map(|mut c| c.remove(0))
}

/// Parse `traecli --version` output while rejecting VS Code / TRAE Desktop IDE launcher output
/// (whose second non-empty line is a 40-character hexadecimal git commit SHA).
pub fn parse_trae_version(raw: &str) -> Option<String> {
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if let Some(second) = lines.get(1) {
        if second.len() == 40 && second.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
    }
    parse_codebuddy_version(raw)
}

/// Return all local TRAE CLI home directories to scan (`$TRAECLI_HOME`, `$TRAE_HOME/cli`,
/// `$TRAEX_HOME/cli`, `~/.trae/cli`), deduplicated by canonical path.
pub(crate) fn default_trae_dirs() -> Vec<PathBuf> {
    let mut dirs_out = Vec::new();
    let mut seen = HashSet::new();

    let mut push_dir = |dir: PathBuf| {
        let key = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if seen.insert(key) {
            dirs_out.push(dir);
        }
    };

    if let Ok(cli_home) = env::var("TRAECLI_HOME") {
        let trimmed = cli_home.trim();
        if !trimmed.is_empty() {
            push_dir(expand_tilde(trimmed));
        }
    }
    for home_var in ["TRAE_HOME", "TRAEX_HOME"] {
        if let Ok(trae_home) = env::var(home_var) {
            let trimmed = trae_home.trim();
            if !trimmed.is_empty() {
                push_dir(expand_tilde(trimmed).join("cli"));
            }
        }
    }
    if let Some(home) = dirs::home_dir() {
        push_dir(home.join(".trae").join("cli"));
    }

    dirs_out
}

pub(crate) fn collect_trae_rollout_candidates(
    roots: &[PathBuf],
    cutoff_mtime: SystemTime,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        files.extend(collect_codex_rollout_candidates(root, cutoff_mtime));
    }
    // Prefer uncompressed `.jsonl` over `.jsonl.zst`, then deterministic path order.
    files.sort_by(|a, b| {
        let a_zst = is_zstd_rollout_file(a);
        let b_zst = is_zstd_rollout_file(b);
        a_zst.cmp(&b_zst).then_with(|| a.cmp(b))
    });
    let mut seen_paths = HashSet::new();
    let mut seen_logical = HashSet::new();
    files.retain(|p| {
        let key = fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        if !seen_paths.insert(key) {
            return false;
        }
        let logical = logical_rollout_name(p);
        logical.is_empty() || seen_logical.insert(logical)
    });
    files
}

pub(crate) fn parse_trae_rollout_file(
    path: &Path,
    cutoff_date: NaiveDate,
) -> Vec<(Option<String>, ProviderTokenRecord)> {
    codex_quota::parse_codex_rollout_file_with_default_model(path, cutoff_date, TRAE_DEFAULT_MODEL)
}

pub fn has_local_trae_logs() -> bool {
    let roots = default_trae_dirs();
    !collect_trae_rollout_candidates(&roots, SystemTime::UNIX_EPOCH).is_empty()
}

/// Probe the official `traecli` binary locally (zero network, zero OAuth) and return a
/// Local Token Mode snapshot.
pub fn fetch_trae_quota(
    custom_path: Option<&str>,
    timeout: Duration,
) -> Result<QuotaSnapshot, String> {
    let has_custom = custom_path.map(str::trim).is_some_and(|s| !s.is_empty());
    match find_trae_binary_candidates(custom_path) {
        Ok(candidates) => {
            let mut last_failed: Option<String> = None;
            for binary in candidates {
                let binary_display = binary.to_string_lossy().into_owned();
                if let Some(cli_version) =
                    probe_cli_raw_version_output_with_env(&binary, timeout, &[])
                        .and_then(|raw| parse_trae_version(&raw))
                {
                    return Ok(QuotaSnapshot {
                        provider: "trae".to_string(),
                        source: TRAE_LOCAL_SOURCE.to_string(),
                        agy_binary: binary_display,
                        cli_version: Some(cli_version),
                        account: None,
                        plan: Some("Local Tokens".to_string()),
                        fetched_at: Utc::now().to_rfc3339(),
                        cached: false,
                        groups: Vec::new(),
                    });
                }
                last_failed = Some(binary_display);
            }
            if !has_custom && has_local_trae_logs() {
                return Ok(QuotaSnapshot {
                    provider: "trae".to_string(),
                    source: TRAE_LOCAL_SOURCE.to_string(),
                    agy_binary: String::new(),
                    cli_version: None,
                    account: None,
                    plan: Some("Local Tokens".to_string()),
                    fetched_at: Utc::now().to_rfc3339(),
                    cached: false,
                    groups: Vec::new(),
                });
            }
            let failed_display = last_failed.unwrap_or_else(|| "traecli".to_string());
            Err(format!(
                "TRAE CLI failed to execute (`{failed_display} --version`). Verify that the path points to `traecli` (not the TRAE Desktop IDE launcher)."
            ))
        }
        Err(err) => {
            if !has_custom && has_local_trae_logs() {
                return Ok(QuotaSnapshot {
                    provider: "trae".to_string(),
                    source: TRAE_LOCAL_SOURCE.to_string(),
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

pub fn scan_local_usage_in_dirs(
    roots: &[PathBuf],
    cutoff_date: NaiveDate,
    cutoff_mtime: SystemTime,
) -> (u64, Vec<ProviderTokenRecord>) {
    let files = collect_trae_rollout_candidates(roots, cutoff_mtime);
    if files.is_empty() {
        return (0, Vec::new());
    }
    let mut sessions_counted: u64 = 0;
    let mut all_records: Vec<ProviderTokenRecord> = Vec::new();
    let mut seen_response_ids: HashSet<String> = HashSet::new();

    for path in files {
        let tagged = parse_trae_rollout_file(&path, cutoff_date);
        let mut accepted = false;
        for (resp_id, rec) in tagged {
            if let Some(id) = resp_id {
                if !seen_response_ids.insert(id) {
                    continue;
                }
            }
            accepted = true;
            all_records.push(rec);
        }
        if accepted {
            sessions_counted += 1;
        }
    }

    (sessions_counted, all_records)
}

pub fn scan_local_usage(
    cutoff_date: NaiveDate,
    cutoff_mtime: SystemTime,
) -> (u64, Vec<ProviderTokenRecord>) {
    let roots = default_trae_dirs();
    scan_local_usage_in_dirs(&roots, cutoff_date, cutoff_mtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Local;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_test_dir(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "vibebar-trae-test-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_traecli_version_output() {
        assert_eq!(
            parse_trae_version("traecli 0.221.0\ninstallation: public\n"),
            Some("0.221.0".into())
        );
        assert_eq!(
            parse_trae_version("traex v0.221.0-tob.1\n"),
            Some("0.221.0-tob.1".into())
        );
        assert_eq!(
            parse_trae_version("1.99.3\n0123456789abcdef0123456789abcdef01234567\narm64\n"),
            None,
            "VS Code / TRAE Desktop IDE version output with 40-char git SHA must be rejected"
        );
        assert_eq!(parse_trae_version(""), None);
    }

    #[cfg(unix)]
    #[test]
    fn fetch_trae_quota_rejects_ide_like_or_failing_custom_binary() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_test_dir("ide-binary");
        let fake_ide = dir.join("trae");
        fs::write(
            &fake_ide,
            "#!/bin/sh\necho '1.99.3'\necho '0123456789abcdef0123456789abcdef01234567'\necho 'arm64'\n",
        )
        .unwrap();
        fs::set_permissions(&fake_ide, fs::Permissions::from_mode(0o755)).unwrap();

        let res = fetch_trae_quota(
            Some(fake_ide.to_string_lossy().as_ref()),
            Duration::from_secs(3),
        );
        assert!(
            res.is_err(),
            "custom path pointing to IDE launcher must return Err"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_trae_cli_rollouts_with_cache_reasoning_and_archived_dedup() {
        let dir = temp_test_dir("rollouts");
        let sessions_dir = dir.join(".trae/cli/sessions/2026/12/09");
        let archived_dir = dir.join(".trae/cli/archived_sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        fs::create_dir_all(&archived_dir).unwrap();

        let ts = Utc::now().to_rfc3339();
        let rollout_name = "rollout-2026-12-09T10-00-00-abc123.jsonl";
        let rollout_body = format!(
            concat!(
                r#"{{"timestamp":"{ts}","type":"session_meta","payload":{{"id":"thread-1"}}}}"#,
                "\n",
                r#"{{"timestamp":"{ts}","type":"turn_context","payload":{{"model":"doubao-seed-code"}}}}"#,
                "\n",
                r#"{{"timestamp":"{ts}","type":"token_usage_record","payload":{{"thread_id":"thread-1","response_id":"resp-1","usage":{{"input_tokens":5000,"cached_input_tokens":4000,"output_tokens":900,"reasoning_output_tokens":300,"total_tokens":5900}}}}}}"#,
                "\n",
                r#"{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":5000,"cached_input_tokens":4000,"output_tokens":900,"reasoning_output_tokens":300,"total_tokens":5900}},"last_token_usage":{{"input_tokens":5000,"cached_input_tokens":4000,"output_tokens":900,"reasoning_output_tokens":300,"total_tokens":5900}}}}}}}}"#,
                "\n"
            ),
            ts = ts
        );
        fs::write(sessions_dir.join(rollout_name), &rollout_body).unwrap();
        // Archived copy with same logical filename must not double-count.
        fs::write(archived_dir.join(rollout_name), &rollout_body).unwrap();

        let cutoff_date = Local::now().date_naive() - chrono::Duration::days(7);
        let cutoff_mtime = SystemTime::now() - Duration::from_secs(3600);
        let (sessions, records) =
            scan_local_usage_in_dirs(&[dir.join(".trae/cli")], cutoff_date, cutoff_mtime);

        assert_eq!(sessions, 1);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].model, "doubao-seed-code");
        assert_eq!(records[0].input_tokens, 1000); // 5000 - 4000 cached
        assert_eq!(records[0].cached_input_tokens, 4000);
        assert_eq!(records[0].output_tokens, 600); // 900 - 300 reasoning
        assert_eq!(records[0].reasoning_tokens, 300);
        assert_eq!(records[0].total_tokens, 5900);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn defaults_model_to_trae_unknown_when_turn_context_absent() {
        let dir = temp_test_dir("default-model");
        let sessions_dir = dir.join(".trae/cli/sessions/2026/12/09");
        fs::create_dir_all(&sessions_dir).unwrap();
        let ts = Utc::now().to_rfc3339();
        let file = sessions_dir.join("rollout-no-model.jsonl");
        fs::write(
            &file,
            format!(
                r#"{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"token_count","info":{{"last_token_usage":{{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":300,"reasoning_output_tokens":0,"total_tokens":1300}}}}}}}}"#,
                ts = ts
            ),
        )
        .unwrap();

        let cutoff_date = Local::now().date_naive() - chrono::Duration::days(7);
        let parsed = parse_trae_rollout_file(&file, cutoff_date);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].1.model, TRAE_DEFAULT_MODEL);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trae_not_found_message_matches_platform_installer() {
        let msg = trae_not_found_message();
        #[cfg(windows)]
        assert!(msg.contains("install_v2.ps1"), "Windows install hint should use install_v2.ps1");
        #[cfg(not(windows))]
        assert!(msg.contains("install_v2.sh"), "Unix install hint should use install_v2.sh");
    }
}
