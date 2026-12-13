//! Unified file-level incremental offline token scanner & persisted index (`token-index-v1.json.zst`).
//!
//! Key guarantees:
//! - Pure offline read-only local log & SQLite scanning (zero OAuth, zero network).
//! - Per-file `(mtime_secs, mtime_nanos, byte_len)` change stamps + 2s hot-file grace window:
//!   unchanged historical session files are never opened, decompressed, or parsed again.
//! - Exact cross-file deduplication preserved across all 6 CLI providers (Antigravity + Gemini CLI,
//!   Codex, Claude Code, Grok, Kimi Code, MiniMax).
//! - Per-provider parser versioning: bumping one provider never invalidates the other 5.
//! - Strictly bounded worker pool (`<= 4` concurrent file parsers total across all providers).
//! - Single-flight coalescing + generous freshness TTL (`150s`) + 0-change disk-write skip.

use chrono::{Duration as ChronoDuration, Local, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::claude_quota;
use crate::codebuddy_quota;
use crate::codex_quota;
use crate::commandcode_quota;
use crate::grok_quota;
use crate::kimi_quota;
use crate::minimax_quota::{self, MinimaxDbPaths};
use crate::qoder_quota::{self, QoderMigrationLedger};
use crate::storage::{
    ALL_PROVIDERS, PROVIDER_ANTIGRAVITY, PROVIDER_CLAUDE, PROVIDER_CODEBUDDY, PROVIDER_CODEX,
    PROVIDER_COMMANDCODE, PROVIDER_CUSTOM, PROVIDER_DOUBAOWORK, PROVIDER_DSH, PROVIDER_GROK,
    PROVIDER_KIMI, PROVIDER_MINIMAX, PROVIDER_QODER, PROVIDER_TRAE, PROVIDER_WORKBUDDY,
};
use crate::trae_quota;
use crate::token_usage::{
    self, AntigravityCandidate, HeatmapUsageReport, LocalTokenRangeReport, LocalTokenUsageReport,
    TokenTotals, UsageEvent, HEATMAP_SCAN_DAYS, HEATMAP_SCHEMA_VERSION, LONG_RANGE_DAYS, SCAN_DAYS,
};

// Re-alias chrono::Duration cleanly without colliding with std::time::Duration
type Days = ChronoDuration;

/// 三家新增来源 + 自定义 Agent 的会话数，顺序固定为 [workbuddy, doubaowork, dsh, custom]。
fn extra_session_counts(
    filter: &str,
    cutoff_date: chrono::NaiveDate,
    cutoff_sys: SystemTime,
) -> [u64; 4] {
    let mut out = [0u64; 4];
    let list: [(&'static str, usize); 4] = [
        (PROVIDER_WORKBUDDY, 0),
        (PROVIDER_DOUBAOWORK, 1),
        (PROVIDER_DSH, 2),
        (PROVIDER_CUSTOM, 3),
    ];
    for (provider, index) in list {
        if filter == "all" || filter == provider {
            let (sessions, _records) =
                crate::extra_usage::scan_local_usage(provider, cutoff_date, cutoff_sys);
            out[index] = sessions as u64;
        }
    }
    out
}

/// 三家新增来源（WorkBuddy / 豆包工作 / DeepSeek Harness）不走磁盘索引管线，
/// 直接从 Agent Meter 用量库读事件后并入聚合，口径与面板一致。
fn extra_usage_events(
    filter: &str,
    cutoff_date: chrono::NaiveDate,
    cutoff_sys: SystemTime,
) -> Vec<UsageEvent> {
    let providers: &[&'static str] = if filter == "all" {
        &[
            PROVIDER_WORKBUDDY,
            PROVIDER_DOUBAOWORK,
            PROVIDER_DSH,
            PROVIDER_CUSTOM,
        ]
    } else if filter == PROVIDER_WORKBUDDY {
        &[PROVIDER_WORKBUDDY]
    } else if filter == PROVIDER_DOUBAOWORK {
        &[PROVIDER_DOUBAOWORK]
    } else if filter == PROVIDER_DSH {
        &[PROVIDER_DSH]
    } else if filter == PROVIDER_CUSTOM {
        &[PROVIDER_CUSTOM]
    } else {
        &[]
    };

    let mut out: Vec<UsageEvent> = Vec::new();
    for provider in providers {
        let (_sessions, records) =
            crate::extra_usage::scan_local_usage(provider, cutoff_date, cutoff_sys);
        for rec in records {
            if rec.total_tokens == 0 {
                continue;
            }
            out.push(UsageEvent {
                local_date: rec.local_date,
                source: *provider,
                model: token_usage::pretty_model_name(&rec.model),
                totals: TokenTotals {
                    input_tokens: rec.input_tokens,
                    cached_input_tokens: rec.cached_input_tokens,
                    output_tokens: rec.output_tokens,
                    reasoning_tokens: rec.reasoning_tokens,
                    total_tokens: rec.total_tokens,
                    turns: rec.turns,
                },
            });
        }
    }
    out
}

pub const TOKEN_INDEX_FILENAME: &str = "token-index-v1.json.zst";
pub const TOKEN_INDEX_FORMAT_VERSION: u32 = 2;
/// Retain turns from the last 200 days inside any parsed file entry so a file parsed during
/// a Today or 30D scan never needs to be re-parsed when the user later opens 180D Overview/Share.
const PARSE_RETENTION_DAYS: i64 = 200;
/// Settled files whose mtime is at least 25 days old are compacted into post-dedup daily rollups
/// and preserved inside the index if upstream CLIs (e.g. Claude Code / Gemini CLI 30d GC) remove
/// the original session logs.
const ARCHIVE_COMPACT_AGE_DAYS: i64 = 25;
/// Files modified within 2 seconds of `scan_started` are parsed immediately for live accuracy
/// and flagged `hot_on_last_scan = true` so they are re-verified once they settle (>2s old).
const HOT_FILE_GRACE_SECS: u64 = 2;
/// Maximum allowed decompressed index size (256 MiB) to guard against corrupt archives.
const MAX_DECOMPRESSED_INDEX_BYTES: u64 = 256 * 1024 * 1024;
/// Strict upper bound on concurrent file-parsing worker threads to keep CPU & SSD IOPS gentle.
const MAX_SCAN_WORKERS: usize = 4;
/// Default freshness window for non-forced Overview / Models / Share queries (2.5 minutes).
pub const UI_FRESHNESS_TTL: Duration = Duration::from_secs(150);
/// Coalesce window for back-to-back `force = true` requests (e.g. Manual Refresh firing both
/// Overview and Share simultaneously).
const FORCE_COALESCE_WINDOW: Duration = Duration::from_secs(2);
/// Reuse window for Tray Today watcher right after a full/all-provider scan just ran.
const TODAY_FAST_REUSE_TTL: Duration = Duration::from_secs(15);

static SCAN_ID_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn expected_parser_version(provider: &str) -> u32 {
    match provider {
        PROVIDER_ANTIGRAVITY => 2,
        PROVIDER_CODEX => 2,
        PROVIDER_CLAUDE => 2,
        PROVIDER_GROK => 2,
        PROVIDER_KIMI => 2,
        PROVIDER_MINIMAX => 2,
        PROVIDER_CODEBUDDY => 3,
        PROVIDER_QODER => 2,
        PROVIDER_TRAE => 1,
        PROVIDER_COMMANDCODE => 2,
        _ => 1,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HeatmapScanProgressPayload {
    pub scan_id: u64,
    pub completed: usize,
    pub total: usize,
    pub provider: String,
    pub completed_providers: Vec<String>,
    pub active_providers: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenScanStats {
    pub sync_runs: u64,
    pub files_parsed: u64,
    pub files_cached: u64,
    pub entries_pruned: u64,
    pub index_writes: u64,
}

#[derive(Debug, Clone)]
pub struct ScanRoots {
    pub home_dir: Option<PathBuf>,
    pub codex_dir: Option<PathBuf>,
    pub claude_projects_dir: Option<PathBuf>,
    pub grok_roots: Vec<PathBuf>,
    pub kimi_sessions_dir: Option<PathBuf>,
    pub minimax_dbs: Option<MinimaxDbPaths>,
    pub codebuddy_projects_dirs: Vec<PathBuf>,
    pub qoder_projects_dirs: Vec<PathBuf>,
    pub qoder_migration_dbs: Vec<PathBuf>,
    pub trae_dirs: Vec<PathBuf>,
    pub commandcode_projects_dirs: Vec<PathBuf>,
}

impl ScanRoots {
    pub fn from_env() -> Self {
        Self {
            home_dir: dirs::home_dir(),
            codex_dir: codex_quota::default_codex_dir(),
            claude_projects_dir: claude_quota::default_claude_projects_dir(),
            grok_roots: grok_quota::default_grok_session_roots(),
            kimi_sessions_dir: kimi_quota::default_kimi_sessions_dir(),
            minimax_dbs: minimax_quota::default_minimax_db_paths(),
            codebuddy_projects_dirs: codebuddy_quota::default_codebuddy_projects_dirs(),
            qoder_projects_dirs: qoder_quota::default_qoder_projects_dirs(),
            qoder_migration_dbs: qoder_quota::default_qoder_migration_dbs(),
            trae_dirs: trae_quota::default_trae_dirs(),
            commandcode_projects_dirs: commandcode_quota::default_commandcode_projects_dirs(),
        }
    }

    #[cfg(test)]
    pub fn under_home(home: &Path) -> Self {
        Self {
            home_dir: Some(home.to_path_buf()),
            codex_dir: Some(home.join(".codex")),
            claude_projects_dir: Some(home.join(".claude").join("projects")),
            grok_roots: vec![
                home.join(".grok").join("sessions"),
                home.join(".grok").join("archived_sessions"),
            ],
            kimi_sessions_dir: Some(home.join(".kimi-code").join("sessions")),
            minimax_dbs: Some(minimax_quota::minimax_db_paths_under(&home.join(".minimax"))),
            codebuddy_projects_dirs: vec![home.join(".codebuddy").join("projects")],
            qoder_projects_dirs: vec![
                home.join(".qoder-cn").join("projects"),
                home.join(".qoder").join("projects"),
            ],
            qoder_migration_dbs: qoder_quota::discover_qoder_migration_dbs_in_roots(&[
                home.join("Library").join("Application Support"),
                home.join(".config"),
            ]),
            trae_dirs: vec![home.join(".trae").join("cli")],
            commandcode_projects_dirs: vec![home.join(".commandcode").join("projects")],
        }
    }
    pub fn effective_qoder_migration_dbs(&self) -> Vec<PathBuf> {
        let mut dbs = self.qoder_migration_dbs.clone();
        if let Some(ref home) = self.home_dir {
            let mut extra = qoder_quota::discover_qoder_migration_dbs_in_roots(&[
                home.join("Library").join("Application Support"),
                home.join(".config"),
            ]);
            for p in extra.drain(..) {
                if !dbs.contains(&p) {
                    dbs.push(p);
                }
            }
            dbs.sort();
            dbs.dedup();
        }
        dbs
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    pub byte_len: u64,
    #[serde(default)]
    pub inode: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DailyModelTotals {
    pub local_date: NaiveDate,
    pub model: String,
    pub totals: TokenTotals,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GeminiIndexedTurn {
    pub local_date: NaiveDate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<String>,
    pub model: String,
    pub totals: TokenTotals,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodexIndexedTurn {
    #[serde(skip)]
    pub request_cache_writes: Option<u64>,
    pub local_date: NaiveDate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resp_id: Option<String>,
    pub model: String,
    pub totals: TokenTotals,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClaudeIndexedTurn {
    // Only raw, freshly parsed turns have the pricing detail. Never change the disk format.
    #[serde(skip)]
    pub cache_writes: Option<claude_quota::CacheWrites>,
    pub local_date: NaiveDate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<String>,
    pub model: String,
    pub totals: TokenTotals,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GrokIndexedTurn {
    pub local_date: NaiveDate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_id: Option<String>,
    pub models: Vec<(String, TokenTotals)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "k")]
pub enum IndexedPayload {
    Antigravity {
        db_path: String,
        daily: Vec<DailyModelTotals>,
    },
    Gemini {
        path: String,
        session_id: String,
        turns: Vec<GeminiIndexedTurn>,
    },
    Codex {
        path: String,
        is_zstd: bool,
        logical_name: String,
        turns: Vec<CodexIndexedTurn>,
    },
    Claude {
        path: String,
        turns: Vec<ClaudeIndexedTurn>,
    },
    Grok {
        updates_path: String,
        created_at: String,
        is_subagent_child: bool,
        turns: Vec<GrokIndexedTurn>,
    },
    Kimi {
        session_key: String,
        daily: Vec<DailyModelTotals>,
    },
    Minimax {
        daily: Vec<DailyModelTotals>,
        session_dates: Vec<(String, NaiveDate)>,
    },
    Codebuddy {
        path: String,
        turns: Vec<ClaudeIndexedTurn>,
    },
    Qoder {
        path: String,
        turns: Vec<ClaudeIndexedTurn>,
    },
    Trae {
        path: String,
        is_zstd: bool,
        logical_name: String,
        turns: Vec<CodexIndexedTurn>,
    },
    CommandCode {
        path: String,
        turns: Vec<ClaudeIndexedTurn>,
    },
    /// Post-dedup daily rollup for settled aged entries (>= 25d old). Keeps 180D index compact
    /// and preserves historical usage if upstream CLIs delete old raw logs (e.g. 30d GC).
    CompactedDaily {
        source: String,
        #[serde(default)]
        session_key: String,
        daily: Vec<DailyModelTotals>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndexedEntry {
    pub stamp: Vec<Option<FileStamp>>,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    #[serde(default)]
    pub hot_on_last_scan: bool,
    pub payload: IndexedPayload,
}

impl IndexedEntry {
    fn modified_since(&self, cutoff: (i64, u32)) -> bool {
        (self.mtime_secs, self.mtime_nanos) >= cutoff
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderIndexSection {
    pub parser_version: u32,
    /// Maximum horizon (in days, e.g. 1, 30, 98) already indexed on disk for this provider.
    #[serde(default)]
    pub covered_days: i64,
    pub entries: BTreeMap<String, IndexedEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenIndex {
    pub format_version: u32,
    pub providers: BTreeMap<String, ProviderIndexSection>,
}

impl Default for TokenIndex {
    fn default() -> Self {
        let mut providers = BTreeMap::new();
        for &p in ALL_PROVIDERS {
            providers.insert(
                p.to_string(),
                ProviderIndexSection {
                    parser_version: expected_parser_version(p),
                    covered_days: 0,
                    entries: BTreeMap::new(),
                },
            );
        }
        Self {
            format_version: TOKEN_INDEX_FORMAT_VERSION,
            providers,
        }
    }
}

impl TokenIndex {
    /// Enforce format & per-provider parser versions. Returns `true` if any section was reset.
    pub fn sanitize_versions(&mut self) -> bool {
        if self.format_version != TOKEN_INDEX_FORMAT_VERSION {
            *self = Self::default();
            return true;
        }
        let mut mutated = false;
        for &prov in ALL_PROVIDERS {
            let expected = expected_parser_version(prov);
            match self.providers.get_mut(prov) {
                Some(sec) => {
                    if sec.parser_version != expected {
                        sec.parser_version = expected;
                        sec.covered_days = 0;
                        sec.entries.clear();
                        mutated = true;
                    }
                }
                None => {
                    self.providers.insert(
                        prov.to_string(),
                        ProviderIndexSection {
                            parser_version: expected,
                            covered_days: 0,
                            entries: BTreeMap::new(),
                        },
                    );
                    mutated = true;
                }
            }
        }
        mutated
    }
}

fn system_time_to_tuple(st: SystemTime) -> (i64, u32) {
    match st.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            if d.subsec_nanos() == 0 {
                (-(d.as_secs() as i64), 0)
            } else {
                (-(d.as_secs() as i64) - 1, 1_000_000_000 - d.subsec_nanos())
            }
        }
    }
}

#[cfg(unix)]
fn metadata_inode(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

#[cfg(not(unix))]
fn metadata_inode(_meta: &fs::Metadata) -> u64 {
    0
}

fn stat_file(path: &Path) -> Option<(FileStamp, SystemTime)> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime = meta.modified().ok()?;
    let (mtime_secs, mtime_nanos) = system_time_to_tuple(mtime);
    Some((
        FileStamp {
            mtime_secs,
            mtime_nanos,
            byte_len: meta.len(),
            inode: metadata_inode(&meta),
        },
        mtime,
    ))
}

fn is_mtime_hot(mtime: SystemTime, scan_started: SystemTime) -> bool {
    match scan_started.duration_since(mtime) {
        Ok(age) => age < Duration::from_secs(HOT_FILE_GRACE_SECS),
        Err(_) => true,
    }
}

fn inspect_composite_paths(
    paths: &[&Path],
    scan_started: SystemTime,
) -> (Vec<Option<FileStamp>>, (i64, u32), bool) {
    let mut stamps = Vec::with_capacity(paths.len());
    let mut max_mtime: (i64, u32) = (i64::MIN, 0);
    let mut any_hot = false;
    for p in paths {
        if let Some((st, mtime)) = stat_file(p) {
            if (st.mtime_secs, st.mtime_nanos) > max_mtime {
                max_mtime = (st.mtime_secs, st.mtime_nanos);
            }
            if is_mtime_hot(mtime, scan_started) {
                any_hot = true;
            }
            stamps.push(Some(st));
        } else {
            stamps.push(None);
        }
    }
    (stamps, max_mtime, any_hot)
}

fn load_index_from_disk(path: &Path) -> Option<TokenIndex> {
    let file = File::open(path).ok()?;
    let decoder = zstd::stream::read::Decoder::new(file).ok()?;
    let mut limited = decoder.take(MAX_DECOMPRESSED_INDEX_BYTES + 1);
    let mut index: TokenIndex = serde_json::from_reader(&mut limited).ok()?;
    if limited.limit() == 0 {
        return None;
    }
    let _ = index.sanitize_versions();
    Some(index)
}

fn save_index_json_to_disk(path: &Path, json_bytes: &[u8]) -> Result<(), String> {
    let compressed = zstd::stream::encode_all(json_bytes, 3)
        .map_err(|e| format!("Failed to compress token index: {e}"))?;
    crate::storage::write_atomic_bytes(path, &compressed)
}

fn aggregate_daily_models<I>(iter: I) -> Vec<DailyModelTotals>
where
    I: IntoIterator<Item = (NaiveDate, String, TokenTotals)>,
{
    let mut map: BTreeMap<(NaiveDate, String), TokenTotals> = BTreeMap::new();
    for (date, model, tot) in iter {
        if tot.total_tokens == 0 {
            continue;
        }
        map.entry((date, model)).or_default().add(&tot);
    }
    map.into_iter()
        .map(|((local_date, model), totals)| DailyModelTotals {
            local_date,
            model,
            totals,
        })
        .collect()
}

enum DirtyJobSpec {
    Antigravity {
        entry_key: String,
        cand: AntigravityCandidate,
        stamp: Vec<Option<FileStamp>>,
        mtime: (i64, u32),
        hot: bool,
    },
    Gemini {
        entry_key: String,
        path: PathBuf,
        stamp: Vec<Option<FileStamp>>,
        mtime: (i64, u32),
        hot: bool,
    },
    Codex {
        entry_key: String,
        path: PathBuf,
        stamp: Vec<Option<FileStamp>>,
        mtime: (i64, u32),
        hot: bool,
    },
    Claude {
        entry_key: String,
        path: PathBuf,
        stamp: Vec<Option<FileStamp>>,
        mtime: (i64, u32),
        hot: bool,
    },
    Grok {
        entry_key: String,
        cand: grok_quota::GrokCandidateSession,
        stamp: Vec<Option<FileStamp>>,
        mtime: (i64, u32),
        hot: bool,
    },
    Kimi {
        entry_key: String,
        cand: kimi_quota::KimiCandidateFile,
        stamp: Vec<Option<FileStamp>>,
        mtime: (i64, u32),
        hot: bool,
    },
    Minimax {
        entry_key: String,
        paths: MinimaxDbPaths,
        stamp: Vec<Option<FileStamp>>,
        mtime: (i64, u32),
        hot: bool,
    },
    Codebuddy {
        entry_key: String,
        path: PathBuf,
        stamp: Vec<Option<FileStamp>>,
        mtime: (i64, u32),
        hot: bool,
    },
    Qoder {
        entry_key: String,
        path: PathBuf,
        ledger: Arc<QoderMigrationLedger>,
        stamp: Vec<Option<FileStamp>>,
        mtime: (i64, u32),
        hot: bool,
    },
    Trae {
        entry_key: String,
        path: PathBuf,
        stamp: Vec<Option<FileStamp>>,
        mtime: (i64, u32),
        hot: bool,
    },
    CommandCode {
        entry_key: String,
        path: PathBuf,
        stamp: Vec<Option<FileStamp>>,
        mtime: (i64, u32),
        hot: bool,
    },
}

struct DirtyJob {
    provider_idx: usize,
    provider: &'static str,
    spec: DirtyJobSpec,
}

impl DirtyJob {
    fn execute(
        &self,
        retention_cutoff_date: NaiveDate,
    ) -> Option<(&'static str, String, IndexedEntry)> {
        match &self.spec {
            DirtyJobSpec::Antigravity {
                entry_key,
                cand,
                stamp,
                mtime,
                hot,
            } => {
                let evs = if cand.db_path.is_file() {
                    match token_usage::try_scan_single_antigravity_session(
                        &cand.uuid,
                        &cand.db_path,
                        &cand.transcript_full,
                        &cand.transcript_compact,
                        retention_cutoff_date,
                    ) {
                        Ok(evs) => evs,
                        Err(_) => return None,
                    }
                } else if stamp.first().is_some_and(Option::is_some) {
                    return None;
                } else {
                    Vec::new()
                };
                let daily = aggregate_daily_models(
                    evs.into_iter().map(|e| (e.local_date, e.model, e.totals)),
                );
                Some((
                    self.provider,
                    entry_key.clone(),
                    IndexedEntry {
                        stamp: stamp.clone(),
                        mtime_secs: mtime.0,
                        mtime_nanos: mtime.1,
                        hot_on_last_scan: *hot,
                        payload: IndexedPayload::Antigravity {
                            db_path: cand.db_path.to_string_lossy().into_owned(),
                            daily,
                        },
                    },
                ))
            }
            DirtyJobSpec::Gemini {
                entry_key,
                path,
                stamp,
                mtime,
                hot,
            } => {
                let (session_id, parsed_turns) =
                    token_usage::parse_gemini_candidate_file(path, retention_cutoff_date);
                let turns = parsed_turns
                    .into_iter()
                    .map(|t| GeminiIndexedTurn {
                        local_date: t.local_date,
                        msg_id: t.msg_id,
                        model: t.model,
                        totals: t.totals,
                    })
                    .collect();
                Some((
                    self.provider,
                    entry_key.clone(),
                    IndexedEntry {
                        stamp: stamp.clone(),
                        mtime_secs: mtime.0,
                        mtime_nanos: mtime.1,
                        hot_on_last_scan: *hot,
                        payload: IndexedPayload::Gemini {
                            path: path.to_string_lossy().into_owned(),
                            session_id,
                            turns,
                        },
                    },
                ))
            }
            DirtyJobSpec::Codex {
                entry_key,
                path,
                stamp,
                mtime,
                hot,
            } => {
                let tagged = codex_quota::parse_codex_rollout_file(path, retention_cutoff_date);
                let turns = tagged
                    .into_iter()
                    .filter(|(_, rec)| rec.total_tokens > 0)
                    .map(|(resp_id, rec)| CodexIndexedTurn {
                        request_cache_writes: rec.request_cache_writes,
                        local_date: rec.local_date,
                        resp_id,
                        model: token_usage::pretty_model_name(&rec.model),
                        totals: TokenTotals {
                            input_tokens: rec.input_tokens,
                            cached_input_tokens: rec.cached_input_tokens,
                            output_tokens: rec.output_tokens,
                            reasoning_tokens: rec.reasoning_tokens,
                            total_tokens: rec.total_tokens,
                            turns: rec.turns,
                        },
                    })
                    .collect();
                Some((
                    self.provider,
                    entry_key.clone(),
                    IndexedEntry {
                        stamp: stamp.clone(),
                        mtime_secs: mtime.0,
                        mtime_nanos: mtime.1,
                        hot_on_last_scan: *hot,
                        payload: IndexedPayload::Codex {
                            path: path.to_string_lossy().into_owned(),
                            is_zstd: codex_quota::is_zstd_rollout_file(path),
                            logical_name: codex_quota::logical_rollout_name(path),
                            turns,
                        },
                    },
                ))
            }
            DirtyJobSpec::Claude {
                entry_key,
                path,
                stamp,
                mtime,
                hot,
            } => {
                let parsed = claude_quota::parse_claude_jsonl_file(path, retention_cutoff_date);
                let turns = parsed
                    .into_iter()
                    .filter(|(_, rec)| rec.total_tokens > 0)
                    .map(|(msg_id, rec)| ClaudeIndexedTurn {
                        cache_writes: Some(rec.cache_writes),
                        local_date: rec.local_date,
                        msg_id,
                        model: token_usage::pretty_model_name(&rec.model),
                        totals: TokenTotals {
                            input_tokens: rec.input_tokens,
                            cached_input_tokens: rec.cached_input_tokens,
                            output_tokens: rec.output_tokens,
                            reasoning_tokens: rec.reasoning_tokens,
                            total_tokens: rec.total_tokens,
                            turns: rec.turns,
                        },
                    })
                    .collect();
                Some((
                    self.provider,
                    entry_key.clone(),
                    IndexedEntry {
                        stamp: stamp.clone(),
                        mtime_secs: mtime.0,
                        mtime_nanos: mtime.1,
                        hot_on_last_scan: *hot,
                        payload: IndexedPayload::Claude {
                            path: path.to_string_lossy().into_owned(),
                            turns,
                        },
                    },
                ))
            }
            DirtyJobSpec::Grok {
                entry_key,
                cand,
                stamp,
                mtime,
                hot,
            } => {
                let parsed = grok_quota::parse_grok_session(cand, retention_cutoff_date);
                let turns = parsed
                    .turns
                    .into_iter()
                    .map(|t| GrokIndexedTurn {
                        local_date: t.local_date,
                        prompt_id: t.prompt_id,
                        models: t
                            .records
                            .into_iter()
                            .filter(|r| r.total_tokens > 0)
                            .map(|r| {
                                (
                                    token_usage::pretty_model_name(&r.model),
                                    TokenTotals {
                                        input_tokens: r.input_tokens,
                                        cached_input_tokens: r.cached_input_tokens,
                                        output_tokens: r.output_tokens,
                                        reasoning_tokens: r.reasoning_tokens,
                                        total_tokens: r.total_tokens,
                                        turns: r.turns,
                                    },
                                )
                            })
                            .collect(),
                    })
                    .collect();
                Some((
                    self.provider,
                    entry_key.clone(),
                    IndexedEntry {
                        stamp: stamp.clone(),
                        mtime_secs: mtime.0,
                        mtime_nanos: mtime.1,
                        hot_on_last_scan: *hot,
                        payload: IndexedPayload::Grok {
                            updates_path: cand.updates_path.to_string_lossy().into_owned(),
                            created_at: parsed.created_at,
                            is_subagent_child: parsed.is_subagent_child,
                            turns,
                        },
                    },
                ))
            }
            DirtyJobSpec::Kimi {
                entry_key,
                cand,
                stamp,
                mtime,
                hot,
            } => {
                let recs = kimi_quota::parse_kimi_wire_file(&cand.wire_path, retention_cutoff_date);
                let daily = aggregate_daily_models(recs.into_iter().map(|r| {
                    (
                        r.local_date,
                        token_usage::pretty_model_name(&r.model),
                        TokenTotals {
                            input_tokens: r.input_tokens,
                            cached_input_tokens: r.cached_input_tokens,
                            output_tokens: r.output_tokens,
                            reasoning_tokens: r.reasoning_tokens,
                            total_tokens: r.total_tokens,
                            turns: r.turns,
                        },
                    )
                }));
                Some((
                    self.provider,
                    entry_key.clone(),
                    IndexedEntry {
                        stamp: stamp.clone(),
                        mtime_secs: mtime.0,
                        mtime_nanos: mtime.1,
                        hot_on_last_scan: *hot,
                        payload: IndexedPayload::Kimi {
                            session_key: cand.session_key.clone(),
                            daily,
                        },
                    },
                ))
            }
            DirtyJobSpec::Minimax {
                entry_key,
                paths,
                stamp,
                mtime,
                hot,
            } => {
                let retention_sys = SystemTime::UNIX_EPOCH;
                let Ok(rows) = minimax_quota::try_scan_minimax_dbs_rows(
                    paths,
                    retention_cutoff_date,
                    retention_sys,
                ) else {
                    return None;
                };
                let mut sess_dates_set: HashSet<(String, NaiveDate)> = HashSet::new();
                let mut tuples = Vec::with_capacity(rows.len());
                for row in rows {
                    if !row.session_id.is_empty() {
                        sess_dates_set.insert((row.session_id, row.local_date));
                    }
                    let r = row.record;
                    tuples.push((
                        r.local_date,
                        token_usage::pretty_model_name(&r.model),
                        TokenTotals {
                            input_tokens: r.input_tokens,
                            cached_input_tokens: r.cached_input_tokens,
                            output_tokens: r.output_tokens,
                            reasoning_tokens: r.reasoning_tokens,
                            total_tokens: r.total_tokens,
                            turns: r.turns,
                        },
                    ));
                }
                let daily = aggregate_daily_models(tuples);
                let mut session_dates: Vec<(String, NaiveDate)> = sess_dates_set.into_iter().collect();
                session_dates.sort();
                Some((
                    self.provider,
                    entry_key.clone(),
                    IndexedEntry {
                        stamp: stamp.clone(),
                        mtime_secs: mtime.0,
                        mtime_nanos: mtime.1,
                        hot_on_last_scan: *hot,
                        payload: IndexedPayload::Minimax {
                            daily,
                            session_dates,
                        },
                    },
                ))
            }
            DirtyJobSpec::Codebuddy {
                entry_key,
                path,
                stamp,
                mtime,
                hot,
            } => {
                let parsed = codebuddy_quota::parse_codebuddy_jsonl_file(path, retention_cutoff_date);
                let turns = parsed
                    .into_iter()
                    .filter(|(_, rec)| rec.total_tokens > 0)
                    .map(|(msg_id, rec)| ClaudeIndexedTurn {
                        cache_writes: None,
                        local_date: rec.local_date,
                        msg_id,
                        model: token_usage::pretty_model_name(&rec.model),
                        totals: TokenTotals {
                            input_tokens: rec.input_tokens,
                            cached_input_tokens: rec.cached_input_tokens,
                            output_tokens: rec.output_tokens,
                            reasoning_tokens: rec.reasoning_tokens,
                            total_tokens: rec.total_tokens,
                            turns: rec.turns,
                        },
                    })
                    .collect();
                Some((
                    self.provider,
                    entry_key.clone(),
                    IndexedEntry {
                        stamp: stamp.clone(),
                        mtime_secs: mtime.0,
                        mtime_nanos: mtime.1,
                        hot_on_last_scan: *hot,
                        payload: IndexedPayload::Codebuddy {
                            path: path.to_string_lossy().into_owned(),
                            turns,
                        },
                    },
                ))
            }
            DirtyJobSpec::Qoder {
                entry_key,
                path,
                ledger,
                stamp,
                mtime,
                hot,
            } => {
                let parsed = qoder_quota::parse_qoder_jsonl_file(path, retention_cutoff_date, ledger);
                let turns = parsed
                    .into_iter()
                    .filter(|(_, rec)| rec.total_tokens > 0)
                    .map(|(msg_id, rec)| ClaudeIndexedTurn {
                        cache_writes: None,
                        local_date: rec.local_date,
                        msg_id,
                        model: token_usage::pretty_model_name(&rec.model),
                        totals: TokenTotals {
                            input_tokens: rec.input_tokens,
                            cached_input_tokens: rec.cached_input_tokens,
                            output_tokens: rec.output_tokens,
                            reasoning_tokens: rec.reasoning_tokens,
                            total_tokens: rec.total_tokens,
                            turns: rec.turns,
                        },
                    })
                    .collect();
                Some((
                    self.provider,
                    entry_key.clone(),
                    IndexedEntry {
                        stamp: stamp.clone(),
                        mtime_secs: mtime.0,
                        mtime_nanos: mtime.1,
                        hot_on_last_scan: *hot,
                        payload: IndexedPayload::Qoder {
                            path: path.to_string_lossy().into_owned(),
                            turns,
                        },
                    },
                ))
            }
            DirtyJobSpec::Trae {
                entry_key,
                path,
                stamp,
                mtime,
                hot,
            } => {
                let tagged = trae_quota::parse_trae_rollout_file(path, retention_cutoff_date);
                let turns = tagged
                    .into_iter()
                    .filter(|(_, rec)| rec.total_tokens > 0)
                    .map(|(resp_id, rec)| CodexIndexedTurn {
                        request_cache_writes: None,
                        local_date: rec.local_date,
                        resp_id,
                        model: token_usage::pretty_model_name(&rec.model),
                        totals: TokenTotals {
                            input_tokens: rec.input_tokens,
                            cached_input_tokens: rec.cached_input_tokens,
                            output_tokens: rec.output_tokens,
                            reasoning_tokens: rec.reasoning_tokens,
                            total_tokens: rec.total_tokens,
                            turns: rec.turns,
                        },
                    })
                    .collect();
                Some((
                    self.provider,
                    entry_key.clone(),
                    IndexedEntry {
                        stamp: stamp.clone(),
                        mtime_secs: mtime.0,
                        mtime_nanos: mtime.1,
                        hot_on_last_scan: *hot,
                        payload: IndexedPayload::Trae {
                            path: path.to_string_lossy().into_owned(),
                            is_zstd: codex_quota::is_zstd_rollout_file(path),
                            logical_name: codex_quota::logical_rollout_name(path),
                            turns,
                        },
                    },
                ))
            }
            DirtyJobSpec::CommandCode {
                entry_key,
                path,
                stamp,
                mtime,
                hot,
            } => {
                let parsed =
                    commandcode_quota::parse_commandcode_jsonl_file(path, retention_cutoff_date);
                let turns = parsed
                    .into_iter()
                    .filter(|(_, rec)| rec.total_tokens > 0)
                    .map(|(msg_id, rec)| ClaudeIndexedTurn {
                        cache_writes: None,
                        local_date: rec.local_date,
                        msg_id,
                        model: token_usage::pretty_model_name(&rec.model),
                        totals: TokenTotals {
                            input_tokens: rec.input_tokens,
                            cached_input_tokens: rec.cached_input_tokens,
                            output_tokens: rec.output_tokens,
                            reasoning_tokens: rec.reasoning_tokens,
                            total_tokens: rec.total_tokens,
                            turns: rec.turns,
                        },
                    })
                    .collect();
                Some((
                    self.provider,
                    entry_key.clone(),
                    IndexedEntry {
                        stamp: stamp.clone(),
                        mtime_secs: mtime.0,
                        mtime_nanos: mtime.1,
                        hot_on_last_scan: *hot,
                        payload: IndexedPayload::CommandCode {
                            path: path.to_string_lossy().into_owned(),
                            turns,
                        },
                    },
                ))
            }
        }
    }
}

fn cutoff_sys_for_horizon(today: NaiveDate, horizon_days: i64, now_sys: SystemTime) -> SystemTime {
    if horizon_days <= 1 {
        token_usage::today_cutoff_system_time(today)
    } else if horizon_days <= SCAN_DAYS {
        now_sys
            .checked_sub(Duration::from_secs((SCAN_DAYS as u64 + 1) * 86_400))
            .unwrap_or(SystemTime::UNIX_EPOCH)
    } else {
        let days = horizon_days.max(HEATMAP_SCAN_DAYS) as u64;
        now_sys
            .checked_sub(Duration::from_secs((days + 2) * 86_400))
            .unwrap_or(SystemTime::UNIX_EPOCH)
    }
}

struct CachedEntryMeta {
    stamp: Vec<Option<FileStamp>>,
    hot_on_last_scan: bool,
    antigravity_db_path: Option<String>,
}

fn snapshot_section_meta(sec: Option<&ProviderIndexSection>) -> HashMap<String, CachedEntryMeta> {
    let Some(sec) = sec else {
        return HashMap::new();
    };
    sec.entries
        .iter()
        .map(|(k, e)| {
            let antigravity_db_path = match &e.payload {
                IndexedPayload::Antigravity { db_path, .. } => Some(db_path.clone()),
                _ => None,
            };
            (
                k.clone(),
                CachedEntryMeta {
                    stamp: e.stamp.clone(),
                    hot_on_last_scan: e.hot_on_last_scan,
                    antigravity_db_path,
                },
            )
        })
        .collect()
}

fn is_meta_cache_hit(
    existing: Option<&CachedEntryMeta>,
    stamp: &[Option<FileStamp>],
    hot_now: bool,
) -> bool {
    let Some(ex) = existing else {
        return false;
    };
    !ex.hot_on_last_scan && !hot_now && ex.stamp.as_slice() == stamp
}

struct ProviderDiscoveryPlan {
    provider: &'static str,
    horizon_days: i64,
    scan_cutoff_tuple: (i64, u32),
    seen_keys: HashSet<String>,
    dirty_specs: Vec<DirtyJobSpec>,
    cached_hits: u64,
    discovery_incomplete: bool,
}

fn discover_provider_plan(
    provider: &'static str,
    horizon_days: i64,
    today: NaiveDate,
    scan_started: SystemTime,
    roots: &ScanRoots,
    existing_meta: &HashMap<String, CachedEntryMeta>,
) -> ProviderDiscoveryPlan {
    let scan_cutoff_sys = cutoff_sys_for_horizon(today, horizon_days, scan_started);
    let scan_cutoff_tuple = system_time_to_tuple(scan_cutoff_sys);
    let mut seen_keys = HashSet::new();
    let mut dirty_specs = Vec::new();
    let mut cached_hits = 0u64;
    let mut discovery_incomplete = false;

    match provider {
        PROVIDER_ANTIGRAVITY => {
            if let Some(ref home) = roots.home_dir {
                for cand in token_usage::collect_antigravity_candidates(home, scan_cutoff_sys) {
                    let entry_key = format!("agy:{}", cand.key);
                    let (stamp, mtime, hot) = inspect_composite_paths(
                        &[
                            &cand.db_path,
                            &cand.wal_path,
                            &cand.transcript_full,
                            &cand.transcript_compact,
                        ],
                        scan_started,
                    );
                    if mtime.0 == i64::MIN {
                        continue;
                    }
                    seen_keys.insert(entry_key.clone());
                    let existing = existing_meta.get(&entry_key);
                    let same_db_path = existing.is_some_and(|e| {
                        e.antigravity_db_path
                            .as_deref()
                            .is_some_and(|p| p == cand.db_path.to_string_lossy().as_ref())
                    });
                    if same_db_path && is_meta_cache_hit(existing, &stamp, hot) {
                        cached_hits += 1;
                    } else {
                        dirty_specs.push(DirtyJobSpec::Antigravity {
                            entry_key,
                            cand,
                            stamp,
                            mtime,
                            hot,
                        });
                    }
                }

                for path in token_usage::collect_gemini_candidates(home, scan_cutoff_sys) {
                    let entry_key = format!("gem:{}", path.to_string_lossy());
                    let (stamp, mtime, hot) = inspect_composite_paths(&[&path], scan_started);
                    if mtime.0 == i64::MIN {
                        continue;
                    }
                    seen_keys.insert(entry_key.clone());
                    let existing = existing_meta.get(&entry_key);
                    if is_meta_cache_hit(existing, &stamp, hot) {
                        cached_hits += 1;
                    } else {
                        dirty_specs.push(DirtyJobSpec::Gemini {
                            entry_key,
                            path,
                            stamp,
                            mtime,
                            hot,
                        });
                    }
                }
            }
        }
        PROVIDER_CODEX => {
            if let Some(ref codex_dir) = roots.codex_dir {
                for path in
                    codex_quota::collect_codex_rollout_candidates(codex_dir, scan_cutoff_sys)
                {
                    let entry_key = path.to_string_lossy().into_owned();
                    let (stamp, mtime, hot) = inspect_composite_paths(&[&path], scan_started);
                    if mtime.0 == i64::MIN {
                        continue;
                    }
                    seen_keys.insert(entry_key.clone());
                    let existing = existing_meta.get(&entry_key);
                    if is_meta_cache_hit(existing, &stamp, hot) {
                        cached_hits += 1;
                    } else {
                        dirty_specs.push(DirtyJobSpec::Codex {
                            entry_key,
                            path,
                            stamp,
                            mtime,
                            hot,
                        });
                    }
                }
            }
        }
        PROVIDER_CLAUDE => {
            if let Some(ref projects_dir) = roots.claude_projects_dir {
                for path in
                    claude_quota::collect_claude_jsonl_candidates(projects_dir, scan_cutoff_sys)
                {
                    let entry_key = path.to_string_lossy().into_owned();
                    let (stamp, mtime, hot) = inspect_composite_paths(&[&path], scan_started);
                    if mtime.0 == i64::MIN {
                        continue;
                    }
                    seen_keys.insert(entry_key.clone());
                    let existing = existing_meta.get(&entry_key);
                    if is_meta_cache_hit(existing, &stamp, hot) {
                        cached_hits += 1;
                    } else {
                        dirty_specs.push(DirtyJobSpec::Claude {
                            entry_key,
                            path,
                            stamp,
                            mtime,
                            hot,
                        });
                    }
                }
            }
        }
        PROVIDER_GROK => {
            for cand in
                grok_quota::collect_grok_session_candidates(&roots.grok_roots, scan_cutoff_sys)
            {
                let entry_key = cand.updates_path.to_string_lossy().into_owned();
                let Some((_, updates_st)) = stat_file(&cand.updates_path) else {
                    continue;
                };
                let updates_mtime = system_time_to_tuple(updates_st);
                let (stamp, _, hot) = inspect_composite_paths(
                    &[&cand.updates_path, &cand.summary_path],
                    scan_started,
                );
                seen_keys.insert(entry_key.clone());
                let existing = existing_meta.get(&entry_key);
                if is_meta_cache_hit(existing, &stamp, hot) {
                    cached_hits += 1;
                } else {
                    dirty_specs.push(DirtyJobSpec::Grok {
                        entry_key,
                        cand,
                        stamp,
                        mtime: updates_mtime,
                        hot,
                    });
                }
            }
        }
        PROVIDER_KIMI => {
            if let Some(ref sessions_dir) = roots.kimi_sessions_dir {
                for cand in kimi_quota::collect_kimi_wire_candidates(sessions_dir, scan_cutoff_sys)
                {
                    let entry_key = cand.wire_path.to_string_lossy().into_owned();
                    let (stamp, mtime, hot) =
                        inspect_composite_paths(&[&cand.wire_path], scan_started);
                    if mtime.0 == i64::MIN {
                        continue;
                    }
                    seen_keys.insert(entry_key.clone());
                    let existing = existing_meta.get(&entry_key);
                    if is_meta_cache_hit(existing, &stamp, hot) {
                        cached_hits += 1;
                    } else {
                        dirty_specs.push(DirtyJobSpec::Kimi {
                            entry_key,
                            cand,
                            stamp,
                            mtime,
                            hot,
                        });
                    }
                }
            }
        }
        PROVIDER_MINIMAX => {
            if let Some(ref db_paths) = roots.minimax_dbs {
                let (stamp, mtime, hot) = inspect_composite_paths(
                    &[
                        &db_paths.v2_db,
                        &db_paths.v2_wal,
                        &db_paths.legacy_db,
                        &db_paths.legacy_wal,
                    ],
                    scan_started,
                );
                if mtime.0 != i64::MIN {
                    let entry_key = String::from("minimax:dbs");
                    seen_keys.insert(entry_key.clone());
                    let existing = existing_meta.get(&entry_key);
                    if is_meta_cache_hit(existing, &stamp, hot) {
                        cached_hits += 1;
                    } else {
                        dirty_specs.push(DirtyJobSpec::Minimax {
                            entry_key,
                            paths: db_paths.clone(),
                            stamp,
                            mtime,
                            hot,
                        });
                    }
                }
            }
        }
        PROVIDER_CODEBUDDY => {
            for path in codebuddy_quota::collect_codebuddy_jsonl_candidates(
                &roots.codebuddy_projects_dirs,
                scan_cutoff_sys,
            ) {
                let entry_key = path.to_string_lossy().into_owned();
                let (stamp, mtime, hot) = inspect_composite_paths(&[&path], scan_started);
                if mtime.0 == i64::MIN {
                    continue;
                }
                seen_keys.insert(entry_key.clone());
                let existing = existing_meta.get(&entry_key);
                if is_meta_cache_hit(existing, &stamp, hot) {
                    cached_hits += 1;
                } else {
                    dirty_specs.push(DirtyJobSpec::Codebuddy {
                        entry_key,
                        path,
                        stamp,
                        mtime,
                        hot,
                    });
                }
            }
        }
        PROVIDER_QODER => {
            let candidates = qoder_quota::collect_qoder_jsonl_candidates(
                &roots.qoder_projects_dirs,
                scan_cutoff_sys,
            );
            if !candidates.is_empty() {
                let migration_dbs = roots.effective_qoder_migration_dbs();
                match QoderMigrationLedger::try_load(&migration_dbs) {
                    Ok(loaded_ledger) => {
                        let ledger = Arc::new(loaded_ledger);
                        for path in candidates {
                            let entry_key = path.to_string_lossy().into_owned();
                            let (mut stamp, mtime, hot) =
                                inspect_composite_paths(&[&path], scan_started);
                            if mtime.0 == i64::MIN {
                                continue;
                            }
                            // Per-file migration ledger stamp: only invalidates the specific JSONL
                            // whose `migration_ledger` row (including uncheckpointed `-wal` writes)
                            // changed, avoiding full-corpus cache thrashing on unrelated DB tables.
                            let mig_stamp = ledger.entry_fingerprint(&path).map(
                                |(imported_at_ms, emitted_lines, is_final)| FileStamp {
                                    mtime_secs: imported_at_ms,
                                    mtime_nanos: is_final as u32,
                                    byte_len: emitted_lines,
                                    inode: is_final,
                                },
                            );
                            stamp.push(mig_stamp);
                            seen_keys.insert(entry_key.clone());
                            let existing = existing_meta.get(&entry_key);
                            if is_meta_cache_hit(existing, &stamp, hot) {
                                cached_hits += 1;
                            } else {
                                dirty_specs.push(DirtyJobSpec::Qoder {
                                    entry_key,
                                    path,
                                    ledger: Arc::clone(&ledger),
                                    stamp,
                                    mtime,
                                    hot,
                                });
                            }
                        }
                    }
                    Err(_) => {
                        // Transient SQLite lock/busy/I/O error on `sessionMigration.sqlite`:
                        // abort Qoder discovery for this tick and keep cached entries intact
                        // rather than double-counting migrated external sessions as Qoder turns.
                        discovery_incomplete = true;
                    }
                }
            }
        }
        PROVIDER_TRAE => {
            for path in trae_quota::collect_trae_rollout_candidates(&roots.trae_dirs, scan_cutoff_sys)
            {
                let entry_key = path.to_string_lossy().into_owned();
                let (stamp, mtime, hot) = inspect_composite_paths(&[&path], scan_started);
                if mtime.0 == i64::MIN {
                    continue;
                }
                seen_keys.insert(entry_key.clone());
                let existing = existing_meta.get(&entry_key);
                if is_meta_cache_hit(existing, &stamp, hot) {
                    cached_hits += 1;
                } else {
                    dirty_specs.push(DirtyJobSpec::Trae {
                        entry_key,
                        path,
                        stamp,
                        mtime,
                        hot,
                    });
                }
            }
        }
        PROVIDER_COMMANDCODE => {
            for path in commandcode_quota::collect_commandcode_jsonl_candidates(
                &roots.commandcode_projects_dirs,
                scan_cutoff_sys,
            ) {
                let entry_key = path.to_string_lossy().into_owned();
                let (stamp, mtime, hot) = inspect_composite_paths(&[&path], scan_started);
                if mtime.0 == i64::MIN {
                    continue;
                }
                seen_keys.insert(entry_key.clone());
                let existing = existing_meta.get(&entry_key);
                if is_meta_cache_hit(existing, &stamp, hot) {
                    cached_hits += 1;
                } else {
                    dirty_specs.push(DirtyJobSpec::CommandCode {
                        entry_key,
                        path,
                        stamp,
                        mtime,
                        hot,
                    });
                }
            }
        }
        _ => {}
    }

    ProviderDiscoveryPlan {
        provider,
        horizon_days,
        scan_cutoff_tuple,
        seen_keys,
        dirty_specs,
        cached_hits,
        discovery_incomplete,
    }
}

struct ParseBatchOutput {
    plans: Vec<ProviderDiscoveryPlan>,
    parsed_entries: Vec<(&'static str, String, IndexedEntry)>,
    cached_hits: u64,
    incomplete_providers: HashSet<&'static str>,
}

struct SyncOutcome {
    parsed_files: u64,
    cached_hits: u64,
    pruned_entries: u64,
    mutated: bool,
    incomplete_providers: HashSet<&'static str>,
}

fn claude_turn_wins(candidate: &ClaudeIndexedTurn, existing: &ClaudeIndexedTurn) -> bool {
    let new_out = candidate
        .totals
        .output_tokens
        .saturating_add(candidate.totals.reasoning_tokens);
    let old_out = existing
        .totals
        .output_tokens
        .saturating_add(existing.totals.reasoning_tokens);
    new_out > old_out
        || (new_out == old_out && candidate.totals.total_tokens > existing.totals.total_tokens)
}

fn execute_parse_plans<F>(
    mut plans: Vec<ProviderDiscoveryPlan>,
    progress_providers: &[&'static str],
    scan_id: u64,
    today: NaiveDate,
    on_progress: F,
) -> ParseBatchOutput
where
    F: Fn(HeatmapScanProgressPayload) + Send + Sync,
{
    let retention_cutoff_date = today - Days::days(PARSE_RETENTION_DAYS);

    // Order plans from fewest dirty files to most dirty files so fast/cached providers
    // complete immediately and advance progress indicators smoothly while heavier logs stream.
    plans.sort_by_key(|p| p.dirty_specs.len());

    let total_progress = progress_providers.len();
    let progress_tracker: Mutex<Vec<String>> = Mutex::new(Vec::with_capacity(total_progress));

    let emit_provider_done = |prov: &'static str| {
        if total_progress == 0 || !progress_providers.contains(&prov) {
            return;
        }
        let payload = {
            let mut done = progress_tracker.lock().unwrap();
            if done.iter().any(|p| p == prov) {
                return;
            }
            done.push(prov.to_string());
            let completed_providers = done.clone();
            let active_providers: Vec<String> = progress_providers
                .iter()
                .filter(|&&p| !completed_providers.iter().any(|c| c == p))
                .map(|&p| p.to_string())
                .collect();
            HeatmapScanProgressPayload {
                scan_id,
                completed: completed_providers.len(),
                total: total_progress,
                provider: prov.to_string(),
                completed_providers,
                active_providers,
            }
        };
        on_progress(payload);
    };

    // Any progress provider that wasn't even in `plans` (already fresh in RAM) finishes first.
    let planned_set: HashSet<&'static str> = plans.iter().map(|p| p.provider).collect();
    for &prov in progress_providers {
        if !planned_set.contains(prov) {
            emit_provider_done(prov);
        }
    }

    let mut remaining_per_plan: Vec<AtomicUsize> = Vec::with_capacity(plans.len());
    let mut flat_jobs: Vec<DirtyJob> = Vec::new();
    let mut cached_hits = 0u64;

    for (idx, plan) in plans.iter_mut().enumerate() {
        cached_hits += plan.cached_hits;
        let count = plan.dirty_specs.len();
        remaining_per_plan.push(AtomicUsize::new(count));
        if count == 0 {
            emit_provider_done(plan.provider);
        } else {
            let specs = std::mem::take(&mut plan.dirty_specs);
            for spec in specs {
                flat_jobs.push(DirtyJob {
                    provider_idx: idx,
                    provider: plan.provider,
                    spec,
                });
            }
        }
    }

    let (parsed_entries, incomplete_providers): (
        Vec<(&'static str, String, IndexedEntry)>,
        HashSet<&'static str>,
    ) = if flat_jobs.is_empty() {
        (Vec::new(), HashSet::new())
    } else if flat_jobs.len() == 1 {
        let job = &flat_jobs[0];
        let out = job.execute(retention_cutoff_date);
        if remaining_per_plan[job.provider_idx].fetch_sub(1, Ordering::AcqRel) == 1 {
            emit_provider_done(job.provider);
        }
        let mut incomplete = HashSet::new();
        let entries = match out {
            Some(entry) => vec![entry],
            None => {
                incomplete.insert(job.provider);
                Vec::new()
            }
        };
        (entries, incomplete)
    } else {
        let worker_count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(MAX_SCAN_WORKERS)
            .clamp(1, MAX_SCAN_WORKERS)
            .min(flat_jobs.len());
        let cursor = AtomicUsize::new(0);
        let cursor_ref = &cursor;
        let jobs_ref = &flat_jobs;
        let rem_ref = &remaining_per_plan;
        let emit_ref = &emit_provider_done;

        std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                handles.push(s.spawn(move || {
                    let mut local_out = Vec::new();
                    let mut local_incomplete: HashSet<&'static str> = HashSet::new();
                    loop {
                        let i = cursor_ref.fetch_add(1, Ordering::Relaxed);
                        let Some(job) = jobs_ref.get(i) else {
                            break;
                        };
                        let res = job.execute(retention_cutoff_date);
                        if rem_ref[job.provider_idx].fetch_sub(1, Ordering::AcqRel) == 1 {
                            emit_ref(job.provider);
                        }
                        if let Some(entry) = res {
                            local_out.push(entry);
                        } else {
                            local_incomplete.insert(job.provider);
                        }
                    }
                    (local_out, local_incomplete)
                }));
            }
            let mut merged = Vec::with_capacity(flat_jobs.len());
            let mut merged_incomplete = HashSet::new();
            for h in handles {
                if let Ok((part, inc)) = h.join() {
                    merged.extend(part);
                    merged_incomplete.extend(inc);
                }
            }
            (merged, merged_incomplete)
        })
    };

    let mut incomplete_providers = incomplete_providers;
    for plan in &plans {
        if plan.discovery_incomplete {
            incomplete_providers.insert(plan.provider);
        }
    }

    ParseBatchOutput {
        plans,
        parsed_entries,
        cached_hits,
        incomplete_providers,
    }
}

/// Compact settled per-turn entries (older than `ARCHIVE_COMPACT_AGE_DAYS`) in-place into
/// post-dedup daily rollups. Any aged entry sharing a dedup key with a recent (< 25d) entry is
/// deferred until its recent sibling also settles, guaranteeing exact cross-file dedup.
fn compact_settled_provider(
    provider: &'static str,
    section: &mut ProviderIndexSection,
    compact_cutoff_tuple: (i64, u32),
) -> bool {
    match provider {
        // Note: `PROVIDER_COMMANDCODE` intentionally stays uncompacted (like `PROVIDER_GROK`)
        // because official `command-code` never auto-deletes session JSONLs and permits `/fork`
        // or `/clone` of arbitrarily old sessions preserving `id:timestamp_ms` dedup keys.
        PROVIDER_CLAUDE | PROVIDER_CODEBUDDY | PROVIDER_QODER => {
            let has_candidate = section.entries.values().any(|e| {
                !e.hot_on_last_scan
                    && !e.modified_since(compact_cutoff_tuple)
                    && matches!(
                        (provider, &e.payload),
                        (PROVIDER_CLAUDE, IndexedPayload::Claude { .. })
                            | (PROVIDER_CODEBUDDY, IndexedPayload::Codebuddy { .. })
                            | (PROVIDER_QODER, IndexedPayload::Qoder { .. })
                    )
            });
            if !has_candidate {
                return false;
            }

            let mut raw_entries: Vec<(&str, &str, bool, &[ClaudeIndexedTurn])> = section
                .entries
                .iter()
                .filter_map(|(key, e)| {
                    let is_aged = !e.hot_on_last_scan && !e.modified_since(compact_cutoff_tuple);
                    match (provider, &e.payload) {
                        (PROVIDER_CLAUDE, IndexedPayload::Claude { path, turns })
                        | (PROVIDER_CODEBUDDY, IndexedPayload::Codebuddy { path, turns })
                        | (PROVIDER_QODER, IndexedPayload::Qoder { path, turns }) => {
                            Some((key.as_str(), path.as_str(), is_aged, turns.as_slice()))
                        }
                        _ => None,
                    }
                })
                .collect();
            raw_entries.sort_by(|a, b| a.1.cmp(b.1));

            let mut recent_msg_ids: HashSet<&str> = HashSet::new();
            for &(_, _, is_aged, turns) in &raw_entries {
                if !is_aged {
                    for turn in turns {
                        if let Some(ref id) = turn.msg_id {
                            recent_msg_ids.insert(id.as_str());
                        }
                    }
                }
            }

            // Defer ANY aged entry that contains a `msg_id` also present in a recent (< 25d)
            // sibling — even if the recent sibling sorted lexicographically earlier and won all
            // turns in `deduped` — so deleting/rewinding that recent fork later never leaves
            // the aged parent stuck with an empty `daily: []`.
            let mut deferred_keys: HashSet<&str> = HashSet::new();
            for &(key, _, is_aged, turns) in &raw_entries {
                if !is_aged {
                    continue;
                }
                if turns.iter().any(|turn| {
                    turn.msg_id
                        .as_deref()
                        .is_some_and(|id| recent_msg_ids.contains(id))
                }) {
                    deferred_keys.insert(key);
                }
            }

            let mut deduped: Vec<(&str, &str, bool, &ClaudeIndexedTurn)> = Vec::new();
            let mut id_to_idx: HashMap<&str, usize> = HashMap::new();
            for &(key, path, is_aged, turns) in &raw_entries {
                for turn in turns {
                    if turn.totals.total_tokens == 0 {
                        continue;
                    }
                    if let Some(ref id) = turn.msg_id {
                        if let Some(&idx) = id_to_idx.get(id.as_str()) {
                            if claude_turn_wins(turn, deduped[idx].3) {
                                deduped[idx] = (key, path, is_aged, turn);
                            }
                        } else {
                            id_to_idx.insert(id.as_str(), deduped.len());
                            deduped.push((key, path, is_aged, turn));
                        }
                    } else {
                        deduped.push((key, path, is_aged, turn));
                    }
                }
            }

            let mut aged_tuples: HashMap<&str, Vec<(NaiveDate, String, TokenTotals)>> =
                HashMap::new();
            let mut aged_meta: Vec<(String, String)> = Vec::new();
            for &(key, path, is_aged, _) in &raw_entries {
                if is_aged {
                    aged_tuples.entry(key).or_default();
                    aged_meta.push((key.to_string(), path.to_string()));
                }
            }

            for (owner_key, _, owner_is_aged, turn) in deduped {
                if !owner_is_aged {
                    continue;
                }
                if let Some(ref id) = turn.msg_id {
                    if recent_msg_ids.contains(id.as_str()) {
                        deferred_keys.insert(owner_key);
                        continue;
                    }
                }
                if let Some(list) = aged_tuples.get_mut(owner_key) {
                    list.push((turn.local_date, turn.model.clone(), turn.totals.clone()));
                }
            }

            let updates: Vec<(String, String, Vec<DailyModelTotals>)> = aged_meta
                .into_iter()
                .filter(|(k, _)| !deferred_keys.contains(k.as_str()))
                .map(|(k, path)| {
                    let tuples = aged_tuples.remove(k.as_str()).unwrap_or_default();
                    let daily = aggregate_daily_models(tuples);
                    let session_key = match provider {
                        PROVIDER_CLAUDE => claude_quota::claude_session_key(Path::new(&path))
                            .to_string_lossy()
                            .into_owned(),
                        PROVIDER_CODEBUDDY => {
                            codebuddy_quota::codebuddy_session_key(Path::new(&path))
                                .to_string_lossy()
                                .into_owned()
                        }
                        _ => qoder_quota::qoder_session_key(Path::new(&path))
                            .to_string_lossy()
                            .into_owned(),
                    };
                    (k, session_key, daily)
                })
                .collect();

            if updates.is_empty() {
                return false;
            }
            let src = match provider {
                PROVIDER_CLAUDE => "claude",
                PROVIDER_CODEBUDDY => "codebuddy",
                _ => "qoder",
            };
            for (k, session_key, daily) in updates {
                if let Some(entry) = section.entries.get_mut(&k) {
                    entry.payload = IndexedPayload::CompactedDaily {
                        source: src.to_string(),
                        session_key,
                        daily,
                    };
                }
            }
            true
        }
        PROVIDER_CODEX | PROVIDER_TRAE => {
            let is_codex = provider == PROVIDER_CODEX;
            let has_candidate = section.entries.values().any(|e| {
                !e.hot_on_last_scan
                    && !e.modified_since(compact_cutoff_tuple)
                    && matches!(
                        (is_codex, &e.payload),
                        (true, IndexedPayload::Codex { .. })
                            | (false, IndexedPayload::Trae { .. })
                    )
            });
            if !has_candidate {
                return false;
            }

            type CodexRawEntry<'a> = (&'a str, &'a str, bool, &'a str, bool, &'a [CodexIndexedTurn]);
            let mut raw_entries: Vec<CodexRawEntry<'_>> = section
                .entries
                .iter()
                .filter_map(|(key, e)| {
                    let is_aged = !e.hot_on_last_scan && !e.modified_since(compact_cutoff_tuple);
                    match (is_codex, &e.payload) {
                        (
                            true,
                            IndexedPayload::Codex {
                                path,
                                is_zstd,
                                logical_name,
                                turns,
                            },
                        )
                        | (
                            false,
                            IndexedPayload::Trae {
                                path,
                                is_zstd,
                                logical_name,
                                turns,
                            },
                        ) => Some((
                            key.as_str(),
                            path.as_str(),
                            *is_zstd,
                            logical_name.as_str(),
                            is_aged,
                            turns.as_slice(),
                        )),
                        _ => None,
                    }
                })
                .collect();
            raw_entries.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.1.cmp(b.1)));

            let mut recent_logical: HashSet<&str> = HashSet::new();
            let mut recent_resp_ids: HashSet<&str> = HashSet::new();
            for &(_, _, _, logical_name, is_aged, turns) in &raw_entries {
                if !is_aged {
                    if !logical_name.is_empty() {
                        recent_logical.insert(logical_name);
                    }
                    for turn in turns {
                        if let Some(ref id) = turn.resp_id {
                            recent_resp_ids.insert(id.as_str());
                        }
                    }
                }
            }

            let mut seen_logical: HashSet<&str> = HashSet::new();
            for e in section.entries.values() {
                if let IndexedPayload::CompactedDaily {
                    session_key,
                    daily,
                    ..
                } = &e.payload
                {
                    if !session_key.is_empty() && !daily.is_empty() {
                        seen_logical.insert(session_key.as_str());
                    }
                }
            }
            let mut seen_resp_ids: HashSet<&str> = HashSet::new();
            let mut updates: Vec<(String, String, Vec<DailyModelTotals>)> = Vec::new();

            for &(key, path, _, logical_name, is_aged, turns) in &raw_entries {
                let logical_dup = !logical_name.is_empty() && !seen_logical.insert(logical_name);
                if logical_dup {
                    if is_aged && !recent_logical.contains(logical_name) {
                        updates.push((key.to_string(), logical_name.to_string(), Vec::new()));
                    }
                    continue;
                }
                let mut conflicts_recent =
                    !logical_name.is_empty() && recent_logical.contains(logical_name);
                let mut tuples: Vec<(NaiveDate, String, TokenTotals)> = Vec::new();
                for turn in turns {
                    if turn.totals.total_tokens == 0 {
                        continue;
                    }
                    if let Some(ref id) = turn.resp_id {
                        if !seen_resp_ids.insert(id.as_str()) {
                            continue;
                        }
                        if is_aged && recent_resp_ids.contains(id.as_str()) {
                            conflicts_recent = true;
                        }
                    }
                    if is_aged {
                        tuples.push((turn.local_date, turn.model.clone(), turn.totals.clone()));
                    }
                }
                if is_aged && !conflicts_recent {
                    let session_key = if !logical_name.is_empty() {
                        logical_name.to_string()
                    } else {
                        path.to_string()
                    };
                    updates.push((key.to_string(), session_key, aggregate_daily_models(tuples)));
                }
            }

            if updates.is_empty() {
                return false;
            }
            let src = if is_codex { "codex" } else { "trae" };
            for (k, session_key, daily) in updates {
                if let Some(entry) = section.entries.get_mut(&k) {
                    entry.payload = IndexedPayload::CompactedDaily {
                        source: src.to_string(),
                        session_key,
                        daily,
                    };
                }
            }
            true
        }
        PROVIDER_ANTIGRAVITY => {
            let has_candidate = section.entries.values().any(|e| {
                !e.hot_on_last_scan
                    && !e.modified_since(compact_cutoff_tuple)
                    && matches!(e.payload, IndexedPayload::Gemini { .. })
            });
            if !has_candidate {
                return false;
            }

            let mut gemini_jsonl_stems: HashSet<&str> = HashSet::new();
            let mut recent_gemini_msgs: HashSet<(&str, &str)> = HashSet::new();
            let mut recent_gemini_stems: HashSet<&str> = HashSet::new();
            for (key, entry) in &section.entries {
                let is_aged = !entry.hot_on_last_scan && !entry.modified_since(compact_cutoff_tuple);
                if let Some(stem) = key.strip_prefix("gem:").and_then(|p| p.strip_suffix(".jsonl")) {
                    gemini_jsonl_stems.insert(stem);
                }
                if let IndexedPayload::Gemini {
                    path,
                    session_id,
                    turns,
                } = &entry.payload
                {
                    if let Some(stem) = path.strip_suffix(".jsonl") {
                        gemini_jsonl_stems.insert(stem);
                        if !is_aged {
                            recent_gemini_stems.insert(stem);
                        }
                    } else if !is_aged {
                        if let Some(stem) = path.strip_suffix(".json") {
                            recent_gemini_stems.insert(stem);
                        }
                    }
                    if !is_aged && !session_id.is_empty() {
                        for turn in turns {
                            if let Some(ref msg_id) = turn.msg_id {
                                recent_gemini_msgs.insert((session_id.as_str(), msg_id.as_str()));
                            }
                        }
                    }
                }
            }

            let mut seen_gemini_msgs: HashSet<(&str, &str)> = HashSet::new();
            let mut updates: Vec<(String, String, Vec<DailyModelTotals>)> = Vec::new();
            for (key, entry) in &section.entries {
                let is_aged = !entry.hot_on_last_scan && !entry.modified_since(compact_cutoff_tuple);
                let IndexedPayload::Gemini {
                    path,
                    session_id,
                    turns,
                } = &entry.payload
                else {
                    continue;
                };
                if let Some(stem) = path.strip_suffix(".json") {
                    if gemini_jsonl_stems.contains(stem) {
                        if is_aged && !recent_gemini_stems.contains(stem) {
                            updates.push((key.clone(), session_id.clone(), Vec::new()));
                        }
                        continue;
                    }
                }
                let mut conflicts_recent = path
                    .strip_suffix(".jsonl")
                    .or_else(|| path.strip_suffix(".json"))
                    .is_some_and(|stem| recent_gemini_stems.contains(stem));
                let mut tuples: Vec<(NaiveDate, String, TokenTotals)> = Vec::new();
                for turn in turns {
                    if let Some(ref msg_id) = turn.msg_id {
                        if !session_id.is_empty() {
                            if !seen_gemini_msgs.insert((session_id.as_str(), msg_id.as_str())) {
                                continue;
                            }
                            if is_aged
                                && recent_gemini_msgs
                                    .contains(&(session_id.as_str(), msg_id.as_str()))
                            {
                                conflicts_recent = true;
                            }
                        }
                    }
                    if is_aged && turn.totals.total_tokens > 0 {
                        tuples.push((turn.local_date, turn.model.clone(), turn.totals.clone()));
                    }
                }
                if is_aged && !conflicts_recent {
                    let sk = if !session_id.is_empty() {
                        session_id.clone()
                    } else {
                        path.clone()
                    };
                    updates.push((key.clone(), sk, aggregate_daily_models(tuples)));
                }
            }

            if updates.is_empty() {
                return false;
            }
            for (k, session_key, daily) in updates {
                if let Some(entry) = section.entries.get_mut(&k) {
                    entry.payload = IndexedPayload::CompactedDaily {
                        source: "gemini".to_string(),
                        session_key,
                        daily,
                    };
                }
            }
            true
        }
        _ => false,
    }
}

fn apply_sync_results(
    index: &mut TokenIndex,
    batch: ParseBatchOutput,
    scan_started: SystemTime,
) -> SyncOutcome {
    let retention_cutoff_sys = scan_started
        .checked_sub(Duration::from_secs(
            (PARSE_RETENTION_DAYS as u64 + 2) * 86_400,
        ))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let retention_cutoff_tuple = system_time_to_tuple(retention_cutoff_sys);

    let archive_preserve_cutoff_sys = scan_started
        .checked_sub(Duration::from_secs(
            ARCHIVE_COMPACT_AGE_DAYS as u64 * 86_400,
        ))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let archive_preserve_cutoff_tuple = system_time_to_tuple(archive_preserve_cutoff_sys);

    let parsed_files = batch.parsed_entries.len() as u64;
    let mut mutated = parsed_files > 0;
    for (provider, key, entry) in batch.parsed_entries {
        if let Some(section) = index.providers.get_mut(provider) {
            section.entries.insert(key, entry);
        }
    }

    // Evict superseded vanished `CompactedDaily` entries for Codex / TRAE when a live raw
    // rollout with the same `logical_name` exists on disk (e.g. an archived `.jsonl` / `.jsonl.zst`
    // thread that was later unarchived/resumed under `sessions/`, or an older `.jsonl.zst` now
    // superseded by its uncompressed `.jsonl`), preventing both 2× double-counting and dropped turns.
    for plan in &batch.plans {
        if plan.discovery_incomplete
            || !matches!(plan.provider, PROVIDER_CODEX | PROVIDER_TRAE)
        {
            continue;
        }
        let Some(section) = index.providers.get_mut(plan.provider) else {
            continue;
        };
        let live_logical: HashSet<String> = section
            .entries
            .iter()
            .filter(|(key, _)| plan.seen_keys.contains(*key))
            .filter_map(|(_, entry)| match &entry.payload {
                IndexedPayload::Codex { logical_name, .. }
                | IndexedPayload::Trae { logical_name, .. }
                    if !logical_name.is_empty() =>
                {
                    Some(logical_name.clone())
                }
                _ => None,
            })
            .collect();
        if !live_logical.is_empty() {
            let before = section.entries.len();
            section.entries.retain(|key, entry| {
                if plan.seen_keys.contains(key) {
                    return true;
                }
                if let IndexedPayload::CompactedDaily { session_key, .. } = &entry.payload {
                    if !session_key.is_empty() && live_logical.contains(session_key) {
                        return false;
                    }
                }
                true
            });
            if section.entries.len() < before {
                mutated = true;
            }
        }
    }

    // Compact settled aged entries (>= 25d old) BEFORE retaining/pruning so even a file that
    // just vanished from upstream 30d GC is compacted into tiny post-dedup daily rollups first.
    for plan in &batch.plans {
        if plan.discovery_incomplete {
            continue;
        }
        if let Some(section) = index.providers.get_mut(plan.provider) {
            if compact_settled_provider(plan.provider, section, archive_preserve_cutoff_tuple) {
                mutated = true;
            }
        }
    }

    let mut pruned_entries = 0u64;
    for plan in &batch.plans {
        if plan.discovery_incomplete {
            continue;
        }
        let Some(section) = index.providers.get_mut(plan.provider) else {
            continue;
        };
        let before = section.entries.len();
        section.entries.retain(|key, entry| {
            if plan.seen_keys.contains(key) {
                return true;
            }
            if !entry.modified_since(retention_cutoff_tuple) {
                return false;
            }
            if plan.provider == PROVIDER_MINIMAX {
                // `minimax:dbs` is only absent from `seen_keys` when both SQLite files are gone.
                return false;
            }
            // Preserve settled historical files (>= 25d old) within the 200d retention window
            // so upstream 30-day CLI log rotation (Claude Code / Gemini CLI) never wipes
            // already-indexed 180D usage history.
            if !entry.modified_since(archive_preserve_cutoff_tuple) {
                return true;
            }
            if entry.modified_since(plan.scan_cutoff_tuple) {
                return false;
            }
            true
        });
        let removed = before.saturating_sub(section.entries.len()) as u64;
        if removed > 0 {
            pruned_entries += removed;
            mutated = true;
        }
        if !batch.incomplete_providers.contains(plan.provider)
            && plan.horizon_days > section.covered_days
        {
            section.covered_days = plan.horizon_days;
            mutated = true;
        }
    }

    SyncOutcome {
        parsed_files,
        cached_hits: batch.cached_hits,
        pruned_entries,
        mutated,
        incomplete_providers: batch.incomplete_providers,
    }
}

#[derive(Default)]
struct ProjectedData {
    events: Vec<UsageEvent>,
    antigravity_sessions: u64,
    gemini_sessions: u64,
    codex_sessions: u64,
    claude_sessions: u64,
    grok_sessions: u64,
    kimi_sessions: u64,
    minimax_sessions: u64,
    codebuddy_sessions: u64,
    qoder_sessions: u64,
    trae_sessions: u64,
    commandcode_sessions: u64,
}

fn project_from_index(
    index: &TokenIndex,
    filter: &str,
    query_cutoff_date: NaiveDate,
    query_cutoff_sys: SystemTime,
) -> ProjectedData {
    project_with_usage(
        index,
        filter,
        query_cutoff_date,
        query_cutoff_sys,
        |_, _, _, _| {},
    )
}

// Annual pricing must see precisely the same winners as the normal usage projection.
// Compacted rows have no per-request billing detail and count only towards total usage.
fn project_with_usage(
    index: &TokenIndex,
    filter: &str,
    query_cutoff_date: NaiveDate,
    query_cutoff_sys: SystemTime,
    mut on_usage: impl FnMut(NaiveDate, &str, &TokenTotals, claude_quota::CacheWrites),
) -> ProjectedData {
    let cutoff_tuple = system_time_to_tuple(query_cutoff_sys);
    let mut out = ProjectedData::default();

    let want_agy = filter == "all" || filter == PROVIDER_ANTIGRAVITY;
    let want_codex = filter == "all" || filter == PROVIDER_CODEX;
    let want_claude = filter == "all" || filter == PROVIDER_CLAUDE;
    let want_grok = filter == "all" || filter == PROVIDER_GROK;
    let want_kimi = filter == "all" || filter == PROVIDER_KIMI;
    let want_minimax = filter == "all" || filter == PROVIDER_MINIMAX;
    let want_codebuddy = filter == "all" || filter == PROVIDER_CODEBUDDY;
    let want_qoder = filter == "all" || filter == PROVIDER_QODER;
    let want_trae = filter == "all" || filter == PROVIDER_TRAE;
    let want_commandcode = filter == "all" || filter == PROVIDER_COMMANDCODE;

    if want_agy {
        if let Some(sec) = index.providers.get(PROVIDER_ANTIGRAVITY) {
            // Collect `.jsonl` Gemini paths (including already-compacted entries) so superseded
            // `.json` siblings are skipped even across partial syncs.
            let mut gemini_jsonl_stems: HashSet<String> = HashSet::new();
            for (key, entry) in &sec.entries {
                if let Some(stem) = key.strip_prefix("gem:").and_then(|p| p.strip_suffix(".jsonl")) {
                    gemini_jsonl_stems.insert(stem.to_string());
                } else if let IndexedPayload::Gemini { path, .. } = &entry.payload {
                    if let Some(stem) = path.strip_suffix(".jsonl") {
                        gemini_jsonl_stems.insert(stem.to_string());
                    }
                }
            }

            let mut seen_gemini_msgs: HashSet<(String, String)> = HashSet::new();
            for entry in sec.entries.values() {
                if !entry.modified_since(cutoff_tuple) {
                    continue;
                }
                match &entry.payload {
                    IndexedPayload::Antigravity { daily, .. } => {
                        let mut has_any = false;
                        for row in daily {
                            if row.local_date < query_cutoff_date {
                                continue;
                            }
                            has_any = true;
                            out.events.push(UsageEvent {
                                local_date: row.local_date,
                                source: "antigravity",
                                model: row.model.clone(),
                                totals: row.totals.clone(),
                            });
                        }
                        if has_any {
                            out.antigravity_sessions += 1;
                        }
                    }
                    IndexedPayload::Gemini {
                        path,
                        session_id,
                        turns,
                    } => {
                        if let Some(stem) = path.strip_suffix(".json") {
                            if gemini_jsonl_stems.contains(stem) {
                                continue;
                            }
                        }
                        let mut session_has_event = false;
                        for turn in turns {
                            if turn.local_date < query_cutoff_date {
                                continue;
                            }
                            if let Some(ref msg_id) = turn.msg_id {
                                if !session_id.is_empty()
                                    && !seen_gemini_msgs
                                        .insert((session_id.clone(), msg_id.clone()))
                                {
                                    continue;
                                }
                            }
                            session_has_event = true;
                            out.events.push(UsageEvent {
                                local_date: turn.local_date,
                                source: "gemini",
                                model: turn.model.clone(),
                                totals: turn.totals.clone(),
                            });
                        }
                        if session_has_event {
                            out.gemini_sessions += 1;
                        }
                    }
                    IndexedPayload::CompactedDaily { source, daily, .. } => {
                        let mut has_any = false;
                        let src_static: &'static str = if source == "gemini" {
                            "gemini"
                        } else {
                            "antigravity"
                        };
                        for row in daily {
                            if row.local_date < query_cutoff_date || row.totals.total_tokens == 0 {
                                continue;
                            }
                            has_any = true;
                            out.events.push(UsageEvent {
                                local_date: row.local_date,
                                source: src_static,
                                model: row.model.clone(),
                                totals: row.totals.clone(),
                            });
                        }
                        if has_any {
                            if src_static == "gemini" {
                                out.gemini_sessions += 1;
                            } else {
                                out.antigravity_sessions += 1;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    if want_codex {
        if let Some(sec) = index.providers.get(PROVIDER_CODEX) {
            let mut codex_entries: Vec<(&str, bool, &str, &[CodexIndexedTurn])> = sec
                .entries
                .values()
                .filter(|e| e.modified_since(cutoff_tuple))
                .filter_map(|e| match &e.payload {
                    IndexedPayload::Codex {
                        path,
                        is_zstd,
                        logical_name,
                        turns,
                    } => Some((
                        path.as_str(),
                        *is_zstd,
                        logical_name.as_str(),
                        turns.as_slice(),
                    )),
                    _ => None,
                })
                .collect();

            codex_entries.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)));

            let mut seen_logical: HashSet<&str> = HashSet::new();
            let mut seen_resp_ids: HashSet<&str> = HashSet::new();

            // Live raw rollouts take precedence over `CompactedDaily` snapshots so unarchived or
            // resumed sessions never lose newly appended turns and `.jsonl` + `.jsonl.zst` never
            // double-count.
            for (_, _, logical_name, turns) in codex_entries {
                if !logical_name.is_empty() && !seen_logical.insert(logical_name) {
                    continue;
                }
                let mut file_accepted = false;
                for turn in turns {
                    if turn.local_date < query_cutoff_date || turn.totals.total_tokens == 0 {
                        continue;
                    }
                    if let Some(ref id) = turn.resp_id {
                        if !seen_resp_ids.insert(id.as_str()) {
                            continue;
                        }
                    }
                    file_accepted = true;
                    if let Some(total) = turn.request_cache_writes {
                        on_usage(
                            turn.local_date,
                            &turn.model,
                            &turn.totals,
                            claude_quota::CacheWrites {
                                total,
                                ..Default::default()
                            },
                        );
                    }
                    out.events.push(UsageEvent {
                        local_date: turn.local_date,
                        source: "codex",
                        model: turn.model.clone(),
                        totals: turn.totals.clone(),
                    });
                }
                if file_accepted {
                    out.codex_sessions += 1;
                }
            }

            let mut compacted_codex: Vec<(&str, &str, &[DailyModelTotals])> = sec
                .entries
                .iter()
                .filter(|(_, e)| e.modified_since(cutoff_tuple))
                .filter_map(|(k, e)| match &e.payload {
                    IndexedPayload::CompactedDaily {
                        session_key,
                        daily,
                        ..
                    } if !daily.is_empty() => {
                        Some((k.as_str(), session_key.as_str(), daily.as_slice()))
                    }
                    _ => None,
                })
                .collect();
            compacted_codex.sort_by(|a, b| {
                a.0.to_ascii_lowercase()
                    .ends_with(".zst")
                    .cmp(&b.0.to_ascii_lowercase().ends_with(".zst"))
                    .then_with(|| a.0.cmp(b.0))
            });
            for (_, session_key, daily) in compacted_codex {
                if !session_key.is_empty() && !seen_logical.insert(session_key) {
                    continue;
                }
                let mut has_any = false;
                for row in daily {
                    if row.local_date < query_cutoff_date || row.totals.total_tokens == 0 {
                        continue;
                    }
                    has_any = true;
                    out.events.push(UsageEvent {
                        local_date: row.local_date,
                        source: "codex",
                        model: row.model.clone(),
                        totals: row.totals.clone(),
                    });
                }
                if has_any {
                    out.codex_sessions += 1;
                }
            }
        }
    }

    if want_claude {
        if let Some(sec) = index.providers.get(PROVIDER_CLAUDE) {
            // Deduplicate `msg_id` globally across ALL raw indexed files (deterministically sorted
            // by path) BEFORE filtering by `query_cutoff_date` using zero-copy references so
            // cross-midnight messages always pick the same winning record across Today..189D.
            let mut claude_entries: Vec<(&str, &[ClaudeIndexedTurn])> = sec
                .entries
                .values()
                .filter_map(|e| match &e.payload {
                    IndexedPayload::Claude { path, turns } => {
                        Some((path.as_str(), turns.as_slice()))
                    }
                    _ => None,
                })
                .collect();
            claude_entries.sort_by(|a, b| a.0.cmp(b.0));

            let mut deduped: Vec<(&str, &ClaudeIndexedTurn)> = Vec::new();
            let mut id_to_idx: HashMap<&str, usize> = HashMap::new();

            for (path, turns) in claude_entries {
                for turn in turns {
                    if turn.totals.total_tokens == 0 {
                        continue;
                    }
                    if let Some(ref id) = turn.msg_id {
                        if let Some(&idx) = id_to_idx.get(id.as_str()) {
                            if claude_turn_wins(turn, deduped[idx].1) {
                                deduped[idx] = (path, turn);
                            }
                        } else {
                            id_to_idx.insert(id.as_str(), deduped.len());
                            deduped.push((path, turn));
                        }
                    } else {
                        deduped.push((path, turn));
                    }
                }
            }

            let mut seen_sessions: HashSet<String> = HashSet::new();
            for (owner_path, turn) in deduped {
                if turn.local_date < query_cutoff_date {
                    continue;
                }
                seen_sessions.insert(
                    claude_quota::claude_session_key(Path::new(owner_path))
                        .to_string_lossy()
                        .into_owned(),
                );
                if let Some(writes) = turn.cache_writes {
                    on_usage(turn.local_date, &turn.model, &turn.totals, writes);
                }
                out.events.push(UsageEvent {
                    local_date: turn.local_date,
                    source: "claude",
                    model: turn.model.clone(),
                    totals: turn.totals.clone(),
                });
            }

            for entry in sec.entries.values() {
                if !entry.modified_since(cutoff_tuple) {
                    continue;
                }
                if let IndexedPayload::CompactedDaily {
                    session_key, daily, ..
                } = &entry.payload
                {
                    let mut has_any = false;
                    for row in daily {
                        if row.local_date < query_cutoff_date || row.totals.total_tokens == 0 {
                            continue;
                        }
                        has_any = true;
                        out.events.push(UsageEvent {
                            local_date: row.local_date,
                            source: "claude",
                            model: row.model.clone(),
                            totals: row.totals.clone(),
                        });
                    }
                    if has_any && !session_key.is_empty() {
                        seen_sessions.insert(session_key.clone());
                    }
                }
            }
            out.claude_sessions = seen_sessions.len() as u64;
        }
    }

    if want_grok {
        if let Some(sec) = index.providers.get(PROVIDER_GROK) {
            // Sort ALL non-subagent Grok sessions chronologically and register every `prompt_id`
            // in `seen_prompts` BEFORE applying `query_cutoff_date` so cross-day `/fork` sessions
            // never double-count inherited prompt history.
            let mut grok_sessions: Vec<(&str, &str, &[GrokIndexedTurn])> = sec
                .entries
                .values()
                .filter_map(|e| match &e.payload {
                    IndexedPayload::Grok {
                        updates_path,
                        created_at,
                        is_subagent_child,
                        turns,
                    } if !*is_subagent_child => {
                        Some((created_at.as_str(), updates_path.as_str(), turns.as_slice()))
                    }
                    _ => None,
                })
                .collect();

            grok_sessions.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(b.1)));

            let mut seen_prompts: HashSet<&str> = HashSet::new();
            for (_, _, turns) in grok_sessions {
                let mut session_has_event = false;
                for turn in turns {
                    if let Some(ref pid) = turn.prompt_id {
                        if !seen_prompts.insert(pid.as_str()) {
                            continue;
                        }
                    }
                    if turn.local_date < query_cutoff_date {
                        continue;
                    }
                    for (model, totals) in &turn.models {
                        if totals.total_tokens == 0 {
                            continue;
                        }
                        session_has_event = true;
                        out.events.push(UsageEvent {
                            local_date: turn.local_date,
                            source: "grok",
                            model: model.clone(),
                            totals: totals.clone(),
                        });
                    }
                }
                if session_has_event {
                    out.grok_sessions += 1;
                }
            }
        }
    }

    if want_kimi {
        if let Some(sec) = index.providers.get(PROVIDER_KIMI) {
            let mut counted_sessions: HashSet<&str> = HashSet::new();
            for entry in sec.entries.values() {
                if !entry.modified_since(cutoff_tuple) {
                    continue;
                }
                let IndexedPayload::Kimi { session_key, daily } = &entry.payload else {
                    continue;
                };
                let mut has_usage = false;
                for row in daily {
                    if row.local_date < query_cutoff_date || row.totals.total_tokens == 0 {
                        continue;
                    }
                    has_usage = true;
                    out.events.push(UsageEvent {
                        local_date: row.local_date,
                        source: "kimi",
                        model: row.model.clone(),
                        totals: row.totals.clone(),
                    });
                }
                if has_usage {
                    counted_sessions.insert(session_key.as_str());
                }
            }
            out.kimi_sessions = counted_sessions.len() as u64;
        }
    }

    if want_minimax {
        if let Some(sec) = index.providers.get(PROVIDER_MINIMAX) {
            let mut seen_sessions: HashSet<&str> = HashSet::new();
            for entry in sec.entries.values() {
                if !entry.modified_since(cutoff_tuple) {
                    continue;
                }
                let IndexedPayload::Minimax {
                    daily,
                    session_dates,
                } = &entry.payload
                else {
                    continue;
                };
                for (sess_id, dt) in session_dates {
                    if *dt >= query_cutoff_date && !sess_id.is_empty() {
                        seen_sessions.insert(sess_id.as_str());
                    }
                }
                for row in daily {
                    if row.local_date < query_cutoff_date || row.totals.total_tokens == 0 {
                        continue;
                    }
                    out.events.push(UsageEvent {
                        local_date: row.local_date,
                        source: "minimax",
                        model: row.model.clone(),
                        totals: row.totals.clone(),
                    });
                }
            }
            out.minimax_sessions = seen_sessions.len() as u64;
        }
    }

    if want_codebuddy {
        if let Some(sec) = index.providers.get(PROVIDER_CODEBUDDY) {
            // Deduplicate `msg_id` globally across ALL raw indexed files (sorted deterministically
            // by path) BEFORE filtering by `query_cutoff_date`, matching Claude dedup semantics.
            let mut codebuddy_entries: Vec<(&str, &[ClaudeIndexedTurn])> = sec
                .entries
                .values()
                .filter_map(|e| match &e.payload {
                    IndexedPayload::Codebuddy { path, turns } => {
                        Some((path.as_str(), turns.as_slice()))
                    }
                    _ => None,
                })
                .collect();
            codebuddy_entries.sort_by(|a, b| a.0.cmp(b.0));

            let mut deduped: Vec<(&str, &ClaudeIndexedTurn)> = Vec::new();
            let mut id_to_idx: HashMap<&str, usize> = HashMap::new();
            for (path, turns) in codebuddy_entries {
                for turn in turns {
                    if turn.totals.total_tokens == 0 {
                        continue;
                    }
                    if let Some(ref id) = turn.msg_id {
                        if let Some(&idx) = id_to_idx.get(id.as_str()) {
                            if claude_turn_wins(turn, deduped[idx].1) {
                                deduped[idx] = (path, turn);
                            }
                        } else {
                            id_to_idx.insert(id.as_str(), deduped.len());
                            deduped.push((path, turn));
                        }
                    } else {
                        deduped.push((path, turn));
                    }
                }
            }

            let mut seen_sessions: HashSet<String> = HashSet::new();
            for (owner_path, turn) in deduped {
                if turn.local_date < query_cutoff_date {
                    continue;
                }
                seen_sessions.insert(
                    codebuddy_quota::codebuddy_session_key(Path::new(owner_path))
                        .to_string_lossy()
                        .into_owned(),
                );
                out.events.push(UsageEvent {
                    local_date: turn.local_date,
                    source: "codebuddy",
                    model: turn.model.clone(),
                    totals: turn.totals.clone(),
                });
            }

            for entry in sec.entries.values() {
                if !entry.modified_since(cutoff_tuple) {
                    continue;
                }
                if let IndexedPayload::CompactedDaily {
                    session_key, daily, ..
                } = &entry.payload
                {
                    let mut has_any = false;
                    for row in daily {
                        if row.local_date < query_cutoff_date || row.totals.total_tokens == 0 {
                            continue;
                        }
                        has_any = true;
                        out.events.push(UsageEvent {
                            local_date: row.local_date,
                            source: "codebuddy",
                            model: row.model.clone(),
                            totals: row.totals.clone(),
                        });
                    }
                    if has_any && !session_key.is_empty() {
                        seen_sessions.insert(session_key.clone());
                    }
                }
            }
            out.codebuddy_sessions = seen_sessions.len() as u64;
        }
    }

    if want_qoder {
        if let Some(sec) = index.providers.get(PROVIDER_QODER) {
            let mut qoder_entries: Vec<(&str, &[ClaudeIndexedTurn])> = sec
                .entries
                .values()
                .filter_map(|e| match &e.payload {
                    IndexedPayload::Qoder { path, turns } => {
                        Some((path.as_str(), turns.as_slice()))
                    }
                    _ => None,
                })
                .collect();
            qoder_entries.sort_by(|a, b| a.0.cmp(b.0));

            let mut deduped: Vec<(&str, &ClaudeIndexedTurn)> = Vec::new();
            let mut id_to_idx: HashMap<&str, usize> = HashMap::new();
            for (path, turns) in qoder_entries {
                for turn in turns {
                    if turn.totals.total_tokens == 0 {
                        continue;
                    }
                    if let Some(ref id) = turn.msg_id {
                        if let Some(&idx) = id_to_idx.get(id.as_str()) {
                            if claude_turn_wins(turn, deduped[idx].1) {
                                deduped[idx] = (path, turn);
                            }
                        } else {
                            id_to_idx.insert(id.as_str(), deduped.len());
                            deduped.push((path, turn));
                        }
                    } else {
                        deduped.push((path, turn));
                    }
                }
            }

            let mut seen_sessions: HashSet<String> = HashSet::new();
            for (owner_path, turn) in deduped {
                if turn.local_date < query_cutoff_date {
                    continue;
                }
                seen_sessions.insert(
                    qoder_quota::qoder_session_key(Path::new(owner_path))
                        .to_string_lossy()
                        .into_owned(),
                );
                out.events.push(UsageEvent {
                    local_date: turn.local_date,
                    source: "qoder",
                    model: turn.model.clone(),
                    totals: turn.totals.clone(),
                });
            }

            for entry in sec.entries.values() {
                if !entry.modified_since(cutoff_tuple) {
                    continue;
                }
                if let IndexedPayload::CompactedDaily {
                    session_key, daily, ..
                } = &entry.payload
                {
                    let mut has_any = false;
                    for row in daily {
                        if row.local_date < query_cutoff_date || row.totals.total_tokens == 0 {
                            continue;
                        }
                        has_any = true;
                        out.events.push(UsageEvent {
                            local_date: row.local_date,
                            source: "qoder",
                            model: row.model.clone(),
                            totals: row.totals.clone(),
                        });
                    }
                    if has_any && !session_key.is_empty() {
                        seen_sessions.insert(session_key.clone());
                    }
                }
            }
            out.qoder_sessions = seen_sessions.len() as u64;
        }
    }

    if want_trae {
        if let Some(sec) = index.providers.get(PROVIDER_TRAE) {
            let mut trae_entries: Vec<(&str, bool, &str, &[CodexIndexedTurn])> = sec
                .entries
                .values()
                .filter(|e| e.modified_since(cutoff_tuple))
                .filter_map(|e| match &e.payload {
                    IndexedPayload::Trae {
                        path,
                        is_zstd,
                        logical_name,
                        turns,
                    } => Some((
                        path.as_str(),
                        *is_zstd,
                        logical_name.as_str(),
                        turns.as_slice(),
                    )),
                    _ => None,
                })
                .collect();

            trae_entries.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(b.0)));

            let mut seen_logical: HashSet<&str> = HashSet::new();
            let mut seen_resp_ids: HashSet<&str> = HashSet::new();

            // Live raw rollouts take precedence over `CompactedDaily` snapshots so unarchived or
            // resumed threads never lose newly appended turns and `.jsonl` + `.jsonl.zst` never
            // double-count.
            for (_, _, logical_name, turns) in trae_entries {
                if !logical_name.is_empty() && !seen_logical.insert(logical_name) {
                    continue;
                }
                let mut file_accepted = false;
                for turn in turns {
                    if turn.local_date < query_cutoff_date || turn.totals.total_tokens == 0 {
                        continue;
                    }
                    if let Some(ref id) = turn.resp_id {
                        if !seen_resp_ids.insert(id.as_str()) {
                            continue;
                        }
                    }
                    file_accepted = true;
                    out.events.push(UsageEvent {
                        local_date: turn.local_date,
                        source: "trae",
                        model: turn.model.clone(),
                        totals: turn.totals.clone(),
                    });
                }
                if file_accepted {
                    out.trae_sessions += 1;
                }
            }

            let mut compacted_trae: Vec<(&str, &str, &[DailyModelTotals])> = sec
                .entries
                .iter()
                .filter(|(_, e)| e.modified_since(cutoff_tuple))
                .filter_map(|(k, e)| match &e.payload {
                    IndexedPayload::CompactedDaily {
                        session_key,
                        daily,
                        ..
                    } if !daily.is_empty() => {
                        Some((k.as_str(), session_key.as_str(), daily.as_slice()))
                    }
                    _ => None,
                })
                .collect();
            compacted_trae.sort_by(|a, b| {
                a.0.to_ascii_lowercase()
                    .ends_with(".zst")
                    .cmp(&b.0.to_ascii_lowercase().ends_with(".zst"))
                    .then_with(|| a.0.cmp(b.0))
            });
            for (_, session_key, daily) in compacted_trae {
                if !session_key.is_empty() && !seen_logical.insert(session_key) {
                    continue;
                }
                let mut has_any = false;
                for row in daily {
                    if row.local_date < query_cutoff_date || row.totals.total_tokens == 0 {
                        continue;
                    }
                    has_any = true;
                    out.events.push(UsageEvent {
                        local_date: row.local_date,
                        source: "trae",
                        model: row.model.clone(),
                        totals: row.totals.clone(),
                    });
                }
                if has_any {
                    out.trae_sessions += 1;
                }
            }
        }
    }

    if want_commandcode {
        if let Some(sec) = index.providers.get(PROVIDER_COMMANDCODE) {
            let mut cc_entries: Vec<(&str, &[ClaudeIndexedTurn])> = sec
                .entries
                .values()
                .filter_map(|e| match &e.payload {
                    IndexedPayload::CommandCode { path, turns } => {
                        Some((path.as_str(), turns.as_slice()))
                    }
                    _ => None,
                })
                .collect();
            cc_entries.sort_by(|a, b| a.0.cmp(b.0));

            let mut deduped: Vec<(&str, &ClaudeIndexedTurn)> = Vec::new();
            let mut id_to_idx: HashMap<&str, usize> = HashMap::new();
            for (path, turns) in cc_entries {
                for turn in turns {
                    if turn.totals.total_tokens == 0 {
                        continue;
                    }
                    if let Some(ref id) = turn.msg_id {
                        if let Some(&idx) = id_to_idx.get(id.as_str()) {
                            if claude_turn_wins(turn, deduped[idx].1) {
                                deduped[idx] = (path, turn);
                            }
                        } else {
                            id_to_idx.insert(id.as_str(), deduped.len());
                            deduped.push((path, turn));
                        }
                    } else {
                        deduped.push((path, turn));
                    }
                }
            }

            let mut seen_sessions: HashSet<String> = HashSet::new();
            for (owner_path, turn) in deduped {
                if turn.local_date < query_cutoff_date {
                    continue;
                }
                seen_sessions.insert(owner_path.to_string());
                out.events.push(UsageEvent {
                    local_date: turn.local_date,
                    source: "commandcode",
                    model: turn.model.clone(),
                    totals: turn.totals.clone(),
                });
            }

            for entry in sec.entries.values() {
                if !entry.modified_since(cutoff_tuple) {
                    continue;
                }
                if let IndexedPayload::CompactedDaily {
                    session_key, daily, ..
                } = &entry.payload
                {
                    let mut has_any = false;
                    for row in daily {
                        if row.local_date < query_cutoff_date || row.totals.total_tokens == 0 {
                            continue;
                        }
                        has_any = true;
                        out.events.push(UsageEvent {
                            local_date: row.local_date,
                            source: "commandcode",
                            model: row.model.clone(),
                            totals: row.totals.clone(),
                        });
                    }
                    if has_any && !session_key.is_empty() {
                        seen_sessions.insert(session_key.clone());
                    }
                }
            }
            out.commandcode_sessions = seen_sessions.len() as u64;
        }
    }

    out
}

#[derive(Clone, Copy)]
struct RuntimeSyncMeta {
    synced_at: Instant,
    synced_date: NaiveDate,
    horizon_days: i64,
}

type ProgressListener = Arc<dyn Fn(HeatmapScanProgressPayload) + Send + Sync>;

struct ManagerInner {
    loaded: bool,
    index: TokenIndex,
    sync_meta: BTreeMap<String, RuntimeSyncMeta>,
    last_today_sync: Option<(Instant, NaiveDate)>,
    sync_epoch: u64,
    saved_heatmap_epoch: u64,
    saved_token_epochs: BTreeMap<String, u64>,
    scan_in_flight: bool,
    pending_max_days: i64,
    active_listeners: Vec<ProgressListener>,
    stats: TokenScanStats,
}

#[derive(Clone)]
pub struct TokenIndexManager {
    inner: Arc<(Mutex<ManagerInner>, Condvar)>,
    index_path: PathBuf,
    custom_roots: Option<ScanRoots>,
    freshness_ttl: Duration,
}

// Keep session identity across project moves. The same subagent filename
// can occur under different parent sessions, so include its parent and suffix.
fn replay_transcript_key(path: &Path) -> &Path {
    for dir in path.ancestors().skip(1) {
        if dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("subagents"))
        {
            if let Some(project) = dir.parent().and_then(Path::parent) {
                return path.strip_prefix(project).unwrap_or(path);
            }
        }
    }
    path.file_name().map(Path::new).unwrap_or(path)
}

impl TokenIndexManager {
    pub fn new_default() -> Self {
        let index_path = crate::storage::app_data_dir().join(TOKEN_INDEX_FILENAME);
        Self::with_config(index_path, None, UI_FRESHNESS_TTL)
    }

    pub fn with_config(
        index_path: PathBuf,
        custom_roots: Option<ScanRoots>,
        freshness_ttl: Duration,
    ) -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(ManagerInner {
                    loaded: false,
                    index: TokenIndex::default(),
                    sync_meta: BTreeMap::new(),
                    last_today_sync: None,
                    sync_epoch: 0,
                    saved_heatmap_epoch: 0,
                    saved_token_epochs: BTreeMap::new(),
                    scan_in_flight: false,
                    pending_max_days: 0,
                    active_listeners: Vec::new(),
                    stats: TokenScanStats::default(),
                }),
                Condvar::new(),
            )),
            index_path,
            custom_roots,
            freshness_ttl,
        }
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> TokenScanStats {
        self.inner.0.lock().unwrap().stats
    }

    fn resolve_roots(&self) -> ScanRoots {
        self.custom_roots
            .clone()
            .unwrap_or_else(ScanRoots::from_env)
    }

    /// Separate read-only projection. The rolling dashboard index intentionally limits
    /// retention. Reusing that horizon for Replay would lose the start of the year.
    pub(crate) fn scan_replay(
        &self,
        scan: &mut crate::replay::Scan,
        providers: &[&'static str],
    ) -> Result<(), String> {
        let roots = self.resolve_roots();
        let today = Local::now().date_naive();
        // Deduplicate streaming snapshots that straddle local New Year's midnight
        // before applying the strict calendar filter to totals and pricing.
        let cutoff = scan.start.pred_opt().unwrap_or(scan.start);
        let horizon = (today - cutoff).num_days() + 1;
        let mut scratch = TokenIndex::default();
        // Only bring forward archived summaries. A fresh file with the same key
        // replaces its snapshot below. Projection also honors logical rollout IDs.
        let mut copy_archives = |index: &TokenIndex| {
            for &id in providers {
                if let Some(section) = index.providers.get(id) {
                    let entries = &mut scratch.providers.get_mut(id).unwrap().entries;
                    for (key, entry) in &section.entries {
                        if matches!(entry.payload, IndexedPayload::CompactedDaily { .. }) {
                            entries.insert(key.clone(), entry.clone());
                        }
                    }
                }
            }
        };
        {
            let guard = self.inner.0.lock().unwrap();
            if guard.loaded {
                copy_archives(&guard.index);
            } else {
                drop(guard);
                if let Some(index) = load_index_from_disk(&self.index_path) {
                    copy_archives(&index);
                }
            }
        }
        for &provider in providers {
            scan.check()?;
            let plan = discover_provider_plan(
                provider,
                horizon,
                today,
                SystemTime::now(),
                &roots,
                &HashMap::new(),
            );
            scan.incomplete |= plan.discovery_incomplete;
            let entries = &mut scratch.providers.get_mut(provider).unwrap().entries;
            let mut live_transcripts = HashSet::new();
            for spec in plan.dirty_specs {
                scan.check()?;
                let job = DirtyJob {
                    provider_idx: 0,
                    provider,
                    spec,
                };
                if let Some((_, key, entry)) = job.execute(cutoff) {
                    // A missing or empty raw file must not shadow a retained summary.
                    let in_year = |date| (scan.start..=scan.end).contains(&date);
                    let story_path = match &entry.payload {
                        IndexedPayload::Claude { path, turns }
                        | IndexedPayload::Codebuddy { path, turns }
                        | IndexedPayload::Qoder { path, turns } => {
                            if turns.is_empty() {
                                continue;
                            }
                            live_transcripts
                                .insert(replay_transcript_key(Path::new(path)).to_owned());
                            (provider == PROVIDER_CLAUDE && turns.iter().any(|t| in_year(t.local_date)))
                                .then_some(path)
                        }
                        IndexedPayload::Codex { path, turns, .. }
                        | IndexedPayload::Trae { path, turns, .. } => {
                            if turns.is_empty() {
                                continue;
                            }
                            (provider == PROVIDER_CODEX && turns.iter().any(|t| in_year(t.local_date)))
                                .then_some(path)
                        }
                        IndexedPayload::Gemini { turns, .. } if turns.is_empty() => continue,
                        _ => None,
                    };
                    if scan.stories {
                        if let Some(path) = story_path {
                            scan.read_moments(provider, Path::new(path))?;
                        }
                    }
                    entries.insert(key, entry);
                } else {
                    scan.incomplete = true;
                }
            }
            if !live_transcripts.is_empty() {
                entries.retain(|key, entry| {
                    !matches!(entry.payload, IndexedPayload::CompactedDaily { .. })
                        || !live_transcripts.contains(replay_transcript_key(Path::new(key)))
                });
            }
            scan.check()?;
            let projection = project_with_usage(
                &scratch,
                provider,
                cutoff,
                SystemTime::UNIX_EPOCH,
                |date, model, totals, writes| {
                    if (scan.start..=scan.end).contains(&date) {
                        scan.estimate.add(provider, model, totals, writes);
                    }
                },
            );
            scratch.providers.remove(provider);
            for event in projection.events {
                scan.record(event.local_date, event.source, &event.model, &event.totals);
            }
        }
        Ok(())
    }

    fn providers_for_filter(filter: &str) -> Vec<&'static str> {
        match filter {
            PROVIDER_ANTIGRAVITY => vec![PROVIDER_ANTIGRAVITY],
            PROVIDER_CODEX => vec![PROVIDER_CODEX],
            PROVIDER_CLAUDE => vec![PROVIDER_CLAUDE],
            PROVIDER_GROK => vec![PROVIDER_GROK],
            PROVIDER_KIMI => vec![PROVIDER_KIMI],
            PROVIDER_MINIMAX => vec![PROVIDER_MINIMAX],
            PROVIDER_CODEBUDDY => vec![PROVIDER_CODEBUDDY],
            PROVIDER_QODER => vec![PROVIDER_QODER],
            PROVIDER_TRAE => vec![PROVIDER_TRAE],
            PROVIDER_COMMANDCODE => vec![PROVIDER_COMMANDCODE],
            _ => ALL_PROVIDERS.to_vec(),
        }
    }

    fn provider_needs_sync(
        inner: &ManagerInner,
        prov: &str,
        required_days: i64,
        today: NaiveDate,
        force: bool,
        ttl: Duration,
    ) -> bool {
        let Some(meta) = inner.sync_meta.get(prov) else {
            return true;
        };
        if meta.synced_date != today || meta.horizon_days < required_days {
            return true;
        }
        let window = if force { FORCE_COALESCE_WINDOW.min(ttl) } else { ttl };
        meta.synced_at.elapsed() >= window
    }

    /// Ensure `target_providers` are synced up to `required_days`, coalescing concurrent scans
    /// via Single-Flight and skipping disk I/O completely when fresh within TTL.
    /// Returns `(did_sync_disk, scan_duration_ms)`.
    fn ensure_synced(
        &self,
        target_providers: &[&'static str],
        required_days: i64,
        force: bool,
        effective_ttl: Duration,
        progress_listener: Option<ProgressListener>,
    ) -> (bool, u64) {
        let started = Instant::now();
        let (lock, cvar) = &*self.inner;
        let mut guard = lock.lock().unwrap();

        // Lazy-load persisted index once outside the lock if not yet loaded.
        if !guard.loaded {
            if guard.scan_in_flight {
                while guard.scan_in_flight {
                    guard = cvar.wait(guard).unwrap();
                }
            } else {
                guard.scan_in_flight = true;
                let path = self.index_path.clone();
                drop(guard);
                let disk_index = load_index_from_disk(&path).unwrap_or_default();
                guard = lock.lock().unwrap();
                guard.index = disk_index;
                guard.loaded = true;
                guard.scan_in_flight = false;
                cvar.notify_all();
            }
        }

        loop {
            let today = Local::now().date_naive();
            let stale_provs: Vec<&'static str> = if required_days <= 1 {
                let today_fresh = guard.last_today_sync.is_some_and(|(at, dt)| {
                    let window = if force {
                        FORCE_COALESCE_WINDOW.min(effective_ttl)
                    } else {
                        effective_ttl
                    };
                    dt == today && at.elapsed() < window
                });
                if today_fresh {
                    Vec::new()
                } else {
                    target_providers.to_vec()
                }
            } else {
                target_providers
                    .iter()
                    .copied()
                    .filter(|&p| {
                        Self::provider_needs_sync(
                            &guard,
                            p,
                            required_days,
                            today,
                            force,
                            effective_ttl,
                        )
                    })
                    .collect()
            };

            if stale_provs.is_empty() {
                return (false, started.elapsed().as_millis() as u64);
            }

            if guard.scan_in_flight {
                guard.pending_max_days = guard.pending_max_days.max(required_days);
                if let Some(ref listener) = progress_listener {
                    guard.active_listeners.push(Arc::clone(listener));
                }
                while guard.scan_in_flight {
                    guard = cvar.wait(guard).unwrap();
                }
                // Loop and re-evaluate: if the in-flight scan already satisfied our providers &
                // horizon, `stale_provs` will now be empty and we return in 0ms!
                continue;
            }

            guard.scan_in_flight = true;
            if let Some(ref listener) = progress_listener {
                guard.active_listeners.push(Arc::clone(listener));
            }

            // When `force == true`, sync all 6 providers up to at least their already-indexed
            // horizon so concurrent Overview (30D) + Share (98D) manual refreshes coalesce into 1 scan.
            let sync_provs: Vec<&'static str> = if force {
                ALL_PROVIDERS.to_vec()
            } else {
                stale_provs
            };

            let base_days = if required_days <= 1 {
                1
            } else {
                let d = required_days.max(guard.pending_max_days);
                guard.pending_max_days = 0;
                d
            };

            // Snapshot only tiny file stamps (zero deep-cloning of turns or daily rollups)
            // before dropping the lock for lock-free disk discovery and parallel file parsing.
            let mut synced_horizons: Vec<(&'static str, i64)> = Vec::with_capacity(sync_provs.len());
            let mut meta_by_provider: Vec<(&'static str, i64, HashMap<String, CachedEntryMeta>)> =
                Vec::with_capacity(sync_provs.len());
            for &prov in &sync_provs {
                let sec = guard.index.providers.get(prov);
                let already_covered = sec.map(|s| s.covered_days).unwrap_or(0);
                // Keep Today watcher lightweight (`required_days <= 1` stays at horizon = 1)
                // and avoid escalating Overview 30D manual refreshes to 189D across all CLIs
                // unless a long-horizon scan (> SCAN_DAYS) was explicitly requested/coalesced.
                let prov_horizon = if required_days <= 1 {
                    1
                } else if force {
                    if base_days > SCAN_DAYS {
                        base_days.max(already_covered).max(SCAN_DAYS)
                    } else {
                        base_days.max(SCAN_DAYS)
                    }
                } else {
                    base_days
                };
                synced_horizons.push((prov, prov_horizon));
                meta_by_provider.push((prov, prov_horizon, snapshot_section_meta(sec)));
            }
            drop(guard);

            let scan_started_sys = SystemTime::now();
            let scan_today = Local::now().date_naive();
            let roots = self.resolve_roots();
            let scan_id = SCAN_ID_SEQ.fetch_add(1, Ordering::Relaxed) + 1;

            let mut plans = Vec::with_capacity(meta_by_provider.len());
            for (prov, prov_horizon, existing_meta) in &meta_by_provider {
                plans.push(discover_provider_plan(
                    prov,
                    *prov_horizon,
                    scan_today,
                    scan_started_sys,
                    &roots,
                    existing_meta,
                ));
            }

            let inner_ref = &self.inner;
            let batch = execute_parse_plans(
                plans,
                ALL_PROVIDERS,
                scan_id,
                scan_today,
                |payload| {
                    let listeners = {
                        let g = inner_ref.0.lock().unwrap();
                        g.active_listeners.clone()
                    };
                    for cb in listeners {
                        cb(payload.clone());
                    }
                },
            );

            let finished_instant = Instant::now();
            guard = lock.lock().unwrap();
            let outcome = apply_sync_results(&mut guard.index, batch, scan_started_sys);
            if synced_horizons.len() == ALL_PROVIDERS.len()
                && outcome.incomplete_providers.is_empty()
            {
                guard.last_today_sync = Some((finished_instant, scan_today));
            }
            for (prov, prov_horizon) in synced_horizons {
                if prov_horizon > 1 && !outcome.incomplete_providers.contains(prov) {
                    let prev_h = guard
                        .sync_meta
                        .get(prov)
                        .filter(|m| m.synced_date == scan_today)
                        .map(|m| m.horizon_days)
                        .unwrap_or(0);
                    guard.sync_meta.insert(
                        prov.to_string(),
                        RuntimeSyncMeta {
                            synced_at: finished_instant,
                            synced_date: scan_today,
                            horizon_days: prov_horizon.max(prev_h),
                        },
                    );
                }
            }
            guard.sync_epoch = guard.sync_epoch.wrapping_add(1).max(1);
            guard.stats.sync_runs += 1;
            guard.stats.files_parsed += outcome.parsed_files;
            guard.stats.files_cached += outcome.cached_hits;
            guard.stats.entries_pruned += outcome.pruned_entries;

            // Serialize mutated index while holding lock briefly, then compress & atomically
            // write to disk outside the lock while `scan_in_flight` serializes writers.
            let json_to_save = if outcome.mutated {
                serde_json::to_vec(&guard.index).ok()
            } else {
                None
            };
            drop(guard);

            let mut wrote_disk = false;
            if let Some(json_bytes) = json_to_save {
                if save_index_json_to_disk(&self.index_path, &json_bytes).is_ok() {
                    wrote_disk = true;
                }
            }

            guard = lock.lock().unwrap();
            if wrote_disk {
                guard.stats.index_writes += 1;
            }
            guard.active_listeners.clear();
            guard.scan_in_flight = false;
            cvar.notify_all();

            return (true, started.elapsed().as_millis() as u64);
        }
    }

    /// Query 30D / 7D / Today usage report for `"all"` or a single provider.
    /// Returns `(report, should_save_snapshot)`.
    pub fn local_token_usage(
        &self,
        provider_filter: Option<&str>,
        force: bool,
    ) -> (LocalTokenUsageReport, bool) {
        let started = Instant::now();
        let filter = token_usage::normalize_provider_filter(provider_filter);
        let targets = Self::providers_for_filter(filter);
        let _ = self.ensure_synced(&targets, SCAN_DAYS, force, self.freshness_ttl, None);

        let today = Local::now().date_naive();
        let cutoff_date = today - Days::days(SCAN_DAYS - 1);
        let cutoff_sys = cutoff_sys_for_horizon(today, SCAN_DAYS, SystemTime::now());

        let (projected, should_save) = {
            let mut guard = self.inner.0.lock().unwrap();
            let proj = project_from_index(&guard.index, filter, cutoff_date, cutoff_sys);
            let epoch = guard.sync_epoch;
            let save = epoch > 0 && guard.saved_token_epochs.get(filter).copied() != Some(epoch);
            if save {
                guard.saved_token_epochs.insert(filter.to_string(), epoch);
            }
            (proj, save)
        };

        let mut events = projected.events;
        events.extend(extra_usage_events(filter, cutoff_date, cutoff_sys));
        let extra_sessions = extra_session_counts(filter, cutoff_date, cutoff_sys);

        let report = LocalTokenUsageReport {
            provider_filter: filter.to_string(),
            scanned_at: Utc::now().to_rfc3339(),
            scan_duration_ms: started.elapsed().as_millis() as u64,
            antigravity_sessions: projected.antigravity_sessions,
            gemini_sessions: projected.gemini_sessions,
            codex_sessions: projected.codex_sessions,
            claude_sessions: projected.claude_sessions,
            grok_sessions: projected.grok_sessions,
            kimi_sessions: projected.kimi_sessions,
            minimax_sessions: projected.minimax_sessions,
            codebuddy_sessions: projected.codebuddy_sessions,
            qoder_sessions: projected.qoder_sessions,
            trae_sessions: projected.trae_sessions,
            commandcode_sessions: projected.commandcode_sessions,
            workbuddy_sessions: extra_sessions[0],
            doubaowork_sessions: extra_sessions[1],
            dsh_sessions: extra_sessions[2],
            custom_sessions: extra_sessions[3],
            today: token_usage::aggregate_range(&events, today, 1),
            last_7d: token_usage::aggregate_range(&events, today, 7),
            last_30d: token_usage::aggregate_range(&events, today, SCAN_DAYS),
        };
        (report, should_save)
    }

    /// Query an on-demand long-range token usage summary (e.g. 180D) for `"all"` or a single
    /// provider, sharing the unified incremental index with Share Studio without bloating the
    /// startup `LocalTokenUsageReport` caches.
    pub fn range_token_usage(
        &self,
        provider_filter: Option<&str>,
        days: Option<i64>,
        force: bool,
    ) -> LocalTokenRangeReport {
        let started = Instant::now();
        let filter = token_usage::normalize_provider_filter(provider_filter);
        let clamped_days = days
            .unwrap_or(LONG_RANGE_DAYS)
            .clamp(1, HEATMAP_SCAN_DAYS);
        let sync_horizon = if clamped_days > SCAN_DAYS {
            HEATMAP_SCAN_DAYS
        } else {
            clamped_days
        };
        let targets = Self::providers_for_filter(filter);
        let _ = self.ensure_synced(&targets, sync_horizon, force, self.freshness_ttl, None);

        let today = Local::now().date_naive();
        let cutoff_date = today - Days::days(clamped_days - 1);
        let cutoff_sys = cutoff_sys_for_horizon(today, sync_horizon, SystemTime::now());

        let projected = {
            let guard = self.inner.0.lock().unwrap();
            project_from_index(&guard.index, filter, cutoff_date, cutoff_sys)
        };

        LocalTokenRangeReport {
            provider_filter: filter.to_string(),
            days: clamped_days as u32,
            scanned_at: Utc::now().to_rfc3339(),
            scan_duration_ms: started.elapsed().as_millis() as u64,
            summary: token_usage::aggregate_range(
                &{
                    let mut events = projected.events;
                    events.extend(extra_usage_events(filter, cutoff_date, cutoff_sys));
                    events
                },
                today,
                clamped_days,
            ),
        }
    }

    /// Query 189-day (27 ISO weeks) Share Studio heatmap + 30D/90D/180D Top Models report,
    /// streaming per-provider completion events when a disk sync executes.
    /// Returns `(report, should_save_snapshot)`.
    pub fn heatmap_token_usage<F>(
        &self,
        force: bool,
        on_progress: F,
    ) -> (HeatmapUsageReport, bool)
    where
        F: Fn(HeatmapScanProgressPayload) + Send + Sync + 'static,
    {
        let started = Instant::now();
        let listener: ProgressListener = Arc::new(on_progress);
        let _ = self.ensure_synced(
            ALL_PROVIDERS,
            HEATMAP_SCAN_DAYS,
            force,
            self.freshness_ttl,
            Some(listener),
        );

        let today = Local::now().date_naive();
        let cutoff_date = today - Days::days(HEATMAP_SCAN_DAYS - 1);
        let cutoff_sys = cutoff_sys_for_horizon(today, HEATMAP_SCAN_DAYS, SystemTime::now());

        let (projected, should_save) = {
            let mut guard = self.inner.0.lock().unwrap();
            let proj = project_from_index(&guard.index, "all", cutoff_date, cutoff_sys);
            let epoch = guard.sync_epoch;
            let save = epoch > 0 && guard.saved_heatmap_epoch != epoch;
            if save {
                guard.saved_heatmap_epoch = epoch;
            }
            (proj, save)
        };

        let mut events = projected.events;
        events.extend(extra_usage_events("all", cutoff_date, cutoff_sys));

        let report = HeatmapUsageReport {
            schema_version: HEATMAP_SCHEMA_VERSION,
            today: today.format("%Y-%m-%d").to_string(),
            days_scanned: HEATMAP_SCAN_DAYS as u32,
            scanned_at: Utc::now().to_rfc3339(),
            scan_duration_ms: started.elapsed().as_millis() as u64,
            daily: token_usage::aggregate_heatmap_daily(&events, today, HEATMAP_SCAN_DAYS),
            models_30d: token_usage::aggregate_top_models(&events, today - Days::days(29), today),
            models_90d: token_usage::aggregate_top_models(
                &events,
                token_usage::iso_weeks_start_date(today, 13),
                today,
            ),
            models_180d: token_usage::aggregate_top_models_with_limit(
                &events,
                token_usage::iso_weeks_start_date(today, 26),
                today,
                12,
            ),
        };
        (report, should_save)
    }

    /// Ultra-lightweight Today totals scan for the macOS menu bar watcher and hover preview card.
    /// Only stats files modified since `local_midnight - 1h` and only parses files whose
    /// `(mtime, size)` changed since the previous tick.
    /// Returns `(today_ymd, today_totals, any_files_parsed)`.
    pub fn scan_today_totals(&self, force: bool) -> (String, token_usage::TokenTotals, bool) {
        let before_parsed = self.inner.0.lock().unwrap().stats.files_parsed;
        let _ = self.ensure_synced(ALL_PROVIDERS, 1, force, TODAY_FAST_REUSE_TTL, None);
        let today = Local::now().date_naive();
        let cutoff_sys = token_usage::today_cutoff_system_time(today);

        let (totals, after_parsed) = {
            let guard = self.inner.0.lock().unwrap();
            let projected = project_from_index(&guard.index, "all", today, cutoff_sys);
            let mut sum = token_usage::TokenTotals::default();
            for ev in projected.events {
                if ev.local_date == today {
                    sum.add(&ev.totals);
                }
            }
            (sum, guard.stats.files_parsed)
        };

        (
            today.format("%Y-%m-%d").to_string(),
            totals,
            after_parsed > before_parsed,
        )
    }

    /// Ultra-lightweight Today total tokens scan (wrapper over `scan_today_totals`).
    #[allow(dead_code)]
    pub fn scan_today_total_tokens(&self, force: bool) -> (String, u64, bool) {
        let (date, totals, any_parsed) = self.scan_today_totals(force);
        (date, totals.total_tokens, any_parsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    fn make_temp_test_dir(prefix: &str) -> PathBuf {
        let seq = TEST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "vibebar-{prefix}-{}-{}",
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn write_backdated_file(path: &Path, content: &str, secs_ago: u64) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, content).expect("write test file");
        let old = SystemTime::now()
            .checked_sub(Duration::from_secs(secs_ago))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let f = fs::File::options()
            .write(true)
            .open(path)
            .expect("open for set_modified");
        let _ = f.set_modified(old);
    }

    fn sample_kimi_line(model: &str, input_other: u64, cache_read: u64, output: u64) -> String {
        let ts_ms = Utc::now().timestamp_millis();
        format!(
            "{{\"type\":\"usage.record\",\"agentId\":\"main\",\"model\":\"kimi-code/{model}\",\"usage\":{{\"inputOther\":{input_other},\"output\":{output},\"inputCacheRead\":{cache_read},\"inputCacheCreation\":0}},\"usageScope\":\"turn\",\"time\":{ts_ms}}}\n"
        )
    }

    fn sample_claude_line(msg_id: &str, model: &str, input: u64, cache_read: u64, output: u64) -> String {
        let ts = Utc::now().to_rfc3339();
        format!(
            "{{\"type\":\"assistant\",\"timestamp\":\"{ts}\",\"message\":{{\"id\":\"{msg_id}\",\"model\":\"{model}\",\"usage\":{{\"input_tokens\":{input},\"cache_read_input_tokens\":{cache_read},\"cache_creation_input_tokens\":0,\"output_tokens\":{output}}}}}}}\n"
        )
    }

    #[test]
    fn incremental_cache_hit_skips_reparse_and_avoids_disk_write() {
        let root = make_temp_test_dir("inc-hit");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let kimi_file = home.join(".kimi-code/sessions/wd_a/sess_1/agents/main/wire.jsonl");
        write_backdated_file(&kimi_file, &sample_kimi_line("k3", 1000, 4000, 500), 60);

        let mgr1 = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let (rep1, _) = mgr1.heatmap_token_usage(true, |_| {});
        let s1 = mgr1.stats();
        assert_eq!(s1.files_parsed, 1);
        assert_eq!(s1.index_writes, 1);
        assert!(index_path.is_file());
        let total1: u64 = rep1.daily.iter().map(|d| d.kimi.total_tokens).sum();
        assert_eq!(total1, 5500);

        // Fresh manager simulates app restart: loads zstd index from disk, stats file, parses 0 files & writes 0 times
        let mgr2 = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let (rep2, _) = mgr2.heatmap_token_usage(true, |_| {});
        let s2 = mgr2.stats();
        assert_eq!(s2.files_parsed, 0, "unchanged file must not be re-parsed");
        assert_eq!(s2.files_cached, 1, "unchanged file must hit incremental cache");
        assert_eq!(s2.index_writes, 0, "0 dirty files must not write index to disk");
        let total2: u64 = rep2.daily.iter().map(|d| d.kimi.total_tokens).sum();
        assert_eq!(total2, total1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dirty_file_only_reparses_changed_file_and_prunes_deleted_file() {
        let root = make_temp_test_dir("inc-dirty-prune");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let f1 = home.join(".kimi-code/sessions/wd_a/sess_1/agents/main/wire.jsonl");
        let f2 = home.join(".kimi-code/sessions/wd_a/sess_2/agents/main/wire.jsonl");
        write_backdated_file(&f1, &sample_kimi_line("k3", 1000, 0, 200), 120);
        write_backdated_file(&f2, &sample_kimi_line("k3", 2000, 0, 300), 120);

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let (rep1, _) = mgr.heatmap_token_usage(true, |_| {});
        assert_eq!(rep1.daily.iter().map(|d| d.kimi.total_tokens).sum::<u64>(), 3500);
        assert_eq!(mgr.stats().files_parsed, 2);

        // Mutate only f2 -> f1 stays cached, only f2 is re-parsed
        write_backdated_file(
            &f2,
            &format!(
                "{}{}",
                sample_kimi_line("k3", 2000, 0, 300),
                sample_kimi_line("k3", 500, 0, 100)
            ),
            60,
        );
        let (rep2, _) = mgr.heatmap_token_usage(true, |_| {});
        assert_eq!(rep2.daily.iter().map(|d| d.kimi.total_tokens).sum::<u64>(), 4100);
        let s2 = mgr.stats();
        assert_eq!(s2.files_parsed, 3, "only the 1 modified file should be re-parsed");
        assert_eq!(s2.files_cached, 1, "unchanged f1 should hit cache");

        // Delete f1 -> pruned from index & totals reflect only f2
        fs::remove_file(&f1).expect("remove f1");
        let (rep3, _) = mgr.heatmap_token_usage(true, |_| {});
        assert_eq!(rep3.daily.iter().map(|d| d.kimi.total_tokens).sum::<u64>(), 2900);
        assert_eq!(mgr.stats().entries_pruned, 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn claude_cross_file_dedup_matches_winner_rule_incrementally() {
        let root = make_temp_test_dir("inc-claude-dedup");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let f1 = home.join(".claude/projects/proj_a/sess_1.jsonl");
        let f2 = home.join(".claude/projects/proj_a/sess_2.jsonl");
        // Same msg_id across two files: f2 has higher output_tokens (800 > 100) so f2 must win
        write_backdated_file(&f1, &sample_claude_line("msg_shared", "claude-sonnet-4", 500, 1000, 100), 90);
        write_backdated_file(&f2, &sample_claude_line("msg_shared", "claude-sonnet-4", 500, 1000, 800), 90);

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let (rep, _) = mgr.local_token_usage(Some("claude"), true);
        assert_eq!(rep.today.claude.output_tokens, 800);
        assert_eq!(rep.today.claude.total_tokens, 2300);
        assert_eq!(rep.today.claude.turns, 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn freshness_ttl_prevents_redundant_scans_until_forced() {
        let root = make_temp_test_dir("inc-ttl");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let f1 = home.join(".kimi-code/sessions/wd_a/sess_1/agents/main/wire.jsonl");
        write_backdated_file(&f1, &sample_kimi_line("k3", 1000, 0, 200), 60);

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(180),
        );
        let _ = mgr.heatmap_token_usage(false, |_| {});
        assert_eq!(mgr.stats().sync_runs, 1);

        // Switching between Overview and Share within TTL performs 0 additional disk syncs
        let _ = mgr.local_token_usage(Some("all"), false);
        let _ = mgr.local_token_usage(Some("kimi"), false);
        let _ = mgr.heatmap_token_usage(false, |_| {});
        assert_eq!(
            mgr.stats().sync_runs,
            1,
            "non-forced calls within TTL must reuse in-memory index with 0 disk scans"
        );

        // Back-to-back force within FORCE_COALESCE_WINDOW (2s) coalesces to prevent double scans
        let _ = mgr.heatmap_token_usage(true, |_| {});
        assert_eq!(mgr.stats().sync_runs, 1);

        // Once past FORCE_COALESCE_WINDOW, explicit manual refresh forces a fresh sync
        {
            let mut guard = mgr.inner.0.lock().unwrap();
            let past = Instant::now()
                .checked_sub(FORCE_COALESCE_WINDOW + Duration::from_secs(1))
                .unwrap();
            for meta in guard.sync_meta.values_mut() {
                meta.synced_at = past;
            }
        }
        let _ = mgr.heatmap_token_usage(true, |_| {});
        assert_eq!(mgr.stats().sync_runs, 2);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_index_file_recovers_gracefully() {
        let root = make_temp_test_dir("inc-corrupt");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let f1 = home.join(".kimi-code/sessions/wd_a/sess_1/agents/main/wire.jsonl");
        write_backdated_file(&f1, &sample_kimi_line("k3", 700, 300, 100), 60);
        fs::write(&index_path, b"not valid zstd garbage!!!").expect("write corrupt index");

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let (rep, _) = mgr.heatmap_token_usage(true, |_| {});
        assert_eq!(rep.daily.iter().map(|d| d.kimi.total_tokens).sum::<u64>(), 1100);
        assert_eq!(mgr.stats().files_parsed, 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn codebuddy_incremental_index_and_cross_file_dedup() {
        let root = make_temp_test_dir("inc-codebuddy");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let today_ms = Utc::now().timestamp_millis();
        let f1 = home.join(".codebuddy/projects/Users-demo-a/sess-1.jsonl");
        let f2 = home.join(".codebuddy/projects/Users-demo-a/sess-1/subagents/agent-1.jsonl");
        let line1 = format!(
            "{{\"id\":\"u1\",\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":{today_ms},\"providerData\":{{\"messageId\":\"cb-dup\",\"requestModelId\":\"glm-5.3\",\"rawUsage\":{{\"prompt_tokens\":5000,\"completion_tokens\":200,\"prompt_tokens_details\":{{\"cached_tokens\":3000}}}}}}}}\n"
        );
        let line2 = format!(
            concat!(
                "{{\"id\":\"u2\",\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"cb-dup\",\"requestModelId\":\"glm-5.3\",\"rawUsage\":{{\"prompt_tokens\":5000,\"completion_tokens\":900,\"prompt_tokens_details\":{{\"cached_tokens\":3000}}}}}}}}\n",
                "{{\"id\":\"u3\",\"type\":\"message\",\"role\":\"assistant\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"cb-sub\",\"requestModelId\":\"claude-sonnet-4\",\"rawUsage\":{{\"input_tokens\":400,\"output_tokens\":100,\"cache_read_input_tokens\":1000,\"cache_creation_input_tokens\":200}}}}}}\n"
            ),
            ts = today_ms
        );
        write_backdated_file(&f1, &line1, 60);
        write_backdated_file(&f2, &line2, 60);

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let (rep, _) = mgr.local_token_usage(Some("codebuddy"), true);
        // cb-dup wins with output=900 (input=2000, cached=3000, output=900, total=5900)
        // cb-sub: input=400+200=600, cached=1000, output=100, total=1700
        // f2 is a subagent under sess-1, so both collapse into 1 logical session.
        assert_eq!(rep.codebuddy_sessions, 1);
        assert_eq!(rep.today.codebuddy.input_tokens, 2600);
        assert_eq!(rep.today.codebuddy.cached_input_tokens, 4000);
        assert_eq!(rep.today.codebuddy.output_tokens, 1000);
        assert_eq!(rep.today.codebuddy.total_tokens, 7600);
        assert_eq!(rep.today.codebuddy.turns, 2);
        assert_eq!(mgr.stats().files_parsed, 2);

        // Warm re-scan with unchanged mtimes hits incremental cache
        let (rep2, _) = mgr.local_token_usage(Some("codebuddy"), true);
        assert_eq!(rep2.today.codebuddy.total_tokens, 7600);
        assert_eq!(mgr.stats().files_parsed, 2);
        assert!(mgr.stats().files_cached >= 2);

        let _ = fs::remove_dir_all(&root);
    }

    fn sample_claude_line_at(
        ts_rfc3339: &str,
        msg_id: &str,
        model: &str,
        input: u64,
        cache_read: u64,
        output: u64,
    ) -> String {
        format!(
            "{{\"type\":\"assistant\",\"timestamp\":\"{ts_rfc3339}\",\"message\":{{\"id\":\"{msg_id}\",\"model\":\"{model}\",\"usage\":{{\"input_tokens\":{input},\"cache_read_input_tokens\":{cache_read},\"cache_creation_input_tokens\":0,\"output_tokens\":{output}}}}}}}\n"
        )
    }

    #[test]
    fn claude_cross_midnight_msg_id_matches_between_today_and_30d() {
        let root = make_temp_test_dir("inc-claude-midnight");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let today_dt = Local::now();
        let yesterday_dt = today_dt - Days::days(1);
        let ts_yesterday = yesterday_dt.to_rfc3339();
        let ts_today = today_dt.to_rfc3339();

        // Yesterday's file holds the winning higher-output record for `msg_cross` (output=900, total=2400).
        let f_old = home.join(".claude/projects/proj_a/sess_old.jsonl");
        write_backdated_file(
            &f_old,
            &sample_claude_line_at(&ts_yesterday, "msg_cross", "claude-sonnet-4", 500, 1000, 900),
            36 * 3600,
        );
        // Today's file has a smaller mirrored chunk of `msg_cross` (output=100) + a real today turn (500).
        let f_today = home.join(".claude/projects/proj_a/sess_today.jsonl");
        let today_content = format!(
            "{}{}",
            sample_claude_line_at(&ts_today, "msg_cross", "claude-sonnet-4", 500, 1000, 100),
            sample_claude_line_at(&ts_today, "msg_today_only", "claude-sonnet-4", 200, 0, 300),
        );
        write_backdated_file(&f_today, &today_content, 60);

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let (rep_30d, _) = mgr.local_token_usage(Some("claude"), true);
        let (_, today_total, _) = mgr.scan_today_total_tokens(true);

        // `msg_cross` belongs to yesterday (2400); today only contains `msg_today_only` (500).
        assert_eq!(rep_30d.today.claude.total_tokens, 500);
        assert_eq!(rep_30d.last_30d.claude.total_tokens, 2900);
        assert_eq!(
            today_total, rep_30d.today.claude.total_tokens,
            "Today scan must agree with 30D report's today bucket for cross-midnight msg_ids"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn claude_subagents_fold_into_parent_session_count() {
        let root = make_temp_test_dir("inc-claude-subagents");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let parent = home.join(".claude/projects/proj_a/sess-main.jsonl");
        let sub1 = home.join(".claude/projects/proj_a/sess-main/subagents/agent-1.jsonl");
        let sub2 = home.join(".claude/projects/proj_a/sess-main/subagents/workflows/wf1/agent-2.jsonl");
        let other = home.join(".claude/projects/proj_a/sess-other.jsonl");

        write_backdated_file(&parent, &sample_claude_line("msg_p1", "claude-opus-4", 400, 0, 200), 60);
        write_backdated_file(&sub1, &sample_claude_line("msg_s1", "claude-opus-4", 300, 0, 100), 60);
        write_backdated_file(&sub2, &sample_claude_line("msg_s2", "claude-opus-4", 200, 0, 100), 60);
        write_backdated_file(&other, &sample_claude_line("msg_o1", "claude-opus-4", 150, 0, 50), 60);

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let (rep, _) = mgr.local_token_usage(Some("claude"), true);
        assert_eq!(
            rep.claude_sessions, 2,
            "subagent transcripts must fold into parent session count"
        );
        assert_eq!(rep.today.claude.total_tokens, 1500);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn grok_cross_day_fork_does_not_double_count_old_prompts() {
        let root = make_temp_test_dir("inc-grok-fork");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let today_dt = Utc::now();
        let yesterday_dt = today_dt - Days::days(1);
        let ts_yesterday_ms = yesterday_dt.timestamp_millis();
        let ts_today_ms = today_dt.timestamp_millis();

        let make_turn = |prompt_id: &str, ts_ms: i64, input: u64, output: u64| {
            format!(
                "{{\"params\":{{\"_meta\":{{\"agentTimestampMs\":{ts_ms}}},\"update\":{{\"sessionUpdate\":\"turn_completed\",\"prompt_id\":\"{prompt_id}\",\"usage\":{{\"inputTokens\":{input},\"outputTokens\":{output},\"totalTokens\":{}}}}}}}}}\n",
                input + output
            )
        };

        // Original session created yesterday with prompt `p-old` (5000 tokens).
        let orig_dir = home.join(".grok/sessions/proj-a/sess-orig");
        write_backdated_file(
            &orig_dir.join("summary.json"),
            &format!(
                r#"{{"created_at":"{}","current_model_id":"grok-4"}}"#,
                yesterday_dt.to_rfc3339()
            ),
            36 * 3600,
        );
        write_backdated_file(
            &orig_dir.join("updates.jsonl"),
            &make_turn("p-old", ts_yesterday_ms, 4000, 1000),
            36 * 3600,
        );

        // Forked session created today: replays `p-old` (even stamped today) + new prompt `p-new` (1200).
        let fork_dir = home.join(".grok/sessions/proj-a/sess-fork");
        write_backdated_file(
            &fork_dir.join("summary.json"),
            &format!(
                r#"{{"created_at":"{}","forked_at":"{}","current_model_id":"grok-4"}}"#,
                today_dt.to_rfc3339(),
                today_dt.to_rfc3339()
            ),
            60,
        );
        let fork_updates = format!(
            "{}{}",
            make_turn("p-old", ts_today_ms, 4000, 1000),
            make_turn("p-new", ts_today_ms, 900, 300),
        );
        write_backdated_file(&fork_dir.join("updates.jsonl"), &fork_updates, 60);

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let (rep_30d, _) = mgr.local_token_usage(Some("grok"), true);
        let (_, today_total, _) = mgr.scan_today_total_tokens(true);

        assert_eq!(
            rep_30d.today.grok.total_tokens, 1200,
            "forked session must not recount inherited old prompt today"
        );
        assert_eq!(rep_30d.last_30d.grok.total_tokens, 6200);
        assert_eq!(today_total, 1200);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_today_total_tokens_force_keeps_horizon_one() {
        let root = make_temp_test_dir("inc-today-horizon");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let old_ts_ms = (Utc::now() - Days::days(5)).timestamp_millis();
        let make_old_kimi_line = |input_other: u64| {
            format!(
                "{{\"type\":\"usage.record\",\"agentId\":\"main\",\"model\":\"kimi-code/k3\",\"usage\":{{\"inputOther\":{input_other},\"output\":0,\"inputCacheRead\":0,\"inputCacheCreation\":0}},\"usageScope\":\"turn\",\"time\":{old_ts_ms}}}\n"
            )
        };

        let f_old = home.join(".kimi-code/sessions/wd_a/sess_old/agents/main/wire.jsonl");
        let f_today = home.join(".kimi-code/sessions/wd_a/sess_today/agents/main/wire.jsonl");
        write_backdated_file(&f_old, &make_old_kimi_line(1000), 5 * 86_400);
        write_backdated_file(&f_today, &sample_kimi_line("k3", 400, 0, 100), 60);

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );

        // Cold forced Today scan must only parse today's file and keep covered_days == 1.
        let (_, today_toks, any_parsed) = mgr.scan_today_total_tokens(true);
        assert_eq!(today_toks, 500);
        assert!(any_parsed);
        assert_eq!(
            mgr.stats().files_parsed,
            1,
            "scan_today_total_tokens(true) must not scan 5-day-old files"
        );
        let covered = mgr
            .inner
            .0
            .lock()
            .unwrap()
            .index
            .providers
            .get(PROVIDER_KIMI)
            .map(|s| s.covered_days)
            .unwrap_or(0);
        assert_eq!(covered, 1);

        // Even after a 98D heatmap scan sets covered_days == 98, a forced Today scan must STILL
        // keep horizon = 1 (parsing new today files while ignoring historical files older than today).
        let _ = mgr.heatmap_token_usage(true, |_| {});
        {
            // Expire the 2s coalesce window so the subsequent forced Today scan executes a real disk sync.
            mgr.inner.0.lock().unwrap().last_today_sync = None;
        }
        let f_old2 = home.join(".kimi-code/sessions/wd_a/sess_old2/agents/main/wire.jsonl");
        let f_today2 = home.join(".kimi-code/sessions/wd_a/sess_today2/agents/main/wire.jsonl");
        write_backdated_file(&f_old2, &make_old_kimi_line(999), 5 * 86_400);
        write_backdated_file(&f_today2, &sample_kimi_line("k3", 250, 0, 50), 60);
        let before_stats = mgr.stats();
        let (_, today_toks2, any_parsed2) = mgr.scan_today_total_tokens(true);
        let after_stats = mgr.stats();
        assert!(any_parsed2);
        assert_eq!(after_stats.sync_runs, before_stats.sync_runs + 1);
        assert_eq!(today_toks2, 800);
        assert_eq!(
            after_stats.files_parsed,
            before_stats.files_parsed + 1,
            "forced Today scan after 98D index must only parse today's new file and NOT upgrade to 98D"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn transient_sqlite_error_does_not_poison_cached_minimax_entry() {
        let root = make_temp_test_dir("inc-sqlite-busy");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let db_path = home.join(".minimax/v2/sqlite/runtime-state.sqlite");
        fs::create_dir_all(db_path.parent().unwrap()).expect("create minimax db dir");

        let now_ms = Utc::now().timestamp_millis();
        {
            let conn = rusqlite::Connection::open(&db_path).expect("create minimax db");
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE local_runtime_token_usage (
                     session_id TEXT,
                     turn_id TEXT,
                     model TEXT,
                     ts INTEGER,
                     input_tokens INTEGER,
                     output_tokens INTEGER,
                     reasoning_tokens INTEGER,
                     cache_read_tokens INTEGER,
                     cache_write_tokens INTEGER
                 );",
            )
            .expect("init minimax schema");
            conn.execute(
                "INSERT INTO local_runtime_token_usage VALUES ('s1', 't1', 'MiniMax-M2', ?1, 1500, 500, 0, 0, 0)",
                rusqlite::params![now_ms],
            )
            .expect("insert initial row");
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }
        // Backdate DB so it is not treated as hot-on-last-scan.
        let old = SystemTime::now()
            .checked_sub(Duration::from_secs(60))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if let Ok(f) = fs::File::options().write(true).open(&db_path) {
            let _ = f.set_modified(old);
        }

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let (rep1, _) = mgr.local_token_usage(Some("minimax"), true);
        assert_eq!(rep1.today.minimax.total_tokens, 2000);
        assert_eq!(mgr.stats().files_parsed, 1);

        // Hold an EXCLUSIVE lock with a committed WAL frame so `-wal` is non-empty and readers
        // hit SQLITE_BUSY -> must NOT overwrite the cached 2000-token entry with 0!
        let lock_conn = rusqlite::Connection::open(&db_path).expect("open lock conn");
        lock_conn
            .execute_batch(
                "PRAGMA locking_mode = EXCLUSIVE;
                 BEGIN EXCLUSIVE;",
            )
            .expect("acquire exclusive lock");
        lock_conn
            .execute(
                "INSERT INTO local_runtime_token_usage VALUES ('s1', 't2', 'MiniMax-M2', ?1, 1000, 500, 0, 0, 0)",
                rusqlite::params![now_ms + 1],
            )
            .expect("insert second row under exclusive lock");
        lock_conn.execute_batch("COMMIT;").expect("commit into wal while keeping exclusive lock");

        let (rep_locked, _) = mgr.local_token_usage(Some("minimax"), true);
        assert_eq!(
            rep_locked.today.minimax.total_tokens, 2000,
            "transient SQLITE_BUSY must preserve cached entry instead of poisoning it to 0"
        );
        // Also verify a subsequent non-forced query with a non-zero freshness TTL does NOT
        // treat the incomplete SQLITE_BUSY scan as fresh once the lock is released.
        let mgr_ttl = TokenIndexManager::with_config(
            index_path,
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(150),
        );
        let (rep_locked_ttl, _) = mgr_ttl.local_token_usage(Some("minimax"), false);
        assert_eq!(rep_locked_ttl.today.minimax.total_tokens, 2000);

        // Release lock -> next NON-forced scan retries immediately and picks up both rows (3500 tokens).
        drop(lock_conn);
        let (rep_recovered_ttl, _) = mgr_ttl.local_token_usage(Some("minimax"), false);
        assert_eq!(
            rep_recovered_ttl.today.minimax.total_tokens, 3500,
            "incomplete SQLITE_BUSY scan must not stamp sync_meta fresh or block non-forced retry"
        );
        let (rep_recovered, _) = mgr.local_token_usage(Some("minimax"), true);
        assert_eq!(rep_recovered.today.minimax.total_tokens, 3500);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn qoder_trae_commandcode_incremental_index_dedup_and_all_rollup() {
        let root = make_temp_test_dir("inc-qtc-rollup");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let now = Utc::now();
        let ts = now.to_rfc3339();
        let old_ts = (now - ChronoDuration::hours(2)).to_rfc3339();
        let imported_at_ms = (now - ChronoDuration::hours(1)).timestamp_millis();

        // 1. Qoder CN native session (authoritative usage: 1000+400=1400 in, 200 cache, 300 out = 1900)
        //    + Qoder Global migrated Codex session (2 imported lines skipped via sessionMigration.sqlite,
        //      1 native appended turn counted: 900 in, 100 cache, 300 out = 1300)
        //    Total Qoder = 3200 tokens across 2 sessions.
        let qoder_cn_file = home.join(".qoder-cn/projects/proj_cn/sess-cn.jsonl");
        let qoder_cn_content = format!(
            concat!(
                r#"{{"type":"assistant","uuid":"q1","timestamp":"{ts}","message":{{"id":"qm_1","role":"assistant","model":"qoder-cn/qwen3-coder-plus","content":[{{"type":"text","text":"done"}}],"usage":{{"input_tokens":1000,"cache_creation_input_tokens":400,"cache_read_input_tokens":200,"output_tokens":300}}}}}}"#,
                "\n"
            ),
            ts = ts
        );
        write_backdated_file(&qoder_cn_file, &qoder_cn_content, 60);

        let qoder_migrated_file = home.join(".qoder/projects/proj_imp/migrated-sess.jsonl");
        let qoder_migrated_content = format!(
            concat!(
                r#"{{"type":"user","uuid":"imp-u","timestamp":"{old_ts}","message":{{"role":"user","content":"imported codex prompt"}}}}"#,
                "\n",
                r#"{{"type":"assistant","uuid":"imp-a","timestamp":"{old_ts}","message":{{"id":"imp_m","role":"assistant","model":"gpt-5","content":[{{"type":"text","text":"imported codex reply"}}],"usage":{{"input_tokens":50000,"output_tokens":10000}}}}}}"#,
                "\n",
                r#"{{"type":"assistant","uuid":"nat-a","timestamp":"{ts}","message":{{"id":"nat_m","role":"assistant","model":"cmodel","content":[{{"type":"text","text":"native qoder reply"}}],"usage":{{"input_tokens":900,"output_tokens":300,"cache_read_input_tokens":100,"cache_creation_input_tokens":0}}}}}}"#,
                "\n"
            ),
            old_ts = old_ts,
            ts = ts
        );
        write_backdated_file(&qoder_migrated_file, &qoder_migrated_content, 60);

        let mig_db = home.join("Library/Application Support/com.qoder.app.stable/sessionMigration.sqlite");
        fs::create_dir_all(mig_db.parent().unwrap()).unwrap();
        {
            let conn = rusqlite::Connection::open(&mig_db).unwrap();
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
                rusqlite::params![qoder_migrated_file.to_string_lossy().as_ref(), imported_at_ms],
            )
            .unwrap();
        }
        let backdate = SystemTime::now() - Duration::from_secs(60);
        if let Ok(f) = fs::File::options().write(true).open(&mig_db) {
            let _ = f.set_modified(backdate);
        }

        // 2. TRAE CLI rollout + archived copy (logical filename dedup):
        //    input=5000 (cached=4000 -> net 1000), output=900 (reasoning=300 -> visible 600), total=5900.
        let rollout_name = "rollout-2026-12-09T10-00-00-trae1.jsonl";
        let trae_body = format!(
            concat!(
                r#"{{"timestamp":"{ts}","type":"session_meta","payload":{{"id":"trae-thread-1"}}}}"#,
                "\n",
                r#"{{"timestamp":"{ts}","type":"turn_context","payload":{{"model":"doubao-seed-code"}}}}"#,
                "\n",
                r#"{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":5000,"cached_input_tokens":4000,"output_tokens":900,"reasoning_output_tokens":300,"total_tokens":5900}},"last_token_usage":{{"input_tokens":5000,"cached_input_tokens":4000,"output_tokens":900,"reasoning_output_tokens":300,"total_tokens":5900}}}}}}}}"#,
                "\n"
            ),
            ts = ts
        );
        write_backdated_file(
            &home.join(".trae/cli/sessions/2026/12/09").join(rollout_name),
            &trae_body,
            60,
        );
        write_backdated_file(
            &home.join(".trae/cli/archived_sessions").join(rollout_name),
            &trae_body,
            60,
        );

        // 3. Command Code v3 tree with /rewind abandoned branch, sidecar files, and /fork dedup:
        //    a1 (active, Vercel AI SDK v6 inclusive input=1000, cacheRead=600, cacheWrite=100, output=200 => in=400, cache=600, out=200, total=1200)
        //    a_rewound (abandoned branch => ignored)
        //    a2 (active leaf on a1 => in=500, out=100, total=600)
        //    fork file copies a1 (same id+ts => deduped!) + adds a3 (in=300, out=100, total=400)
        //    sidecars (.checkpoints.jsonl & .prompts.jsonl => ignored!)
        //    Total Command Code = 1200 + 600 + 400 = 2200 tokens across 2 sessions.
        let cc_ts_ms = now.timestamp_millis();
        let cc_main = home.join(".commandcode/projects/proj_cc/session-a.jsonl");
        let cc_main_body = format!(
            concat!(
                r#"{{"type":"session","version":3,"id":"sess-a"}}"#,
                "\n",
                r#"{{"type":"model_change","id":"mc1","parentId":null,"model":"anthropic/claude-sonnet-4-5"}}"#,
                "\n",
                r#"{{"type":"message","id":"a1","parentId":"mc1","timestamp":{ts_ms},"message":{{"role":"assistant","content":"hi"}},"usage":{{"inputTokens":1000,"cacheReadTokens":600,"cacheWriteTokens":100,"outputTokens":200}}}}"#,
                "\n",
                r#"{{"type":"message","id":"a_rewound","parentId":"a1","timestamp":{ts_ms},"message":{{"role":"assistant","content":"bad"}},"usage":{{"inputTokens":99999,"outputTokens":999}}}}"#,
                "\n",
                r#"{{"type":"message","id":"a2","parentId":"a1","timestamp":{ts_ms2},"message":{{"role":"assistant","content":"good"}},"usage":{{"inputTokens":500,"cacheReadTokens":0,"cacheWriteTokens":0,"outputTokens":100}}}}"#,
                "\n"
            ),
            ts_ms = cc_ts_ms,
            ts_ms2 = cc_ts_ms + 1000
        );
        write_backdated_file(&cc_main, &cc_main_body, 60);
        write_backdated_file(
            &home.join(".commandcode/projects/proj_cc/session-a.checkpoints.jsonl"),
            &cc_main_body,
            60,
        );
        write_backdated_file(
            &home.join(".commandcode/projects/proj_cc/session-a.prompts.jsonl"),
            &cc_main_body,
            60,
        );
        let cc_fork = home.join(".commandcode/projects/proj_cc/session-b-fork.jsonl");
        let cc_fork_body = format!(
            concat!(
                r#"{{"type":"session","version":3,"id":"sess-b"}}"#,
                "\n",
                r#"{{"type":"model_change","id":"mc1","parentId":null,"model":"anthropic/claude-sonnet-4-5"}}"#,
                "\n",
                r#"{{"type":"message","id":"a1","parentId":"mc1","timestamp":{ts_ms},"message":{{"role":"assistant","content":"hi"}},"usage":{{"inputTokens":1000,"cacheReadTokens":600,"cacheWriteTokens":100,"outputTokens":200}}}}"#,
                "\n",
                r#"{{"type":"message","id":"a3","parentId":"a1","timestamp":{ts_ms3},"message":{{"role":"assistant","content":"forked"}},"usage":{{"inputTokens":300,"cacheReadTokens":0,"cacheWriteTokens":0,"outputTokens":100}}}}"#,
                "\n"
            ),
            ts_ms = cc_ts_ms,
            ts_ms3 = cc_ts_ms + 2000
        );
        write_backdated_file(&cc_fork, &cc_fork_body, 60);

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );

        let (rep_all, _) = mgr.local_token_usage(Some("all"), true);
        assert_eq!(rep_all.qoder_sessions, 2);
        assert_eq!(rep_all.trae_sessions, 1);
        assert_eq!(rep_all.commandcode_sessions, 2);

        assert_eq!(rep_all.today.qoder.input_tokens, 2300); // 1400 + 900
        assert_eq!(rep_all.today.qoder.cached_input_tokens, 300); // 200 + 100
        assert_eq!(rep_all.today.qoder.output_tokens, 600); // 300 + 300
        assert_eq!(rep_all.today.qoder.total_tokens, 3200);

        assert_eq!(rep_all.today.trae.input_tokens, 1000);
        assert_eq!(rep_all.today.trae.cached_input_tokens, 4000);
        assert_eq!(rep_all.today.trae.output_tokens, 600);
        assert_eq!(rep_all.today.trae.reasoning_tokens, 300);
        assert_eq!(rep_all.today.trae.total_tokens, 5900);

        assert_eq!(rep_all.today.commandcode.input_tokens, 1200); // 400 + 500 + 300
        assert_eq!(rep_all.today.commandcode.cached_input_tokens, 600);
        assert_eq!(rep_all.today.commandcode.output_tokens, 400); // 200 + 100 + 100
        assert_eq!(rep_all.today.commandcode.total_tokens, 2200);

        assert_eq!(
            rep_all.today.totals.total_tokens,
            3200 + 5900 + 2200,
            "All rollup must equal Qoder + TRAE + Command Code"
        );
        assert_eq!(rep_all.last_7d.totals.total_tokens, 3200 + 5900 + 2200);
        assert_eq!(rep_all.last_30d.totals.total_tokens, 3200 + 5900 + 2200);

        // Verify per-provider scoped queries isolate cleanly.
        let (rep_qoder, _) = mgr.local_token_usage(Some("qoder"), false);
        assert_eq!(rep_qoder.today.totals.total_tokens, 3200);
        assert_eq!(rep_qoder.today.trae.total_tokens, 0);

        let (rep_trae, _) = mgr.local_token_usage(Some("trae"), false);
        assert_eq!(rep_trae.today.totals.total_tokens, 5900);
        assert_eq!(rep_trae.today.qoder.total_tokens, 0);

        let (rep_cc, _) = mgr.local_token_usage(Some("commandcode"), false);
        assert_eq!(rep_cc.today.totals.total_tokens, 2200);
        assert_eq!(rep_cc.today.qoder.total_tokens, 0);

        // Verify Share Studio heatmap includes all three providers.
        let (hm, _) = mgr.heatmap_token_usage(true, |_| {});
        let today_pt = hm.daily.last().expect("heatmap must include today");
        assert_eq!(today_pt.qoder.total_tokens, 3200);
        assert_eq!(today_pt.trae.total_tokens, 5900);
        assert_eq!(today_pt.commandcode.total_tokens, 2200);
        assert_eq!(today_pt.totals.total_tokens, 3200 + 5900 + 2200);

        // Verify incremental cache hit on unchanged files: second forced sync parses 0 files.
        let before = mgr.stats();
        let (rep_cached, _) = mgr.local_token_usage(Some("all"), true);
        let after = mgr.stats();
        assert_eq!(rep_cached.today.totals.total_tokens, 3200 + 5900 + 2200);
        assert_eq!(
            after.files_parsed, before.files_parsed,
            "unchanged Qoder/TRAE/CommandCode files must hit incremental index cache"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn qoder_migration_db_runtime_multi_db_and_wal_invalidate_token_index() {
        let root = make_temp_test_dir("inc-qoder-mig-wal");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let now = Utc::now();
        let ts = now.to_rfc3339();
        let imported_at_ms = now.timestamp_millis();

        let cn_file = home.join(".qoder-cn/projects/p1/imp-cn.jsonl");
        let cn_body = format!(
            r#"{{"type":"assistant","uuid":"u1","timestamp":"{ts}","message":{{"id":"m_cn","role":"assistant","model":"gpt-5","content":[{{"type":"text","text":"imported"}}],"usage":{{"input_tokens":4000,"output_tokens":500}}}}}}"#,
            ts = ts
        );
        write_backdated_file(&cn_file, &cn_body, 60);

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );

        // Before CN migration DB exists -> 4500 tokens counted.
        let (rep0, _) = mgr.local_token_usage(Some("qoder"), true);
        assert_eq!(rep0.today.qoder.total_tokens, 4500);

        // Create CN migration DB in WAL mode, checkpoint empty, scan once to record stamp.
        let cn_db =
            home.join("Library/Application Support/com.qodercn.app.stable/sessionMigration.sqlite");
        fs::create_dir_all(cn_db.parent().unwrap()).unwrap();
        {
            let conn = rusqlite::Connection::open(&cn_db).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE migration_ledger (
                     source_product TEXT NOT NULL,
                     source_ref TEXT NOT NULL,
                     target_session_id TEXT NOT NULL,
                     target_jsonl_path TEXT NOT NULL,
                     imported_at INTEGER NOT NULL,
                     status TEXT NOT NULL,
                     emitted_line_count INTEGER NOT NULL DEFAULT 0
                 );
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
        }
        let backdate = SystemTime::now() - Duration::from_secs(60);
        if let Ok(f) = fs::File::options().write(true).open(&cn_db) {
            let _ = f.set_modified(backdate);
        }
        let (rep1, _) = mgr.local_token_usage(Some("qoder"), true);
        assert_eq!(rep1.today.qoder.total_tokens, 4500);

        // Write imported ledger row strictly into `-wal` (main DB file untouched).
        let wal_pin = rusqlite::Connection::open(&cn_db).unwrap();
        wal_pin
            .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM migration_ledger;")
            .unwrap();
        let writer = rusqlite::Connection::open(&cn_db).unwrap();
        writer.execute_batch("PRAGMA wal_autocheckpoint = 0;").unwrap();
        writer
            .execute(
                "INSERT INTO migration_ledger VALUES ('codex','s1','imp-cn',?1,?2,'imported',1)",
                rusqlite::params![cn_file.to_string_lossy().as_ref(), imported_at_ms],
            )
            .unwrap();

        let (rep2, _) = mgr.local_token_usage(Some("qoder"), true);
        assert_eq!(
            rep2.today.qoder.total_tokens, 0,
            "uncheckpointed -wal write in runtime-created CN migration DB must invalidate TokenIndex cache"
        );

        drop(writer);
        drop(wal_pin);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[ignore = "benchmarks real cold vs warm incremental scan on this machine"]
    fn live_benchmark_cold_vs_warm_incremental() {
        let tmp = make_temp_test_dir("live-bench");
        let index_path = tmp.join("token-index-v1.json.zst");

        let t0 = Instant::now();
        let mgr1 = TokenIndexManager::with_config(index_path.clone(), None, Duration::from_secs(150));
        let progress_ticks: Arc<Mutex<Vec<(usize, usize, String)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let progress_clone = Arc::clone(&progress_ticks);
        let (cold_hm, _) = mgr1.heatmap_token_usage(true, move |p| {
            progress_clone
                .lock()
                .unwrap()
                .push((p.completed, p.total, p.provider));
        });
        let cold_ms = t0.elapsed().as_millis();
        let cold_stats = mgr1.stats();

        // Instant in-memory Overview projection within TTL
        let t1 = Instant::now();
        let (mem_local, _) = mgr1.local_token_usage(Some("all"), false);
        let mem_local_ms = t1.elapsed().as_millis();

        // Fresh process restart -> loads persisted zstd index & runs forced incremental sync
        let t2 = Instant::now();
        let mgr2 = TokenIndexManager::with_config(index_path.clone(), None, Duration::from_secs(150));
        let (warm_hm, _) = mgr2.heatmap_token_usage(true, |_| {});
        let warm_ms = t2.elapsed().as_millis();
        let warm_stats = mgr2.stats();

        // Today fast tray tick
        let t3 = Instant::now();
        let (today_ymd, today_toks, any_parsed) = mgr2.scan_today_total_tokens(false);
        let today_ms = t3.elapsed().as_millis();

        let cold_total: u64 = cold_hm.daily.iter().map(|d| d.totals.total_tokens).sum();
        let warm_total: u64 = warm_hm.daily.iter().map(|d| d.totals.total_tokens).sum();
        let index_kb = fs::metadata(&index_path).map(|m| m.len() / 1024).unwrap_or(0);

        let ticks_snapshot = progress_ticks.lock().unwrap().clone();
        println!("COLD 98D: {cold_ms}ms | total={cold_total} | stats={cold_stats:?} | index={index_kb}KB");
        println!("PROGRESS TICKS: {ticks_snapshot:?}");
        println!("IN-MEM 30D OVERVIEW (TTL HIT): {mem_local_ms}ms | 30d_total={}", mem_local.last_30d.totals.total_tokens);
        println!("WARM RESTART INCREMENTAL 98D: {warm_ms}ms | total={warm_total} | stats={warm_stats:?}");
        println!("TRAY TODAY TICK: {today_ms}ms | date={today_ymd} | tokens={today_toks} | any_parsed={any_parsed}");

        assert!(!ticks_snapshot.is_empty());
        assert_eq!(warm_hm.daily.len(), cold_hm.daily.len());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn aged_claude_session_is_compacted_and_survives_upstream_30d_deletion() {
        let root = make_temp_test_dir("inc-claude-archive");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let aged_dt = Local::now() - Days::days(35);
        let aged_ts = aged_dt.to_rfc3339();
        let f1 = home.join(".claude/projects/proj_a/sess_aged_1.jsonl");
        let f2 = home.join(".claude/projects/proj_a/sess_aged_2.jsonl");

        // Shared msg_id across two 35-day-old files: f2 wins with output=900 > 100.
        write_backdated_file(
            &f1,
            &format!(
                "{}{}",
                sample_claude_line_at(&aged_ts, "msg_dup_old", "claude-sonnet-4", 500, 1000, 100),
                sample_claude_line_at(&aged_ts, "msg_only_f1", "claude-sonnet-4", 300, 200, 100),
            ),
            35 * 86_400,
        );
        write_backdated_file(
            &f2,
            &sample_claude_line_at(&aged_ts, "msg_dup_old", "claude-sonnet-4", 500, 1000, 900),
            35 * 86_400,
        );

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let (hm1, _) = mgr.heatmap_token_usage(true, |_| {});
        // Expected: msg_dup_old winner (500+1000+900 = 2400) + msg_only_f1 (300+200+100 = 600) = 3000
        let total1: u64 = hm1.daily.iter().map(|d| d.claude.total_tokens).sum();
        assert_eq!(total1, 3000);

        // Verify both aged entries were compacted in-place to CompactedDaily
        {
            let guard = mgr.inner.0.lock().unwrap();
            let sec = guard.index.providers.get(PROVIDER_CLAUDE).unwrap();
            assert_eq!(sec.entries.len(), 2);
            for entry in sec.entries.values() {
                assert!(
                    matches!(entry.payload, IndexedPayload::CompactedDaily { .. }),
                    "35-day-old Claude entry should be compacted into CompactedDaily"
                );
            }
        }

        // Simulate Claude Code 30-day cleanup deleting both raw JSONL files from disk!
        fs::remove_file(&f1).expect("remove f1");
        fs::remove_file(&f2).expect("remove f2");

        // Fresh manager simulates app restart after upstream 30d GC
        let mgr2 = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let (hm2, _) = mgr2.heatmap_token_usage(true, |_| {});
        let total2: u64 = hm2.daily.iter().map(|d| d.claude.total_tokens).sum();
        assert_eq!(
            total2, 3000,
            "compacted aged Claude history must survive upstream 30-day raw file deletion"
        );
        let range180 = mgr2.range_token_usage(Some("claude"), Some(180), false);
        assert_eq!(range180.summary.claude.total_tokens, 3000);
        assert_eq!(range180.summary.models.len(), 1);
        assert_eq!(range180.summary.models[0].model, "claude-sonnet-4");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn range_token_usage_180d_covers_old_events_and_shares_heatmap_index() {
        let root = make_temp_test_dir("inc-range-180d");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let old_ts_ms = (Utc::now() - Days::days(150)).timestamp_millis();
        let old_kimi_line = format!(
            "{{\"type\":\"usage.record\",\"agentId\":\"main\",\"model\":\"kimi-code/k2.5\",\"usage\":{{\"inputOther\":3000,\"output\":1000,\"inputCacheRead\":2000,\"inputCacheCreation\":0}},\"usageScope\":\"turn\",\"time\":{old_ts_ms}}}\n"
        );
        let f_old = home.join(".kimi-code/sessions/wd_a/sess_150d/agents/main/wire.jsonl");
        let f_now = home.join(".kimi-code/sessions/wd_a/sess_now/agents/main/wire.jsonl");
        write_backdated_file(&f_old, &old_kimi_line, 150 * 86_400);
        write_backdated_file(&f_now, &sample_kimi_line("k3", 800, 200, 200), 60);

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(180),
        );

        // 180D range query captures both the 150-day-old session (6000) and today (1200)
        let rep180 = mgr.range_token_usage(Some("all"), Some(180), false);
        assert_eq!(rep180.days, 180);
        assert_eq!(rep180.summary.daily.len(), 180);
        assert_eq!(rep180.summary.kimi.total_tokens, 7200);
        assert_eq!(mgr.stats().sync_runs, 1);

        // Subsequent Share Studio heatmap call reuses the warm 189D index with 0 extra disk syncs
        let (hm, _) = mgr.heatmap_token_usage(false, |_| {});
        assert_eq!(hm.days_scanned, HEATMAP_SCAN_DAYS as u32);
        assert_eq!(hm.daily.len(), HEATMAP_SCAN_DAYS as usize);
        assert_eq!(hm.daily.iter().map(|d| d.kimi.total_tokens).sum::<u64>(), 7200);
        assert_eq!(hm.models_30d.len(), 1);
        assert_eq!(hm.models_90d.len(), 1);
        assert_eq!(hm.models_180d.len(), 2);
        assert_eq!(
            mgr.stats().sync_runs,
            1,
            "heatmap_token_usage after range_token_usage(180) must reuse warm index within TTL"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn overview_force_refresh_does_not_escalate_to_189d_after_heatmap() {
        let root = make_temp_test_dir("inc-no-escalate");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let f_now = home.join(".kimi-code/sessions/wd_a/sess_now/agents/main/wire.jsonl");
        write_backdated_file(&f_now, &sample_kimi_line("k3", 500, 0, 100), 60);

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        // First run a 189D heatmap scan so covered_days == 189.
        let _ = mgr.heatmap_token_usage(true, |_| {});
        // Now drop a 120-day-old file onto disk.
        let old_ts_ms = (Utc::now() - Days::days(120)).timestamp_millis();
        let f_120d = home.join(".kimi-code/sessions/wd_a/sess_120d/agents/main/wire.jsonl");
        write_backdated_file(
            &f_120d,
            &format!(
                "{{\"type\":\"usage.record\",\"agentId\":\"main\",\"model\":\"kimi-code/k2\",\"usage\":{{\"inputOther\":9000,\"output\":0,\"inputCacheRead\":0,\"inputCacheCreation\":0}},\"usageScope\":\"turn\",\"time\":{old_ts_ms}}}\n"
            ),
            120 * 86_400,
        );

        let before_parsed = mgr.stats().files_parsed;
        // Forced 30D Overview refresh must stay at 30D horizon and NOT scan the 120-day-old file.
        let _ = mgr.local_token_usage(Some("kimi"), true);
        assert_eq!(
            mgr.stats().files_parsed,
            before_parsed,
            "forced 30D Overview refresh must not escalate to 189D disk scan"
        );

        // Explicit 180D refresh DOES pick up the 120-day-old file.
        let rep180 = mgr.range_token_usage(Some("kimi"), Some(180), true);
        assert_eq!(rep180.summary.kimi.total_tokens, 9600);

        let _ = fs::remove_dir_all(&root);
    }

    fn write_backdated_zst_file(path: &Path, content: &str, secs_ago: u64) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        let compressed = zstd::stream::encode_all(content.as_bytes(), 3).expect("compress zst");
        fs::write(path, compressed).expect("write zst file");
        let old = SystemTime::now()
            .checked_sub(Duration::from_secs(secs_ago))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let f = fs::File::options()
            .write(true)
            .open(path)
            .expect("open for set_modified");
        let _ = f.set_modified(old);
    }

    #[test]
    fn trae_and_codex_compacted_zst_and_unarchive_never_double_count_or_drop_turns() {
        let root = make_temp_test_dir("inc-trae-codex-zst-unarchive");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let aged_ts = (Utc::now() - Days::days(35)).to_rfc3339();
        let now_ts = Utc::now().to_rfc3339();

        let make_turn = |ts: &str, model: &str, resp_id: &str, inp: u64, out: u64| {
            format!(
                concat!(
                    r#"{{"timestamp":"{ts}","type":"turn_context","payload":{{"model":"{model}"}}}}"#,
                    "\n",
                    r#"{{"timestamp":"{ts}","type":"token_usage_record","payload":{{"thread_id":"t1","response_id":"{resp_id}","usage":{{"input_tokens":{inp},"cached_input_tokens":0,"output_tokens":{out},"reasoning_output_tokens":0,"total_tokens":{tot}}}}}}}"#,
                    "\n"
                ),
                ts = ts,
                model = model,
                resp_id = resp_id,
                inp = inp,
                out = out,
                tot = inp + out
            )
        };

        // --- Scenario A (TRAE): aged archived `.jsonl.zst` compacted, then uncompressed `.jsonl`
        // appears under `sessions/` -> must NOT double-count (total stays 1500, sessions == 1).
        let trae_zst = home.join(".trae/cli/archived_sessions/rollout-2026-10-01-a.jsonl.zst");
        let trae_body_old = make_turn(&aged_ts, "doubao-seed-code", "resp-t1", 1000, 500);
        write_backdated_zst_file(&trae_zst, &trae_body_old, 35 * 86_400);

        // --- Scenario B (Codex): aged archived `.jsonl` compacted, then unarchived to `sessions/`
        // with a newly appended turn -> must NOT drop the new turn (total == 1500 + 800 = 2300).
        let codex_arch = home.join(".codex/archived_sessions/rollout-2026-10-01-b.jsonl");
        let codex_body_old = make_turn(&aged_ts, "gpt-5.4", "resp-c1", 1000, 500);
        write_backdated_file(&codex_arch, &codex_body_old, 35 * 86_400);

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let r1 = mgr.range_token_usage(Some("all"), Some(180), true);
        assert_eq!(r1.summary.trae.total_tokens, 1500);
        assert_eq!(r1.summary.codex.total_tokens, 1500);
        {
            let guard = mgr.inner.0.lock().unwrap();
            let proj = project_from_index(
                &guard.index,
                "all",
                Local::now().date_naive() - Days::days(180),
                SystemTime::UNIX_EPOCH,
            );
            assert_eq!(proj.trae_sessions, 1);
            assert_eq!(proj.codex_sessions, 1);
        }

        // Verify both aged entries were compacted to CompactedDaily
        {
            let guard = mgr.inner.0.lock().unwrap();
            let t_sec = guard.index.providers.get(PROVIDER_TRAE).unwrap();
            assert!(t_sec
                .entries
                .values()
                .all(|e| matches!(e.payload, IndexedPayload::CompactedDaily { .. })));
            let c_sec = guard.index.providers.get(PROVIDER_CODEX).unwrap();
            assert!(c_sec
                .entries
                .values()
                .all(|e| matches!(e.payload, IndexedPayload::CompactedDaily { .. })));
        }

        // Scenario A: uncompressed `.jsonl` appears alongside `.jsonl.zst`
        let trae_live = home.join(".trae/cli/sessions/2026/10/01/rollout-2026-10-01-a.jsonl");
        write_backdated_file(&trae_live, &trae_body_old, 60);

        // Scenario B: Codex thread unarchived from `archived_sessions/` -> `sessions/` with new turn
        fs::remove_file(&codex_arch).unwrap();
        let codex_live = home.join(".codex/sessions/2026/10/01/rollout-2026-10-01-b.jsonl");
        let codex_body_resumed = format!(
            "{}{}",
            codex_body_old,
            make_turn(&now_ts, "gpt-5.4", "resp-c2", 600, 200)
        );
        write_backdated_file(&codex_live, &codex_body_resumed, 60);

        let r2 = mgr.range_token_usage(Some("all"), Some(180), true);
        assert_eq!(
            r2.summary.trae.total_tokens, 1500,
            "TRAE .jsonl + compacted .jsonl.zst must never 2x double-count"
        );
        assert_eq!(
            r2.summary.codex.total_tokens, 2300,
            "unarchived Codex session must preserve old turns and include newly appended turn"
        );
        {
            let guard = mgr.inner.0.lock().unwrap();
            let proj = project_from_index(
                &guard.index,
                "all",
                Local::now().date_naive() - Days::days(180),
                SystemTime::UNIX_EPOCH,
            );
            assert_eq!(proj.trae_sessions, 1);
            assert_eq!(proj.codex_sessions, 1);
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn claude_lexicographic_fork_defers_aged_parent_and_commandcode_post_25d_fork_dedups() {
        let root = make_temp_test_dir("inc-fork-compaction");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let aged_ts = (Utc::now() - Days::days(35)).to_rfc3339();
        let now_ts = Utc::now().to_rfc3339();

        // 1. Claude lexicographic fork (`aaa-fork.jsonl` < `zzz-orig.jsonl`):
        //    Recent fork wins shared `msg_shared`, so `zzz-orig.jsonl` MUST be deferred from
        //    compaction (not compacted to `daily: []` or losing `msg_shared` if fork is deleted).
        let claude_orig = home.join(".claude/projects/p1/zzz-orig.jsonl");
        let claude_fork = home.join(".claude/projects/p1/aaa-fork.jsonl");
        write_backdated_file(
            &claude_orig,
            &format!(
                "{}{}",
                sample_claude_line_at(&aged_ts, "msg_shared", "claude-sonnet-4", 800, 0, 200),
                sample_claude_line_at(&aged_ts, "msg_orig_only", "claude-sonnet-4", 400, 0, 100),
            ),
            35 * 86_400,
        );
        write_backdated_file(
            &claude_fork,
            &sample_claude_line_at(&aged_ts, "msg_shared", "claude-sonnet-4", 800, 0, 200),
            60,
        );

        // 2. Command Code aged session (40d old) stays uncompacted so a later `/fork` sharing
        //    `(id, timestamp)` still deduplicates cleanly without double-counting.
        let cc_orig = home.join(".commandcode/projects/proj-cc/zzz-old.jsonl");
        let cc_old_line = format!(
            concat!(
                r#"{{"type":"session","version":3,"id":"s-old","timestamp":"{aged_ts}"}}"#,
                "\n",
                r#"{{"type":"model_change","id":"mc1","parentId":null,"model":"anthropic/claude-sonnet-4-5","timestamp":"{aged_ts}"}}"#,
                "\n",
                r#"{{"type":"message","id":"e_old","parentId":"mc1","timestamp":"{aged_ts}","message":{{"role":"assistant","content":"old"}},"usage":{{"inputTokens":1600,"outputTokens":400,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                "\n"
            ),
            aged_ts = aged_ts
        );
        write_backdated_file(&cc_orig, &cc_old_line, 40 * 86_400);

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let r1 = mgr.range_token_usage(Some("all"), Some(180), true);
        assert_eq!(r1.summary.claude.total_tokens, 1500);
        assert_eq!(r1.summary.commandcode.total_tokens, 2000);

        // Verify Claude `zzz-orig.jsonl` was DEFERRED (still raw `IndexedPayload::Claude`)
        // and Command Code `zzz-old.jsonl` stayed raw `IndexedPayload::CommandCode`.
        {
            let guard = mgr.inner.0.lock().unwrap();
            let claude_entry = guard
                .index
                .providers
                .get(PROVIDER_CLAUDE)
                .unwrap()
                .entries
                .iter()
                .find(|(k, _)| Path::new(k).file_name().and_then(|n| n.to_str()) == Some("zzz-orig.jsonl"))
                .map(|(_, v)| v)
                .expect("expected zzz-orig.jsonl in Claude index section");
            assert!(
                matches!(claude_entry.payload, IndexedPayload::Claude { .. }),
                "aged Claude parent sharing msg_id with lexicographically earlier recent fork must be deferred"
            );
            let cc_entry = guard
                .index
                .providers
                .get(PROVIDER_COMMANDCODE)
                .unwrap()
                .entries
                .iter()
                .find(|(k, _)| Path::new(k).file_name().and_then(|n| n.to_str()) == Some("zzz-old.jsonl"))
                .map(|(_, v)| v)
                .expect("expected zzz-old.jsonl in Command Code index section");
            assert!(
                matches!(cc_entry.payload, IndexedPayload::CommandCode { .. }),
                "Command Code entries must stay uncompacted to preserve post-25d /fork dedup keys"
            );
        }

        // Delete the recent Claude fork -> aged parent must still deliver full 1500 tokens!
        fs::remove_file(&claude_fork).unwrap();
        // Now fork the 40-day-old Command Code session today (`aaa-fork.jsonl` < `zzz-old.jsonl`)
        let cc_fork = home.join(".commandcode/projects/proj-cc/aaa-fork.jsonl");
        let cc_fork_body = format!(
            concat!(
                r#"{{"type":"session","version":3,"id":"s-fork","timestamp":"{now_ts}"}}"#,
                "\n",
                r#"{{"type":"model_change","id":"mc1","parentId":null,"model":"anthropic/claude-sonnet-4-5","timestamp":"{aged_ts}"}}"#,
                "\n",
                r#"{{"type":"message","id":"e_old","parentId":"mc1","timestamp":"{aged_ts}","message":{{"role":"assistant","content":"old"}},"usage":{{"inputTokens":1600,"outputTokens":400,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                "\n",
                r#"{{"type":"message","id":"e_new","parentId":"e_old","timestamp":"{now_ts}","message":{{"role":"assistant","content":"new"}},"usage":{{"inputTokens":600,"outputTokens":200,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                "\n"
            ),
            aged_ts = aged_ts,
            now_ts = now_ts
        );
        write_backdated_file(&cc_fork, &cc_fork_body, 60);

        let r2 = mgr.range_token_usage(Some("all"), Some(180), true);
        assert_eq!(
            r2.summary.claude.total_tokens, 1500,
            "deleting recent Claude fork must never lose aged parent's shared turn"
        );
        assert_eq!(
            r2.summary.commandcode.total_tokens, 2800,
            "forking a 40-day-old Command Code session must dedup shared e_old (2000 + 800 = 2800, not 4800)"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn qoder_busy_migration_db_marks_incomplete_and_unrelated_table_writes_hit_cache() {
        let root = make_temp_test_dir("inc-qoder-busy-and-cache");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let now = Utc::now();
        let ts = now.to_rfc3339();
        let imported_at_ms = now.timestamp_millis();

        let imp_file = home.join(".qoder-cn/projects/p1/imp.jsonl");
        write_backdated_file(
            &imp_file,
            &format!(
                r#"{{"type":"assistant","uuid":"u1","timestamp":"{ts}","message":{{"id":"m_imp","role":"assistant","model":"gpt-5","content":[{{"type":"text","text":"imp"}}],"usage":{{"input_tokens":8000,"output_tokens":1000}}}}}}"#,
                ts = ts
            ),
            60,
        );
        let native_file = home.join(".qoder-cn/projects/p1/native.jsonl");
        write_backdated_file(
            &native_file,
            &format!(
                r#"{{"type":"assistant","uuid":"u2","timestamp":"{ts}","message":{{"id":"m_nat","role":"assistant","model":"cmodel","content":[{{"type":"text","text":"nat"}}],"usage":{{"input_tokens":1200,"output_tokens":300}}}}}}"#,
                ts = ts
            ),
            60,
        );

        let db_path =
            home.join("Library/Application Support/com.qodercn.app.stable/sessionMigration.sqlite");
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE migration_ledger (
                     source_product TEXT NOT NULL,
                     source_ref TEXT NOT NULL,
                     target_session_id TEXT NOT NULL,
                     target_jsonl_path TEXT NOT NULL,
                     imported_at INTEGER NOT NULL,
                     status TEXT NOT NULL,
                     emitted_line_count INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE candidate_snapshot (id INTEGER PRIMARY KEY, payload TEXT);
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO migration_ledger VALUES ('codex','s1','imp',?1,?2,'imported',1)",
                rusqlite::params![imp_file.to_string_lossy().as_ref(), imported_at_ms],
            )
            .unwrap();
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        }

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let (r1, _) = mgr.local_token_usage(Some("qoder"), true);
        assert_eq!(r1.today.qoder.total_tokens, 1500);
        let parsed_after_r1 = mgr.stats().files_parsed;

        // Write to an UNRELATED table (`candidate_snapshot`) in `-wal` -> must NOT trigger
        // re-parsing any Qoder JSONL files!
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO candidate_snapshot VALUES (1, 'desktop-heartbeat')",
                [],
            )
            .unwrap();
        }
        let (r2, _) = mgr.local_token_usage(Some("qoder"), true);
        assert_eq!(r2.today.qoder.total_tokens, 1500);
        assert_eq!(
            mgr.stats().files_parsed,
            parsed_after_r1,
            "writes to unrelated Qoder Desktop SQLite tables must not invalidate Qoder JSONL cache"
        );

        // Hold an EXCLUSIVE lock on `sessionMigration.sqlite` while adding a new 35-day-old
        // migrated JSONL -> Qoder discovery must abort as incomplete, preserve cached `1500`,
        // and NOT poison the index or compact the unreadable migrated file!
        let aged_ts = (now - Days::days(35)).to_rfc3339();
        let new_imp = home.join(".qoder-cn/projects/p1/new_imp_aged.jsonl");
        write_backdated_file(
            &new_imp,
            &format!(
                r#"{{"type":"assistant","uuid":"u3","timestamp":"{aged_ts}","message":{{"id":"m_new_imp","role":"assistant","model":"gpt-5","content":[{{"type":"text","text":"imp2"}}],"usage":{{"input_tokens":50000,"output_tokens":5000}}}}}}"#,
                aged_ts = aged_ts
            ),
            35 * 86_400,
        );
        let lock_conn = rusqlite::Connection::open(&db_path).unwrap();
        lock_conn
            .execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;")
            .unwrap();
        lock_conn
            .execute(
                "INSERT INTO migration_ledger VALUES ('codex','s2','new_imp_aged',?1,?2,'imported',1)",
                rusqlite::params![new_imp.to_string_lossy().as_ref(), imported_at_ms],
            )
            .unwrap();
        lock_conn.execute_batch("COMMIT;").unwrap();

        let r_locked = mgr.range_token_usage(Some("qoder"), Some(180), true);
        assert_eq!(
            r_locked.summary.qoder.total_tokens, 1500,
            "SQLITE_BUSY on sessionMigration.sqlite must preserve cached Qoder data and never ingest migrated files"
        );

        // Release exclusive lock -> next scan reads the ledger cleanly and skips `new_imp_aged` (stays 1500).
        drop(lock_conn);
        let r_recovered = mgr.range_token_usage(Some("qoder"), Some(180), true);
        assert_eq!(r_recovered.summary.qoder.total_tokens, 1500);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn all_ten_providers_180d_matrix_with_compaction_and_empty_home() {
        // 1. Empty home directory: all 10 providers must succeed cleanly with 0 tokens.
        let empty_root = make_temp_test_dir("inc-10prov-empty");
        let empty_home = empty_root.join("home");
        fs::create_dir_all(&empty_home).unwrap();
        let empty_mgr = TokenIndexManager::with_config(
            empty_root.join("index.json.zst"),
            Some(ScanRoots::under_home(&empty_home)),
            Duration::from_secs(0),
        );
        let empty_180 = empty_mgr.range_token_usage(Some("all"), Some(180), true);
        assert_eq!(empty_180.days, 180);
        assert_eq!(empty_180.summary.daily.len(), 180);
        assert_eq!(empty_180.summary.totals.total_tokens, 0);
        let (empty_hm, _) = empty_mgr.heatmap_token_usage(false, |_| {});
        assert_eq!(empty_hm.daily.len(), HEATMAP_SCAN_DAYS as usize);
        let _ = fs::remove_dir_all(&empty_root);

        // 2. Populated 10-provider 180D matrix (both aged >= 45d and today logs).
        let root = make_temp_test_dir("inc-10prov-full");
        let home = root.join("home");
        let index_path = root.join("token-index-v1.json.zst");

        let now = Utc::now();
        let now_ts = now.to_rfc3339();
        let now_ms = now.timestamp_millis();
        let aged = now - Days::days(45);
        let aged_ts = aged.to_rfc3339();
        let aged_ms = aged.timestamp_millis();
        let aged_secs_ago: u64 = 45 * 86_400;

        // 1) Gemini CLI (1100 aged)
        let gem_file = home.join(".gemini/tmp/proj-g/chats/session-2026-old.jsonl");
        write_backdated_file(
            &gem_file,
            &format!(
                concat!(
                    r#"{{"sessionId":"gem-old","projectHash":"h1"}}"#,
                    "\n",
                    r#"{{"id":"g1","type":"gemini","model":"gemini-2.5-pro","timestamp":"{aged_ts}","tokens":{{"input":900,"cached":300,"output":150,"thoughts":50,"total":1100}}}}"#,
                    "\n"
                ),
                aged_ts = aged_ts
            ),
            aged_secs_ago,
        );

        // 2) Codex (1200 aged)
        let codex_file = home.join(".codex/sessions/2026/10/01/rollout-2026-10-01-c.jsonl");
        write_backdated_file(
            &codex_file,
            &format!(
                concat!(
                    r#"{{"timestamp":"{aged_ts}","type":"turn_context","payload":{{"model":"gpt-5.4"}}}}"#,
                    "\n",
                    r#"{{"timestamp":"{aged_ts}","type":"token_usage_record","payload":{{"thread_id":"c1","response_id":"cr1","usage":{{"input_tokens":1000,"cached_input_tokens":200,"output_tokens":200,"reasoning_output_tokens":0,"total_tokens":1200}}}}}}"#,
                    "\n"
                ),
                aged_ts = aged_ts
            ),
            aged_secs_ago,
        );

        // 3) Claude (1300 aged)
        let claude_file = home.join(".claude/projects/p1/c-old.jsonl");
        write_backdated_file(
            &claude_file,
            &sample_claude_line_at(&aged_ts, "cm1", "claude-sonnet-4", 800, 300, 200),
            aged_secs_ago,
        );

        // 4) Grok (1400 aged)
        let grok_file = home.join(".grok/sessions/proj-x/sess-g/updates.jsonl");
        write_backdated_file(
            &grok_file,
            &format!(
                r#"{{"timestamp":{aged_ms},"method":"_x.ai/session/update","params":{{"sessionId":"gs1","update":{{"sessionUpdate":"turn_completed","prompt_id":"gp1","usage":{{"inputTokens":1100,"outputTokens":300,"totalTokens":1400,"cacheReadTokens":100,"reasoningTokens":50,"modelCalls":1,"modelUsage":{{"grok-4.6-build":{{"inputTokens":1100,"outputTokens":300,"totalTokens":1400,"cacheReadTokens":100,"reasoningTokens":50,"modelCalls":1}}}}}}}}}}}}"#,
                aged_ms = aged_ms
            ),
            aged_secs_ago,
        );

        // 5) Kimi (1500 aged)
        let kimi_file = home.join(".kimi-code/sessions/wd/s1/agents/main/wire.jsonl");
        write_backdated_file(
            &kimi_file,
            &format!(
                r#"{{"type":"usage.record","agentId":"main","model":"kimi-code/k2.5","usage":{{"inputOther":1000,"output":300,"inputCacheRead":200,"inputCacheCreation":0}},"usageScope":"turn","time":{aged_ms}}}"#,
                aged_ms = aged_ms
            ),
            aged_secs_ago,
        );

        // 6) MiniMax (1600 aged)
        let mm_db = home.join(".minimax/v2/sqlite/runtime-state.sqlite");
        fs::create_dir_all(mm_db.parent().unwrap()).unwrap();
        {
            let conn = rusqlite::Connection::open(&mm_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE local_runtime_token_usage (
                     session_id TEXT, turn_id TEXT, model TEXT, ts INTEGER,
                     input_tokens INTEGER, output_tokens INTEGER, reasoning_tokens INTEGER,
                     cache_read_tokens INTEGER, cache_write_tokens INTEGER
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO local_runtime_token_usage VALUES ('ms1','mt1','MiniMax-M2.5',?1,1200,400,0,0,0)",
                rusqlite::params![aged_ms],
            )
            .unwrap();
        }

        // 7) CodeBuddy (1700 aged)
        let cb_file = home.join(".codebuddy/projects/p1/cb-old.jsonl");
        write_backdated_file(
            &cb_file,
            &sample_claude_line_at(&aged_ts, "cbm1", "glm-4.7", 1200, 200, 300),
            aged_secs_ago,
        );

        // 8) Qoder (1800 aged)
        let qoder_file = home.join(".qoder-cn/projects/p1/q-old.jsonl");
        write_backdated_file(
            &qoder_file,
            &format!(
                r#"{{"type":"assistant","uuid":"qu1","timestamp":"{aged_ts}","message":{{"id":"qm1","role":"assistant","model":"qwen3-coder-plus","content":[{{"type":"text","text":"ok"}}],"usage":{{"input_tokens":1300,"cache_read_input_tokens":200,"cache_creation_input_tokens":0,"output_tokens":300}}}}}}"#,
                aged_ts = aged_ts
            ),
            aged_secs_ago,
        );

        // 9) TRAE (1900 aged)
        let trae_file = home.join(".trae/cli/sessions/2026/10/01/rollout-2026-10-01-t.jsonl");
        write_backdated_file(
            &trae_file,
            &format!(
                concat!(
                    r#"{{"timestamp":"{aged_ts}","type":"turn_context","payload":{{"model":"doubao-seed-code"}}}}"#,
                    "\n",
                    r#"{{"timestamp":"{aged_ts}","type":"token_usage_record","payload":{{"thread_id":"tt1","response_id":"tr1","usage":{{"input_tokens":1500,"cached_input_tokens":300,"output_tokens":400,"reasoning_output_tokens":0,"total_tokens":1900}}}}}}"#,
                    "\n"
                ),
                aged_ts = aged_ts
            ),
            aged_secs_ago,
        );

        // 10) Command Code (2000 aged + 500 today)
        let cc_aged = home.join(".commandcode/projects/p1/cc-old.jsonl");
        write_backdated_file(
            &cc_aged,
            &format!(
                concat!(
                    r#"{{"type":"session","version":3,"id":"cc1","timestamp":"{aged_ts}"}}"#,
                    "\n",
                    r#"{{"type":"message","id":"cc_m1","parentId":null,"timestamp":"{aged_ts}","message":{{"role":"assistant","model":"anthropic/claude-opus-4-6","content":"old"}},"usage":{{"inputTokens":1600,"outputTokens":400,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                    "\n"
                ),
                aged_ts = aged_ts
            ),
            aged_secs_ago,
        );
        let cc_today = home.join(".commandcode/projects/p1/cc-today.jsonl");
        write_backdated_file(
            &cc_today,
            &format!(
                concat!(
                    r#"{{"type":"session","version":3,"id":"cc2","timestamp":"{now_ts}"}}"#,
                    "\n",
                    r#"{{"type":"message","id":"cc_m2","parentId":null,"timestamp":"{now_ts}","message":{{"role":"assistant","model":"deepseek/deepseek-r1","content":"now"}},"usage":{{"inputTokens":400,"outputTokens":100,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                    "\n"
                ),
                now_ts = now_ts
            ),
            60,
        );
        let _ = now_ms;

        let mgr = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let r180 = mgr.range_token_usage(Some("all"), Some(180), true);
        assert_eq!(r180.summary.gemini.total_tokens, 1100);
        assert_eq!(r180.summary.codex.total_tokens, 1200);
        assert_eq!(r180.summary.claude.total_tokens, 1300);
        assert_eq!(r180.summary.grok.total_tokens, 1400);
        assert_eq!(r180.summary.kimi.total_tokens, 1500);
        assert_eq!(r180.summary.minimax.total_tokens, 1600);
        assert_eq!(r180.summary.codebuddy.total_tokens, 1700);
        assert_eq!(r180.summary.qoder.total_tokens, 1800);
        assert_eq!(r180.summary.trae.total_tokens, 1900);
        assert_eq!(r180.summary.commandcode.total_tokens, 2500);
        let expected_total = 1100 + 1200 + 1300 + 1400 + 1500 + 1600 + 1700 + 1800 + 1900 + 2500;
        assert_eq!(r180.summary.totals.total_tokens, expected_total);

        let (hm, _) = mgr.heatmap_token_usage(false, |_| {});
        assert_eq!(
            hm.models_30d.len(),
            1,
            "only today's Command Code model should appear in 30D model breakdown"
        );
        assert_eq!(
            hm.models_180d.len(),
            11,
            "all 10 aged provider models + 1 today model must appear in 180D breakdown"
        );

        // Simulate upstream GC deleting all aged raw JSONLs across compacted providers ->
        // persisted v2 index must retain the exact 180D totals after restart!
        for p in [&gem_file, &codex_file, &claude_file, &cb_file, &qoder_file, &trae_file] {
            fs::remove_file(p).unwrap();
        }
        let mgr2 = TokenIndexManager::with_config(
            index_path,
            Some(ScanRoots::under_home(&home)),
            Duration::from_secs(0),
        );
        let r180_after = mgr2.range_token_usage(Some("all"), Some(180), true);
        assert_eq!(
            r180_after.summary.totals.total_tokens, expected_total,
            "all compacted aged providers must survive upstream log deletion across restarts"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
