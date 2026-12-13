use crate::pty_quota::{QuotaGroup, QuotaSnapshot, QuotaWindow};
use chrono::{DateTime, Local, NaiveDate, Utc};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const STDERR_CAP_BYTES: usize = 16 * 1024;
const STDERR_COLLECT_TIMEOUT: Duration = Duration::from_millis(150);
const MAX_JSONL_LINE_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_MODEL_NAME: &str = "codex";
const MAX_SANITY_TOKENS: u64 = 10_000_000;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Normalized local token usage record produced by offline session scanning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderTokenRecord {
    // None indicates a cumulative delta, not a measured request.
    pub request_cache_writes: Option<u64>,
    pub local_date: NaiveDate,
    pub model: String,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub turns: u64,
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

fn is_non_empty_executable_file(path: &Path) -> bool {
    is_executable_file(path)
        && fs::metadata(path)
            .map(|m| m.len() > 0)
            .unwrap_or(false)
}

fn strip_surrounding_quotes(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 {
        let bytes = trimmed.as_bytes();
        if (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')
        {
            return trimmed[1..trimmed.len() - 1].trim();
        }
    }
    trimmed
}

fn expand_percent_env_vars<F>(raw: &str, mut env_lookup: F) -> String
where
    F: FnMut(&str) -> Option<String>,
{
    if !raw.contains('%') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 1..];
        let Some(end) = after_start.find('%') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let var_name = &after_start[..end];
        let valid_name = !var_name.is_empty()
            && var_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'(' | b')'));
        if valid_name {
            if let Some(val) = env_lookup(var_name)
                .or_else(|| env_lookup(&var_name.to_ascii_uppercase()))
                .filter(|v| !v.is_empty())
            {
                out.push_str(&val);
                rest = &after_start[end + 1..];
                continue;
            }
        }
        out.push('%');
        out.push_str(var_name);
        rest = &after_start[end..];
    }
    out.push_str(rest);
    out
}

fn expand_custom_path_with_env<F>(raw: &str, env_lookup: F) -> PathBuf
where
    F: FnMut(&str) -> Option<String>,
{
    let unquoted = strip_surrounding_quotes(raw);
    let expanded_env = expand_percent_env_vars(unquoted, env_lookup);
    let rest = expanded_env
        .strip_prefix("~/")
        .or_else(|| expanded_env.strip_prefix("~\\"));
    if let Some(sub) = rest {
        if let Some(home) = dirs::home_dir() {
            return home.join(sub);
        }
    }
    PathBuf::from(expanded_env)
}

fn expand_custom_path(raw: &str) -> PathBuf {
    expand_custom_path_with_env(raw, |key| env::var(key).ok())
}

fn normalized_path_segments_lower(raw: &str) -> Vec<String> {
    strip_surrounding_quotes(raw)
        .split(['/', '\\'])
        .filter(|seg| !seg.is_empty())
        .map(|seg| seg.to_ascii_lowercase())
        .collect()
}

/// Detect Windows Store App Execution Alias paths like
/// `%LOCALAPPDATA%\Microsoft\WindowsApps\codex.exe` (which sit on default `PATH`).
fn is_windows_app_execution_alias_path(raw: &str) -> bool {
    let segs = normalized_path_segments_lower(raw);
    segs.windows(3)
        .any(|w| w[0] == "microsoft" && w[1] == "windowsapps" && w[2] == "codex.exe")
}

/// Detect whether a path points into Microsoft Store / Codex Desktop managed CLI locations
/// whose version directory changes on app updates, e.g.:
/// - `%LOCALAPPDATA%\OpenAI\Codex\bin\<version-or-hash>\codex.exe`
/// - `%LOCALAPPDATA%\Programs\OpenAI\Codex\bin\<version-or-hash>\codex.exe`
/// - `%LOCALAPPDATA%\Packages\OpenAI.Codex_<id>\LocalCache\Local\OpenAI\Codex\bin\<ver>\codex.exe`
/// - `%ProgramFiles%\WindowsApps\OpenAI.Codex_<ver>_<arch>__<id>\app\resources\codex.exe`
/// - `%LOCALAPPDATA%\Microsoft\WindowsApps\codex.exe` (MSIX AppExecutionAlias)
fn is_windows_codex_store_managed_path(raw: &str) -> bool {
    let segs = normalized_path_segments_lower(raw);
    if segs.windows(3).any(|w| w == ["openai", "codex", "bin"]) {
        return true;
    }
    if segs
        .windows(2)
        .any(|w| (w[0] == "windowsapps" || w[0] == "packages") && w[1].starts_with("openai.codex_"))
    {
        return true;
    }
    is_windows_app_execution_alias_path(raw)
}

/// If `path` lies inside a `.../OpenAI/Codex/bin/...` directory tree, return that `.../bin` root.
fn store_bin_root_from_path(path: &Path) -> Option<PathBuf> {
    let components: Vec<std::path::Component<'_>> = path.components().collect();
    if components.len() < 3 {
        return None;
    }
    for idx in 0..=components.len() - 3 {
        let a = components[idx].as_os_str().to_string_lossy();
        let b = components[idx + 1].as_os_str().to_string_lossy();
        let c = components[idx + 2].as_os_str().to_string_lossy();
        if a.eq_ignore_ascii_case("openai")
            && b.eq_ignore_ascii_case("codex")
            && c.eq_ignore_ascii_case("bin")
        {
            let mut root = PathBuf::new();
            for comp in &components[..=idx + 2] {
                root.push(comp.as_os_str());
            }
            return Some(root);
        }
    }
    None
}

/// If `path` lies under `.../<parent_lower>/<child_prefix_lower>*`, return the `.../<parent_lower>` dir.
fn parent_dir_before_prefixed_segment(
    path: &Path,
    parent_lower: &str,
    child_prefix_lower: &str,
) -> Option<PathBuf> {
    let components: Vec<std::path::Component<'_>> = path.components().collect();
    if components.len() < 2 {
        return None;
    }
    for idx in 0..=components.len() - 2 {
        let parent = components[idx].as_os_str().to_string_lossy();
        let child = components[idx + 1].as_os_str().to_string_lossy();
        if parent.eq_ignore_ascii_case(parent_lower)
            && child.to_ascii_lowercase().starts_with(child_prefix_lower)
        {
            let mut root = PathBuf::new();
            for comp in &components[..=idx] {
                root.push(comp.as_os_str());
            }
            return Some(root);
        }
    }
    None
}

/// Extract a dotted numeric version tuple (e.g. `"0.115.0"`, `"v0.115.0"`, `"codex-0.115.0-x64"`,
/// `"OpenAI.Codex_26.311.1420.0_x64__2p2nqsd0c76g0"` -> `Some(vec![26, 311, 1420, 0])`).
/// Intentionally returns `None` for non-dotted hex hashes so hashes never outrank newer mtimes.
fn parse_dotted_semver(text: &str) -> Option<Vec<u64>> {
    for raw_token in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '.') {
        let token = raw_token.trim_matches('.');
        if token.is_empty() {
            continue;
        }
        let candidate = match token.as_bytes() {
            [b'v' | b'V', next, ..] if next.is_ascii_digit() => &token[1..],
            _ => token,
        };
        if !candidate.contains('.') {
            continue;
        }
        let mut nums = Vec::new();
        let mut all_valid = true;
        for part in candidate.split('.') {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                all_valid = false;
                break;
            }
            match part.parse::<u64>() {
                Ok(n) => nums.push(n),
                Err(_) => {
                    all_valid = false;
                    break;
                }
            }
        }
        if all_valid && nums.len() >= 2 {
            return Some(nums);
        }
    }
    None
}

/// Parse matching `OpenAI.Codex_*` subkey paths from `reg query ...\Packages /f "OpenAI.Codex_" /k`.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_windows_reg_matching_package_keys(output: &str) -> Vec<String> {
    let mut keys = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if !lower.starts_with("hkey_current_user\\") && !lower.starts_with("hkcu\\") {
            continue;
        }
        let last_seg = trimmed.rsplit('\\').next().unwrap_or("");
        if last_seg.to_ascii_lowercase().starts_with("openai.codex_")
            && !keys.iter().any(|k: &String| k.eq_ignore_ascii_case(trimmed))
        {
            keys.push(trimmed.to_string());
        }
    }
    keys
}

/// Parse the `PackageRootFolder` value from `reg query <subkey> /v PackageRootFolder`
/// while preserving spaces in paths such as `C:\Program Files\WindowsApps\OpenAI.Codex_...`.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_windows_reg_package_root_folder(output: &str) -> Option<PathBuf> {
    for line in output.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if !lower.starts_with("packagerootfolder") {
            continue;
        }
        for reg_type in ["REG_EXPAND_SZ", "REG_SZ"] {
            if let Some(pos) = trimmed.find(reg_type) {
                let value = trimmed[pos + reg_type.len()..].trim();
                if !value.is_empty() {
                    return Some(PathBuf::from(value));
                }
            }
        }
    }
    None
}

/// Query current-user readable HKCU AppModel package registry for `OpenAI.Codex_*`
/// `PackageRootFolder` paths so non-admin Windows users can resolve Tier 1 bundled
/// `app\resources\codex.exe` without listing ACL-protected `C:\Program Files\WindowsApps`.
#[cfg(windows)]
fn query_hkcu_codex_package_root_dirs(bypass_cache: bool) -> Vec<PathBuf> {
    use std::os::windows::process::CommandExt;
    use std::sync::{Mutex, OnceLock};

    const CACHE_TTL: Duration = Duration::from_secs(5);
    const PACKAGES_KEY: &str =
        r"HKCU\Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages";
    static CACHE: OnceLock<Mutex<Option<(Instant, Vec<PathBuf>)>>> = OnceLock::new();

    let lock = CACHE.get_or_init(|| Mutex::new(None));
    if !bypass_cache {
        if let Ok(guard) = lock.lock() {
            if let Some((fetched_at, ref dirs)) = *guard {
                if fetched_at.elapsed() < CACHE_TTL {
                    return dirs.clone();
                }
            }
        }
    }

    let mut roots = Vec::new();
    let list_out = Command::new("reg")
        .args(["query", PACKAGES_KEY, "/f", "OpenAI.Codex_", "/k"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    if let Ok(out) = list_out {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for subkey in parse_windows_reg_matching_package_keys(&text) {
                let val_out = Command::new("reg")
                    .args(["query", &subkey, "/v", "PackageRootFolder"])
                    .stdin(Stdio::null())
                    .stderr(Stdio::null())
                    .creation_flags(CREATE_NO_WINDOW)
                    .output();
                if let Ok(vout) = val_out {
                    if vout.status.success() {
                        let vtext = String::from_utf8_lossy(&vout.stdout);
                        if let Some(pkg_root) = parse_windows_reg_package_root_folder(&vtext) {
                            push_unique_path(&mut roots, pkg_root);
                        }
                    }
                }
            }
        }
    }

    if let Ok(mut guard) = lock.lock() {
        *guard = Some((Instant::now(), roots.clone()));
    }
    roots
}

#[cfg(not(windows))]
fn query_hkcu_codex_package_root_dirs(_bypass_cache: bool) -> Vec<PathBuf> {
    Vec::new()
}

#[derive(Debug, Default, Clone)]
struct WindowsStoreSearchRoots {
    local_app_data: Option<PathBuf>,
    program_files: Option<PathBuf>,
    extra_bin_roots: Vec<PathBuf>,
    extra_packages_roots: Vec<PathBuf>,
    extra_windows_apps_roots: Vec<PathBuf>,
    /// Direct MSIX package root directories (e.g. from HKCU AppModel `PackageRootFolder`).
    package_root_dirs: Vec<PathBuf>,
}

impl WindowsStoreSearchRoots {
    fn from_system_env() -> Self {
        #[cfg(windows)]
        {
            Self {
                local_app_data: env::var_os("LOCALAPPDATA").map(PathBuf::from),
                program_files: env::var_os("ProgramFiles")
                    .or_else(|| env::var_os("PROGRAMFILES"))
                    .map(PathBuf::from),
                extra_bin_roots: Vec::new(),
                extra_packages_roots: Vec::new(),
                extra_windows_apps_roots: Vec::new(),
                package_root_dirs: Vec::new(),
            }
        }
        #[cfg(not(windows))]
        {
            Self::default()
        }
    }

    fn with_hkcu_package_roots(mut self, bypass_cache: bool) -> Self {
        for dir in query_hkcu_codex_package_root_dirs(bypass_cache) {
            push_unique_path(&mut self.package_root_dirs, dir);
        }
        self
    }

    fn with_path_hints(mut self, hint_paths: &[&Path]) -> Self {
        for &p in hint_paths {
            if let Some(bin_root) = store_bin_root_from_path(p) {
                if !self.extra_bin_roots.contains(&bin_root) {
                    self.extra_bin_roots.push(bin_root);
                }
            }
            if let Some(pkg_root) = parent_dir_before_prefixed_segment(p, "packages", "openai.codex_")
            {
                if !self.extra_packages_roots.contains(&pkg_root) {
                    self.extra_packages_roots.push(pkg_root);
                }
            }
            if let Some(wa_root) =
                parent_dir_before_prefixed_segment(p, "windowsapps", "openai.codex_")
            {
                if !self.extra_windows_apps_roots.contains(&wa_root) {
                    self.extra_windows_apps_roots.push(wa_root);
                }
            }
        }
        self
    }
}

fn push_unique_path(list: &mut Vec<PathBuf>, path: PathBuf) {
    let key = path.to_string_lossy().to_ascii_lowercase();
    if !list
        .iter()
        .any(|existing| existing.to_string_lossy().to_ascii_lowercase() == key)
    {
        list.push(path);
    }
}

fn path_mtime_or_epoch(path: &Path) -> SystemTime {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn collect_codex_exe_under_bin_root<F>(
    bin_root: &Path,
    is_valid_binary: &F,
    out: &mut Vec<(SystemTime, Option<Vec<u64>>, SystemTime, String, PathBuf)>,
) where
    F: Fn(&Path) -> bool,
{
    fn visit<F>(
        dir: &Path,
        depth: usize,
        semver_hint: Option<Vec<u64>>,
        is_valid_binary: &F,
        out: &mut Vec<(SystemTime, Option<Vec<u64>>, SystemTime, String, PathBuf)>,
    ) where
        F: Fn(&Path) -> bool,
    {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                if depth < 2 {
                    let next_semver = semver_hint.clone().or_else(|| parse_dotted_semver(&name));
                    visit(&path, depth + 1, next_semver, is_valid_binary, out);
                }
            } else if name.eq_ignore_ascii_case("codex.exe") && is_valid_binary(&path) {
                let file_mtime = path_mtime_or_epoch(&path);
                let dir_mtime = path_mtime_or_epoch(dir);
                let path_key = path.to_string_lossy().to_ascii_lowercase();
                out.push((file_mtime, semver_hint.clone(), dir_mtime, path_key, path));
            }
        }
    }

    if bin_root.is_dir() {
        visit(bin_root, 0, None, is_valid_binary, out);
    }
}

/// Collect Microsoft Store / Codex Desktop `codex.exe` candidates in two ranked tiers:
/// - Tier 0: User-writable staged CLI binaries under `OpenAI\Codex\bin\[<ver-dir>\]codex.exe`,
///   `Programs\OpenAI\Codex\bin\...`, and `Packages\OpenAI.Codex_*\LocalCache\Local\OpenAI\Codex\bin\...`.
/// - Tier 1: Last-resort `WindowsApps\OpenAI.Codex_*\app\resources\codex.exe` (never `app\Codex.exe` GUI).
fn collect_windows_store_codex_candidates_tiered<F>(
    roots: &WindowsStoreSearchRoots,
    is_valid_binary: F,
) -> (Vec<PathBuf>, Vec<PathBuf>)
where
    F: Fn(&Path) -> bool,
{
    let mut bin_roots: Vec<PathBuf> = Vec::new();
    for extra in &roots.extra_bin_roots {
        push_unique_path(&mut bin_roots, extra.clone());
    }
    if let Some(ref local) = roots.local_app_data {
        push_unique_path(&mut bin_roots, local.join("OpenAI").join("Codex").join("bin"));
        push_unique_path(
            &mut bin_roots,
            local.join("Programs").join("OpenAI").join("Codex").join("bin"),
        );
    }

    let mut packages_roots: Vec<PathBuf> = Vec::new();
    for extra in &roots.extra_packages_roots {
        push_unique_path(&mut packages_roots, extra.clone());
    }
    if let Some(ref local) = roots.local_app_data {
        push_unique_path(&mut packages_roots, local.join("Packages"));
    }
    for pkg_root in &packages_roots {
        if let Ok(entries) = fs::read_dir(pkg_root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if !name.starts_with("openai.codex_") {
                    continue;
                }
                let base = entry.path();
                push_unique_path(
                    &mut bin_roots,
                    base.join("LocalCache")
                        .join("Local")
                        .join("OpenAI")
                        .join("Codex")
                        .join("bin"),
                );
                push_unique_path(
                    &mut bin_roots,
                    base.join("LocalState")
                        .join("OpenAI")
                        .join("Codex")
                        .join("bin"),
                );
            }
        }
    }

    let mut tier0_scored: Vec<(SystemTime, Option<Vec<u64>>, SystemTime, String, PathBuf)> =
        Vec::new();
    for bin_root in &bin_roots {
        collect_codex_exe_under_bin_root(bin_root, &is_valid_binary, &mut tier0_scored);
    }
    // Prefer newest binary mtime first (handles hash-named update dirs reliably), breaking
    // ties by dotted semver (e.g. 0.10.0 > 0.9.0), parent dir mtime, and deterministic path order.
    tier0_scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| b.3.cmp(&a.3))
    });
    let mut tier0: Vec<PathBuf> = Vec::new();
    for (_, _, _, _, path) in tier0_scored {
        push_unique_path(&mut tier0, path);
    }

    let mut pkg_dirs: Vec<PathBuf> = Vec::new();
    for direct in &roots.package_root_dirs {
        push_unique_path(&mut pkg_dirs, direct.clone());
    }

    let mut windows_apps_roots: Vec<PathBuf> = Vec::new();
    for extra in &roots.extra_windows_apps_roots {
        push_unique_path(&mut windows_apps_roots, extra.clone());
    }
    if let Some(ref pf) = roots.program_files {
        push_unique_path(&mut windows_apps_roots, pf.join("WindowsApps"));
    }

    for wa_root in &windows_apps_roots {
        let Ok(entries) = fs::read_dir(wa_root) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.to_ascii_lowercase().starts_with("openai.codex_") {
                push_unique_path(&mut pkg_dirs, entry.path());
            }
        }
    }

    let mut tier1_scored: Vec<(Option<Vec<u64>>, SystemTime, String, PathBuf)> = Vec::new();
    for pkg_dir in pkg_dirs {
        let pkg_name = pkg_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !pkg_name.to_ascii_lowercase().starts_with("openai.codex_") {
            continue;
        }
        let pkg_semver = parse_dotted_semver(&pkg_name);
        // Strictly inspect bundled CLI resource paths only — never `app\Codex.exe` (Electron GUI).
        for rel in [
            ["app", "resources", "codex.exe"].as_slice(),
            ["resources", "codex.exe"].as_slice(),
        ] {
            let mut candidate = pkg_dir.clone();
            for seg in rel {
                candidate.push(seg);
            }
            if is_valid_binary(&candidate) {
                let mtime = path_mtime_or_epoch(&candidate);
                let key = candidate.to_string_lossy().to_ascii_lowercase();
                tier1_scored.push((pkg_semver.clone(), mtime, key, candidate));
            }
        }
    }
    tier1_scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
    });
    let mut tier1: Vec<PathBuf> = Vec::new();
    for (_, _, _, path) in tier1_scored {
        push_unique_path(&mut tier1, path);
    }

    (tier0, tier1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedCodexBinary {
    path: PathBuf,
    is_store_managed: bool,
    #[cfg_attr(not(test), allow(dead_code))]
    recovered_from_stale_store_path: bool,
}

#[cfg(not(windows))]
fn nvm_node_bin_dirs(home: &Path) -> Vec<PathBuf> {
    let versions_dir = home.join(".nvm").join("versions").join("node");
    let Ok(entries) = fs::read_dir(&versions_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<(Vec<u64>, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let bin_dir = entry.path().join("bin");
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

fn resolve_codex_binary_with_roots(
    custom_path: Option<&str>,
    roots: &WindowsStoreSearchRoots,
) -> Result<ResolvedCodexBinary, String> {
    if let Some(explicit) = custom_path.map(str::trim).filter(|s| !s.is_empty()) {
        let expanded = expand_custom_path(explicit);
        let is_store = is_windows_codex_store_managed_path(explicit)
            || is_windows_codex_store_managed_path(&expanded.to_string_lossy());
        let valid_explicit = if is_store {
            is_non_empty_executable_file(&expanded)
        } else {
            is_executable_file(&expanded)
        };
        if valid_explicit {
            return Ok(ResolvedCodexBinary {
                path: expanded,
                is_store_managed: is_store,
                recovered_from_stale_store_path: false,
            });
        }
        if is_store {
            let recovery_roots = roots.clone().with_path_hints(&[expanded.as_path()]);
            let (tier0, tier1) = collect_windows_store_codex_candidates_tiered(
                &recovery_roots,
                is_non_empty_executable_file,
            );
            if let Some(recovered) = tier0.into_iter().chain(tier1).next() {
                return Ok(ResolvedCodexBinary {
                    path: recovered,
                    is_store_managed: true,
                    recovered_from_stale_store_path: true,
                });
            }
            // Tier 0 & readable directory scan missed: query HKCU AppModel registry (non-admin safe).
            let reg_roots = recovery_roots.with_hkcu_package_roots(true);
            let (reg_tier0, reg_tier1) = collect_windows_store_codex_candidates_tiered(
                &reg_roots,
                is_non_empty_executable_file,
            );
            if let Some(recovered) = reg_tier0.into_iter().chain(reg_tier1).next() {
                return Ok(ResolvedCodexBinary {
                    path: recovered,
                    is_store_managed: true,
                    recovered_from_stale_store_path: true,
                });
            }
            return Err(format!(
                "Saved Microsoft Store `codex` path no longer exists ({}), and no updated Store `codex.exe` was found. Clear the custom path in Settings or reopen Codex.",
                expanded.display()
            ));
        }
        return Err(format!(
            "Custom `codex` path is not executable: {}",
            expanded.display()
        ));
    }

    #[cfg(windows)]
    let names = &["codex.exe", "codex.cmd", "codex.bat"];
    #[cfg(not(windows))]
    let names = &["codex"];

    if let Some(found) = search_in_path(names) {
        let found_str = found.to_string_lossy();
        if is_windows_app_execution_alias_path(&found_str) {
            // Prefer directly runnable staged Store CLI under `%LOCALAPPDATA%\OpenAI\Codex\bin`
            // over MSIX AppExecutionAlias when present; otherwise keep alias tagged as Store-managed
            // so `fetch_live_quota` can still fall back on launch error.
            let (tier0, _) =
                collect_windows_store_codex_candidates_tiered(roots, is_non_empty_executable_file);
            if let Some(staged) = tier0.into_iter().next() {
                return Ok(ResolvedCodexBinary {
                    path: staged,
                    is_store_managed: true,
                    recovered_from_stale_store_path: false,
                });
            }
            return Ok(ResolvedCodexBinary {
                path: found,
                is_store_managed: true,
                recovered_from_stale_store_path: false,
            });
        }
        let is_store = is_windows_codex_store_managed_path(&found_str);
        return Ok(ResolvedCodexBinary {
            path: found,
            is_store_managed: is_store,
            recovered_from_stale_store_path: false,
        });
    }

    let mut fallbacks: Vec<(PathBuf, bool)> = Vec::new();

    #[cfg(not(windows))]
    {
        fallbacks.push((PathBuf::from("/opt/homebrew/bin/codex"), false));
        fallbacks.push((PathBuf::from("/usr/local/bin/codex"), false));
        if let Some(home) = dirs::home_dir() {
            fallbacks.push((home.join(".local").join("bin").join("codex"), false));
            fallbacks.push((home.join(".npm-global").join("bin").join("codex"), false));
            fallbacks.push((home.join(".volta").join("bin").join("codex"), false));
            fallbacks.push((home.join(".bun").join("bin").join("codex"), false));
            fallbacks.push((home.join(".cargo").join("bin").join("codex"), false));
            for nvm_bin in nvm_node_bin_dirs(&home) {
                fallbacks.push((nvm_bin.join("codex"), false));
            }
        }
        let (tier0, tier1) =
            collect_windows_store_codex_candidates_tiered(roots, is_non_empty_executable_file);
        for candidate in tier0.into_iter().chain(tier1) {
            fallbacks.push((candidate, true));
        }
    }

    #[cfg(windows)]
    {
        if let Ok(app_data) = env::var("APPDATA") {
            let npm = PathBuf::from(&app_data).join("npm");
            fallbacks.push((npm.join("codex.cmd"), false));
            fallbacks.push((npm.join("codex.exe"), false));
            fallbacks.push((npm.join("codex.bat"), false));
        }
        let (store_staged, store_windows_apps) =
            collect_windows_store_codex_candidates_tiered(roots, is_non_empty_executable_file);
        for candidate in store_staged {
            fallbacks.push((candidate, true));
        }
        if let Ok(local_app_data) = env::var("LOCALAPPDATA") {
            let base = PathBuf::from(&local_app_data);
            fallbacks.push((base.join("Programs").join("codex").join("codex.exe"), false));
            fallbacks.push((base.join("Codex").join("codex.exe"), false));
            fallbacks.push((base.join("pnpm").join("codex.cmd"), false));
            fallbacks.push((base.join("Volta").join("bin").join("codex.exe"), false));
        }
        if let Some(home) = dirs::home_dir() {
            fallbacks.push((home.join(".local").join("bin").join("codex.exe"), false));
            fallbacks.push((home.join(".local").join("bin").join("codex.cmd"), false));
            fallbacks.push((home.join(".npm-global").join("codex.cmd"), false));
            fallbacks.push((home.join(".volta").join("bin").join("codex.exe"), false));
            fallbacks.push((home.join(".bun").join("bin").join("codex.exe"), false));
        }
        for candidate in store_windows_apps {
            fallbacks.push((candidate, true));
        }
    }

    for (candidate, is_store) in fallbacks {
        if is_executable_file(&candidate) {
            return Ok(ResolvedCodexBinary {
                path: candidate,
                is_store_managed: is_store,
                recovered_from_stale_store_path: false,
            });
        }
    }

    // Last-resort non-admin Windows Tier 1: query HKCU AppModel registry only when all
    // filesystem checks (including Tier 0 staged bins) missed.
    #[cfg(windows)]
    {
        let reg_roots = roots.clone().with_hkcu_package_roots(false);
        let (_, reg_windows_apps) =
            collect_windows_store_codex_candidates_tiered(&reg_roots, is_non_empty_executable_file);
        for candidate in reg_windows_apps {
            if is_executable_file(&candidate) {
                return Ok(ResolvedCodexBinary {
                    path: candidate,
                    is_store_managed: true,
                    recovered_from_stale_store_path: false,
                });
            }
        }
    }

    Err(
        "Official `codex` CLI not found. Install Codex CLI or set the binary path in Settings."
            .to_string(),
    )
}

fn resolve_codex_binary(custom_path: Option<&str>) -> Result<ResolvedCodexBinary, String> {
    let roots = WindowsStoreSearchRoots::from_system_env();
    resolve_codex_binary_with_roots(custom_path, &roots)
}

/// Locate the unmodified official `codex` CLI binary across macOS, Linux, and Windows.
pub fn find_codex_binary(custom_path: Option<&str>) -> Result<PathBuf, String> {
    resolve_codex_binary(custom_path).map(|resolved| resolved.path)
}

/// Build an augmented `PATH` so `#!/usr/bin/env node` inside `codex.js` reliably
/// resolves `node` even when launched from a minimal GUI environment (e.g. macOS Finder).
fn augmented_path_env(codex_path: &Path) -> String {
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut push_unique = |dir: PathBuf| {
        if !dir.as_os_str().is_empty() && !paths.contains(&dir) {
            paths.push(dir);
        }
    };

    if let Some(parent) = codex_path.parent() {
        push_unique(parent.to_path_buf());
    }
    if let Ok(canon) = fs::canonicalize(codex_path) {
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
                ".volta/bin",
                ".bun/bin",
                ".npm-global/bin",
                ".local/bin",
                ".fnm/current/bin",
                ".asdf/shims",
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
            push_unique(home.join(".volta").join("bin"));
            push_unique(home.join(".bun").join("bin"));
        }
    }

    env::join_paths(paths)
        .map(|os| os.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// RAII child guard ensuring the spawned `codex app-server` (and any child process tree)
/// is terminated and reaped on timeout, error, or early drop.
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
        // Close stdin first to signal clean EOF to `codex app-server --stdio`.
        drop(stdin);

        let grace_deadline = Instant::now() + Duration::from_millis(300);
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
            // Terminate the entire process tree (e.g. `cmd.exe /C codex.cmd` -> `node.exe` -> `codex.exe`).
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
            // Spawned with `process_group(0)` so signaling `-pid` also cleans up
            // any grandchild spawned by a `#!/usr/bin/env node` wrapper script.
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

fn build_codex_command(codex_path: &Path, sandbox_dir: &Path) -> Command {
    const ARGS: &[&str] = &["app-server", "--stdio"];

    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;

        let is_batch = matches!(
            codex_path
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
                &codex_path.to_string_lossy(),
                ARGS,
            );
            inner.args(["/D", "/S", "/C"]).raw_arg(raw_cmd);
            inner
        } else {
            let mut inner = Command::new(codex_path);
            inner.args(ARGS);
            inner
        };
        c.creation_flags(CREATE_NO_WINDOW);
        c
    };

    #[cfg(not(windows))]
    let mut cmd = {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new(codex_path);
        c.process_group(0);
        c.args(ARGS);
        c
    };

    cmd.current_dir(sandbox_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let path_env = augmented_path_env(codex_path);
    if !path_env.is_empty() {
        cmd.env("PATH", path_env);
    }
    crate::cli_proxy::resolve_cli_proxy_plan().apply_to_std_command(&mut cmd);

    cmd
}

/// Extract CLI version from `initialize.result.userAgent`, e.g.
/// `"agy-usage/0.172.0 (Mac OS 26.6.2; arm64) ..."` -> `Some("0.172.0")`.
fn parse_cli_version(user_agent: &str) -> Option<String> {
    let first_token = user_agent.split_whitespace().next()?;
    let (_, ver) = first_token.split_once('/')?;
    let trimmed = ver.trim();
    if trimmed.is_empty() || !trimmed.chars().next()?.is_ascii_digit() {
        return None;
    }
    Some(trimmed.to_string())
}

fn non_quota_plan_label(account_type: Option<&str>, is_custom_no_auth: bool) -> Option<String> {
    if let Some(t) = account_type {
        match t.trim().to_ascii_lowercase().as_str() {
            "apikey" | "api_key" | "api-key" => return Some("API Key".to_string()),
            "amazonbedrock" | "amazon_bedrock" | "bedrock" => {
                return Some("Amazon Bedrock".to_string());
            }
            "gcp" | "vertex" => return Some("Google Cloud".to_string()),
            _ => {}
        }
    }
    if is_custom_no_auth {
        return Some("Custom Provider".to_string());
    }
    None
}

fn format_plan_type(account_type: Option<&str>, plan_type: Option<&str>) -> Option<String> {
    if let Some(label) = non_quota_plan_label(account_type, false) {
        return Some(label);
    }
    let raw = plan_type.map(str::trim).filter(|s| !s.is_empty())?;
    let lower = raw.to_ascii_lowercase();
    let formatted = match lower.as_str() {
        "unknown" => return None,
        "pro" => "Pro".to_string(),
        "prolite" | "pro_lite" | "pro-lite" => "Pro Lite".to_string(),
        "promax" | "pro_max" | "pro-max" => "Pro Max".to_string(),
        "plus" => "Plus".to_string(),
        "team" => "Team".to_string(),
        "enterprise" | "enterprise_cbp_usage_based" => "Enterprise".to_string(),
        "business" | "self_serve_business_usage_based" => "Business".to_string(),
        "edu" => "Edu".to_string(),
        "free" => "Free".to_string(),
        "go" => "Go".to_string(),
        "apikey" | "api_key" | "api-key" => "API Key".to_string(),
        other if other.contains("enterprise") => "Enterprise".to_string(),
        other if other.contains("business") => "Business".to_string(),
        _ => {
            let cleaned = raw.replace(['_', '-'], " ");
            let titled: String = cleaned
                .split_whitespace()
                .map(|word| {
                    let mut chars = word.chars();
                    match chars.next() {
                        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                        None => String::new(),
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            if titled.is_empty() {
                return None;
            }
            titled
        }
    };
    Some(formatted)
}

/// Format Unix timestamp `resets_at` relative to `now_utc`, e.g. `"3d 4h"`, `"2h 15m"`, `"12m"`, `"< 1m"`.
fn format_resets_in(resets_at_unix: i64, now_utc: DateTime<Utc>) -> String {
    let diff_secs = resets_at_unix - now_utc.timestamp();
    if diff_secs < 60 {
        return "< 1m".to_string();
    }
    let total_mins = diff_secs / 60;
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

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn format_credits_note(credits: Option<&Value>) -> Option<String> {
    let obj = credits.filter(|v| v.is_object())?;
    if obj.get("unlimited").and_then(Value::as_bool) == Some(true) {
        return Some("Unlimited credits".to_string());
    }
    if obj.get("hasCredits").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let balance = obj.get("balance").and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
    });
    match balance {
        Some(b) if b.is_finite() && b > 0.0 => Some(format!("Credits: {:.2}", b)),
        _ => None,
    }
}

fn parse_rate_limit_window(
    window: &Value,
    credits_note: Option<&str>,
    now_utc: DateTime<Utc>,
) -> Option<(QuotaWindow, Option<u64>)> {
    let used_raw = window
        .get("usedPercent")
        .or_else(|| window.get("used_percent"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())?;
    let used_percent = round2(used_raw.clamp(0.0, 100.0));
    let remaining_percent = round2((100.0 - used_percent).clamp(0.0, 100.0));

    let window_mins = window
        .get("windowDurationMins")
        .or_else(|| window.get("window_minutes"))
        .and_then(Value::as_u64);

    let resets_in = window
        .get("resetsAt")
        .or_else(|| window.get("resets_at"))
        .and_then(Value::as_i64)
        .filter(|&ts| ts > 0)
        .map(|ts| format_resets_in(ts, now_utc));

    let status_text = match (resets_in.as_deref(), credits_note) {
        (Some(r), Some(c)) => format!("Resets in {r} · {c}"),
        (Some(r), None) => format!("Resets in {r}"),
        (None, Some(c)) => c.to_string(),
        (None, None) => String::new(),
    };

    Some((
        QuotaWindow {
            remaining_percent,
            used_percent,
            status_text,
            resets_in,
        },
        window_mins,
    ))
}

fn is_five_hour_slot(window_mins: Option<u64>) -> bool {
    window_mins.map(|m| m <= 360).unwrap_or(true)
}

fn format_group_name(limit_id: &str, limit_name: Option<&str>) -> String {
    if let Some(name) = limit_name.map(str::trim).filter(|s| !s.is_empty()) {
        return name.to_string();
    }
    if limit_id.eq_ignore_ascii_case("codex") {
        return "CODEX MODELS".to_string();
    }
    let cleaned = limit_id.replace(['_', '-'], " ").trim().to_string();
    if cleaned.is_empty() {
        "CODEX MODELS".to_string()
    } else {
        cleaned.to_uppercase()
    }
}

fn parse_limit_entry(limit_id: &str, entry: &Value, now_utc: DateTime<Utc>) -> Option<QuotaGroup> {
    let credits_note = format_credits_note(entry.get("credits"));
    let primary = entry
        .get("primary")
        .filter(|v| v.is_object())
        .and_then(|w| parse_rate_limit_window(w, credits_note.as_deref(), now_utc));
    let secondary = entry
        .get("secondary")
        .filter(|v| v.is_object())
        .and_then(|w| parse_rate_limit_window(w, credits_note.as_deref(), now_utc));

    let (five_hour, weekly) = match (primary, secondary) {
        (Some((pw, pm)), Some((sw, sm))) => {
            let p_5h = is_five_hour_slot(pm);
            let s_5h = is_five_hour_slot(sm);
            if p_5h && !s_5h {
                (Some(pw), Some(sw))
            } else if !p_5h && s_5h {
                (Some(sw), Some(pw))
            } else {
                // Both windows mapped to the same slot: place primary in five_hour and secondary in weekly.
                (Some(pw), Some(sw))
            }
        }
        (Some((pw, pm)), None) => {
            if is_five_hour_slot(pm) {
                (Some(pw), None)
            } else {
                (None, Some(pw))
            }
        }
        (None, Some((sw, sm))) => {
            if is_five_hour_slot(sm) {
                (Some(sw), None)
            } else {
                (None, Some(sw))
            }
        }
        (None, None) => return None,
    };

    let limit_name = entry
        .get("limitName")
        .or_else(|| entry.get("limit_name"))
        .and_then(Value::as_str);
    let name = format_group_name(limit_id, limit_name);

    let mut models: Vec<String> = Vec::new();
    if let Some(slug) = entry
        .get("normalModelSlug")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        models.push(slug.to_string());
    } else if let Some(ln) = limit_name.map(str::trim).filter(|s| !s.is_empty()) {
        models.push(ln.to_string());
    }

    Some(QuotaGroup {
        name,
        models,
        weekly,
        five_hour,
    })
}

fn rpc_error_message(resp: &Value) -> Option<String> {
    let err = resp.get("error").filter(|v| !v.is_null())?;
    let msg = err
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| err.to_string());
    Some(msg)
}

fn looks_like_auth_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("not logged in")
        || lower.contains("unauthenticated")
        || lower.contains("unauthorized")
        || lower.contains("login required")
        || lower.contains("authentication required")
}

fn parse_rpc_responses(
    init_resp: Option<&Value>,
    account_resp: &Value,
    limits_resp: &Value,
    codex_binary: &str,
    now_utc: DateTime<Utc>,
) -> Result<QuotaSnapshot, String> {
    let cli_version = init_resp
        .and_then(|v| v.get("result"))
        .and_then(|r| r.get("userAgent"))
        .and_then(Value::as_str)
        .and_then(parse_cli_version);

    if let Some(err_msg) = rpc_error_message(account_resp) {
        if looks_like_auth_error(&err_msg) {
            return Err("Not logged in to Codex CLI. Run `codex login`.".to_string());
        }
        return Err(format!("Codex account/read failed: {err_msg}"));
    }

    let acct_result = account_resp.get("result").unwrap_or(&Value::Null);
    let requires_auth = acct_result
        .get("requiresOpenaiAuth")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let account_obj = acct_result.get("account").filter(|v| v.is_object());

    if requires_auth && account_obj.is_none() {
        return Err("Not logged in to Codex CLI. Run `codex login`.".to_string());
    }

    let account_type = account_obj
        .and_then(|a| a.get("type"))
        .and_then(Value::as_str);
    let is_custom_no_auth = !requires_auth && account_obj.is_none();
    let non_quota_plan = non_quota_plan_label(account_type, is_custom_no_auth);
    let is_non_quota_account = non_quota_plan.is_some();

    let email = account_obj
        .and_then(|a| a.get("email"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let account_plan_raw = account_obj
        .and_then(|a| a.get("planType"))
        .and_then(Value::as_str);

    // Handle `account/rateLimits/read` errors cleanly (tolerate in API Key / Bedrock / GCP / Custom Provider modes).
    if let Some(err_msg) = rpc_error_message(limits_resp) {
        if is_non_quota_account {
            return Ok(QuotaSnapshot {
                provider: "codex".to_string(),
                source: "official-codex-app-server".to_string(),
                agy_binary: codex_binary.to_string(),
                cli_version,
                account: email,
                plan: non_quota_plan,
                fetched_at: now_utc.to_rfc3339(),
                cached: false,
                groups: Vec::new(),
            });
        }
        if looks_like_auth_error(&err_msg) {
            return Err("Not logged in to Codex CLI. Run `codex login`.".to_string());
        }
        return Err(format!("Codex rateLimits/read failed: {err_msg}"));
    }

    let limits_result = limits_resp.get("result").unwrap_or(&Value::Null);
    let mut entries: Vec<(String, &Value)> = Vec::new();

    if let Some(by_id) = limits_result
        .get("rateLimitsByLimitId")
        .and_then(Value::as_object)
    {
        for (id, val) in by_id {
            if val.is_object() {
                entries.push((id.clone(), val));
            }
        }
        entries.sort_by(|a, b| {
            let a_is_codex = a.0.eq_ignore_ascii_case("codex");
            let b_is_codex = b.0.eq_ignore_ascii_case("codex");
            b_is_codex.cmp(&a_is_codex).then_with(|| a.0.cmp(&b.0))
        });
    }
    if entries.is_empty() {
        if let Some(single) = limits_result.get("rateLimits").filter(|v| v.is_object()) {
            let id = single
                .get("limitId")
                .or_else(|| single.get("limit_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("codex")
                .to_string();
            entries.push((id, single));
        }
    }

    let limits_plan_raw = limits_result
        .get("rateLimits")
        .and_then(|r| r.get("planType"))
        .and_then(Value::as_str)
        .or_else(|| {
            entries
                .first()
                .and_then(|(_, v)| v.get("planType"))
                .and_then(Value::as_str)
        });

    let plan = non_quota_plan
        .or_else(|| format_plan_type(account_type, account_plan_raw.or(limits_plan_raw)));

    let mut groups: Vec<QuotaGroup> = Vec::with_capacity(entries.len());
    for (limit_id, entry) in &entries {
        if let Some(group) = parse_limit_entry(limit_id, entry, now_utc) {
            groups.push(group);
        }
    }

    if groups.is_empty() && !is_non_quota_account {
        if account_obj.is_none() {
            return Err("Not logged in to Codex CLI. Run `codex login`.".to_string());
        }
        return Err("Codex CLI returned no rate limit windows.".to_string());
    }

    Ok(QuotaSnapshot {
        provider: "codex".to_string(),
        source: "official-codex-app-server".to_string(),
        agy_binary: codex_binary.to_string(),
        cli_version,
        account: email,
        plan,
        fetched_at: now_utc.to_rfc3339(),
        cached: false,
        groups,
    })
}

fn spawn_stderr_collector<R: Read + Send + 'static>(mut err_pipe: R) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = err_pipe
            .by_ref()
            .take(STDERR_CAP_BYTES as u64)
            .read_to_end(&mut buf);
        // Drain any remainder without buffering.
        let mut discard = [0u8; 1024];
        while let Ok(n) = err_pipe.read(&mut discard) {
            if n == 0 {
                break;
            }
        }
        let _ = tx.send(String::from_utf8_lossy(&buf).trim().to_string());
    });
    rx
}

fn collect_stderr_snippet(
    rx: Option<mpsc::Receiver<String>>,
    wait_limit: Duration,
) -> Option<String> {
    let text = rx?.recv_timeout(wait_limit).ok()?;
    let first_line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(first_line.chars().take(240).collect())
}

fn read_rpc_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<String>> {
    loop {
        buf.clear();
        let n = reader
            .by_ref()
            .take((MAX_JSONL_LINE_BYTES + 1) as u64)
            .read_until(b'\n', buf)?;
        if n == 0 {
            return Ok(None);
        }
        if buf.len() > MAX_JSONL_LINE_BYTES {
            while !buf.ends_with(b"\n") {
                buf.clear();
                match reader.by_ref().take(64 * 1024).read_until(b'\n', buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            continue;
        }
        if let Ok(line) = String::from_utf8(std::mem::take(buf)) {
            return Ok(Some(line));
        }
    }
}

fn should_retry_store_codex_error(err: &str) -> bool {
    err.starts_with("Failed to launch official `codex` CLI:")
        || err.starts_with("Codex CLI exited before accepting JSON-RPC request:")
        || err.starts_with("Codex CLI exited before returning quota data")
        || err.starts_with("Failed writing JSON-RPC request to `codex`:")
        || err.starts_with("Failed flushing JSON-RPC request to `codex`:")
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
    {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn fetch_live_quota_with_binary(
    codex_path: &Path,
    timeout: Duration,
) -> Result<QuotaSnapshot, String> {
    let codex_display = codex_path.to_string_lossy().into_owned();
    let sandbox_dir = dirs::config_dir()
        .unwrap_or_else(env::temp_dir)
        .join("vibebar")
        .join("pty-sandbox");
    let _ = fs::create_dir_all(&sandbox_dir);

    let mut cmd = build_codex_command(codex_path, &sandbox_dir);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to launch official `codex` CLI: {e}"))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "Failed to open stdin for `codex app-server`.".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Failed to open stdout for `codex app-server`.".to_string())?;
    let stderr = child.stderr.take();

    let child_guard = ChildGuard::new(child);

    // Drain stderr concurrently (capped) via bounded channel so a lingering grandchild
    // holding stderr can never block cleanup or hang the refresh worker.
    let stderr_rx = stderr.map(spawn_stderr_collector);

    let (tx, rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::new();
        while let Ok(Some(text)) = read_rpc_line(&mut reader, &mut buf) {
            if tx.send(text).is_err() {
                break;
            }
        }
    });

    const RPC_LINES: &[&str] = &[
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"vibebar","version":"0.2.0"}}}"#,
        r#"{"jsonrpc":"2.0","method":"initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"account/read","params":{"refreshToken":false}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"account/rateLimits/read","params":null}"#,
    ];

    for line in RPC_LINES {
        if let Err(e) = writeln!(stdin, "{line}") {
            child_guard.shutdown(Some(stdin));
            let stderr_note = collect_stderr_snippet(stderr_rx, STDERR_COLLECT_TIMEOUT);
            return Err(match stderr_note {
                Some(note) => format!("Codex CLI exited before accepting JSON-RPC request: {note}"),
                None => format!("Failed writing JSON-RPC request to `codex`: {e}"),
            });
        }
    }
    if let Err(e) = stdin.flush() {
        child_guard.shutdown(Some(stdin));
        let stderr_note = collect_stderr_snippet(stderr_rx, STDERR_COLLECT_TIMEOUT);
        return Err(match stderr_note {
            Some(note) => format!("Codex CLI exited before accepting JSON-RPC request: {note}"),
            None => format!("Failed flushing JSON-RPC request to `codex`: {e}"),
        });
    }

    let deadline = Instant::now() + timeout;
    let mut init_resp: Option<Value> = None;
    let mut account_resp: Option<Value> = None;
    let mut limits_resp: Option<Value> = None;
    let mut disconnected = false;

    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
            Ok(line) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                // Ignore server-initiated requests/notifications (which carry a `method` field).
                if val.get("method").is_some() {
                    continue;
                }
                match val.get("id").and_then(Value::as_u64) {
                    Some(1) => init_resp = Some(val),
                    Some(2) => account_resp = Some(val),
                    Some(3) => limits_resp = Some(val),
                    _ => {}
                }
                if account_resp.is_some() && limits_resp.is_some() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                disconnected = true;
                break;
            }
        }
    }

    child_guard.shutdown(Some(stdin));

    let (Some(acct), Some(limits)) = (account_resp, limits_resp) else {
        if disconnected {
            let stderr_note = collect_stderr_snippet(stderr_rx, STDERR_COLLECT_TIMEOUT);
            return Err(match stderr_note {
                Some(note) => format!("Codex CLI exited before returning quota data: {note}"),
                None => "Codex CLI exited before returning quota data.".to_string(),
            });
        }
        return Err(format!(
            "Timed out waiting for Codex CLI quota response ({}s).",
            timeout.as_secs()
        ));
    };

    parse_rpc_responses(init_resp.as_ref(), &acct, &limits, &codex_display, Utc::now())
}

/// Launch the unmodified official `codex` binary in JSON-RPC stdio mode (`codex app-server --stdio`),
/// query `account/read` and `account/rateLimits/read`, and shut down cleanly without any PTY or HTTP.
///
/// When a saved Microsoft Store / Codex Desktop path fails to launch (e.g. Store updated the versioned
/// binary directory in-flight), re-detect the current Store binary and retry once.
pub fn fetch_live_quota(
    custom_path: Option<&str>,
    timeout: Duration,
) -> Result<QuotaSnapshot, String> {
    let resolved = resolve_codex_binary(custom_path)?;
    match fetch_live_quota_with_binary(&resolved.path, timeout) {
        Ok(snapshot) => Ok(snapshot),
        Err(first_err)
            if resolved.is_store_managed && should_retry_store_codex_error(&first_err) =>
        {
            let expanded_custom = custom_path
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(expand_custom_path);
            let mut hints: Vec<&Path> = vec![resolved.path.as_path()];
            if let Some(ref cp) = expanded_custom {
                hints.push(cp.as_path());
            }
            let retry_roots = WindowsStoreSearchRoots::from_system_env()
                .with_path_hints(&hints)
                .with_hkcu_package_roots(true);
            let (tier0, tier1) = collect_windows_store_codex_candidates_tiered(
                &retry_roots,
                is_non_empty_executable_file,
            );
            let retry_candidate = tier0
                .into_iter()
                .chain(tier1)
                .find(|candidate| !paths_refer_to_same_file(candidate, &resolved.path));
            if let Some(next_path) = retry_candidate {
                fetch_live_quota_with_binary(&next_path, timeout)
            } else {
                Err(first_err)
            }
        }
        Err(err) => Err(err),
    }
}

fn val_u64(obj: &Value, key: &str) -> u64 {
    obj.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn sane_tok(v: u64) -> u64 {
    if v <= MAX_SANITY_TOKENS {
        v
    } else {
        0
    }
}

fn parse_rfc3339_local_date(ts: &str) -> Option<NaiveDate> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.with_timezone(&Local).date_naive())
}

fn file_recently_modified(path: &Path, cutoff: SystemTime) -> bool {
    path.metadata()
        .and_then(|m| m.modified())
        .map(|mtime| mtime >= cutoff)
        .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct RawUsageTuple {
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
    total: u64,
}

impl RawUsageTuple {
    /// Only check the 5 real billable component fields — ignore `total` alone so post-compaction
    /// `token_count` snapshots (which write `{input:0, cached:0, output:0, reasoning:0, total:N}`
    /// to report context window size) are never counted as billable ghost tokens.
    fn is_zero(&self) -> bool {
        self.input == 0
            && self.cached == 0
            && self.cache_write == 0
            && self.output == 0
            && self.reasoning == 0
    }

    fn matches_core(&self, other: &Self) -> bool {
        self.input == other.input
            && self.cached == other.cached
            && self.cache_write == other.cache_write
            && self.output == other.output
    }

    fn delta_from(&self, prev: Option<&Self>) -> Self {
        match prev {
            None => *self,
            Some(p) => Self {
                input: self.input.saturating_sub(p.input),
                cached: self.cached.saturating_sub(p.cached),
                cache_write: self.cache_write.saturating_sub(p.cache_write),
                output: self.output.saturating_sub(p.output),
                reasoning: self.reasoning.saturating_sub(p.reasoning),
                total: self.total.saturating_sub(p.total),
            },
        }
    }

    fn merge_high_water(&mut self, other: &Self) {
        self.input = self.input.max(other.input);
        self.cached = self.cached.max(other.cached);
        self.cache_write = self.cache_write.max(other.cache_write);
        self.output = self.output.max(other.output);
        self.reasoning = self.reasoning.max(other.reasoning);
        self.total = self.total.max(other.total);
    }
}

fn parse_raw_usage(usage: &Value) -> Option<RawUsageTuple> {
    if !usage.is_object() {
        return None;
    }
    let cached = usage
        .get("cached_input_tokens")
        .or_else(|| usage.get("cache_read_input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(RawUsageTuple {
        input: val_u64(usage, "input_tokens"),
        cached,
        cache_write: val_u64(usage, "cache_write_input_tokens"),
        output: val_u64(usage, "output_tokens"),
        reasoning: val_u64(usage, "reasoning_output_tokens"),
        total: val_u64(usage, "total_tokens"),
    })
}

fn normalize_raw_usage(raw: &RawUsageTuple) -> Option<(u64, u64, u64, u64, u64)> {
    let raw_input = sane_tok(raw.input);
    let cached_input = sane_tok(raw.cached).min(raw_input);
    let cache_write = sane_tok(raw.cache_write);
    let raw_output = sane_tok(raw.output);
    // In Codex JSONL, `output_tokens` already includes `reasoning_output_tokens`.
    // Store visible `output_tokens` exclusive of `reasoning_tokens` so all providers satisfy
    // `input_tokens + cached_input_tokens + output_tokens + reasoning_tokens == total_tokens`
    // and UI breakdowns never double-count reasoning tokens.
    let reasoning_tokens = sane_tok(raw.reasoning).min(raw_output);
    let output_tokens = raw_output.saturating_sub(reasoning_tokens);
    let reported_total = sane_tok(raw.total);

    // In Codex JSONL, `input_tokens` includes `cached_input_tokens`
    // (`input_tokens + output_tokens == total_tokens`).
    let base_uncached = raw_input.saturating_sub(cached_input);
    let uncached_input = if cache_write > 0
        && reported_total > 0
        && raw_input.saturating_add(raw_output) < reported_total
        && raw_input
            .saturating_add(cache_write)
            .saturating_add(raw_output)
            == reported_total
    {
        base_uncached.saturating_add(cache_write)
    } else {
        base_uncached
    };

    // Enforce strict 4-part sum invariant (`input + cached + output + reasoning == total`)
    // so ghost `total_tokens` (e.g. post-compaction context estimates) can never leak through.
    let total_tokens = uncached_input
        .saturating_add(cached_input)
        .saturating_add(output_tokens)
        .saturating_add(reasoning_tokens);

    if total_tokens == 0 {
        return None;
    }

    Some((
        uncached_input,
        cached_input,
        output_tokens,
        reasoning_tokens,
        total_tokens,
    ))
}

#[derive(Debug, Clone)]
struct PendingUsageRecord {
    local_date: NaiveDate,
    model: String,
    raw: RawUsageTuple,
    response_id: Option<String>,
}

fn push_pending_usage(
    pending: PendingUsageRecord,
    cutoff_date: NaiveDate,
    records: &mut Vec<(Option<String>, ProviderTokenRecord)>,
) {
    if pending.local_date < cutoff_date {
        return;
    }
    if let Some((input_tokens, cached_input_tokens, output_tokens, reasoning_tokens, total_tokens)) =
        normalize_raw_usage(&pending.raw)
    {
        records.push((
            pending.response_id,
            ProviderTokenRecord {
                request_cache_writes: Some(pending.raw.cache_write),
                local_date: pending.local_date,
                model: pending.model,
                input_tokens,
                cached_input_tokens,
                output_tokens,
                reasoning_tokens,
                total_tokens,
                turns: 1,
            },
        ));
    }
}

fn non_empty_str<'a>(val: Option<&'a Value>) -> Option<&'a str> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
fn parse_session_reader_tagged<R: BufRead>(
    reader: R,
    cutoff_date: NaiveDate,
) -> Vec<(Option<String>, ProviderTokenRecord)> {
    parse_session_reader_tagged_with_default_model(reader, cutoff_date, DEFAULT_MODEL_NAME)
}

fn parse_session_reader_tagged_with_default_model<R: BufRead>(
    mut reader: R,
    cutoff_date: NaiveDate,
    default_model: &str,
) -> Vec<(Option<String>, ProviderTokenRecord)> {
    let mut current_model = default_model.to_string();
    let mut meta_thread_id: Option<String> = None;
    let mut total_high_water: Option<RawUsageTuple> = None;
    let mut last_signature_by_source: HashMap<
        Option<String>,
        (Option<RawUsageTuple>, Option<RawUsageTuple>),
    > = HashMap::new();
    let mut previous_token_signature: Option<(Option<RawUsageTuple>, Option<RawUsageTuple>)> = None;
    let mut pending_usage: Option<PendingUsageRecord> = None;
    let mut skip_next_matching_last: Option<RawUsageTuple> = None;
    let mut local_seen_response_ids: HashSet<String> = HashSet::new();
    let mut records: Vec<(Option<String>, ProviderTokenRecord)> = Vec::new();
    let mut raw_line = Vec::new();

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
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Fast substring pre-filter avoids JSON parsing huge tool outputs and message payloads.
        if !trimmed.contains("turn_context")
            && !trimmed.contains("token_usage_record")
            && !trimmed.contains("token_count")
            && !trimmed.contains("thread_settings_applied")
            && !trimmed.contains("session_meta")
        {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(event_type) = val.get("type").and_then(Value::as_str) else {
            continue;
        };

        match event_type {
            "session_meta" if meta_thread_id.is_none() => {
                if let Some(payload) = val.get("payload") {
                    meta_thread_id = non_empty_str(
                        payload
                            .get("id")
                            .or_else(|| payload.get("thread_id"))
                            .or_else(|| payload.get("threadId")),
                    )
                    .map(str::to_owned);
                }
            }
            "turn_context" => {
                if let Some(payload) = val.get("payload") {
                    if let Some(m) = non_empty_str(
                        payload
                            .get("model")
                            .or_else(|| payload.get("info").and_then(|i| i.get("model"))),
                    ) {
                        current_model = m.to_string();
                    }
                }
            }
            "token_usage_record" => {
                // Flush any earlier unmatched token_usage_record before handling this one
                // (covers token_usage_record-only logs and consecutive compaction records).
                if let Some(prev) = pending_usage.take() {
                    push_pending_usage(prev, cutoff_date, &mut records);
                }
                skip_next_matching_last = None;

                let Some(payload) = val.get("payload").filter(|v| v.is_object()) else {
                    continue;
                };
                let Some(raw) = payload.get("usage").and_then(parse_raw_usage) else {
                    continue;
                };
                if raw.is_zero() {
                    continue;
                }

                // Skip inherited parent-thread usage records embedded in forked rollouts.
                if let (Some(rec_tid), Some(own_tid)) = (
                    non_empty_str(payload.get("thread_id")),
                    meta_thread_id.as_deref(),
                ) {
                    if rec_tid != own_tid {
                        skip_next_matching_last = Some(raw);
                        continue;
                    }
                }

                let response_id = non_empty_str(payload.get("response_id")).map(str::to_owned);
                if let Some(ref resp_id) = response_id {
                    if !local_seen_response_ids.insert(resp_id.clone()) {
                        skip_next_matching_last = Some(raw);
                        continue;
                    }
                }

                let Some(ts) = val.get("timestamp").and_then(Value::as_str) else {
                    continue;
                };
                let Some(local_date) = parse_rfc3339_local_date(ts) else {
                    continue;
                };

                pending_usage = Some(PendingUsageRecord {
                    local_date,
                    model: current_model.clone(),
                    raw,
                    response_id,
                });
            }
            "event_msg" => {
                let Some(payload) = val.get("payload").filter(|v| v.is_object()) else {
                    continue;
                };
                let payload_type = payload.get("type").and_then(Value::as_str);

                if payload_type == Some("thread_settings_applied") {
                    if let Some(m) = non_empty_str(
                        payload
                            .get("thread_settings")
                            .and_then(|s| s.get("model")),
                    ) {
                        current_model = m.to_string();
                    }
                    continue;
                }

                if payload_type != Some("token_count") {
                    continue;
                }
                let Some(info) = payload.get("info").filter(|v| v.is_object()) else {
                    continue;
                };

                if let Some(m) = non_empty_str(
                    info.get("model")
                        .or_else(|| info.get("model_name"))
                        .or_else(|| payload.get("model")),
                ) {
                    current_model = m.to_string();
                }

                let total = info.get("total_token_usage").and_then(parse_raw_usage);
                let last = info.get("last_token_usage").and_then(parse_raw_usage);
                if total.is_none() && last.is_none() {
                    continue;
                }

                let snapshot_source = payload
                    .get("rate_limits")
                    .and_then(|rl| rl.get("limit_id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let signature = (total, last);

                // If a preceding token_usage_record was skipped (duplicate response_id or
                // foreign thread_id), suppress its immediately paired token_count too.
                if let Some(skip_raw) = skip_next_matching_last.take() {
                    if last.as_ref().is_some_and(|l| l.matches_core(&skip_raw)) {
                        if total.is_some() {
                            last_signature_by_source.insert(snapshot_source, signature);
                        }
                        previous_token_signature = Some(signature);
                        if let Some(t) = total {
                            match total_high_water.as_mut() {
                                Some(hw) => hw.merge_high_water(&t),
                                None => total_high_water = Some(t),
                            }
                        }
                        continue;
                    }
                }

                // Pair preceding `token_usage_record` with this `token_count`.
                // If `last_token_usage` matches `pending`, `token_count` covers it once
                // (carrying `pending.response_id` for cross-file dedup); otherwise
                // (e.g. remote compaction emitting a zero `last_token_usage`) flush `pending`.
                let mut paired_response_id: Option<String> = None;
                if let Some(pending) = pending_usage.take() {
                    let covered = last
                        .as_ref()
                        .is_some_and(|l| l.matches_core(&pending.raw));
                    if covered {
                        paired_response_id = pending.response_id;
                    } else {
                        push_pending_usage(pending, cutoff_date, &mut records);
                    }
                }

                let has_total = total.is_some();
                let duplicate_snapshot = has_total
                    && (last_signature_by_source.get(&snapshot_source) == Some(&signature)
                        || previous_token_signature == Some(signature));
                if has_total {
                    last_signature_by_source.insert(snapshot_source, signature);
                }
                previous_token_signature = Some(signature);

                let delta_raw = if duplicate_snapshot {
                    None
                } else if let Some(l) = last {
                    if l.is_zero() {
                        None
                    } else {
                        Some(l)
                    }
                } else if let Some(t) = total {
                    let d = t.delta_from(total_high_water.as_ref());
                    if d.is_zero() {
                        None
                    } else {
                        Some(d)
                    }
                } else {
                    None
                };

                if let Some(t) = total {
                    match total_high_water.as_mut() {
                        Some(hw) => hw.merge_high_water(&t),
                        None => total_high_water = Some(t),
                    }
                }

                let Some(turn_raw) = delta_raw else {
                    continue;
                };
                let Some(ts) = val.get("timestamp").and_then(Value::as_str) else {
                    continue;
                };
                let Some(local_date) = parse_rfc3339_local_date(ts) else {
                    continue;
                };
                if local_date < cutoff_date {
                    continue;
                }
                let Some((
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                    reasoning_tokens,
                    total_tokens,
                )) = normalize_raw_usage(&turn_raw)
                else {
                    continue;
                };

                records.push((
                    paired_response_id,
                    ProviderTokenRecord {
                        request_cache_writes: last.map(|usage| usage.cache_write),
                        local_date,
                        model: current_model.clone(),
                        input_tokens,
                        cached_input_tokens,
                        output_tokens,
                        reasoning_tokens,
                        total_tokens,
                        turns: 1,
                    },
                ));
            }
            _ => {}
        }
    }

    if let Some(pending) = pending_usage.take() {
        push_pending_usage(pending, cutoff_date, &mut records);
    }

    records
}

#[cfg(test)]
fn parse_session_reader<R: BufRead>(
    reader: R,
    cutoff_date: NaiveDate,
    seen_response_ids: &mut HashSet<String>,
) -> Vec<ProviderTokenRecord> {
    parse_session_reader_tagged(reader, cutoff_date)
        .into_iter()
        .filter_map(|(resp_id, rec)| {
            if let Some(id) = resp_id {
                if !seen_response_ids.insert(id) {
                    return None;
                }
            }
            Some(rec)
        })
        .collect()
}

fn is_codex_rollout_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".jsonl") || lower.ends_with(".jsonl.zst")
}

pub(crate) fn is_zstd_rollout_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().ends_with(".jsonl.zst"))
}

/// Logical rollout filename with any `.zst` compression suffix stripped, used to deduplicate
/// sibling `.jsonl`/`.jsonl.zst` files and archived copies of the same rollout.
pub(crate) fn logical_rollout_name(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".zst") {
        name[..name.len() - 4].to_string()
    } else {
        name.to_string()
    }
}

fn collect_rollout_files(
    dir: &Path,
    max_depth: usize,
    cutoff_mtime: SystemTime,
    out: &mut Vec<PathBuf>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if max_depth > 0 {
                collect_rollout_files(&path, max_depth - 1, cutoff_mtime, out);
            }
        } else if file_type.is_file()
            && is_codex_rollout_file(&path)
            && file_recently_modified(&path, cutoff_mtime)
        {
            out.push(path);
        }
    }
}

pub(crate) fn default_codex_dir() -> Option<PathBuf> {
    env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".codex")))
}

pub(crate) fn collect_codex_rollout_candidates(
    codex_dir: &Path,
    cutoff_mtime: SystemTime,
) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();

    let sessions_dir = codex_dir.join("sessions");
    if sessions_dir.is_dir() {
        collect_rollout_files(&sessions_dir, 4, cutoff_mtime, &mut files);
    }

    let archived_dir = codex_dir.join("archived_sessions");
    if archived_dir.is_dir() {
        collect_rollout_files(&archived_dir, 4, cutoff_mtime, &mut files);
    }

    // Prefer uncompressed `.jsonl` over `.jsonl.zst`, and deterministic lexicographical order.
    files.sort_by(|a, b| {
        let a_zst = is_zstd_rollout_file(a);
        let b_zst = is_zstd_rollout_file(b);
        a_zst.cmp(&b_zst).then_with(|| a.cmp(b))
    });

    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut seen_logical_names: HashSet<String> = HashSet::new();
    files.retain(|p| {
        let key = fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        if !seen_paths.insert(key) {
            return false;
        }
        let logical = logical_rollout_name(p);
        logical.is_empty() || seen_logical_names.insert(logical)
    });
    files
}

pub(crate) fn parse_codex_rollout_file(
    path: &Path,
    cutoff_date: NaiveDate,
) -> Vec<(Option<String>, ProviderTokenRecord)> {
    parse_codex_rollout_file_with_default_model(path, cutoff_date, DEFAULT_MODEL_NAME)
}

pub(crate) fn parse_codex_rollout_file_with_default_model(
    path: &Path,
    cutoff_date: NaiveDate,
    default_model: &str,
) -> Vec<(Option<String>, ProviderTokenRecord)> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    if is_zstd_rollout_file(path) {
        match zstd::stream::read::Decoder::new(file) {
            Ok(decoder) => parse_session_reader_tagged_with_default_model(
                BufReader::with_capacity(64 * 1024, decoder),
                cutoff_date,
                default_model,
            ),
            Err(_) => Vec::new(),
        }
    } else {
        parse_session_reader_tagged_with_default_model(
            BufReader::with_capacity(64 * 1024, file),
            cutoff_date,
            default_model,
        )
    }
}

fn scan_codex_dir(
    codex_dir: &Path,
    cutoff_date: NaiveDate,
    cutoff_mtime: SystemTime,
) -> (u64, Vec<ProviderTokenRecord>) {
    let files = collect_codex_rollout_candidates(codex_dir, cutoff_mtime);

    let worker_count = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 4)
        .min(files.len().max(1));

    let per_file_results: Vec<Vec<(Option<String>, ProviderTokenRecord)>> = if worker_count <= 1
        || files.len() < 8
    {
        files
            .iter()
            .map(|p| parse_codex_rollout_file(p, cutoff_date))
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
                            .map(|p| parse_codex_rollout_file(p, cutoff_date))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            let mut merged = Vec::with_capacity(files.len());
            for handle in handles {
                if let Ok(part) = handle.join() {
                    merged.extend(part);
                }
            }
            merged
        })
    };

    let mut sessions_counted: u64 = 0;
    let mut all_records: Vec<ProviderTokenRecord> = Vec::new();
    let mut seen_response_ids: HashSet<String> = HashSet::new();

    for tagged_records in per_file_results {
        let mut file_accepted = false;
        for (resp_id, rec) in tagged_records {
            if let Some(id) = resp_id {
                if !seen_response_ids.insert(id) {
                    continue;
                }
            }
            file_accepted = true;
            all_records.push(rec);
        }
        if file_accepted {
            sessions_counted += 1;
        }
    }

    (sessions_counted, all_records)
}

/// Pure offline, read-only scan of local Codex CLI session logs under `~/.codex/sessions/`
/// and `~/.codex/archived_sessions/` (including `.jsonl.zst` compressed archives).
/// Zero network, zero credentials.
pub fn scan_local_usage(
    cutoff_date: NaiveDate,
    cutoff_mtime: SystemTime,
) -> (u64, Vec<ProviderTokenRecord>) {
    let Some(base) = default_codex_dir() else {
        return (0, Vec::new());
    };
    scan_codex_dir(&base, cutoff_date, cutoff_mtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;
    use std::io::Cursor;

    fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap()
    }

    #[test]
    fn parses_cli_version_from_user_agent() {
        assert_eq!(
            parse_cli_version(
                "agy-usage/0.172.0 (Mac OS 26.6.2; arm64) dumb (agy-usage; 0.2.0)"
            )
            .as_deref(),
            Some("0.172.0")
        );
        assert_eq!(
            parse_cli_version("codex/0.118.0-beta.2 (Linux; x86_64)").as_deref(),
            Some("0.118.0-beta.2")
        );
        assert_eq!(parse_cli_version("invalid-agent"), None);
        assert_eq!(parse_cli_version("codex/notaversion"), None);
    }

    #[test]
    fn formats_resets_in_relative_durations() {
        let now = fixed_now();
        let base = now.timestamp();

        assert_eq!(format_resets_in(base - 10, now), "< 1m");
        assert_eq!(format_resets_in(base + 30, now), "< 1m");
        assert_eq!(format_resets_in(base + 12 * 60, now), "12m");
        assert_eq!(format_resets_in(base + 2 * 3600, now), "2h");
        assert_eq!(format_resets_in(base + 2 * 3600 + 15 * 60, now), "2h 15m");
        assert_eq!(format_resets_in(base + 3 * 86_400, now), "3d");
        assert_eq!(format_resets_in(base + 3 * 86_400 + 4 * 3600, now), "3d 4h");
    }

    #[test]
    fn formats_plan_types() {
        assert_eq!(format_plan_type(Some("apiKey"), None).as_deref(), Some("API Key"));
        assert_eq!(format_plan_type(Some("chatgpt"), Some("pro")).as_deref(), Some("Pro"));
        assert_eq!(format_plan_type(Some("chatgpt"), Some("plus")).as_deref(), Some("Plus"));
        assert_eq!(format_plan_type(Some("chatgpt"), Some("team")).as_deref(), Some("Team"));
        assert_eq!(
            format_plan_type(Some("chatgpt"), Some("enterprise")).as_deref(),
            Some("Enterprise")
        );
        assert_eq!(format_plan_type(Some("chatgpt"), None), None);
    }

    #[test]
    fn parses_dual_window_5h_and_7d_quota() {
        let now = fixed_now();
        let init = json!({
            "id": 1,
            "result": { "userAgent": "agy-usage/0.172.0 (Mac OS 26.6.2; arm64)" }
        });
        let account = json!({
            "id": 2,
            "result": {
                "account": {
                    "type": "chatgpt",
                    "email": "dev@example.com",
                    "planType": "plus"
                },
                "requiresOpenaiAuth": true
            }
        });
        let limits = json!({
            "id": 3,
            "result": {
                "rateLimits": {
                    "limitId": "codex",
                    "limitName": null,
                    "primary": {
                        "usedPercent": 12.345,
                        "windowDurationMins": 300,
                        "resetsAt": now.timestamp() + 2 * 3600 + 15 * 60
                    },
                    "secondary": {
                        "usedPercent": 41.0,
                        "windowDurationMins": 10080,
                        "resetsAt": now.timestamp() + 3 * 86_400 + 4 * 3600
                    },
                    "credits": {
                        "hasCredits": false,
                        "unlimited": false,
                        "balance": null
                    },
                    "planType": "plus"
                }
            }
        });

        let snap = parse_rpc_responses(Some(&init), &account, &limits, "/opt/homebrew/bin/codex", now)
            .expect("should parse 5h + 7d snapshot");

        assert_eq!(snap.provider, "codex");
        assert_eq!(snap.source, "official-codex-app-server");
        assert_eq!(snap.cli_version.as_deref(), Some("0.172.0"));
        assert_eq!(snap.account.as_deref(), Some("dev@example.com"));
        assert_eq!(snap.plan.as_deref(), Some("Plus"));
        assert!(!snap.cached);
        assert_eq!(snap.groups.len(), 1);

        let g = &snap.groups[0];
        assert_eq!(g.name, "CODEX MODELS");

        let w5 = g.five_hour.as_ref().expect("5h window");
        assert_eq!(w5.used_percent, 12.35);
        assert_eq!(w5.remaining_percent, 87.65);
        assert_eq!(w5.resets_in.as_deref(), Some("2h 15m"));
        assert_eq!(w5.status_text, "Resets in 2h 15m");

        let w7 = g.weekly.as_ref().expect("7d window");
        assert_eq!(w7.used_percent, 41.0);
        assert_eq!(w7.remaining_percent, 59.0);
        assert_eq!(w7.resets_in.as_deref(), Some("3d 4h"));
        assert_eq!(w7.status_text, "Resets in 3d 4h");
    }

    #[test]
    fn parses_7d_only_pro_payload_with_credits() {
        let now = fixed_now();
        let init = json!({
            "id": 1,
            "result": { "userAgent": "agy-usage/0.172.0 (Mac OS 26.6.2; arm64) dumb" }
        });
        let account = json!({
            "id": 2,
            "result": {
                "account": {
                    "type": "chatgpt",
                    "email": "pro@example.com",
                    "planType": "pro"
                },
                "requiresOpenaiAuth": true
            }
        });
        let limits = json!({
            "id": 3,
            "result": {
                "rateLimits": {
                    "limitId": "codex",
                    "limitName": null,
                    "primary": {
                        "usedPercent": 25,
                        "windowDurationMins": 10080,
                        "resetsAt": now.timestamp() + 46 * 60
                    },
                    "secondary": null,
                    "credits": {
                        "hasCredits": true,
                        "unlimited": false,
                        "balance": "38725.8231520000"
                    },
                    "planType": "pro"
                },
                "rateLimitsByLimitId": {
                    "codex": {
                        "limitId": "codex",
                        "limitName": null,
                        "primary": {
                            "usedPercent": 25,
                            "windowDurationMins": 10080,
                            "resetsAt": now.timestamp() + 46 * 60
                        },
                        "secondary": null,
                        "credits": {
                            "hasCredits": true,
                            "unlimited": false,
                            "balance": "38725.8231520000"
                        },
                        "planType": "pro"
                    }
                }
            }
        });

        let snap = parse_rpc_responses(Some(&init), &account, &limits, "/usr/local/bin/codex", now)
            .expect("should parse 7d-only snapshot");

        assert_eq!(snap.plan.as_deref(), Some("Pro"));
        assert_eq!(snap.groups.len(), 1);
        let g = &snap.groups[0];
        assert!(g.five_hour.is_none());
        let w7 = g.weekly.as_ref().expect("7d window");
        assert_eq!(w7.used_percent, 25.0);
        assert_eq!(w7.remaining_percent, 75.0);
        assert_eq!(w7.resets_in.as_deref(), Some("46m"));
        assert_eq!(w7.status_text, "Resets in 46m · Credits: 38725.82");
    }

    #[test]
    fn sorts_multi_limit_pools_with_codex_first_and_handles_same_slot_tiebreak() {
        let now = fixed_now();
        let account = json!({
            "id": 2,
            "result": {
                "account": { "type": "chatgpt", "email": "multi@example.com", "planType": "team" },
                "requiresOpenaiAuth": true
            }
        });
        let limits = json!({
            "id": 3,
            "result": {
                "rateLimitsByLimitId": {
                    "alpha_spark": {
                        "limitId": "alpha_spark",
                        "limitName": "GPT-5.3-Codex-Spark",
                        "normalModelSlug": "gpt-5.3-codex-spark",
                        "primary": { "usedPercent": 10, "windowDurationMins": 300, "resetsAt": now.timestamp() + 1800 },
                        "secondary": { "usedPercent": 20, "windowDurationMins": 360, "resetsAt": now.timestamp() + 3600 }
                    },
                    "codex": {
                        "limitId": "codex",
                        "limitName": null,
                        "primary": { "usedPercent": 5, "windowDurationMins": 300, "resetsAt": now.timestamp() + 600 },
                        "secondary": { "usedPercent": 30, "windowDurationMins": 10080, "resetsAt": now.timestamp() + 86_400 }
                    }
                }
            }
        });

        let snap = parse_rpc_responses(None, &account, &limits, "/opt/homebrew/bin/codex", now)
            .expect("should parse multi-pool snapshot");

        assert_eq!(snap.plan.as_deref(), Some("Team"));
        assert_eq!(snap.groups.len(), 2);
        // `"codex"` must sort before `"alpha_spark"`.
        assert_eq!(snap.groups[0].name, "CODEX MODELS");
        assert_eq!(snap.groups[1].name, "GPT-5.3-Codex-Spark");
        assert_eq!(snap.groups[1].models, vec!["gpt-5.3-codex-spark"]);
        // Same-slot tiebreak: primary -> five_hour, secondary -> weekly.
        assert_eq!(snap.groups[1].five_hour.as_ref().unwrap().used_percent, 10.0);
        assert_eq!(snap.groups[1].weekly.as_ref().unwrap().used_percent, 20.0);
    }

    #[test]
    fn allows_api_key_mode_with_empty_or_error_rate_limits() {
        let now = fixed_now();
        let account = json!({
            "id": 2,
            "result": {
                "account": { "type": "apiKey" },
                "requiresOpenaiAuth": true
            }
        });
        let empty_limits = json!({
            "id": 3,
            "result": { "rateLimits": null, "rateLimitsByLimitId": {} }
        });
        let snap1 = parse_rpc_responses(None, &account, &empty_limits, "codex", now)
            .expect("apiKey with empty limits should succeed");
        assert_eq!(snap1.provider, "codex");
        assert_eq!(snap1.plan.as_deref(), Some("API Key"));
        assert!(snap1.groups.is_empty());

        let err_limits = json!({
            "id": 3,
            "error": { "code": -32000, "message": "Rate limits unavailable for API key auth" }
        });
        let snap2 = parse_rpc_responses(None, &account, &err_limits, "codex", now)
            .expect("apiKey with rateLimits error should still succeed");
        assert_eq!(snap2.plan.as_deref(), Some("API Key"));
        assert!(snap2.groups.is_empty());
    }

    #[test]
    fn returns_clear_error_when_logged_out() {
        let now = fixed_now();
        let account = json!({
            "id": 2,
            "result": {
                "account": null,
                "requiresOpenaiAuth": true
            }
        });
        let limits = json!({ "id": 3, "result": {} });
        let err = parse_rpc_responses(None, &account, &limits, "codex", now).unwrap_err();
        assert!(
            err.contains("codex login"),
            "expected login guidance, got: {err}"
        );
    }

    #[test]
    fn parses_jsonl_token_usage_record_dedup_and_normalization_without_double_counting() {
        let jsonl = [
            r#"{"timestamp":"2026-12-01T11:09:00.000Z","type":"turn_context","payload":{"model":"gpt-5.3-codex"}}"#,
            // First turn: token_usage_record
            r#"{"timestamp":"2026-12-01T11:09:10.266Z","type":"token_usage_record","payload":{"response_id":"resp_1","usage":{"input_tokens":38627,"cached_input_tokens":7296,"cache_write_input_tokens":0,"output_tokens":147,"reasoning_output_tokens":40,"total_tokens":38774}}}"#,
            // Duplicate response_id must be ignored
            r#"{"timestamp":"2026-12-01T11:09:10.300Z","type":"token_usage_record","payload":{"response_id":"resp_1","usage":{"input_tokens":38627,"cached_input_tokens":7296,"cache_write_input_tokens":0,"output_tokens":147,"reasoning_output_tokens":40,"total_tokens":38774}}}"#,
            // Matching event_msg/token_count in same session must NOT double-count
            r#"{"timestamp":"2026-12-01T11:09:10.267Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":38627,"cached_input_tokens":7296,"output_tokens":147,"reasoning_output_tokens":40,"total_tokens":38774},"last_token_usage":{"input_tokens":38627,"cached_input_tokens":7296,"output_tokens":147,"reasoning_output_tokens":40,"total_tokens":38774}}}}"#,
            // Model switch + second turn
            r#"{"timestamp":"2026-12-01T11:10:00.000Z","type":"turn_context","payload":{"model":"o3-codex"}}"#,
            r#"{"timestamp":"2026-12-01T11:10:05.000Z","type":"token_usage_record","payload":{"response_id":"resp_2","usage":{"input_tokens":1000,"cached_input_tokens":400,"cache_write_input_tokens":0,"output_tokens":200,"reasoning_output_tokens":50,"total_tokens":1200}}}"#,
            // Out-of-range old record must be skipped
            r#"{"timestamp":"2025-01-01T00:00:00.000Z","type":"token_usage_record","payload":{"response_id":"resp_old","usage":{"input_tokens":500,"cached_input_tokens":0,"output_tokens":100,"reasoning_output_tokens":0,"total_tokens":600}}}"#,
        ]
        .join("\n");

        let cutoff = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let mut seen = HashSet::new();
        let records = parse_session_reader(Cursor::new(jsonl), cutoff, &mut seen);
        assert_eq!(records.len(), 2);

        assert_eq!(records[0].model, "gpt-5.3-codex");
        assert_eq!(records[0].input_tokens, 31_331);
        assert_eq!(records[0].cached_input_tokens, 7_296);
        // Exclusive visible output = 147 - 40 = 107 so input + cached + output + reasoning == total.
        assert_eq!(records[0].output_tokens, 107);
        assert_eq!(records[0].reasoning_tokens, 40);
        assert_eq!(records[0].total_tokens, 38_774);
        assert_eq!(
            records[0].input_tokens
                + records[0].cached_input_tokens
                + records[0].output_tokens
                + records[0].reasoning_tokens,
            records[0].total_tokens
        );
        assert_eq!(records[0].turns, 1);

        assert_eq!(records[1].model, "o3-codex");
        assert_eq!(records[1].input_tokens, 600);
        assert_eq!(records[1].cached_input_tokens, 400);
        assert_eq!(records[1].output_tokens, 150);
        assert_eq!(records[1].reasoning_tokens, 50);
        assert_eq!(records[1].total_tokens, 1_200);
    }

    #[test]
    fn parses_legacy_event_msg_token_count_with_consecutive_snapshot_dedup() {
        let jsonl = [
            // No turn_context -> defaults to "codex"
            r#"{"timestamp":"2026-12-01T11:09:10.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":100,"reasoning_output_tokens":20,"total_tokens":1100},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":100,"reasoning_output_tokens":20,"total_tokens":1100}}}}"#,
            // Consecutive identical total_token_usage snapshot -> must be deduplicated
            r#"{"timestamp":"2026-12-01T11:09:11.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":100,"reasoning_output_tokens":20,"total_tokens":1100},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":100,"reasoning_output_tokens":20,"total_tokens":1100}}}}"#,
            // Next turn advances total_token_usage -> must be counted
            r#"{"timestamp":"2026-12-01T11:09:20.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":2500,"cached_input_tokens":1000,"output_tokens":250,"reasoning_output_tokens":70,"total_tokens":2750},"last_token_usage":{"input_tokens":1500,"cached_input_tokens":800,"output_tokens":150,"reasoning_output_tokens":50,"total_tokens":1650}}}}"#,
        ]
        .join("\n");

        let cutoff = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let mut seen = HashSet::new();
        let records = parse_session_reader(Cursor::new(jsonl), cutoff, &mut seen);
        assert_eq!(records.len(), 2);

        assert_eq!(records[0].model, "codex");
        assert_eq!(records[0].input_tokens, 800);
        assert_eq!(records[0].cached_input_tokens, 200);
        assert_eq!(records[0].output_tokens, 80);
        assert_eq!(records[0].reasoning_tokens, 20);
        assert_eq!(records[0].total_tokens, 1100);

        assert_eq!(records[1].model, "codex");
        assert_eq!(records[1].input_tokens, 700);
        assert_eq!(records[1].cached_input_tokens, 800);
        assert_eq!(records[1].output_tokens, 100);
        assert_eq!(records[1].reasoning_tokens, 50);
        assert_eq!(records[1].total_tokens, 1650);
    }

    #[test]
    fn handles_total_delta_fallback_thread_settings_and_zst_archives() {
        let jsonl = [
            r#"{"timestamp":"2026-12-01T10:00:00Z","type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"model":"gpt-5.4"}}}"#,
            // Turn 1 without last_token_usage -> computes delta from cumulative total_token_usage
            r#"{"timestamp":"2026-12-01T10:01:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex"},"info":{"total_token_usage":{"input_tokens":1000,"cache_read_input_tokens":300,"output_tokens":120,"reasoning_output_tokens":20,"total_tokens":1120}}}}"#,
            // Rate-limit refresh with different limit_id but identical signature -> must deduplicate
            r#"{"timestamp":"2026-12-01T10:01:01Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"spark"},"info":{"total_token_usage":{"input_tokens":1000,"cache_read_input_tokens":300,"output_tokens":120,"reasoning_output_tokens":20,"total_tokens":1120}}}}"#,
            // Turn 2 without last_token_usage -> delta is +500 input, +200 cached, +80 output (+30 reasoning)
            r#"{"timestamp":"2026-12-01T10:02:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex"},"info":{"total_token_usage":{"input_tokens":1500,"cache_read_input_tokens":500,"output_tokens":200,"reasoning_output_tokens":50,"total_tokens":1700}}}}"#,
        ]
        .join("\n");

        let cutoff = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let mut seen = HashSet::new();
        let records = parse_session_reader(Cursor::new(&jsonl), cutoff, &mut seen);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].model, "gpt-5.4");
        assert_eq!(records[0].input_tokens, 700);
        assert_eq!(records[0].cached_input_tokens, 300);
        assert_eq!(records[0].output_tokens, 100);
        assert_eq!(records[0].reasoning_tokens, 20);
        assert_eq!(records[0].total_tokens, 1120);

        assert_eq!(records[1].model, "gpt-5.4");
        assert_eq!(records[1].input_tokens, 300);
        assert_eq!(records[1].cached_input_tokens, 200);
        assert_eq!(records[1].output_tokens, 50);
        assert_eq!(records[1].reasoning_tokens, 30);
        assert_eq!(records[1].total_tokens, 580);

        // Verify `.jsonl.zst` reading & sibling deduplication (.jsonl wins over .jsonl.zst).
        let base = env::temp_dir().join(format!(
            "agy-usage-codex-zst-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let sess_dir = base.join("sessions").join("2026").join("12").join("01");
        fs::create_dir_all(&sess_dir).unwrap();

        let compressed = zstd::stream::encode_all(Cursor::new(jsonl.as_bytes()), 1).unwrap();
        fs::write(sess_dir.join("rollout-only-zst.jsonl.zst"), &compressed).unwrap();
        // Sibling pair with same logical name -> must only be counted once.
        fs::write(sess_dir.join("rollout-dup.jsonl"), &jsonl).unwrap();
        fs::write(sess_dir.join("rollout-dup.jsonl.zst"), &compressed).unwrap();

        let (sessions, scanned) = scan_codex_dir(&base, cutoff, SystemTime::UNIX_EPOCH);
        let _ = fs::remove_dir_all(&base);

        assert_eq!(sessions, 2);
        assert_eq!(scanned.len(), 4);
    }

    #[test]
    fn scans_sessions_and_archived_sessions_directories() {
        let base = env::temp_dir().join(format!(
            "agy-usage-codex-scan-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let sess_dir = base.join("sessions").join("2026").join("12").join("01");
        let arch_dir = base.join("archived_sessions");
        fs::create_dir_all(&sess_dir).unwrap();
        fs::create_dir_all(&arch_dir).unwrap();

        let today_iso = Utc::now().to_rfc3339();
        let line1 = json!({
            "timestamp": today_iso,
            "type": "token_usage_record",
            "payload": {
                "response_id": "r1",
                "usage": {
                    "input_tokens": 500,
                    "cached_input_tokens": 100,
                    "output_tokens": 50,
                    "reasoning_output_tokens": 10,
                    "total_tokens": 550
                }
            }
        })
        .to_string();
        let line2 = json!({
            "timestamp": today_iso,
            "type": "token_usage_record",
            "payload": {
                "response_id": "r2",
                "usage": {
                    "input_tokens": 300,
                    "cached_input_tokens": 0,
                    "output_tokens": 25,
                    "reasoning_output_tokens": 0,
                    "total_tokens": 325
                }
            }
        })
        .to_string();

        fs::write(sess_dir.join("rollout-1.jsonl"), format!("{line1}\n")).unwrap();
        fs::write(arch_dir.join("archived-1.jsonl"), format!("{line2}\n")).unwrap();

        let cutoff_date = Local::now().date_naive() - chrono::Duration::days(1);
        let cutoff_mtime = SystemTime::now() - Duration::from_secs(60);
        let (sessions, records) = scan_codex_dir(&base, cutoff_date, cutoff_mtime);

        let _ = fs::remove_dir_all(&base);

        assert_eq!(sessions, 2);
        assert_eq!(records.len(), 2);
        let sum_total: u64 = records.iter().map(|r| r.total_tokens).sum();
        assert_eq!(sum_total, 875);
    }

    #[test]
    fn augmented_path_prepends_codex_parent() {
        let path_env = augmented_path_env(Path::new("/custom/codex-bin/codex"));
        let dirs: Vec<PathBuf> = env::split_paths(&path_env).collect();
        assert_eq!(dirs.first(), Some(&PathBuf::from("/custom/codex-bin")));
        #[cfg(not(windows))]
        assert!(dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
    }

    #[test]
    fn bounded_stderr_collector_returns_first_non_empty_line_and_clips_long_lines() {
        let long_line = "x".repeat(300);
        let payload = format!("\n  \n  {long_line}\nsecond line\n");
        let rx = spawn_stderr_collector(Cursor::new(payload.into_bytes()));
        let snippet = collect_stderr_snippet(Some(rx), Duration::from_secs(1))
            .expect("should capture stderr snippet");
        assert_eq!(snippet.chars().count(), 240);
        assert!(snippet.chars().all(|c| c == 'x'));
    }

    #[test]
    fn bounded_stderr_collector_does_not_hang_when_pipe_stays_open() {
        let (_tx, rx) = mpsc::channel::<String>();
        let started = Instant::now();
        let snippet = collect_stderr_snippet(Some(rx), Duration::from_millis(30));
        assert!(snippet.is_none());
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "collect_stderr_snippet should return promptly on timeout"
        );
    }

    #[test]
    fn handles_bedrock_gcp_and_custom_no_auth_providers_and_new_plan_types() {
        let now = fixed_now();
        let err_limits = json!({
            "id": 3,
            "error": { "code": -32000, "message": "Rate limits unsupported for this provider" }
        });
        let empty_limits = json!({
            "id": 3,
            "result": { "rateLimits": null, "rateLimitsByLimitId": {} }
        });

        for (acct_resp, expected_plan) in [
            (
                json!({
                    "id": 2,
                    "result": { "account": { "type": "amazonBedrock" }, "requiresOpenaiAuth": false }
                }),
                "Amazon Bedrock",
            ),
            (
                json!({
                    "id": 2,
                    "result": { "account": { "type": "gcp" }, "requiresOpenaiAuth": false }
                }),
                "Google Cloud",
            ),
            (
                json!({
                    "id": 2,
                    "result": { "account": null, "requiresOpenaiAuth": false }
                }),
                "Custom Provider",
            ),
        ] {
            let s1 = parse_rpc_responses(None, &acct_resp, &err_limits, "codex", now)
                .expect("non-quota account should tolerate rateLimits error");
            assert_eq!(s1.plan.as_deref(), Some(expected_plan));
            assert!(s1.groups.is_empty());

            let s2 = parse_rpc_responses(None, &acct_resp, &empty_limits, "codex", now)
                .expect("non-quota account should tolerate empty limits");
            assert_eq!(s2.plan.as_deref(), Some(expected_plan));
            assert!(s2.groups.is_empty());
        }

        assert_eq!(format_plan_type(Some("chatgpt"), Some("unknown")), None);
        assert_eq!(
            format_plan_type(Some("chatgpt"), Some("prolite")).as_deref(),
            Some("Pro Lite")
        );
        assert_eq!(
            format_plan_type(Some("chatgpt"), Some("promax")).as_deref(),
            Some("Pro Max")
        );
        assert_eq!(
            format_plan_type(Some("chatgpt"), Some("self_serve_business_usage_based")).as_deref(),
            Some("Business")
        );
        assert_eq!(
            format_plan_type(Some("chatgpt"), Some("enterprise_cbp_usage_based")).as_deref(),
            Some("Enterprise")
        );
        assert_eq!(
            format_plan_type(Some("chatgpt"), Some("custom_tier_name")).as_deref(),
            Some("Custom Tier Name")
        );
    }

    #[test]
    fn rejects_post_compaction_ghost_tokens_and_enforces_four_part_sum() {
        let jsonl = [
            r#"{"timestamp":"2026-12-01T11:00:00Z","type":"turn_context","payload":{"model":"gpt-5.4"}}"#,
            // Real turn 1: 1000 input (200 cached), 100 output (20 reasoning) => total 1100
            r#"{"timestamp":"2026-12-01T11:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":100,"reasoning_output_tokens":20,"total_tokens":1100},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":100,"reasoning_output_tokens":20,"total_tokens":1100}}}}"#,
            // Compaction event followed by post-compaction ghost token_count (all 5 components 0, only total_tokens = 128000!)
            r#"{"timestamp":"2026-12-01T11:02:00Z","type":"compacted","payload":{"message":"compacted"}}"#,
            r#"{"timestamp":"2026-12-01T11:02:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":100,"reasoning_output_tokens":20,"total_tokens":129100},"last_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":128000}}}}"#,
        ]
        .join("\n");

        let cutoff = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let mut seen = HashSet::new();
        let records = parse_session_reader(Cursor::new(jsonl), cutoff, &mut seen);
        assert_eq!(
            records.len(),
            1,
            "post-compaction ghost token_count must be rejected"
        );
        assert_eq!(records[0].total_tokens, 1100);

        // Also directly verify normalize_raw_usage rejects zero-component nonzero-total tuples
        // and enforces `input + cached + output + reasoning == total`.
        let ghost = RawUsageTuple {
            input: 0,
            cached: 0,
            cache_write: 0,
            output: 0,
            reasoning: 0,
            total: 9_390_000,
        };
        assert!(ghost.is_zero());
        assert!(normalize_raw_usage(&ghost).is_none());

        let mismatched = RawUsageTuple {
            input: 1000,
            cached: 300,
            cache_write: 0,
            output: 200,
            reasoning: 50,
            total: 99_999,
        };
        let (inp, cached, outp, reas, tot) = normalize_raw_usage(&mismatched).unwrap();
        assert_eq!(inp + cached + outp + reas, tot);
        assert_eq!(tot, 1200);
    }

    #[test]
    fn windows_store_codex_path_classification_and_env_expansion() {
        assert!(is_windows_codex_store_managed_path(
            r"%LOCALAPPDATA%\OpenAI\Codex\bin\0.114.0\codex.exe"
        ));
        assert!(is_windows_codex_store_managed_path(
            r#""C:\Users\Alice\AppData\Local\OpenAI\Codex\bin\win32-x64-9a8b7c\codex.exe""#
        ));
        assert!(is_windows_codex_store_managed_path(
            r"C:\Users\Alice\AppData\Local\Programs\OpenAI\Codex\bin\0.115.0\codex.exe"
        ));
        assert!(is_windows_codex_store_managed_path(
            r"C:\Users\Alice\AppData\Local\Packages\OpenAI.Codex_2p2nqsd0c76g0\LocalCache\Local\OpenAI\Codex\bin\0.115.0\codex.exe"
        ));
        assert!(is_windows_codex_store_managed_path(
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.311.1420.0_x64__2p2nqsd0c76g0\app\resources\codex.exe"
        ));
        assert!(is_windows_app_execution_alias_path(
            r"C:\Users\Alice\AppData\Local\Microsoft\WindowsApps\codex.exe"
        ));
        assert!(is_windows_codex_store_managed_path(
            r"%LOCALAPPDATA%\Microsoft\WindowsApps\codex.exe"
        ));
        // Non-store custom paths must NOT be classified as Store-managed.
        assert!(!is_windows_codex_store_managed_path(
            r"C:\Users\Alice\AppData\Roaming\npm\codex.cmd"
        ));
        assert!(!is_windows_codex_store_managed_path(
            r"C:\Tools\codex\codex.exe"
        ));
        assert!(!is_windows_codex_store_managed_path("/nonexistent/custom/codex"));

        // HKCU AppModel registry parsers handle matching OpenAI.Codex_* keys and spaced paths.
        let reg_list_out = r#"
HKEY_CURRENT_USER\Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages\OpenAI.Codex_26.311.1420.0_x64__2p2nqsd0c76g0
HKEY_CURRENT_USER\Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages\Other.App_1.0.0.0_x64__abc

End of search: 2 match(es) found.
"#;
        assert_eq!(
            parse_windows_reg_matching_package_keys(reg_list_out),
            vec![
                r"HKEY_CURRENT_USER\Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages\OpenAI.Codex_26.311.1420.0_x64__2p2nqsd0c76g0"
                    .to_string()
            ]
        );
        let reg_val_out = r#"
HKEY_CURRENT_USER\Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages\OpenAI.Codex_26.311.1420.0_x64__2p2nqsd0c76g0
    PackageRootFolder    REG_SZ    C:\Program Files\WindowsApps\OpenAI.Codex_26.311.1420.0_x64__2p2nqsd0c76g0
"#;
        assert_eq!(
            parse_windows_reg_package_root_folder(reg_val_out),
            Some(PathBuf::from(
                r"C:\Program Files\WindowsApps\OpenAI.Codex_26.311.1420.0_x64__2p2nqsd0c76g0"
            ))
        );

        // Strip accidental Windows "Copy as path" quotes and expand %LOCALAPPDATA%.
        let expanded = expand_custom_path_with_env(
            r#"  "%LOCALAPPDATA%\OpenAI\Codex\bin\0.115.0\codex.exe"  "#,
            |k| match k {
                "LOCALAPPDATA" => Some(r"C:\Users\Alice\AppData\Local".to_string()),
                _ => None,
            },
        );
        assert_eq!(
            expanded,
            PathBuf::from(r"C:\Users\Alice\AppData\Local\OpenAI\Codex\bin\0.115.0\codex.exe")
        );

        // Dotted semver extraction handles versions without misparsing hex hashes.
        assert_eq!(parse_dotted_semver("0.115.0"), Some(vec![0, 115, 0]));
        assert_eq!(parse_dotted_semver("v0.10.2"), Some(vec![0, 10, 2]));
        assert_eq!(parse_dotted_semver("codex-0.115.0-x64"), Some(vec![0, 115, 0]));
        assert_eq!(
            parse_dotted_semver("OpenAI.Codex_26.311.1420.0_x64__2p2nqsd0c76g0"),
            Some(vec![26, 311, 1420, 0])
        );
        assert_eq!(parse_dotted_semver("9f8e7d6c5b4a"), None);
        assert_eq!(parse_dotted_semver("win32-x64-01234567"), None);
    }

    #[test]
    fn discovers_and_ranks_microsoft_store_codex_candidates() {
        let base = env::temp_dir().join(format!(
            "vibebar-codex-store-discover-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let local_app = base.join("LocalAppData");
        let prog_files = base.join("ProgramFiles");

        let write_dummy_exe = |p: &Path, body: &[u8]| {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
            }
        };

        // Case 1: Empty 0-byte placeholder and old version vs newer version under OpenAI/Codex/bin.
        let v_old = local_app
            .join("OpenAI")
            .join("Codex")
            .join("bin")
            .join("0.9.0")
            .join("codex.exe");
        let v_new = local_app
            .join("OpenAI")
            .join("Codex")
            .join("bin")
            .join("0.10.0")
            .join("codex.exe");
        let v_empty = local_app
            .join("OpenAI")
            .join("Codex")
            .join("bin")
            .join("9.9.9")
            .join("codex.exe");
        write_dummy_exe(&v_old, b"old-codex");
        thread::sleep(Duration::from_millis(25));
        write_dummy_exe(&v_new, b"new-codex");
        write_dummy_exe(&v_empty, b"");

        // Also populate WindowsApps with BOTH Electron GUI `app/Codex.exe` (must be ignored!)
        // and bundled CLI `app/resources/codex.exe` (must stay in Tier 1 behind Tier 0 staged bin).
        let wa_pkg = prog_files
            .join("WindowsApps")
            .join("OpenAI.Codex_26.311.1420.0_x64__2p2nqsd0c76g0");
        let wa_gui = wa_pkg.join("app").join("Codex.exe");
        let wa_cli = wa_pkg.join("app").join("resources").join("codex.exe");
        write_dummy_exe(&wa_gui, b"electron-gui");
        write_dummy_exe(&wa_cli, b"store-cli");

        let roots = WindowsStoreSearchRoots {
            local_app_data: Some(local_app.clone()),
            program_files: Some(prog_files.clone()),
            ..WindowsStoreSearchRoots::default()
        };

        let (tier0, tier1) =
            collect_windows_store_codex_candidates_tiered(&roots, is_non_empty_executable_file);
        assert_eq!(tier0.first(), Some(&v_new));
        assert!(tier0.contains(&v_old));
        assert!(!tier0.contains(&v_empty), "0-byte stub must be skipped");
        assert_eq!(tier1, vec![wa_cli.clone()]);
        assert!(!tier1.contains(&wa_gui), "WindowsApps GUI exe must never be matched");

        // Case 2: Hash-named directory created later beats older semver directory via newer mtime.
        thread::sleep(Duration::from_millis(25));
        let v_hash = local_app
            .join("OpenAI")
            .join("Codex")
            .join("bin")
            .join("0001abcd")
            .join("codex.exe");
        write_dummy_exe(&v_hash, b"newest-hash-codex");
        let (tier0_hash, _) =
            collect_windows_store_codex_candidates_tiered(&roots, is_non_empty_executable_file);
        assert_eq!(tier0_hash.first(), Some(&v_hash));

        // Case 3: MSIX Packages LocalCache layout is also discovered when primary bin dir is absent.
        let pkg_base = base.join("LocalAppDataPkgOnly");
        let pkg_cli = pkg_base
            .join("Packages")
            .join("OpenAI.Codex_2p2nqsd0c76g0")
            .join("LocalCache")
            .join("Local")
            .join("OpenAI")
            .join("Codex")
            .join("bin")
            .join("0.115.0")
            .join("codex.exe");
        write_dummy_exe(&pkg_cli, b"pkg-codex");
        let pkg_roots = WindowsStoreSearchRoots {
            local_app_data: Some(pkg_base),
            ..WindowsStoreSearchRoots::default()
        };
        let (pkg_tier0, _) =
            collect_windows_store_codex_candidates_tiered(&pkg_roots, is_non_empty_executable_file);
        assert_eq!(pkg_tier0, vec![pkg_cli]);

        // Case 4: Direct `package_root_dirs` (from HKCU AppModel registry on non-admin Windows)
        // resolves bundled CLI without requiring `read_dir("ProgramFiles/WindowsApps")`.
        let reg_only_roots = WindowsStoreSearchRoots {
            package_root_dirs: vec![wa_pkg.clone()],
            ..WindowsStoreSearchRoots::default()
        };
        let (reg_tier0, reg_tier1) = collect_windows_store_codex_candidates_tiered(
            &reg_only_roots,
            is_non_empty_executable_file,
        );
        assert!(reg_tier0.is_empty());
        assert_eq!(reg_tier1, vec![wa_cli]);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn recovers_stale_store_custom_path_but_rejects_invalid_non_store_path() {
        let base = env::temp_dir().join(format!(
            "vibebar-codex-stale-store-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let local_app = base.join("LocalAppData");
        let old_deleted = local_app
            .join("OpenAI")
            .join("Codex")
            .join("bin")
            .join("0.112.0")
            .join("codex.exe");
        let current_exe = local_app
            .join("OpenAI")
            .join("Codex")
            .join("bin")
            .join("0.115.0")
            .join("codex.exe");
        fs::create_dir_all(current_exe.parent().unwrap()).unwrap();
        fs::write(&current_exe, b"codex-new").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&current_exe, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // Even with empty system roots, path hint from stale Store path locates sibling new version.
        let empty_roots = WindowsStoreSearchRoots::default();
        let resolved =
            resolve_codex_binary_with_roots(Some(&old_deleted.to_string_lossy()), &empty_roots)
                .expect("stale Store custom path should auto-recover to current version");
        assert_eq!(resolved.path, current_exe);
        assert!(resolved.is_store_managed);
        assert!(resolved.recovered_from_stale_store_path);

        // Non-store invalid custom path still returns an explicit error (no silent fallback).
        let bad_custom = base.join("custom-tools").join("missing-codex.exe");
        let err = resolve_codex_binary_with_roots(
            Some(&bad_custom.to_string_lossy()),
            &WindowsStoreSearchRoots {
                local_app_data: Some(local_app.clone()),
                ..WindowsStoreSearchRoots::default()
            },
        )
        .expect_err("non-store invalid custom path must still fail");
        assert!(err.contains("Custom `codex` path is not executable"));

        // If ALL Store versions are removed, stale Store path returns a clear actionable error.
        let _ = fs::remove_file(&current_exe);
        let missing_store_err =
            resolve_codex_binary_with_roots(Some(&old_deleted.to_string_lossy()), &empty_roots)
                .expect_err("deleted Store path with no replacement should fail");
        assert!(missing_store_err.contains("Microsoft Store"));

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn fetch_live_quota_recovers_from_deleted_or_broken_store_path() {
        use std::os::unix::fs::PermissionsExt;

        let base = env::temp_dir().join(format!(
            "vibebar-codex-fetch-retry-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let bin_root = base.join("OpenAI").join("Codex").join("bin");
        let old_path = bin_root.join("0.112.0").join("codex.exe");
        let new_path = bin_root.join("0.115.0").join("codex.exe");

        let working_script = r#"#!/bin/sh
IFS= read -r _ || true
IFS= read -r _ || true
IFS= read -r _ || true
IFS= read -r _ || true
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"userAgent":"codex/0.115.0 (Windows)"}}'
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"requiresOpenaiAuth":true,"account":{"type":"chatgpt","email":"store@example.com","planType":"pro"}}}'
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"rateLimitsByLimitId":{"codex":{"limitId":"codex","primary":{"usedPercent":15,"windowDurationMins":300,"resetsAt":2000000000},"secondary":{"usedPercent":25,"windowDurationMins":10080,"resetsAt":2000500000}}}}}'
"#;
        fs::create_dir_all(new_path.parent().unwrap()).unwrap();
        fs::write(&new_path, working_script).unwrap();
        fs::set_permissions(&new_path, fs::Permissions::from_mode(0o755)).unwrap();

        // Scenario A: Saved old Store path was deleted by update -> resolves new sibling and succeeds.
        let snap_a = fetch_live_quota(Some(&old_path.to_string_lossy()), Duration::from_secs(5))
            .expect("fetch_live_quota should recover from deleted Store path");
        assert_eq!(snap_a.provider, "codex");
        assert_eq!(snap_a.cli_version.as_deref(), Some("0.115.0"));
        assert_eq!(snap_a.account.as_deref(), Some("store@example.com"));
        assert_eq!(snap_a.agy_binary, new_path.to_string_lossy());
        assert_eq!(snap_a.groups.len(), 1);
        assert_eq!(snap_a.groups[0].weekly.as_ref().unwrap().remaining_percent, 75.0);

        // Scenario B: Saved old Store path still exists as a broken stub -> retries once with new version.
        fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        fs::write(&old_path, "#!/bin/sh\necho 'stale binary error' >&2\nexit 1\n").unwrap();
        fs::set_permissions(&old_path, fs::Permissions::from_mode(0o755)).unwrap();

        let snap_b = fetch_live_quota(Some(&old_path.to_string_lossy()), Duration::from_secs(5))
            .expect("fetch_live_quota should retry once with detected Store sibling on early exit");
        assert_eq!(snap_b.agy_binary, new_path.to_string_lossy());
        assert_eq!(snap_b.cli_version.as_deref(), Some("0.115.0"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore = "requires local official codex CLI installation"]
    fn live_smoke_fetch_and_scan_codex() {
        let bin = find_codex_binary(None).expect("local codex binary should be found");
        let snap = fetch_live_quota(None, Duration::from_secs(15))
            .expect("live codex app-server quota fetch should succeed");
        assert_eq!(snap.provider, "codex");
        assert_eq!(snap.source, "official-codex-app-server");
        assert_eq!(snap.agy_binary, bin.to_string_lossy());
        assert!(!snap.cached);

        let today = Local::now().date_naive();
        let cutoff_date = today - chrono::Duration::days(29);
        let cutoff_mtime = SystemTime::now()
            .checked_sub(Duration::from_secs(31 * 86_400))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let (sessions, records) = scan_local_usage(cutoff_date, cutoff_mtime);
        let total_tokens: u64 = records.iter().map(|r| r.total_tokens).sum();
        println!(
            "LIVE CODEX OK: bin={} version={:?} plan={:?} groups={} sessions_30d={} records={} total_tokens={}",
            snap.agy_binary,
            snap.cli_version,
            snap.plan,
            snap.groups.len(),
            sessions,
            records.len(),
            total_tokens
        );
    }
}
