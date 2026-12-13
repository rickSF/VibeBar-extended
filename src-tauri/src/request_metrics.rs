//! Pure offline, zero-OAuth, zero-gateway per-request latency, TTFT & token-speed telemetry.
//!
//! Reads the same local CLI session logs & SQLite databases already scanned by VibeBar, extracts
//! per-request timing metadata into an isolated incremental SQLite index (`request-metrics-v1.sqlite`),
//! and serves period KPIs (weighted TPS, P50/P95 TTFT), hourly/daily speed trends, per-model speed
//! summaries, and paginated request rows.
//!
//! Precision tiers (never silently conflated):
//! - `exact`: Native millisecond TTFT & streaming/decode duration recorded directly by the CLI
//!   (Antigravity `conversations/*.db` protobuf f11/f12, Kimi `wire.jsonl` `step.end` native fields,
//!   MiniMax `runtime-state.sqlite` `local_runtime_message_rows` `request_duration_ms`/`decode_duration_ms`).
//! - `estimated`: Derived from local session-log timestamps or turn-level API durations
//!   (Codex `token_usage_record` + `item_completed.started_at_ms`, Claude Code `api-request` /
//!   `parentUuid` chain / `thinkingDurationMs` + sequential fallback covering both official Claude
//!   and domestic/custom models, Grok `turn_completed.usage.apiDurationMs`).
//! - `none`: Token count & timestamp recorded, no reliable timing fields available (CodeBuddy,
//!   Gemini CLI, legacy/partial logs).

use chrono::{DateTime, Datelike, Duration as ChronoDuration, Local, TimeZone, Timelike, Utc};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::claude_quota;
use crate::codebuddy_quota;
use crate::codex_quota;
use crate::commandcode_quota;
use crate::grok_quota;
use crate::kimi_quota;
use crate::minimax_quota;
use crate::qoder_quota;
use crate::storage::{
    self, ALL_PROVIDERS, PROVIDER_ANTIGRAVITY, PROVIDER_CLAUDE, PROVIDER_CODEBUDDY, PROVIDER_CODEX,
    PROVIDER_COMMANDCODE, PROVIDER_GROK, PROVIDER_KIMI, PROVIDER_MINIMAX, PROVIDER_QODER,
    PROVIDER_TRAE,
};
use crate::token_index::ScanRoots;
use crate::token_usage;
use crate::trae_quota;

pub const REQUEST_METRICS_DB_FILENAME: &str = "request-metrics-v1.sqlite";
const RETENTION_DAYS: i64 = 35;
const HOT_FILE_GRACE_SECS: u64 = 2;
const MAX_SCAN_WORKERS: usize = 4;
const SYNC_FRESHNESS_TTL: Duration = Duration::from_secs(12);
const FORCE_COALESCE_WINDOW: Duration = Duration::from_secs(2);
const MAX_JSONL_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SANITY_TOKENS: u64 = 1_000_000_000;

/// Minimum plausible request latency (ms); anything shorter is a timestamp artifact.
const MIN_PLAUSIBLE_LATENCY_MS: i64 = 100;
/// Maximum plausible request latency (1 hour); filters laptop sleep or stalled retries.
const MAX_PLAUSIBLE_LATENCY_MS: i64 = 3_600_000;
/// Stricter upper bound when falling back to sequential line timestamps (no parentUuid / api-request).
const MAX_SEQUENTIAL_FALLBACK_LATENCY_MS: i64 = 600_000;

/// Explicit speed metric regimes (never mixed in a single column):
/// - `e2e`: Unified end-to-end throughput `gen_tokens / latency_ms` (incl. TTFT; comparable across all CLIs).
/// - `decode`: Pure native streaming decode speed `gen_tokens / decode_ms` (strictly excludes TTFT & buffered steps).
pub const SPEED_MODE_E2E: &str = "e2e";
pub const SPEED_MODE_DECODE: &str = "decode";

/// Exact streaming decode TPS filter thresholds.
const EXACT_SPEED_MIN_GEN_TOKENS: u64 = 100;
const EXACT_SPEED_MIN_DECODE_MS: u64 = 500;
/// Non-Claude Antigravity models buffer initial thinking summaries into f11 (TTFT) by ~0.6-1.6s,
/// inflating `gen / decode_ms` by 20-40% on short <4s thinking streams.
const AGY_THINKING_MIN_DECODE_MS: i64 = 4_000;
/// Reject exact decode speed when streaming tail collapses to a tiny fraction of total
/// latency while producing an implausibly high rate (buffered tool-call / batch flush artifact).
const EXACT_COLLAPSE_MIN_DECODE_RATIO: f64 = 0.15;
const EXACT_COLLAPSE_MAX_TPS: f64 = 350.0;
/// Unified end-to-end TPS thresholds (applies identically to native and log-estimated latencies).
const E2E_SPEED_MIN_GEN_TOKENS: u64 = 100;
const E2E_SPEED_MIN_LATENCY_MS: u64 = 500;
/// Reject burst/buffered packets exceeding 1,000 tok/s.
const SPEED_MAX_TPS: f64 = 1_000.0;
/// Recent live-speed window (15 minutes) and fallback sample count (last 20 valid samples).
const RECENT_SPEED_WINDOW_MS: i64 = 15 * 60 * 1000;
const RECENT_SPEED_FALLBACK_SAMPLES: usize = 20;

pub const PRECISION_EXACT: &str = "exact";
pub const PRECISION_ESTIMATED: &str = "estimated";
pub const PRECISION_MIXED: &str = "mixed";
pub const PRECISION_NONE: &str = "none";

fn expected_parser_version(provider: &str) -> i64 {
    match provider {
        PROVIDER_ANTIGRAVITY => 4,
        PROVIDER_CODEX => 2,
        PROVIDER_CLAUDE => 3,
        PROVIDER_GROK => 2,
        PROVIDER_KIMI => 3,
        PROVIDER_MINIMAX => 3,
        PROVIDER_CODEBUDDY => 2,
        PROVIDER_QODER => 2,
        PROVIDER_TRAE => 1,
        PROVIDER_COMMANDCODE => 2,
        _ => 2,
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct RequestMetricsQuery {
    /// "all" or one of the 7 provider IDs.
    pub provider: Option<String>,
    /// Providers hidden by the user (excluded when `provider == "all"`).
    pub hidden_providers: Vec<String>,
    /// "today" | "24h" | "7d" | "30d"
    pub range: Option<String>,
    /// Speed metric regime: "e2e" (default, unified end-to-end incl. TTFT) | "decode" (pure native streaming decode).
    pub speed_mode: Option<String>,
    /// Optional exact model name filter.
    pub model: Option<String>,
    /// Optional exact source filter (disambiguates identical model names across sources/CLIs).
    pub source: Option<String>,
    /// Optional trend bucket drill-down key ("YYYY-MM-DD-HH" for today/24h, "YYYY-MM-DD" for 7d/30d).
    pub bucket_key: Option<String>,
    /// Optional anomaly quick filter: "all" | "slow_ttft" | "slow_speed" | "large_output" | "low_cache".
    pub preset: Option<String>,
    /// 0-based page index (legacy offset pagination; superseded by keyset cursor / offset when set).
    pub page: Option<usize>,
    /// Explicit row offset for incremental append under non-time sorts.
    pub offset: Option<usize>,
    /// Keyset cursor timestamp (ms) for drift-free time-ordered incremental loading.
    pub cursor_ts_ms: Option<i64>,
    /// Keyset cursor tie-breaker request_id paired with `cursor_ts_ms`.
    pub cursor_request_id: Option<String>,
    /// Rows per batch (0 = skip row query, e.g. for Models tab speed badges; default 50, max 100).
    pub page_size: Option<usize>,
    /// "time" | "speed" | "ttft" | "latency" | "output" | "total"
    pub sort_by: Option<String>,
    /// "desc" | "asc"
    pub sort_dir: Option<String>,
    /// Fast path: fetch only filtered/sorted rows (+ total_rows) without recomputing buckets/models.
    pub rows_only: bool,
    /// When `rows_only` is true, also recompute `summary` for the active bucket/preset slice (instant SQLite read).
    pub include_summary: bool,
    /// Force incremental re-scan before querying.
    pub force: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RequestMetricsSummary {
    pub speed_mode: String,
    pub total_requests: u64,
    pub timed_requests: u64,
    pub speed_samples: u64,
    pub exact_speed_samples: u64,
    pub estimated_speed_samples: u64,
    pub tps: Option<f64>,
    pub tps_precision: String,
    pub exact_tps: Option<f64>,
    pub estimated_tps: Option<f64>,
    pub decode_tps: Option<f64>,
    pub decode_speed_samples: u64,
    pub e2e_tps: Option<f64>,
    pub e2e_speed_samples: u64,
    pub recent_tps: Option<f64>,
    pub recent_samples: u64,
    pub recent_window: String,
    pub ttft_samples: u64,
    pub exact_ttft_samples: u64,
    pub estimated_ttft_samples: u64,
    pub ttft_p50_ms: Option<u64>,
    pub ttft_p95_ms: Option<u64>,
    pub ttft_precision: String,
    pub exact_ttft_p50_ms: Option<u64>,
    pub estimated_ttft_p50_ms: Option<u64>,
    pub latency_p50_ms: Option<u64>,
    pub latency_precision: String,
    pub total_output_tokens: u64,
    pub visible_output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cache_hit_rate: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestSpeedBucket {
    pub key: String,
    pub label: String,
    pub requests: u64,
    pub speed_samples: u64,
    pub exact_speed_samples: u64,
    pub estimated_speed_samples: u64,
    pub tps: Option<f64>,
    pub tps_precision: String,
    pub ttft_samples: u64,
    pub ttft_p50_ms: Option<u64>,
    pub ttft_precision: String,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSpeedSummary {
    pub provider: String,
    pub source: String,
    pub model: String,
    pub requests: u64,
    pub output_tokens: u64,
    pub visible_output_tokens: u64,
    pub reasoning_tokens: u64,
    pub speed_samples: u64,
    pub exact_speed_samples: u64,
    pub estimated_speed_samples: u64,
    pub tps: Option<f64>,
    pub estimated_tps: Option<f64>,
    pub decode_tps: Option<f64>,
    pub decode_samples: u64,
    pub e2e_tps: Option<f64>,
    pub e2e_samples: u64,
    pub tps_precision: String,
    pub ttft_samples: u64,
    pub ttft_p50_ms: Option<u64>,
    pub ttft_p95_ms: Option<u64>,
    pub ttft_precision: String,
    pub latency_p50_ms: Option<u64>,
    pub latency_precision: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestLogRow {
    pub request_id: String,
    pub provider: String,
    pub source: String,
    pub model: String,
    pub ts_ms: i64,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub latency_ms: Option<u64>,
    pub ttft_ms: Option<u64>,
    pub decode_ms: Option<u64>,
    pub tps: Option<f64>,
    pub decode_tps: Option<f64>,
    pub e2e_tps: Option<f64>,
    pub tps_precision: String,
    pub timing_precision: String,
    pub model_calls: u32,
    pub cache_hit_rate: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestMetricsReport {
    pub scanned_at: String,
    pub scan_duration_ms: u64,
    pub cached: bool,
    pub provider: String,
    pub range: String,
    pub speed_mode: String,
    pub model_filter: Option<String>,
    pub bucket_key: Option<String>,
    pub preset: Option<String>,
    pub summary: RequestMetricsSummary,
    pub buckets: Vec<RequestSpeedBucket>,
    pub models: Vec<ModelSpeedSummary>,
    pub page: usize,
    pub page_size: usize,
    pub total_rows: u64,
    pub has_more: bool,
    pub next_cursor_ts_ms: Option<i64>,
    pub next_cursor_request_id: Option<String>,
    pub rows: Vec<RequestLogRow>,
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedRequestEvent {
    pub request_id: String,
    pub provider: &'static str,
    pub source: &'static str,
    pub model: String,
    pub ts_ms: i64,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub latency_ms: Option<i64>,
    pub ttft_ms: Option<i64>,
    pub decode_ms: Option<i64>,
    pub timing_precision: &'static str,
    pub model_calls: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct FileSyncStamp {
    parser_version: i64,
    mtime_secs: i64,
    mtime_nanos: i64,
    byte_len: i64,
    aux_mtime_secs: i64,
    aux_byte_len: i64,
    hot_on_last_scan: bool,
}

#[derive(Debug, Default)]
struct SyncGate {
    in_flight: bool,
    sync_epoch: u64,
    synced_horizon_days: i64,
    last_sync_at: Option<Instant>,
    last_force_at: Option<Instant>,
    last_scan_duration_ms: u64,
    last_scanned_at: String,
    last_error: Option<String>,
}

fn required_horizon_for_range(range: &str) -> i64 {
    match range {
        "today" | "24h" => 2,
        "7d" => 9,
        _ => RETENTION_DAYS,
    }
}

struct InFlightGuard<'a> {
    inner: &'a RequestMetricsInner,
    armed: bool,
}

impl<'a> InFlightGuard<'a> {
    fn new(inner: &'a RequestMetricsInner) -> Self {
        Self { inner, armed: true }
    }

    fn finish(
        mut self,
        force: bool,
        achieved_horizon_days: i64,
        sync_res: &Result<(), String>,
        scanned_at: &str,
        duration_ms: u64,
    ) {
        self.armed = false;
        let mut g = self.inner.gate.lock().unwrap_or_else(|e| e.into_inner());
        g.in_flight = false;
        g.sync_epoch = g.sync_epoch.wrapping_add(1);
        match sync_res {
            Ok(()) => {
                let now_inst = Instant::now();
                g.last_sync_at = Some(now_inst);
                g.synced_horizon_days = g.synced_horizon_days.max(achieved_horizon_days);
                if force {
                    g.last_force_at = Some(now_inst);
                }
                g.last_scan_duration_ms = duration_ms;
                g.last_scanned_at = scanned_at.to_string();
                g.last_error = None;
            }
            Err(err) => {
                g.last_error = Some(err.clone());
            }
        }
        self.inner.cond.notify_all();
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut g = self.inner.gate.lock().unwrap_or_else(|e| e.into_inner());
            g.in_flight = false;
            g.sync_epoch = g.sync_epoch.wrapping_add(1);
            g.last_error = Some("Request metrics sync aborted unexpectedly".to_string());
            self.inner.cond.notify_all();
        }
    }
}

struct RequestMetricsInner {
    db_path: PathBuf,
    roots_override: Option<ScanRoots>,
    gate: Mutex<SyncGate>,
    cond: Condvar,
    db_rwlock: RwLock<()>,
}

#[derive(Clone)]
pub struct RequestMetricsManager(Arc<RequestMetricsInner>);

impl RequestMetricsManager {
    pub fn new_default() -> Self {
        Self(Arc::new(RequestMetricsInner {
            db_path: storage::app_data_dir().join(REQUEST_METRICS_DB_FILENAME),
            roots_override: None,
            gate: Mutex::new(SyncGate::default()),
            cond: Condvar::new(),
            db_rwlock: RwLock::new(()),
        }))
    }

    #[cfg(test)]
    pub fn with_config(db_path: PathBuf, roots: ScanRoots) -> Self {
        Self(Arc::new(RequestMetricsInner {
            db_path,
            roots_override: Some(roots),
            gate: Mutex::new(SyncGate::default()),
            cond: Condvar::new(),
            db_rwlock: RwLock::new(()),
        }))
    }

    fn current_roots(&self) -> ScanRoots {
        self.0
            .roots_override
            .clone()
            .unwrap_or_else(ScanRoots::from_env)
    }

    /// Background startup warmup: fast 2-day scan first so default 24H/Today views populate
    /// immediately (~15x less I/O on cold start), followed by a lock-free 35-day backfill.
    pub fn warm_sync(&self) {
        let _ = self.ensure_synced(false, 2);
        thread::sleep(Duration::from_secs(2));
        let _ = self.ensure_synced(false, RETENTION_DAYS);
    }

    /// Fast SWR read directly from existing SQLite without waiting for log scanning.
    /// Returns `Ok(None)` when the derived DB does not exist yet, has no indexed events,
    /// or has only synced a shorter horizon than requested by `req.range`.
    pub fn query_cached(&self, req: &RequestMetricsQuery) -> Result<Option<RequestMetricsReport>, String> {
        if !self.0.db_path.is_file() {
            return Ok(None);
        }
        let range = normalize_range_key(req.range.as_deref());
        let required_horizon = required_horizon_for_range(range);
        let (scanned_at, scan_duration_ms) = {
            let g = self.0.gate.lock().unwrap_or_else(|e| e.into_inner());
            let s = if g.last_scanned_at.is_empty() {
                Utc::now().to_rfc3339()
            } else {
                g.last_scanned_at.clone()
            };
            (s, g.last_scan_duration_ms)
        };

        let _read_guard = self.0.db_rwlock.read().unwrap_or_else(|e| e.into_inner());
        let conn = match open_metrics_db_readonly(&self.0.db_path) {
            Ok(c) => c,
            Err(_) => return Ok(None),
        };
        if !db_has_any_events(&conn) {
            return Ok(None);
        }
        let db_horizon = load_synced_horizon(&conn);
        if db_horizon > 0 && db_horizon < required_horizon {
            return Ok(None);
        }
        match query_report_from_conn(&conn, req, scanned_at, scan_duration_ms, true) {
            Ok(report) => Ok(Some(report)),
            Err(err) if is_sqlite_corrupt_msg(&err) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Query request metrics, running a coalesced incremental sync first when stale or forced.
    /// For `rows_only` interactive operations (load-more, sort, bucket drill-down, anomaly preset)
    /// when `force == false` and the DB already exists, serves directly from SQLite in milliseconds
    /// without stalling on a background log re-scan.
    pub fn query(&self, req: &RequestMetricsQuery) -> Result<RequestMetricsReport, String> {
        let range = normalize_range_key(req.range.as_deref());
        let required_horizon = required_horizon_for_range(range);
        let skip_sync = req.rows_only && !req.force && self.0.db_path.is_file();
        let (mut scanned_at, mut scan_duration_ms) = if skip_sync {
            let g = self.0.gate.lock().unwrap_or_else(|e| e.into_inner());
            let s = if g.last_scanned_at.is_empty() {
                Utc::now().to_rfc3339()
            } else {
                g.last_scanned_at.clone()
            };
            (s, g.last_scan_duration_ms)
        } else {
            self.ensure_synced(req.force, required_horizon)?
        };

        let first_attempt = {
            let _read_guard = self.0.db_rwlock.read().unwrap_or_else(|e| e.into_inner());
            open_or_recreate_metrics_db(&self.0.db_path).and_then(|conn| {
                query_report_from_conn(&conn, req, scanned_at.clone(), scan_duration_ms, skip_sync)
            })
        };
        match first_attempt {
            Ok(report) => Ok(report),
            Err(err) if is_sqlite_corrupt_msg(&err) => {
                {
                    let _write_guard = self.0.db_rwlock.write().unwrap_or_else(|e| e.into_inner());
                    remove_metrics_db_files(&self.0.db_path);
                }
                self.mark_stale();
                let (s, d) = self.ensure_synced(true, required_horizon)?;
                scanned_at = s;
                scan_duration_ms = d;
                let _read_guard = self.0.db_rwlock.read().unwrap_or_else(|e| e.into_inner());
                let conn = open_or_recreate_metrics_db(&self.0.db_path)?;
                query_report_from_conn(&conn, req, scanned_at, scan_duration_ms, false)
            }
            Err(err) => Err(err),
        }
    }

    /// Mark cached metrics stale so the next query triggers an incremental sync.
    #[allow(dead_code)]
    pub fn mark_stale(&self) {
        let mut g = self.0.gate.lock().unwrap_or_else(|e| e.into_inner());
        g.last_sync_at = None;
        g.last_force_at = None;
        g.synced_horizon_days = 0;
    }

    fn ensure_synced(&self, force: bool, required_horizon: i64) -> Result<(String, u64), String> {
        let target_horizon = required_horizon.clamp(2, RETENTION_DAYS);
        loop {
            let mut g = self.0.gate.lock().unwrap_or_else(|e| e.into_inner());
            if g.in_flight {
                while g.in_flight {
                    g = self.0.cond.wait(g).unwrap_or_else(|e| e.into_inner());
                }
                if let Some(ref err) = g.last_error {
                    if g.last_sync_at.is_none() || force {
                        return Err(err.clone());
                    }
                }
                if !force {
                    if g.last_sync_at.is_some() && g.synced_horizon_days >= target_horizon {
                        return Ok((g.last_scanned_at.clone(), g.last_scan_duration_ms));
                    }
                    continue;
                }
                if g.last_force_at
                    .is_some_and(|t| t.elapsed() < FORCE_COALESCE_WINDOW)
                    && g.synced_horizon_days >= target_horizon
                {
                    return Ok((g.last_scanned_at.clone(), g.last_scan_duration_ms));
                }
                continue;
            }
            if !force
                && g.synced_horizon_days >= target_horizon
                && g.last_sync_at
                    .is_some_and(|t| t.elapsed() < SYNC_FRESHNESS_TTL)
            {
                return Ok((g.last_scanned_at.clone(), g.last_scan_duration_ms));
            }
            if force
                && g.synced_horizon_days >= target_horizon
                && g.last_force_at
                    .is_some_and(|t| t.elapsed() < FORCE_COALESCE_WINDOW)
            {
                return Ok((g.last_scanned_at.clone(), g.last_scan_duration_ms));
            }
            g.in_flight = true;
            break;
        }

        let in_flight_guard = InFlightGuard::new(&self.0);
        let started = Instant::now();
        let mut achieved_horizon = target_horizon;
        let sync_res = (|| -> Result<(), String> {
            // Stage 1: short write lock only to initialize schema & read existing stamps + horizon.
            let (existing, db_horizon) = {
                let _write_guard = self.0.db_rwlock.write().unwrap_or_else(|e| e.into_inner());
                let conn = open_or_recreate_metrics_db(&self.0.db_path)?;
                match load_file_sync_stamps(&conn) {
                    Ok(stamps) => {
                        let h = if db_has_stale_parser_version(&conn) {
                            0
                        } else {
                            load_synced_horizon(&conn)
                        };
                        (stamps, h)
                    }
                    Err(err) if is_sqlite_corrupt_msg(&err) => {
                        drop(conn);
                        remove_metrics_db_files(&self.0.db_path);
                        let fresh = open_metrics_db(&self.0.db_path)?;
                        (load_file_sync_stamps(&fresh)?, 0)
                    }
                    Err(err) => return Err(err),
                }
            };

            let next_horizon = db_horizon.max(target_horizon);
            achieved_horizon = next_horizon;

            // Stage 2: 100% LOCK-FREE filesystem stat + 4-worker parallel log parsing scoped to
            // `target_horizon` so cold 24H scans touch ~15x fewer files than full 35D scans.
            // Readers (`query_cached` / `rows_only`) never stall while logs are parsed!
            let roots = self.current_roots();
            let (cutoff_ms, stale_file_keys, batches) =
                prepare_sync_batches(&existing, &roots, target_horizon);
            if batches.is_empty() && stale_file_keys.is_empty() && db_horizon >= next_horizon {
                return Ok(());
            }

            // Stage 3: short write lock only for the batched SQLite WAL transaction.
            let _write_guard = self.0.db_rwlock.write().unwrap_or_else(|e| e.into_inner());
            let mut conn = open_or_recreate_metrics_db(&self.0.db_path)?;
            match commit_sync_batches(&mut conn, cutoff_ms, &stale_file_keys, batches, next_horizon) {
                Ok(()) => Ok(()),
                Err(err) if is_sqlite_corrupt_msg(&err) => {
                    drop(conn);
                    remove_metrics_db_files(&self.0.db_path);
                    let mut fresh = open_metrics_db(&self.0.db_path)?;
                    let (c2, s2, b2) =
                        prepare_sync_batches(&HashMap::new(), &roots, target_horizon);
                    achieved_horizon = target_horizon;
                    commit_sync_batches(&mut fresh, c2, &s2, b2, target_horizon)
                }
                Err(err) => Err(err),
            }
        })();
        let duration_ms = started.elapsed().as_millis() as u64;
        let now_rfc3339 = Utc::now().to_rfc3339();

        in_flight_guard.finish(force, achieved_horizon, &sync_res, &now_rfc3339, duration_ms);

        sync_res?;
        Ok((now_rfc3339, duration_ms))
    }
}

fn sqlite_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn remove_metrics_db_files(db_path: &Path) {
    let _ = fs::remove_file(db_path);
    let _ = fs::remove_file(sqlite_sidecar_path(db_path, "-wal"));
    let _ = fs::remove_file(sqlite_sidecar_path(db_path, "-shm"));
}

fn is_sqlite_corrupt_msg(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("database disk image is malformed")
        || lower.contains("file is not a database")
        || lower.contains("not a database")
        || lower.contains("corrupt")
}

fn open_or_recreate_metrics_db(path: &Path) -> Result<Connection, String> {
    match open_metrics_db(path) {
        Ok(conn) => Ok(conn),
        Err(err) if is_sqlite_corrupt_msg(&err) => {
            remove_metrics_db_files(path);
            open_metrics_db(path)
        }
        Err(err) => Err(err),
    }
}

fn open_metrics_db_readonly(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("Failed opening readonly metrics DB {}: {e}", path.display()))?;
    let _ = conn.busy_timeout(Duration::from_millis(500));
    let _ = conn.execute_batch("PRAGMA temp_store = MEMORY;");
    Ok(conn)
}

fn db_has_any_events(conn: &Connection) -> bool {
    conn.query_row("SELECT 1 FROM request_events LIMIT 1", [], |_| Ok(()))
        .is_ok()
}

fn load_synced_horizon(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT value FROM metrics_meta WHERE key = 'synced_horizon_days'",
        [],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .and_then(|s| s.parse::<i64>().ok())
    .unwrap_or(0)
}

fn db_has_stale_parser_version(conn: &Connection) -> bool {
    let Ok(mut stmt) = conn.prepare(
        "SELECT provider, MIN(parser_version) FROM file_sync_state GROUP BY provider",
    ) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) else {
        return false;
    };
    for row in rows.flatten() {
        if row.1 < expected_parser_version(&row.0) {
            return true;
        }
    }
    false
}

fn open_metrics_db(path: &Path) -> Result<Connection, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed creating request metrics directory: {e}"))?;
    }
    let conn = Connection::open(path)
        .map_err(|e| format!("Failed opening request metrics DB {}: {e}", path.display()))?;
    let _ = conn.busy_timeout(Duration::from_secs(3));
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         CREATE TABLE IF NOT EXISTS metrics_meta (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS file_sync_state (
             file_key TEXT PRIMARY KEY,
             provider TEXT NOT NULL,
             parser_version INTEGER NOT NULL,
             mtime_secs INTEGER NOT NULL,
             mtime_nanos INTEGER NOT NULL,
             byte_len INTEGER NOT NULL,
             aux_mtime_secs INTEGER NOT NULL DEFAULT 0,
             aux_byte_len INTEGER NOT NULL DEFAULT 0,
             hot_on_last_scan INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS request_events (
             request_id TEXT PRIMARY KEY,
             provider TEXT NOT NULL,
             source TEXT NOT NULL,
             model TEXT NOT NULL,
             ts_ms INTEGER NOT NULL,
             input_tokens INTEGER NOT NULL,
             cached_input_tokens INTEGER NOT NULL,
             output_tokens INTEGER NOT NULL,
             reasoning_tokens INTEGER NOT NULL,
             total_tokens INTEGER NOT NULL,
             latency_ms INTEGER,
             ttft_ms INTEGER,
             decode_ms INTEGER,
             timing_precision TEXT NOT NULL,
             model_calls INTEGER NOT NULL DEFAULT 1,
             file_key TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_req_ts ON request_events(ts_ms DESC);
         CREATE INDEX IF NOT EXISTS idx_req_ts_id ON request_events(ts_ms DESC, request_id DESC);
         CREATE INDEX IF NOT EXISTS idx_req_prov_ts ON request_events(provider, ts_ms DESC);
         CREATE INDEX IF NOT EXISTS idx_req_prov_ts_id ON request_events(provider, ts_ms DESC, request_id DESC);
         CREATE INDEX IF NOT EXISTS idx_req_prov_model_ts ON request_events(provider, model, ts_ms DESC);
         CREATE INDEX IF NOT EXISTS idx_req_file_key ON request_events(file_key);",
    )
    .map_err(|e| format!("Failed initializing request metrics schema: {e}"))?;
    Ok(conn)
}

fn load_file_sync_stamps(conn: &Connection) -> Result<HashMap<String, FileSyncStamp>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT file_key, parser_version, mtime_secs, mtime_nanos, byte_len,
                    aux_mtime_secs, aux_byte_len, hot_on_last_scan
             FROM file_sync_state",
        )
        .map_err(|e| format!("Failed preparing file_sync_state query: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                FileSyncStamp {
                    parser_version: row.get(1)?,
                    mtime_secs: row.get(2)?,
                    mtime_nanos: row.get(3)?,
                    byte_len: row.get(4)?,
                    aux_mtime_secs: row.get(5)?,
                    aux_byte_len: row.get(6)?,
                    hot_on_last_scan: row.get::<_, i64>(7)? != 0,
                },
            ))
        })
        .map_err(|e| format!("Failed querying file_sync_state: {e}"))?;
    let mut map = HashMap::new();
    for r in rows.flatten() {
        map.insert(r.0, r.1);
    }
    Ok(map)
}

fn stat_file(path: &Path) -> Option<(i64, i64, i64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?;
    let dur = mtime.duration_since(UNIX_EPOCH).unwrap_or_default();
    Some((dur.as_secs() as i64, dur.subsec_nanos() as i64, meta.len() as i64))
}

fn qoder_migration_entry_fingerprint_i64(fp: Option<(i64, u64, u64)>) -> i64 {
    let Some((imported_at_ms, emitted_lines, is_final)) = fp else {
        return 0;
    };
    let mut hash: u64 = 0xcbf29ce484222325;
    for bytes in [
        imported_at_ms.to_le_bytes(),
        emitted_lines.to_le_bytes(),
        is_final.to_le_bytes(),
    ] {
        for b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    if hash == 0 { 1 } else { hash as i64 }
}

fn build_stamp_with_aux_aggregate(
    primary: &Path,
    aux_mtime_secs: i64,
    aux_fingerprint: i64,
    parser_version: i64,
    scan_now_secs: i64,
) -> Option<FileSyncStamp> {
    let (mtime_secs, mtime_nanos, byte_len) = stat_file(primary)?;
    let newest_mtime = mtime_secs.max(aux_mtime_secs);
    let hot = scan_now_secs.saturating_sub(newest_mtime) <= HOT_FILE_GRACE_SECS as i64;
    Some(FileSyncStamp {
        parser_version,
        mtime_secs,
        mtime_nanos,
        byte_len,
        aux_mtime_secs,
        aux_byte_len: aux_fingerprint,
        hot_on_last_scan: hot,
    })
}

fn build_stamp(
    primary: &Path,
    aux: Option<&Path>,
    parser_version: i64,
    scan_now_secs: i64,
) -> Option<FileSyncStamp> {
    let (mtime_secs, mtime_nanos, byte_len) = stat_file(primary)?;
    let (aux_mtime_secs, aux_byte_len) = aux
        .and_then(stat_file)
        .map(|(s, _, l)| (s, l))
        .unwrap_or((0, 0));
    let newest_mtime = mtime_secs.max(aux_mtime_secs);
    let hot = scan_now_secs.saturating_sub(newest_mtime) <= HOT_FILE_GRACE_SECS as i64;
    Some(FileSyncStamp {
        parser_version,
        mtime_secs,
        mtime_nanos,
        byte_len,
        aux_mtime_secs,
        aux_byte_len,
        hot_on_last_scan: hot,
    })
}

fn stamp_unchanged(existing: Option<&FileSyncStamp>, current: &FileSyncStamp) -> bool {
    let Some(prev) = existing else {
        return false;
    };
    !prev.hot_on_last_scan
        && prev.parser_version == current.parser_version
        && prev.mtime_secs == current.mtime_secs
        && prev.mtime_nanos == current.mtime_nanos
        && prev.byte_len == current.byte_len
        && prev.aux_mtime_secs == current.aux_mtime_secs
        && prev.aux_byte_len == current.aux_byte_len
}

enum ParseJob {
    Antigravity {
        file_key: String,
        stamp: FileSyncStamp,
        cand: token_usage::AntigravityCandidate,
    },
    Gemini {
        file_key: String,
        stamp: FileSyncStamp,
        path: PathBuf,
    },
    Codex {
        file_key: String,
        stamp: FileSyncStamp,
        path: PathBuf,
    },
    Claude {
        file_key: String,
        stamp: FileSyncStamp,
        path: PathBuf,
    },
    Grok {
        file_key: String,
        stamp: FileSyncStamp,
        cand: grok_quota::GrokCandidateSession,
    },
    Kimi {
        file_key: String,
        stamp: FileSyncStamp,
        wire_path: PathBuf,
    },
    Minimax {
        file_key: String,
        stamp: FileSyncStamp,
        db_path: PathBuf,
        wal_path: PathBuf,
        table_name: &'static str,
    },
    Codebuddy {
        file_key: String,
        stamp: FileSyncStamp,
        path: PathBuf,
    },
    Qoder {
        file_key: String,
        stamp: FileSyncStamp,
        path: PathBuf,
        ledger: Arc<qoder_quota::QoderMigrationLedger>,
    },
    Trae {
        file_key: String,
        stamp: FileSyncStamp,
        path: PathBuf,
    },
    CommandCode {
        file_key: String,
        stamp: FileSyncStamp,
        path: PathBuf,
    },
}

struct ParsedFileBatch {
    file_key: String,
    provider: &'static str,
    stamp: FileSyncStamp,
    events: Vec<ParsedRequestEvent>,
    commit_stamp: bool,
}

fn prepare_sync_batches(
    existing: &HashMap<String, FileSyncStamp>,
    roots: &ScanRoots,
    scan_horizon_days: i64,
) -> (i64, Vec<String>, Vec<ParsedFileBatch>) {
    let today = Local::now().date_naive();
    let cutoff_date = today - ChronoDuration::days(RETENTION_DAYS);
    let cutoff_ms = Local
        .from_local_datetime(&cutoff_date.and_hms_opt(0, 0, 0).unwrap())
        .earliest()
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0);
    let effective_horizon = scan_horizon_days.clamp(2, RETENTION_DAYS);
    let collect_lookback_days = if effective_horizon >= RETENTION_DAYS {
        RETENTION_DAYS + 2
    } else {
        effective_horizon + 1
    };
    let cutoff_sys = SystemTime::now()
        .checked_sub(Duration::from_secs((collect_lookback_days * 86_400) as u64))
        .unwrap_or(UNIX_EPOCH);
    let collect_cutoff_secs = cutoff_sys
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let scan_now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let mut seen_file_keys: HashSet<String> = HashSet::new();
    let mut jobs: Vec<ParseJob> = Vec::new();

    // 1. Antigravity + Gemini CLI
    if let Some(ref home) = roots.home_dir {
        let agy_ver = expected_parser_version(PROVIDER_ANTIGRAVITY);
        for cand in token_usage::collect_antigravity_candidates(home, cutoff_sys) {
            let primary = if cand.db_path.is_file() {
                &cand.db_path
            } else if cand.transcript_full.is_file() {
                &cand.transcript_full
            } else {
                &cand.transcript_compact
            };
            let aux = if cand.wal_path.is_file() {
                Some(cand.wal_path.as_path())
            } else {
                None
            };
            let file_key = format!("agy:{}", cand.key);
            if let Some(stamp) = build_stamp(primary, aux, agy_ver, scan_now_secs) {
                seen_file_keys.insert(file_key.clone());
                if !stamp_unchanged(existing.get(&file_key), &stamp) {
                    jobs.push(ParseJob::Antigravity {
                        file_key,
                        stamp,
                        cand,
                    });
                }
            }
        }
        for path in token_usage::collect_gemini_candidates(home, cutoff_sys) {
            let file_key = format!("gemini:{}", path.to_string_lossy());
            if let Some(stamp) = build_stamp(&path, None, agy_ver, scan_now_secs) {
                seen_file_keys.insert(file_key.clone());
                if !stamp_unchanged(existing.get(&file_key), &stamp) {
                    jobs.push(ParseJob::Gemini {
                        file_key,
                        stamp,
                        path,
                    });
                }
            }
        }
    }

    // 2. Codex
    if let Some(ref codex_dir) = roots.codex_dir {
        let ver = expected_parser_version(PROVIDER_CODEX);
        for path in codex_quota::collect_codex_rollout_candidates(codex_dir, cutoff_mtime_from(cutoff_sys)) {
            let file_key = format!("codex:{}", path.to_string_lossy());
            if let Some(stamp) = build_stamp(&path, None, ver, scan_now_secs) {
                seen_file_keys.insert(file_key.clone());
                if !stamp_unchanged(existing.get(&file_key), &stamp) {
                    jobs.push(ParseJob::Codex {
                        file_key,
                        stamp,
                        path,
                    });
                }
            }
        }
    }

    // 3. Claude Code (official + domestic/custom models + nested subagents/workflows)
    if let Some(ref claude_dir) = roots.claude_projects_dir {
        let ver = expected_parser_version(PROVIDER_CLAUDE);
        for path in claude_quota::collect_claude_jsonl_candidates(claude_dir, cutoff_sys) {
            let file_key = format!("claude:{}", path.to_string_lossy());
            if let Some(stamp) = build_stamp(&path, None, ver, scan_now_secs) {
                seen_file_keys.insert(file_key.clone());
                if !stamp_unchanged(existing.get(&file_key), &stamp) {
                    jobs.push(ParseJob::Claude {
                        file_key,
                        stamp,
                        path,
                    });
                }
            }
        }
    }

    // 4. Grok
    if !roots.grok_roots.is_empty() {
        let ver = expected_parser_version(PROVIDER_GROK);
        for cand in grok_quota::collect_grok_session_candidates(&roots.grok_roots, cutoff_sys) {
            let file_key = format!("grok:{}", cand.updates_path.to_string_lossy());
            let aux = cand.summary_path.is_file().then_some(cand.summary_path.as_path());
            if let Some(stamp) = build_stamp(&cand.updates_path, aux, ver, scan_now_secs) {
                seen_file_keys.insert(file_key.clone());
                if !stamp_unchanged(existing.get(&file_key), &stamp) {
                    jobs.push(ParseJob::Grok {
                        file_key,
                        stamp,
                        cand,
                    });
                }
            }
        }
    }

    // 5. Kimi Code
    if let Some(ref kimi_dir) = roots.kimi_sessions_dir {
        let ver = expected_parser_version(PROVIDER_KIMI);
        for cand in kimi_quota::collect_kimi_wire_candidates(kimi_dir, cutoff_sys) {
            let file_key = format!("kimi:{}", cand.wire_path.to_string_lossy());
            if let Some(stamp) = build_stamp(&cand.wire_path, None, ver, scan_now_secs) {
                seen_file_keys.insert(file_key.clone());
                if !stamp_unchanged(existing.get(&file_key), &stamp) {
                    jobs.push(ParseJob::Kimi {
                        file_key,
                        stamp,
                        wire_path: cand.wire_path,
                    });
                }
            }
        }
    }

    // 6. MiniMax (both v2 runtime-state.sqlite and legacy sqlite.db)
    if let Some(ref mm_paths) = roots.minimax_dbs {
        let ver = expected_parser_version(PROVIDER_MINIMAX);
        let mm_targets = [
            (
                "v2",
                &mm_paths.v2_db,
                &mm_paths.v2_wal,
                "local_runtime_token_usage",
            ),
            ("legacy", &mm_paths.legacy_db, &mm_paths.legacy_wal, "token_usage"),
        ];
        for (tag, db_path, wal_path, table_name) in mm_targets {
            if db_path.is_file() {
                let file_key = format!("minimax:{tag}:{}", db_path.to_string_lossy());
                let aux = wal_path.is_file().then_some(wal_path.as_path());
                if let Some(stamp) = build_stamp(db_path, aux, ver, scan_now_secs) {
                    seen_file_keys.insert(file_key.clone());
                    if !stamp_unchanged(existing.get(&file_key), &stamp) {
                        jobs.push(ParseJob::Minimax {
                            file_key,
                            stamp,
                            db_path: db_path.clone(),
                            wal_path: wal_path.clone(),
                            table_name,
                        });
                    }
                }
            }
        }
    }

    // 7. CodeBuddy
    if !roots.codebuddy_projects_dirs.is_empty() {
        let ver = expected_parser_version(PROVIDER_CODEBUDDY);
        for path in
            codebuddy_quota::collect_codebuddy_jsonl_candidates(&roots.codebuddy_projects_dirs, cutoff_sys)
        {
            let file_key = format!("codebuddy:{}", path.to_string_lossy());
            if let Some(stamp) = build_stamp(&path, None, ver, scan_now_secs) {
                seen_file_keys.insert(file_key.clone());
                if !stamp_unchanged(existing.get(&file_key), &stamp) {
                    jobs.push(ParseJob::Codebuddy {
                        file_key,
                        stamp,
                        path,
                    });
                }
            }
        }
    }

    // 8. Qoder & Qoder CN
    if !roots.qoder_projects_dirs.is_empty() {
        let ver = expected_parser_version(PROVIDER_QODER);
        let candidates =
            qoder_quota::collect_qoder_jsonl_candidates(&roots.qoder_projects_dirs, cutoff_sys);
        if !candidates.is_empty() {
            let migration_dbs = roots.effective_qoder_migration_dbs();
            match qoder_quota::QoderMigrationLedger::try_load(&migration_dbs) {
                Ok(loaded_ledger) => {
                    let ledger = Arc::new(loaded_ledger);
                    for path in candidates {
                        let file_key = format!("qoder:{}", path.to_string_lossy());
                        let aux_mig_fp =
                            qoder_migration_entry_fingerprint_i64(ledger.entry_fingerprint(&path));
                        if let Some(stamp) = build_stamp_with_aux_aggregate(
                            &path,
                            0,
                            aux_mig_fp,
                            ver,
                            scan_now_secs,
                        ) {
                            seen_file_keys.insert(file_key.clone());
                            if !stamp_unchanged(existing.get(&file_key), &stamp) {
                                jobs.push(ParseJob::Qoder {
                                    file_key,
                                    stamp,
                                    path,
                                    ledger: Arc::clone(&ledger),
                                });
                            }
                        }
                    }
                }
                Err(_) => {
                    // Transient SQLite lock/busy error on `sessionMigration.sqlite`:
                    // preserve existing Qoder rows (prevent stale pruning) and skip re-parsing
                    // until the ledger is readable again.
                    for key in existing.keys() {
                        if key.starts_with("qoder:") {
                            seen_file_keys.insert(key.clone());
                        }
                    }
                }
            }
        }
    }

    // 9. TRAE CLI (codex-rs rollout format)
    if !roots.trae_dirs.is_empty() {
        let ver = expected_parser_version(PROVIDER_TRAE);
        for path in trae_quota::collect_trae_rollout_candidates(&roots.trae_dirs, cutoff_sys) {
            let file_key = format!("trae:{}", path.to_string_lossy());
            if let Some(stamp) = build_stamp(&path, None, ver, scan_now_secs) {
                seen_file_keys.insert(file_key.clone());
                if !stamp_unchanged(existing.get(&file_key), &stamp) {
                    jobs.push(ParseJob::Trae {
                        file_key,
                        stamp,
                        path,
                    });
                }
            }
        }
    }

    // 10. Command Code
    let mut commandcode_candidates: Vec<(String, FileSyncStamp, PathBuf, bool)> = Vec::new();
    let mut any_existing_commandcode_modified = false;
    if !roots.commandcode_projects_dirs.is_empty() {
        let ver = expected_parser_version(PROVIDER_COMMANDCODE);
        for path in commandcode_quota::collect_commandcode_jsonl_candidates(
            &roots.commandcode_projects_dirs,
            cutoff_sys,
        ) {
            let file_key = format!("commandcode:{}", path.to_string_lossy());
            if let Some(stamp) = build_stamp(&path, None, ver, scan_now_secs) {
                seen_file_keys.insert(file_key.clone());
                let prev = existing.get(&file_key);
                let dirty = !stamp_unchanged(prev, &stamp);
                if dirty && prev.is_some() {
                    any_existing_commandcode_modified = true;
                }
                commandcode_candidates.push((file_key, stamp, path, dirty));
            }
        }
    }

    // When running a short-horizon scan (< RETENTION_DAYS), only prune missing files whose last
    // observed mtime fell inside the collector window so older 3..35d indexed files stay intact.
    let stale_file_keys: Vec<String> = existing
        .iter()
        .filter(|(k, stamp)| {
            if seen_file_keys.contains(*k) {
                return false;
            }
            if effective_horizon >= RETENTION_DAYS {
                true
            } else {
                stamp.mtime_secs.max(stamp.aux_mtime_secs) >= collect_cutoff_secs.saturating_add(60)
            }
        })
        .map(|(k, _)| k.clone())
        .collect();

    // Command Code `/fork` copies share `(id, timestamp)` across sibling session files. If an
    // existing Command Code session was modified (e.g. `/rewind`) or deleted, rescan sibling
    // sessions in the same transaction so surviving forked turns are never orphaned when the
    // original owner's `file_key` rows are cleared.
    let any_commandcode_deleted = stale_file_keys
        .iter()
        .any(|k| k.starts_with("commandcode:"));
    let rescan_all_commandcode = any_existing_commandcode_modified || any_commandcode_deleted;
    for (file_key, stamp, path, dirty) in commandcode_candidates {
        if dirty || rescan_all_commandcode {
            jobs.push(ParseJob::CommandCode {
                file_key,
                stamp,
                path,
            });
        }
    }

    if jobs.is_empty() && stale_file_keys.is_empty() {
        return (cutoff_ms, stale_file_keys, Vec::new());
    }

    let worker_count = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, MAX_SCAN_WORKERS)
        .min(jobs.len().max(1));

    let batches: Vec<ParsedFileBatch> = if jobs.is_empty() {
        Vec::new()
    } else if worker_count <= 1 || jobs.len() < 4 {
        jobs.into_iter()
            .map(|job| run_parse_job(job, cutoff_ms))
            .collect()
    } else {
        let queue = Arc::new(Mutex::new(VecDeque::from(jobs)));
        let results = Arc::new(Mutex::new(Vec::new()));
        thread::scope(|scope| {
            for _ in 0..worker_count {
                let q = Arc::clone(&queue);
                let out = Arc::clone(&results);
                scope.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let next = {
                            let mut guard = q.lock().unwrap_or_else(|e| e.into_inner());
                            guard.pop_front()
                        };
                        let Some(job) = next else {
                            break;
                        };
                        local.push(run_parse_job(job, cutoff_ms));
                    }
                    out.lock().unwrap_or_else(|e| e.into_inner()).extend(local);
                });
            }
        });
        Arc::try_unwrap(results)
            .map(|m| m.into_inner().unwrap_or_default())
            .unwrap_or_default()
    };

    (cutoff_ms, stale_file_keys, batches)
}

fn commit_sync_batches(
    conn: &mut Connection,
    cutoff_ms: i64,
    stale_file_keys: &[String],
    batches: Vec<ParsedFileBatch>,
    synced_horizon_days: i64,
) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|e| format!("Failed starting request metrics transaction: {e}"))?;
    {
        let mut delete_events_for_file = tx
            .prepare_cached("DELETE FROM request_events WHERE file_key = ?1")
            .map_err(|e| format!("Failed preparing delete_events_for_file: {e}"))?;
        let mut delete_stamp_for_file = tx
            .prepare_cached("DELETE FROM file_sync_state WHERE file_key = ?1")
            .map_err(|e| format!("Failed preparing delete_stamp_for_file: {e}"))?;

        for stale_key in stale_file_keys {
            delete_events_for_file
                .execute([stale_key])
                .map_err(|e| format!("Failed pruning stale events: {e}"))?;
            delete_stamp_for_file
                .execute([stale_key])
                .map_err(|e| format!("Failed pruning stale file stamp: {e}"))?;
        }

        // Token-winning predicate: only update ts_ms, tokens, timing, and file_key together as an
        // atomic winning record so a partial fork snapshot can never splice its shorter latency
        // onto a complete reply's larger output token count.
        let mut upsert_event = tx
            .prepare_cached(
                "INSERT INTO request_events (
                     request_id, provider, source, model, ts_ms,
                     input_tokens, cached_input_tokens, output_tokens, reasoning_tokens, total_tokens,
                     latency_ms, ttft_ms, decode_ms, timing_precision, model_calls, file_key
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)
                 ON CONFLICT(request_id) DO UPDATE SET
                     model = CASE
                         WHEN (
                             (excluded.output_tokens + excluded.reasoning_tokens) > (request_events.output_tokens + request_events.reasoning_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens > request_events.total_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens = request_events.total_tokens AND (
                                 (excluded.timing_precision = 'exact' AND request_events.timing_precision != 'exact')
                                 OR (excluded.timing_precision = 'estimated' AND request_events.timing_precision = 'none')
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.latency_ms IS NOT NULL AND request_events.latency_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.ttft_ms IS NOT NULL AND request_events.ttft_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.file_key = request_events.file_key)
                             ))
                         ) AND excluded.model != 'unknown' AND excluded.model != 'Unknown'
                         THEN excluded.model ELSE request_events.model END,
                     ts_ms = CASE
                         WHEN (
                             (excluded.output_tokens + excluded.reasoning_tokens) > (request_events.output_tokens + request_events.reasoning_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens > request_events.total_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens = request_events.total_tokens AND (
                                 (excluded.timing_precision = 'exact' AND request_events.timing_precision != 'exact')
                                 OR (excluded.timing_precision = 'estimated' AND request_events.timing_precision = 'none')
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.latency_ms IS NOT NULL AND request_events.latency_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.ttft_ms IS NOT NULL AND request_events.ttft_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.file_key = request_events.file_key)
                             ))
                         )
                         THEN excluded.ts_ms ELSE request_events.ts_ms END,
                     input_tokens = CASE
                         WHEN (
                             (excluded.output_tokens + excluded.reasoning_tokens) > (request_events.output_tokens + request_events.reasoning_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens > request_events.total_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens = request_events.total_tokens AND (
                                 (excluded.timing_precision = 'exact' AND request_events.timing_precision != 'exact')
                                 OR (excluded.timing_precision = 'estimated' AND request_events.timing_precision = 'none')
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.latency_ms IS NOT NULL AND request_events.latency_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.ttft_ms IS NOT NULL AND request_events.ttft_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.file_key = request_events.file_key)
                             ))
                         )
                         THEN excluded.input_tokens ELSE request_events.input_tokens END,
                     cached_input_tokens = CASE
                         WHEN (
                             (excluded.output_tokens + excluded.reasoning_tokens) > (request_events.output_tokens + request_events.reasoning_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens > request_events.total_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens = request_events.total_tokens AND (
                                 (excluded.timing_precision = 'exact' AND request_events.timing_precision != 'exact')
                                 OR (excluded.timing_precision = 'estimated' AND request_events.timing_precision = 'none')
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.latency_ms IS NOT NULL AND request_events.latency_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.ttft_ms IS NOT NULL AND request_events.ttft_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.file_key = request_events.file_key)
                             ))
                         )
                         THEN excluded.cached_input_tokens ELSE request_events.cached_input_tokens END,
                     output_tokens = CASE
                         WHEN (
                             (excluded.output_tokens + excluded.reasoning_tokens) > (request_events.output_tokens + request_events.reasoning_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens > request_events.total_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens = request_events.total_tokens AND (
                                 (excluded.timing_precision = 'exact' AND request_events.timing_precision != 'exact')
                                 OR (excluded.timing_precision = 'estimated' AND request_events.timing_precision = 'none')
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.latency_ms IS NOT NULL AND request_events.latency_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.ttft_ms IS NOT NULL AND request_events.ttft_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.file_key = request_events.file_key)
                             ))
                         )
                         THEN excluded.output_tokens ELSE request_events.output_tokens END,
                     reasoning_tokens = CASE
                         WHEN (
                             (excluded.output_tokens + excluded.reasoning_tokens) > (request_events.output_tokens + request_events.reasoning_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens > request_events.total_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens = request_events.total_tokens AND (
                                 (excluded.timing_precision = 'exact' AND request_events.timing_precision != 'exact')
                                 OR (excluded.timing_precision = 'estimated' AND request_events.timing_precision = 'none')
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.latency_ms IS NOT NULL AND request_events.latency_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.ttft_ms IS NOT NULL AND request_events.ttft_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.file_key = request_events.file_key)
                             ))
                         )
                         THEN excluded.reasoning_tokens ELSE request_events.reasoning_tokens END,
                     total_tokens = CASE
                         WHEN (
                             (excluded.output_tokens + excluded.reasoning_tokens) > (request_events.output_tokens + request_events.reasoning_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens > request_events.total_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens = request_events.total_tokens AND (
                                 (excluded.timing_precision = 'exact' AND request_events.timing_precision != 'exact')
                                 OR (excluded.timing_precision = 'estimated' AND request_events.timing_precision = 'none')
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.latency_ms IS NOT NULL AND request_events.latency_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.ttft_ms IS NOT NULL AND request_events.ttft_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.file_key = request_events.file_key)
                             ))
                         )
                         THEN excluded.total_tokens ELSE request_events.total_tokens END,
                     latency_ms = CASE
                         WHEN (
                             (excluded.output_tokens + excluded.reasoning_tokens) > (request_events.output_tokens + request_events.reasoning_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens > request_events.total_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens = request_events.total_tokens AND (
                                 (excluded.timing_precision = 'exact' AND request_events.timing_precision != 'exact')
                                 OR (excluded.timing_precision = 'estimated' AND request_events.timing_precision = 'none')
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.latency_ms IS NOT NULL AND request_events.latency_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.ttft_ms IS NOT NULL AND request_events.ttft_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.file_key = request_events.file_key)
                             ))
                         )
                         THEN excluded.latency_ms ELSE request_events.latency_ms END,
                     ttft_ms = CASE
                         WHEN (
                             (excluded.output_tokens + excluded.reasoning_tokens) > (request_events.output_tokens + request_events.reasoning_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens > request_events.total_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens = request_events.total_tokens AND (
                                 (excluded.timing_precision = 'exact' AND request_events.timing_precision != 'exact')
                                 OR (excluded.timing_precision = 'estimated' AND request_events.timing_precision = 'none')
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.latency_ms IS NOT NULL AND request_events.latency_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.ttft_ms IS NOT NULL AND request_events.ttft_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.file_key = request_events.file_key)
                             ))
                         )
                         THEN excluded.ttft_ms ELSE request_events.ttft_ms END,
                     decode_ms = CASE
                         WHEN (
                             (excluded.output_tokens + excluded.reasoning_tokens) > (request_events.output_tokens + request_events.reasoning_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens > request_events.total_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens = request_events.total_tokens AND (
                                 (excluded.timing_precision = 'exact' AND request_events.timing_precision != 'exact')
                                 OR (excluded.timing_precision = 'estimated' AND request_events.timing_precision = 'none')
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.latency_ms IS NOT NULL AND request_events.latency_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.ttft_ms IS NOT NULL AND request_events.ttft_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.file_key = request_events.file_key)
                             ))
                         )
                         THEN excluded.decode_ms ELSE request_events.decode_ms END,
                     timing_precision = CASE
                         WHEN (
                             (excluded.output_tokens + excluded.reasoning_tokens) > (request_events.output_tokens + request_events.reasoning_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens > request_events.total_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens = request_events.total_tokens AND (
                                 (excluded.timing_precision = 'exact' AND request_events.timing_precision != 'exact')
                                 OR (excluded.timing_precision = 'estimated' AND request_events.timing_precision = 'none')
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.latency_ms IS NOT NULL AND request_events.latency_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.ttft_ms IS NOT NULL AND request_events.ttft_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.file_key = request_events.file_key)
                             ))
                         )
                         THEN excluded.timing_precision ELSE request_events.timing_precision END,
                     model_calls = CASE
                         WHEN (
                             (excluded.output_tokens + excluded.reasoning_tokens) > (request_events.output_tokens + request_events.reasoning_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens > request_events.total_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens = request_events.total_tokens AND (
                                 (excluded.timing_precision = 'exact' AND request_events.timing_precision != 'exact')
                                 OR (excluded.timing_precision = 'estimated' AND request_events.timing_precision = 'none')
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.latency_ms IS NOT NULL AND request_events.latency_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.ttft_ms IS NOT NULL AND request_events.ttft_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.file_key = request_events.file_key)
                             ))
                         )
                         THEN excluded.model_calls ELSE request_events.model_calls END,
                     file_key = CASE
                         WHEN (
                             (excluded.output_tokens + excluded.reasoning_tokens) > (request_events.output_tokens + request_events.reasoning_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens > request_events.total_tokens)
                             OR ((excluded.output_tokens + excluded.reasoning_tokens) = (request_events.output_tokens + request_events.reasoning_tokens) AND excluded.total_tokens = request_events.total_tokens AND (
                                 (excluded.timing_precision = 'exact' AND request_events.timing_precision != 'exact')
                                 OR (excluded.timing_precision = 'estimated' AND request_events.timing_precision = 'none')
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.latency_ms IS NOT NULL AND request_events.latency_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.ttft_ms IS NOT NULL AND request_events.ttft_ms IS NULL)
                                 OR (excluded.timing_precision = request_events.timing_precision AND excluded.file_key = request_events.file_key)
                             ))
                         )
                         THEN excluded.file_key ELSE request_events.file_key END",
            )
            .map_err(|e| format!("Failed preparing upsert_event: {e}"))?;

        let mut upsert_stamp = tx
            .prepare_cached(
                "INSERT INTO file_sync_state (
                     file_key, provider, parser_version, mtime_secs, mtime_nanos, byte_len,
                     aux_mtime_secs, aux_byte_len, hot_on_last_scan
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
                 ON CONFLICT(file_key) DO UPDATE SET
                     provider = excluded.provider,
                     parser_version = excluded.parser_version,
                     mtime_secs = excluded.mtime_secs,
                     mtime_nanos = excluded.mtime_nanos,
                     byte_len = excluded.byte_len,
                     aux_mtime_secs = excluded.aux_mtime_secs,
                     aux_byte_len = excluded.aux_byte_len,
                     hot_on_last_scan = excluded.hot_on_last_scan",
            )
            .map_err(|e| format!("Failed preparing upsert_stamp: {e}"))?;

        // Pass 1: clear old rows for every rescanned file BEFORE upserting any new rows so a
        // later batch's delete cannot erase a shared request_id re-emitted by an earlier batch
        // (e.g. Command Code `/fork` + `/rewind` or Claude/Grok forked sessions).
        for batch in &batches {
            if batch.commit_stamp {
                delete_events_for_file
                    .execute([&batch.file_key])
                    .map_err(|e| format!("Failed clearing rescanned file events: {e}"))?;
            }
        }

        // Pass 2: upsert freshly parsed events and commit sync stamps atomically.
        for batch in batches {
            for ev in batch.events {
                if ev.ts_ms < cutoff_ms {
                    continue;
                }
                let normalized_model = token_usage::pretty_model_name(&ev.model);
                upsert_event
                    .execute(params![
                        ev.request_id,
                        ev.provider,
                        ev.source,
                        normalized_model,
                        ev.ts_ms,
                        ev.input_tokens as i64,
                        ev.cached_input_tokens as i64,
                        ev.output_tokens as i64,
                        ev.reasoning_tokens as i64,
                        ev.total_tokens as i64,
                        ev.latency_ms,
                        ev.ttft_ms,
                        ev.decode_ms,
                        ev.timing_precision,
                        ev.model_calls as i64,
                        batch.file_key,
                    ])
                    .map_err(|e| format!("Failed upserting request event: {e}"))?;
            }
            if batch.commit_stamp {
                upsert_stamp
                    .execute(params![
                        batch.file_key,
                        batch.provider,
                        batch.stamp.parser_version,
                        batch.stamp.mtime_secs,
                        batch.stamp.mtime_nanos,
                        batch.stamp.byte_len,
                        batch.stamp.aux_mtime_secs,
                        batch.stamp.aux_byte_len,
                        i64::from(batch.stamp.hot_on_last_scan),
                    ])
                    .map_err(|e| format!("Failed upserting file sync stamp: {e}"))?;
            }
        }
    }

    // Prune events older than RETENTION_DAYS so SQLite stays compact and fast, and persist
    // the achieved scan horizon so subsequent restarts know which ranges are ready for SWR.
    let _ = tx.execute("DELETE FROM request_events WHERE ts_ms < ?1", [cutoff_ms]);
    let _ = tx.execute(
        "INSERT INTO metrics_meta (key, value) VALUES ('synced_horizon_days', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [synced_horizon_days.to_string()],
    );
    tx.commit()
        .map_err(|e| format!("Failed committing request metrics transaction: {e}"))?;
    Ok(())
}

fn cutoff_mtime_from(sys: SystemTime) -> SystemTime {
    sys
}

fn run_parse_job(job: ParseJob, cutoff_ms: i64) -> ParsedFileBatch {
    match job {
        ParseJob::Antigravity {
            file_key,
            stamp,
            cand,
        } => {
            let (events, ok) = parse_antigravity_requests(&cand, cutoff_ms);
            ParsedFileBatch {
                file_key,
                provider: PROVIDER_ANTIGRAVITY,
                stamp,
                events,
                commit_stamp: ok,
            }
        }
        ParseJob::Gemini {
            file_key,
            stamp,
            path,
        } => {
            let events = parse_gemini_requests(&path, cutoff_ms);
            ParsedFileBatch {
                file_key,
                provider: PROVIDER_ANTIGRAVITY,
                stamp,
                events,
                commit_stamp: true,
            }
        }
        ParseJob::Codex {
            file_key,
            stamp,
            path,
        } => {
            let events = parse_codex_requests(&path, cutoff_ms);
            ParsedFileBatch {
                file_key,
                provider: PROVIDER_CODEX,
                stamp,
                events,
                commit_stamp: true,
            }
        }
        ParseJob::Claude {
            file_key,
            stamp,
            path,
        } => {
            let events = parse_claude_requests(&path, cutoff_ms);
            ParsedFileBatch {
                file_key,
                provider: PROVIDER_CLAUDE,
                stamp,
                events,
                commit_stamp: true,
            }
        }
        ParseJob::Grok {
            file_key,
            stamp,
            cand,
        } => {
            let events = parse_grok_requests(&cand, cutoff_ms);
            ParsedFileBatch {
                file_key,
                provider: PROVIDER_GROK,
                stamp,
                events,
                commit_stamp: true,
            }
        }
        ParseJob::Kimi {
            file_key,
            stamp,
            wire_path,
        } => {
            let events = parse_kimi_requests(&wire_path, cutoff_ms);
            ParsedFileBatch {
                file_key,
                provider: PROVIDER_KIMI,
                stamp,
                events,
                commit_stamp: true,
            }
        }
        ParseJob::Minimax {
            file_key,
            stamp,
            db_path,
            wal_path,
            table_name,
        } => {
            let (events, ok) = parse_minimax_db_requests(&db_path, &wal_path, table_name, cutoff_ms);
            ParsedFileBatch {
                file_key,
                provider: PROVIDER_MINIMAX,
                stamp,
                events,
                commit_stamp: ok,
            }
        }
        ParseJob::Codebuddy {
            file_key,
            stamp,
            path,
        } => {
            let events = parse_codebuddy_requests(&path, cutoff_ms);
            ParsedFileBatch {
                file_key,
                provider: PROVIDER_CODEBUDDY,
                stamp,
                events,
                commit_stamp: true,
            }
        }
        ParseJob::Qoder {
            file_key,
            stamp,
            path,
            ledger,
        } => {
            let events = parse_qoder_requests(&path, cutoff_ms, &ledger);
            ParsedFileBatch {
                file_key,
                provider: PROVIDER_QODER,
                stamp,
                events,
                commit_stamp: true,
            }
        }
        ParseJob::Trae {
            file_key,
            stamp,
            path,
        } => {
            let events = parse_trae_requests(&path, cutoff_ms);
            ParsedFileBatch {
                file_key,
                provider: PROVIDER_TRAE,
                stamp,
                events,
                commit_stamp: true,
            }
        }
        ParseJob::CommandCode {
            file_key,
            stamp,
            path,
        } => {
            let events = parse_commandcode_requests(&path, cutoff_ms);
            ParsedFileBatch {
                file_key,
                provider: PROVIDER_COMMANDCODE,
                stamp,
                events,
                commit_stamp: true,
            }
        }
    }
}

// ============================================================================
// Shared Timing & Parsing Helpers
// ============================================================================

fn parse_rfc3339_ms(ts: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn sane_tok(v: Option<u64>) -> u64 {
    v.filter(|&x| x <= MAX_SANITY_TOKENS).unwrap_or(0)
}

fn clamp_latency(start_ms: i64, end_ms: i64, max_ms: i64) -> Option<i64> {
    let diff = end_ms.checked_sub(start_ms)?;
    (MIN_PLAUSIBLE_LATENCY_MS..=max_ms)
        .contains(&diff)
        .then_some(diff)
}

fn clamp_ttft(start_ms: i64, first_out_ms: i64, latency_ms: i64) -> Option<i64> {
    let ttft = first_out_ms.checked_sub(start_ms)?;
    (ttft > 0 && ttft <= latency_ms).then_some(ttft)
}

fn clamp_duration_f64(val: &Value) -> Option<i64> {
    let ms = val.as_f64()?;
    (ms.is_finite() && (0.0..=MAX_PLAUSIBLE_LATENCY_MS as f64).contains(&ms))
        .then_some(ms.round() as i64)
}

fn read_capped_line<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>) -> Option<bool> {
    buf.clear();
    let n = reader
        .take((MAX_JSONL_LINE_BYTES + 1) as u64)
        .read_until(b'\n', buf)
        .ok()?;
    if n == 0 {
        return None;
    }
    if buf.len() > MAX_JSONL_LINE_BYTES {
        while !buf.ends_with(b"\n") {
            buf.clear();
            match reader.take(64 * 1024).read_until(b'\n', buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        return Some(false);
    }
    Some(true)
}

fn stable_hash_hex(input: &str) -> String {
    // Compact deterministic 64-bit FNV-1a hex suffix for fallback IDs without extra crates.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in input.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

// ============================================================================
// 1. Antigravity (`conversations/*.db` native exact protobuf f11 & f12)
// ============================================================================

enum ProtoVal<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

fn decode_varint(buf: &[u8], mut offset: usize) -> Option<(u64, usize)> {
    let mut res: u64 = 0;
    for count in 0..10 {
        let b = *buf.get(offset)?;
        offset += 1;
        if count == 9 && b > 1 {
            return None;
        }
        res |= u64::from(b & 0x7f) << (count * 7);
        if (b & 0x80) == 0 {
            return Some((res, offset));
        }
    }
    None
}

fn parse_proto_fields(buf: &[u8]) -> Option<Vec<(u64, ProtoVal<'_>)>> {
    let mut fields = Vec::new();
    let mut offset = 0;
    while offset < buf.len() {
        let (tag, next) = decode_varint(buf, offset)?;
        offset = next;
        let field_num = tag >> 3;
        let wire_type = tag & 7;
        if field_num == 0 {
            return None;
        }
        match wire_type {
            0 => {
                let (val, v_next) = decode_varint(buf, offset)?;
                offset = v_next;
                fields.push((field_num, ProtoVal::Varint(val)));
            }
            2 => {
                let (len, l_next) = decode_varint(buf, offset)?;
                offset = l_next;
                let len = usize::try_from(len).ok()?;
                if len > buf.len().saturating_sub(offset) {
                    return None;
                }
                fields.push((field_num, ProtoVal::Bytes(&buf[offset..offset + len])));
                offset += len;
            }
            1 => {
                if buf.len().saturating_sub(offset) < 8 {
                    return None;
                }
                offset += 8;
            }
            5 => {
                if buf.len().saturating_sub(offset) < 4 {
                    return None;
                }
                offset += 4;
            }
            _ => return None,
        }
    }
    Some(fields)
}

fn find_bytes<'a>(fields: &'a [(u64, ProtoVal<'a>)], num: u64) -> Option<&'a [u8]> {
    fields.iter().find_map(|(n, v)| match v {
        ProtoVal::Bytes(b) if *n == num => Some(*b),
        _ => None,
    })
}

fn find_varint(fields: &[(u64, ProtoVal<'_>)], num: u64) -> Option<u64> {
    fields.iter().find_map(|(n, v)| match v {
        ProtoVal::Varint(x) if *n == num => Some(*x),
        _ => None,
    })
}

fn parse_proto_duration_ms(bytes: &[u8]) -> Option<i64> {
    let fields = parse_proto_fields(bytes)?;
    let secs = find_varint(&fields, 1).unwrap_or(0) as i64;
    let nanos = find_varint(&fields, 2).unwrap_or(0) as i64;
    if secs < 0 || nanos < 0 || nanos >= 1_000_000_000 {
        return None;
    }
    let ms = secs.checked_mul(1000)?.checked_add(nanos / 1_000_000)?;
    (ms <= MAX_PLAUSIBLE_LATENCY_MS).then_some(ms)
}

fn parse_proto_timestamp_ms(bytes: &[u8]) -> Option<i64> {
    let fields = parse_proto_fields(bytes)?;
    let secs = find_varint(&fields, 1)? as i64;
    if secs <= 0 {
        return None;
    }
    let nanos = find_varint(&fields, 2).unwrap_or(0).min(999_999_999) as i64;
    secs.checked_mul(1000)?.checked_add(nanos / 1_000_000)
}

fn resolve_antigravity_model(inner: &[(u64, ProtoVal<'_>)]) -> Option<String> {
    let base = find_bytes(inner, 19)
        .map(|b| String::from_utf8_lossy(b).trim().to_string())
        .filter(|s| !s.is_empty());
    let tiered = find_bytes(inner, 21)
        .map(|b| String::from_utf8_lossy(b).trim().to_string())
        .filter(|s| !s.is_empty());

    let orchestrator_model = match base.as_deref() {
        Some("gemini-pro-orchestrator") => Some("gemini-4-carbon"),
        Some("gemini-pro-orchestrator-argon" | "gemini-pro-orchestrator-g1-pro") => {
            Some("gemini-4-argon")
        }
        Some("gemini-pro-orchestrator-neon") => Some("gemini-4-neon"),
        Some("gemini-flash-worker-agy") => Some("gemini-4-hydrogen"),
        _ => None,
    };

    let filtered_tiered = tiered.filter(|m| {
        let lower = m.to_ascii_lowercase();
        !(orchestrator_model.is_some()
            && (lower.contains("orchestrator")
                || matches!(lower.as_str(), "gemini-flash" | "gemini-flash-worker-agy")))
    });

    [
        filtered_tiered,
        orchestrator_model.map(str::to_string),
        base,
    ]
    .into_iter()
    .flatten()
    .find(|m| !m.is_empty() && !m.eq_ignore_ascii_case("unknown"))
    .map(|m| token_usage::pretty_model_name(&m))
}

#[derive(Debug, Default)]
struct AgyGenRecord {
    model: Option<String>,
    ttft_ms: Option<i64>,
    decode_ms: Option<i64>,
    latency_ms: Option<i64>,
}

#[derive(Debug, Default, Clone, Copy)]
struct AgyStepPayloadFlags {
    has_text: bool,
    has_thinking_summary: bool,
    has_tool_call: bool,
}

fn skip_proto_value(buf: &[u8], offset: usize, wire_type: u64) -> Option<usize> {
    match wire_type {
        0 => decode_varint(buf, offset).map(|(_, next)| next),
        1 => (buf.len().saturating_sub(offset) >= 8).then_some(offset + 8),
        2 => {
            let (len, l_next) = decode_varint(buf, offset)?;
            let len = usize::try_from(len).ok()?;
            (len <= buf.len().saturating_sub(l_next)).then_some(l_next + len)
        }
        5 => (buf.len().saturating_sub(offset) >= 4).then_some(offset + 4),
        _ => None,
    }
}

/// Zero-allocation scan of `steps.step_payload` field 20 (planner response) to detect
/// whether the step emitted prose text (`f20.1`), a thinking summary (`f20.3`), or tool calls (`f20.7`).
fn inspect_antigravity_step_payload(blob: &[u8]) -> AgyStepPayloadFlags {
    let mut flags = AgyStepPayloadFlags::default();
    let mut offset = 0;
    while offset < blob.len() {
        let Some((tag, next)) = decode_varint(blob, offset) else {
            break;
        };
        let field_num = tag >> 3;
        let wire_type = tag & 7;
        if field_num == 0 {
            break;
        }
        if field_num == 20 && wire_type == 2 {
            let Some((len, l_next)) = decode_varint(blob, next) else {
                break;
            };
            let Ok(len) = usize::try_from(len) else {
                break;
            };
            if len > blob.len().saturating_sub(l_next) {
                break;
            }
            let inner = &blob[l_next..l_next + len];
            let mut ioff = 0;
            while ioff < inner.len() {
                let Some((itag, inext)) = decode_varint(inner, ioff) else {
                    break;
                };
                let ifield = itag >> 3;
                let iwire = itag & 7;
                if ifield == 0 {
                    break;
                }
                if iwire == 2 {
                    let Some((ilen, ilnext)) = decode_varint(inner, inext) else {
                        break;
                    };
                    let Ok(ilen) = usize::try_from(ilen) else {
                        break;
                    };
                    if ilen > inner.len().saturating_sub(ilnext) {
                        break;
                    }
                    let slice = &inner[ilnext..ilnext + ilen];
                    match ifield {
                        1 if slice.iter().any(|b| !b.is_ascii_whitespace()) => {
                            flags.has_text = true;
                        }
                        3 if slice.iter().any(|b| !b.is_ascii_whitespace()) => {
                            flags.has_thinking_summary = true;
                        }
                        7 => flags.has_tool_call = true,
                        _ => {}
                    }
                    ioff = ilnext + ilen;
                } else {
                    let Some(after) = skip_proto_value(inner, inext, iwire) else {
                        break;
                    };
                    ioff = after;
                }
            }
            offset = l_next + len;
        } else {
            let Some(after) = skip_proto_value(blob, next, wire_type) else {
                break;
            };
            offset = after;
        }
    }
    flags
}

fn decode_antigravity_gen_record(blob: &[u8]) -> Option<AgyGenRecord> {
    let root = parse_proto_fields(blob)?;
    let f1 = find_bytes(&root, 1)?;
    let inner = parse_proto_fields(f1)?;

    let model = resolve_antigravity_model(&inner);
    let raw_ttft = find_bytes(&inner, 11).and_then(parse_proto_duration_ms);
    let raw_decode = find_bytes(&inner, 12).and_then(parse_proto_duration_ms);
    // Require both f11 (TTFT) and f12 (streaming decode) so we never conflate a single phase
    // with total request latency or mislabel incomplete records as exact.
    // When f12 == 0 (single buffered flush), keep exact total latency_ms while clearing
    // TTFT/decode so speed falls back cleanly to end-to-end throughput.
    let (ttft_ms, decode_ms, latency_ms) = match (raw_ttft, raw_decode) {
        (Some(t), Some(d)) => match t
            .checked_add(d)
            .filter(|&l| (MIN_PLAUSIBLE_LATENCY_MS..=MAX_PLAUSIBLE_LATENCY_MS).contains(&l))
        {
            Some(total) if d > 0 => (Some(t), Some(d), Some(total)),
            Some(total) => (None, None, Some(total)),
            None => (None, None, None),
        },
        _ => (None, None, None),
    };
    if model.is_some() || latency_ms.is_some() {
        Some(AgyGenRecord {
            model,
            ttft_ms,
            decode_ms,
            latency_ms,
        })
    } else {
        None
    }
}

fn encode_sqlite_immutable_uri(abs_path: &Path) -> Option<String> {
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

fn has_active_wal_or_shm(db_path: &Path, wal_path: &Path) -> bool {
    if fs::metadata(wal_path).map(|m| m.len() > 0).unwrap_or(false) {
        return true;
    }
    let mut shm = db_path.as_os_str().to_os_string();
    shm.push("-shm");
    fs::metadata(PathBuf::from(shm)).is_ok()
}

fn open_ro_sqlite_safe(db_path: &Path, wal_path: &Path) -> Option<(Connection, bool)> {
    if !db_path.is_file() {
        return None;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if !has_active_wal_or_shm(db_path, wal_path) {
        if let Some(uri) = encode_sqlite_immutable_uri(db_path) {
            if let Ok(conn) = Connection::open_with_flags(&uri, flags | OpenFlags::SQLITE_OPEN_URI)
            {
                let _ = conn.busy_timeout(Duration::ZERO);
                if conn.prepare("SELECT 1 FROM sqlite_master LIMIT 1").is_ok() {
                    return Some((conn, true));
                }
            }
        }
    }
    let conn = Connection::open_with_flags(db_path, flags).ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(250));
    Some((conn, false))
}

fn parse_antigravity_db_conn(
    conn: &Connection,
    session_uuid: &str,
    cutoff_ms: i64,
) -> Result<Vec<ParsedRequestEvent>, rusqlite::Error> {
    let mut gen_map: HashMap<i64, AgyGenRecord> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT idx, data FROM gen_metadata ORDER BY idx") {
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
        for r in rows {
            let (idx, blob) = r?;
            if let Some(rec) = decode_antigravity_gen_record(&blob) {
                gen_map.insert(idx, rec);
            }
        }
    }

    let has_step_payload = sqlite_table_columns(conn, "steps").contains("step_payload");
    let step_sql = if has_step_payload {
        "SELECT idx, metadata, step_payload FROM steps WHERE step_type=15 AND status=3 ORDER BY idx"
    } else {
        "SELECT idx, metadata, NULL FROM steps WHERE step_type=15 AND status=3 ORDER BY idx"
    };
    let mut stmt = match conn.prepare(step_sql) {
        Ok(s) => s,
        Err(e) => {
            if e.to_string().to_ascii_lowercase().contains("no such table") {
                return Ok(Vec::new());
            }
            return Err(e);
        }
    };
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<Vec<u8>>>(1)?,
            r.get::<_, Option<Vec<u8>>>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for r in rows {
        let (step_idx, blob_opt, payload_opt) = r?;
        let Some(blob) = blob_opt else { continue };
        let Some(meta) = parse_proto_fields(&blob) else {
            continue;
        };
        let Some(usage_bytes) = find_bytes(&meta, 9) else {
            continue;
        };
        let Some(uf) = parse_proto_fields(usage_bytes) else {
            continue;
        };

        let prompt_in = sane_tok(find_varint(&uf, 2));
        let billed_out = sane_tok(find_varint(&uf, 3));
        let cache_write = sane_tok(find_varint(&uf, 4));
        let cache_read = sane_tok(find_varint(&uf, 5));
        let thinking = sane_tok(find_varint(&uf, 9));
        let vis_out = find_varint(&uf, 10).filter(|&x| x <= MAX_SANITY_TOKENS);

        let (output_tokens, reasoning_tokens) = match vis_out {
            Some(v) => (v, thinking),
            None => {
                let r_clamped = thinking.min(billed_out);
                (billed_out.saturating_sub(r_clamped), r_clamped)
            }
        };
        let input_tokens = prompt_in.saturating_add(cache_write);
        let cached_input_tokens = cache_read;
        let total_tokens = input_tokens
            .saturating_add(cached_input_tokens)
            .saturating_add(output_tokens)
            .saturating_add(reasoning_tokens);
        if total_tokens == 0 {
            continue;
        }

        let mut gen_idx: Option<i64> = None;
        if let Some(gen_ref_bytes) = find_bytes(&meta, 20) {
            if let Some(gen_ref) = parse_proto_fields(gen_ref_bytes) {
                if let Some(src_bytes) = find_bytes(&gen_ref, 4) {
                    let src = String::from_utf8_lossy(src_bytes).trim().to_string();
                    if !src.is_empty() && !src.eq_ignore_ascii_case(session_uuid) {
                        continue; // Skip forked step replayed from parent session
                    }
                }
                let raw_idx = find_varint(&gen_ref, 3).unwrap_or(0);
                gen_idx = i64::try_from(raw_idx).ok();
            }
        }

        let Some(ts_ms) = find_bytes(&meta, 1).and_then(parse_proto_timestamp_ms) else {
            continue;
        };
        if ts_ms < cutoff_ms {
            continue;
        }

        let gen = gen_idx.and_then(|i| gen_map.get(&i));
        let model = gen
            .and_then(|g| g.model.clone())
            .unwrap_or_else(|| "antigravity".to_string());
        let (latency_ms, mut ttft_ms, mut decode_ms, timing_precision) = match gen {
            Some(g) if g.latency_ms.is_some() => {
                (g.latency_ms, g.ttft_ms, g.decode_ms, PRECISION_EXACT)
            }
            _ => (None, None, None, PRECISION_NONE),
        };

        // Non-Claude models in Antigravity (e.g. Gemini) buffer full functionCall JSON objects
        // and batch initial thinking summaries into f11 (TTFT) by ~0.6-1.6s, which collapses or
        // compresses f12 (decode_ms). Keep exact total latency_ms (so E2E speed stays exact),
        // and clear distorted decode_ms (plus TTFT on pure buffered tool calls) so pure streaming
        // decode speed is never inflated by short thinking-buffer artifacts.
        if timing_precision == PRECISION_EXACT && !model.to_ascii_lowercase().contains("claude") {
            let flags = payload_opt
                .as_deref()
                .map(inspect_antigravity_step_payload)
                .unwrap_or_default();
            let is_pure_buffered_tool =
                flags.has_tool_call && !flags.has_text && !flags.has_thinking_summary;
            let is_short_thinking_stream = (flags.has_thinking_summary || reasoning_tokens > 0)
                && decode_ms.is_some_and(|d| d < AGY_THINKING_MIN_DECODE_MS);
            let is_hidden_reasoning_prose = flags.has_text
                && !flags.has_thinking_summary
                && reasoning_tokens > 0
                && reasoning_tokens.saturating_mul(2) >= output_tokens;

            if is_pure_buffered_tool {
                ttft_ms = None;
                decode_ms = None;
            } else if is_short_thinking_stream || is_hidden_reasoning_prose {
                decode_ms = None;
            }
        }

        out.push(ParsedRequestEvent {
            request_id: format!("agy:{session_uuid}:{step_idx}"),
            provider: PROVIDER_ANTIGRAVITY,
            source: PROVIDER_ANTIGRAVITY,
            model,
            ts_ms,
            input_tokens,
            cached_input_tokens,
            output_tokens,
            reasoning_tokens,
            total_tokens,
            latency_ms,
            ttft_ms,
            decode_ms,
            timing_precision,
            model_calls: 1,
        });
    }
    Ok(out)
}

fn parse_antigravity_requests(
    cand: &token_usage::AntigravityCandidate,
    cutoff_ms: i64,
) -> (Vec<ParsedRequestEvent>, bool) {
    if !cand.db_path.is_file() {
        return (Vec::new(), true);
    }
    let Some((conn, is_immutable)) = open_ro_sqlite_safe(&cand.db_path, &cand.wal_path) else {
        return (Vec::new(), false);
    };
    match parse_antigravity_db_conn(&conn, &cand.uuid, cutoff_ms) {
        Ok(events) => (events, true),
        Err(_) if is_immutable => {
            drop(conn);
            let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            if let Ok(normal) = Connection::open_with_flags(&cand.db_path, flags) {
                let _ = normal.busy_timeout(Duration::from_millis(250));
                if let Ok(events) = parse_antigravity_db_conn(&normal, &cand.uuid, cutoff_ms) {
                    return (events, true);
                }
            }
            (Vec::new(), false)
        }
        Err(_) => (Vec::new(), false),
    }
}

// ============================================================================
// 1b. Gemini CLI (no native timing; record tokens + timestamps for completeness)
// ============================================================================

fn parse_gemini_requests(path: &Path, cutoff_ms: i64) -> Vec<ParsedRequestEvent> {
    let Ok(data) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Some(doc) = token_usage::parse_gemini_session_document(&data) else {
        return Vec::new();
    };
    let session_id = doc
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("gemini")
                .to_string()
        });
    let Some(messages) = doc.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut last_model = String::from("gemini");
    for (idx, msg) in messages.iter().enumerate() {
        if let Some(msg_type) = msg.get("type").and_then(Value::as_str) {
            if msg_type != "gemini" {
                continue;
            }
        }
        if let Some(m) = msg.get("model").and_then(Value::as_str) {
            if !m.trim().is_empty() {
                last_model = token_usage::pretty_model_name(m);
            }
        }
        let Some(tokens) = msg.get("tokens").and_then(Value::as_object) else {
            continue;
        };
        let Some(ts_ms) = msg
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_ms)
        else {
            continue;
        };
        if ts_ms < cutoff_ms {
            continue;
        }
        let raw_in = sane_tok(tokens.get("input").and_then(Value::as_u64));
        let cached = sane_tok(tokens.get("cached").and_then(Value::as_u64)).min(raw_in);
        let mut input_tokens = raw_in.saturating_sub(cached);
        let output_tokens = sane_tok(tokens.get("output").and_then(Value::as_u64));
        let thoughts = sane_tok(tokens.get("thoughts").and_then(Value::as_u64));
        let mut total_tokens = input_tokens
            .saturating_add(cached)
            .saturating_add(output_tokens)
            .saturating_add(thoughts);
        if total_tokens == 0 {
            let fallback = sane_tok(tokens.get("tool").and_then(Value::as_u64))
                .max(sane_tok(tokens.get("total").and_then(Value::as_u64)));
            if fallback == 0 {
                continue;
            }
            input_tokens = fallback;
            total_tokens = fallback;
        }
        let id = msg
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("idx{idx}"));
        out.push(ParsedRequestEvent {
            request_id: format!("gemini:{session_id}:{id}"),
            provider: PROVIDER_ANTIGRAVITY,
            source: "gemini",
            model: last_model.clone(),
            ts_ms,
            input_tokens,
            cached_input_tokens: cached,
            output_tokens,
            reasoning_tokens: thoughts,
            total_tokens,
            latency_ms: None,
            ttft_ms: None,
            decode_ms: None,
            timing_precision: PRECISION_NONE,
            model_calls: 1,
        });
    }
    out
}

// ============================================================================
// 2. Codex (`sessions/**/*.jsonl(.zst)` RequestTimer + started_at_ms TTFT)
// ============================================================================

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct CodexRawUsage {
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
    total_tokens: u64,
}

impl CodexRawUsage {
    fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let input = sane_tok(obj.get("input_tokens").and_then(Value::as_u64));
        let cached = sane_tok(
            obj.get("cached_input_tokens")
                .or_else(|| obj.get("cache_read_input_tokens"))
                .and_then(Value::as_u64),
        );
        let output = sane_tok(obj.get("output_tokens").and_then(Value::as_u64));
        let reasoning = sane_tok(obj.get("reasoning_output_tokens").and_then(Value::as_u64));
        let total = sane_tok(obj.get("total_tokens").and_then(Value::as_u64));
        Some(Self {
            input_tokens: input,
            cached_input_tokens: cached,
            output_tokens: output,
            reasoning_tokens: reasoning,
            total_tokens: total,
        })
    }

    fn is_zero(&self) -> bool {
        self.input_tokens == 0
            && self.cached_input_tokens == 0
            && self.output_tokens == 0
            && self.reasoning_tokens == 0
            && self.total_tokens == 0
    }

    fn matches_core(&self, other: &Self) -> bool {
        self.input_tokens == other.input_tokens
            && self.cached_input_tokens == other.cached_input_tokens
            && self.output_tokens == other.output_tokens
            && self.reasoning_tokens == other.reasoning_tokens
    }

    fn delta_from(&self, prev: Option<&Self>) -> Self {
        let Some(p) = prev else { return *self };
        Self {
            input_tokens: self.input_tokens.saturating_sub(p.input_tokens),
            cached_input_tokens: self
                .cached_input_tokens
                .saturating_sub(p.cached_input_tokens),
            output_tokens: self.output_tokens.saturating_sub(p.output_tokens),
            reasoning_tokens: self.reasoning_tokens.saturating_sub(p.reasoning_tokens),
            total_tokens: self.total_tokens.saturating_sub(p.total_tokens),
        }
    }

    fn merge_high_water(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.max(other.input_tokens);
        self.cached_input_tokens = self.cached_input_tokens.max(other.cached_input_tokens);
        self.output_tokens = self.output_tokens.max(other.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.max(other.reasoning_tokens);
        self.total_tokens = self.total_tokens.max(other.total_tokens);
    }

    fn normalize(&self) -> Option<(u64, u64, u64, u64, u64)> {
        let cached = self.cached_input_tokens.min(self.input_tokens);
        let uncached_input = self.input_tokens.saturating_sub(cached);
        // OpenAI/Codex `output_tokens` already includes `reasoning_output_tokens`.
        let reasoning = self.reasoning_tokens.min(self.output_tokens);
        let visible_output = self.output_tokens.saturating_sub(reasoning);
        let total = uncached_input
            .saturating_add(cached)
            .saturating_add(visible_output)
            .saturating_add(reasoning);
        (total > 0).then_some((uncached_input, cached, visible_output, reasoning, total))
    }
}

const CODEX_SAME_FLUSH_SLACK_MS: i64 = 100;

#[derive(Debug, Default)]
struct CodexRequestTimer {
    last_boundary_ms: Option<i64>,
    last_token_count_ms: Option<i64>,
    request_start_ms: Option<i64>,
    last_model_output_ms: Option<i64>,
    tool_output_after_model_output_ms: Option<i64>,
    usage_record: Option<(i64, CodexRawUsage, Option<String>)>,
    first_output_ms: Option<i64>,
}

impl CodexRequestTimer {
    fn observe(&mut self, val: &Value, ts_ms: Option<i64>) {
        let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
        let payload = val.get("payload");
        let ptype = payload
            .and_then(|p| p.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");

        match kind {
            "turn_context" => {
                if let Some(ts) = ts_ms {
                    self.last_boundary_ms = self.last_boundary_ms.max(Some(ts));
                }
            }
            "token_usage_record" => {
                if let (Some(ts), Some(usage)) = (
                    ts_ms,
                    payload
                        .and_then(|p| p.get("usage"))
                        .and_then(CodexRawUsage::from_value),
                ) {
                    let resp_id = payload
                        .and_then(|p| p.get("response_id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    self.usage_record = Some((ts, usage, resp_id));
                }
            }
            "response_item" => {
                let Some(ts) = ts_ms else { return };
                match ptype {
                    "message" => {
                        let role = payload
                            .and_then(|p| p.get("role"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if role == "assistant" {
                            self.observe_model_output(ts);
                        } else {
                            self.last_boundary_ms = self.last_boundary_ms.max(Some(ts));
                        }
                    }
                    "reasoning" => self.observe_model_output(ts),
                    item if item.ends_with("_output") => {
                        self.last_boundary_ms = self.last_boundary_ms.max(Some(ts));
                        if self.last_model_output_ms.is_some() {
                            self.tool_output_after_model_output_ms = Some(ts);
                        }
                    }
                    item if item.ends_with("_call") => self.observe_model_output(ts),
                    _ => {}
                }
            }
            "event_msg" => match ptype {
                "task_started" | "turn_aborted" => {
                    *self = Self {
                        last_boundary_ms: self.last_boundary_ms.max(ts_ms),
                        last_token_count_ms: self.last_token_count_ms,
                        ..Self::default()
                    };
                }
                "item_completed" => {
                    let item_type = payload
                        .and_then(|p| p.get("item"))
                        .and_then(|i| i.get("type"))
                        .and_then(Value::as_str);
                    if matches!(item_type, Some("Reasoning" | "AgentMessage")) {
                        if let Some(started) =
                            payload.and_then(|p| p.get("started_at_ms")).and_then(Value::as_i64)
                        {
                            self.first_output_ms = Some(
                                self.first_output_ms
                                    .map_or(started, |prev| prev.min(started)),
                            );
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn observe_model_output(&mut self, ts: i64) {
        let trails_token_count = self.request_start_ms.is_none()
            && self
                .last_token_count_ms
                .is_some_and(|at| ts - at <= CODEX_SAME_FLUSH_SLACK_MS);
        if trails_token_count {
            return;
        }
        if self.request_start_ms.is_none() {
            self.request_start_ms = self.last_boundary_ms;
        }
        self.last_model_output_ms = Some(ts);
        self.tool_output_after_model_output_ms = None;
    }

    fn finish_request(
        &mut self,
        token_count_ms: Option<i64>,
        last: Option<&CodexRawUsage>,
    ) -> (Option<i64>, Option<i64>, Option<String>) {
        let start_ms = self.request_start_ms.or(self.last_boundary_ms);
        let first_out_ms = self.first_output_ms;
        let rec = self.usage_record.take();
        let (record_end_ms, resp_id) = match rec {
            Some((ts, u, id))
                if last.is_none_or(|l| {
                    u.input_tokens == l.input_tokens
                        && u.cached_input_tokens == l.cached_input_tokens
                        && u.output_tokens == l.output_tokens
                }) =>
            {
                (Some(ts), id)
            }
            _ => (None, None),
        };

        let waited_for_tools = match (self.tool_output_after_model_output_ms, token_count_ms) {
            (Some(tool_ms), Some(tc_ms)) => tc_ms - tool_ms <= CODEX_SAME_FLUSH_SLACK_MS,
            (Some(_), None) => true,
            (None, _) => false,
        };
        let end_ms = record_end_ms.or(if waited_for_tools {
            self.last_model_output_ms
        } else {
            token_count_ms
        });

        *self = Self {
            last_boundary_ms: self.last_boundary_ms.max(token_count_ms),
            last_token_count_ms: token_count_ms,
            ..Self::default()
        };

        let Some(start) = start_ms else {
            return (None, None, resp_id);
        };
        let Some(end) = end_ms else {
            return (None, None, resp_id);
        };
        let Some(latency_ms) = clamp_latency(start, end, MAX_PLAUSIBLE_LATENCY_MS) else {
            return (None, None, resp_id);
        };
        let ttft_ms = first_out_ms.and_then(|f| clamp_ttft(start, f, latency_ms));
        (Some(latency_ms), ttft_ms, resp_id)
    }
}

struct PendingCodexUsage {
    ts_ms: i64,
    model: String,
    raw: CodexRawUsage,
    response_id: Option<String>,
    latency_ms: Option<i64>,
    ttft_ms: Option<i64>,
}

fn push_pending_codex_usage(
    pending: PendingCodexUsage,
    logical_name: &str,
    cutoff_ms: i64,
    event_seq: &mut u64,
    out: &mut Vec<ParsedRequestEvent>,
) {
    if pending.ts_ms < cutoff_ms {
        return;
    }
    let Some((input_tokens, cached_input_tokens, output_tokens, reasoning_tokens, total_tokens)) =
        pending.raw.normalize()
    else {
        return;
    };
    *event_seq += 1;
    let request_id = match pending.response_id {
        Some(id) => format!("codex:resp:{id}"),
        None => format!("codex:{logical_name}:{}:{ts}", *event_seq, ts = pending.ts_ms),
    };
    let timing_precision = if pending.latency_ms.is_some() {
        PRECISION_ESTIMATED
    } else {
        PRECISION_NONE
    };
    out.push(ParsedRequestEvent {
        request_id,
        provider: PROVIDER_CODEX,
        source: PROVIDER_CODEX,
        model: pending.model,
        ts_ms: pending.ts_ms,
        input_tokens,
        cached_input_tokens,
        output_tokens,
        reasoning_tokens,
        total_tokens,
        latency_ms: pending.latency_ms,
        ttft_ms: pending.ttft_ms,
        decode_ms: None,
        timing_precision,
        model_calls: 1,
    });
}

fn parse_codex_reader<R: BufRead>(
    mut reader: R,
    logical_name: &str,
    cutoff_ms: i64,
) -> Vec<ParsedRequestEvent> {
    #[derive(Deserialize)]
    struct CodexHeaderLine<'a> {
        #[serde(default)]
        timestamp: Option<&'a str>,
        #[serde(rename = "type", default)]
        kind: Option<&'a str>,
        #[serde(default)]
        payload: Option<CodexHeaderPayload<'a>>,
    }
    #[derive(Deserialize)]
    struct CodexHeaderPayload<'a> {
        #[serde(rename = "type", default)]
        ptype: Option<&'a str>,
        #[serde(default)]
        role: Option<&'a str>,
    }

    let mut out = Vec::new();
    let mut buf = Vec::new();
    let mut timer = CodexRequestTimer::default();
    let mut current_model = "codex".to_string();
    let mut meta_thread_id: Option<String> = None;
    let mut total_high_water: Option<CodexRawUsage> = None;
    let mut last_signature_by_source: HashMap<
        Option<String>,
        (Option<CodexRawUsage>, Option<CodexRawUsage>),
    > = HashMap::new();
    let mut previous_token_signature: Option<(Option<CodexRawUsage>, Option<CodexRawUsage>)> = None;
    let mut local_seen_response_ids: HashSet<String> = HashSet::new();
    let mut skip_next_matching_last: Option<CodexRawUsage> = None;
    let mut pending_usage: Option<PendingCodexUsage> = None;
    let mut event_seq: u64 = 0;

    fn non_empty(v: Option<&Value>) -> Option<&str> {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    while let Some(ok_len) = read_capped_line(&mut reader, &mut buf) {
        if !ok_len {
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Fast pre-filter: avoid full serde_json::Value allocations on large response_item payloads.
        let is_response_item = trimmed.contains("\"response_item\"");
        let needs_full_json = trimmed.contains("\"token_count\"")
            || trimmed.contains("\"token_usage_record\"")
            || trimmed.contains("\"turn_context\"")
            || trimmed.contains("\"session_meta\"")
            || trimmed.contains("\"thread_settings_applied\"")
            || trimmed.contains("\"item_completed\"")
            || trimmed.contains("\"task_started\"")
            || trimmed.contains("\"turn_aborted\"");

        if is_response_item && !needs_full_json {
            if let Ok(hdr) = serde_json::from_str::<CodexHeaderLine<'_>>(trimmed) {
                if hdr.kind == Some("response_item") {
                    if let (Some(ts), Some(p)) = (
                        hdr.timestamp.and_then(parse_rfc3339_ms),
                        hdr.payload,
                    ) {
                        match p.ptype.unwrap_or("") {
                            "message" => {
                                if p.role == Some("assistant") {
                                    timer.observe_model_output(ts);
                                } else {
                                    timer.last_boundary_ms = timer.last_boundary_ms.max(Some(ts));
                                }
                            }
                            "reasoning" => timer.observe_model_output(ts),
                            item if item.ends_with("_output") => {
                                timer.last_boundary_ms = timer.last_boundary_ms.max(Some(ts));
                                if timer.last_model_output_ms.is_some() {
                                    timer.tool_output_after_model_output_ms = Some(ts);
                                }
                            }
                            item if item.ends_with("_call") => timer.observe_model_output(ts),
                            _ => {}
                        }
                    }
                }
            }
            continue;
        }

        if !needs_full_json {
            continue;
        }

        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let ts_ms = val
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_ms);

        let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
        let payload = val.get("payload");
        let ptype = payload
            .and_then(|p| p.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");

        // Track session thread_id and active model from session_meta / turn_context / thread_settings_applied
        if kind == "session_meta" {
            if let Some(tid) = non_empty(payload.and_then(|p| p.get("id"))) {
                meta_thread_id = Some(tid.to_string());
            }
            if let Some(m) = non_empty(payload.and_then(|p| p.get("model"))) {
                current_model = m.to_string();
            }
            timer.observe(&val, ts_ms);
            continue;
        } else if kind == "turn_context" {
            if let Some(m) = non_empty(
                payload
                    .and_then(|p| p.get("model"))
                    .or_else(|| payload.and_then(|p| p.pointer("/info/model"))),
            ) {
                current_model = m.to_string();
            }
            timer.observe(&val, ts_ms);
            continue;
        } else if kind == "event_msg" && ptype == "thread_settings_applied" {
            if let Some(m) = non_empty(
                payload
                    .and_then(|p| p.pointer("/thread_settings/model"))
                    .or_else(|| payload.and_then(|p| p.get("model"))),
            ) {
                current_model = m.to_string();
            }
            continue;
        }

        if kind == "token_usage_record" {
            if let Some(prev) = pending_usage.take() {
                push_pending_codex_usage(prev, logical_name, cutoff_ms, &mut event_seq, &mut out);
            }
            let Some(p) = payload else {
                continue;
            };
            let Some(raw) = p.get("usage").and_then(CodexRawUsage::from_value) else {
                continue;
            };
            if raw.is_zero() {
                continue;
            }
            // Skip inherited parent-thread usage records embedded in forked rollouts.
            if let (Some(rec_tid), Some(own_tid)) =
                (non_empty(p.get("thread_id")), meta_thread_id.as_deref())
            {
                if rec_tid != own_tid {
                    skip_next_matching_last = Some(raw);
                    continue;
                }
            }
            let response_id = non_empty(p.get("response_id")).map(str::to_owned);
            if let Some(ref resp_id) = response_id {
                if !local_seen_response_ids.insert(resp_id.clone()) {
                    skip_next_matching_last = Some(raw);
                    continue;
                }
            }
            if let Some(m) = non_empty(p.get("model")) {
                current_model = m.to_string();
            }
            timer.observe(&val, ts_ms);
            if let Some(ts) = ts_ms {
                let start_ms = timer.request_start_ms.or(timer.last_boundary_ms);
                let lat = start_ms.and_then(|s| clamp_latency(s, ts, MAX_PLAUSIBLE_LATENCY_MS));
                let ttft = start_ms
                    .zip(timer.first_output_ms)
                    .zip(lat)
                    .and_then(|((s, f), l)| clamp_ttft(s, f, l));
                pending_usage = Some(PendingCodexUsage {
                    ts_ms: ts,
                    model: current_model.clone(),
                    raw,
                    response_id,
                    latency_ms: lat,
                    ttft_ms: ttft,
                });
            }
            continue;
        }

        if kind == "event_msg" && ptype == "token_count" {
            let info = payload.and_then(|p| p.get("info"));
            if let Some(m) = non_empty(
                info.and_then(|i| i.get("model"))
                    .or_else(|| info.and_then(|i| i.get("model_name")))
                    .or_else(|| payload.and_then(|p| p.get("model"))),
            ) {
                current_model = m.to_string();
            }
            let last = info
                .and_then(|i| i.get("last_token_usage"))
                .and_then(CodexRawUsage::from_value);
            let total = info
                .and_then(|i| i.get("total_token_usage"))
                .and_then(CodexRawUsage::from_value);

            let snapshot_source = payload
                .and_then(|p| p.get("rate_limits"))
                .and_then(|rl| rl.get("limit_id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let signature = (total, last);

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
                    if let Some(ts) = ts_ms {
                        timer.last_boundary_ms = timer.last_boundary_ms.max(Some(ts));
                    }
                    continue;
                }
            }

            let mut paired_response_id: Option<String> = None;
            if let Some(pending) = pending_usage.take() {
                let covered = last
                    .as_ref()
                    .is_some_and(|l| l.matches_core(&pending.raw));
                if covered {
                    paired_response_id = pending.response_id;
                } else {
                    push_pending_codex_usage(
                        pending,
                        logical_name,
                        cutoff_ms,
                        &mut event_seq,
                        &mut out,
                    );
                }
            }

            let has_total = total.is_some();
            let dup = has_total
                && (last_signature_by_source.get(&snapshot_source) == Some(&signature)
                    || previous_token_signature == Some(signature));
            if has_total {
                last_signature_by_source.insert(snapshot_source, signature);
            }
            previous_token_signature = Some(signature);

            let delta = if dup {
                None
            } else if let Some(l) = last.filter(|l| !l.is_zero()) {
                Some(l)
            } else if let Some(t) = total {
                let d = t.delta_from(total_high_water.as_ref());
                (!d.is_zero()).then_some(d)
            } else {
                None
            };
            if let Some(t) = total {
                match total_high_water.as_mut() {
                    Some(hw) => hw.merge_high_water(&t),
                    None => total_high_water = Some(t),
                }
            }

            let Some(turn_raw) = delta else {
                // Still advance boundary so next request starts cleanly
                if let Some(ts) = ts_ms {
                    timer.last_boundary_ms = timer.last_boundary_ms.max(Some(ts));
                }
                continue;
            };
            let (latency_ms, ttft_ms, timer_resp_id) = timer.finish_request(ts_ms, last.as_ref());
            let resp_id = paired_response_id.or(timer_resp_id);
            let Some(ts) = ts_ms else { continue };
            if ts < cutoff_ms {
                continue;
            }
            let Some((input_tokens, cached_input_tokens, output_tokens, reasoning_tokens, total_tokens)) =
                turn_raw.normalize()
            else {
                continue;
            };
            event_seq += 1;
            let request_id = match resp_id {
                Some(id) => format!("codex:resp:{id}"),
                None => format!("codex:{logical_name}:{event_seq}:{ts}"),
            };
            let timing_precision = if latency_ms.is_some() {
                PRECISION_ESTIMATED
            } else {
                PRECISION_NONE
            };
            out.push(ParsedRequestEvent {
                request_id,
                provider: PROVIDER_CODEX,
                source: PROVIDER_CODEX,
                model: current_model.clone(),
                ts_ms: ts,
                input_tokens,
                cached_input_tokens,
                output_tokens,
                reasoning_tokens,
                total_tokens,
                latency_ms,
                ttft_ms,
                decode_ms: None,
                timing_precision,
                model_calls: 1,
            });
            continue;
        }

        timer.observe(&val, ts_ms);
    }

    if let Some(pending) = pending_usage.take() {
        push_pending_codex_usage(pending, logical_name, cutoff_ms, &mut event_seq, &mut out);
    }

    out
}

fn parse_codex_requests(path: &Path, cutoff_ms: i64) -> Vec<ParsedRequestEvent> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let logical = codex_quota::logical_rollout_name(path);
    if codex_quota::is_zstd_rollout_file(path) {
        match zstd::stream::read::Decoder::new(file) {
            Ok(dec) => parse_codex_reader(BufReader::with_capacity(64 * 1024, dec), &logical, cutoff_ms),
            Err(_) => Vec::new(),
        }
    } else {
        parse_codex_reader(BufReader::with_capacity(64 * 1024, file), &logical, cutoff_ms)
    }
}

// ============================================================================
// 3. Claude Code (`~/.claude/projects/**/*.jsonl`)
//    Supports official Anthropic models + domestic/third-party models (DeepSeek,
//    Qwen, GLM, Kimi, MiniMax, etc.) + native `api-request`/`parentUuid`/
//    `thinkingDurationMs` + sequential timestamp fallback.
// ============================================================================

struct ClaudeChainNode {
    parent: Option<String>,
    timestamp_ms: Option<i64>,
    is_attachment: bool,
    msg_key: Option<String>,
}

struct ClaudeMsgAgg {
    request_id: String,
    canonical_msg_key: Option<String>,
    model: String,
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
    total_tokens: u64,
    first_parent: Option<String>,
    request_ref: Option<String>,
    fallback_start_ms: Option<i64>,
    starts_at_first_block: bool,
    has_stop_reason: bool,
    first_output_ms: Option<i64>,
    end_ms: i64,
}

fn claude_canonical_msg_key(
    message_id: Option<&str>,
    request_ref: Option<&str>,
) -> Option<String> {
    message_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|id| format!("claude:{id}"))
        .or_else(|| {
            // Domestic/OpenAI-compat gateways sometimes omit message.id; fall back to requestRef
            // so multi-block chunks from one reply still aggregate into one request.
            request_ref
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|rref| format!("claude:req:{rref}"))
        })
}

fn resolve_claude_chain_start(
    chain: &HashMap<String, ClaudeChainNode>,
    first_parent: Option<&str>,
    self_msg_key: Option<&str>,
) -> Option<i64> {
    let mut cur = first_parent?;
    for _ in 0..128 {
        let node = chain.get(cur)?;
        let same_msg = self_msg_key.is_some() && node.msg_key.as_deref() == self_msg_key;
        if !node.is_attachment && !same_msg {
            return node.timestamp_ms;
        }
        cur = node.parent.as_deref()?;
    }
    None
}

#[derive(Deserialize)]
struct ClaudeContentKindLight {
    #[serde(rename = "type", default)]
    kind: Option<String>,
}

#[derive(Deserialize)]
struct ClaudeOutputDetailsLight {
    #[serde(default)]
    thinking_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct ClaudeUsageLight {
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    output_tokens_details: Option<ClaudeOutputDetailsLight>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ClaudeContentLight {
    Blocks(Vec<ClaudeContentKindLight>),
    Other(serde::de::IgnoredAny),
}

#[derive(Deserialize)]
struct ClaudeMessageLight {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    stop_reason: Option<String>,
    #[serde(default)]
    usage: Option<ClaudeUsageLight>,
    #[serde(default)]
    content: Option<ClaudeContentLight>,
}

#[derive(Deserialize)]
struct ClaudeLineLight {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    uuid: Option<String>,
    #[serde(rename = "parentUuid", default)]
    parent_uuid: Option<String>,
    #[serde(rename = "requestRef", default)]
    request_ref: Option<String>,
    #[serde(rename = "apiBlockIndex", default)]
    api_block_index: Option<u64>,
    #[serde(rename = "thinkingDurationMs", default)]
    thinking_duration_ms: Option<i64>,
    #[serde(rename = "requestedModel", default)]
    requested_model: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    message: Option<ClaudeMessageLight>,
}

/// Fast zero-content-alloc struct for non-assistant lines (user / tool_result / system / attachment / api-request).
#[derive(Deserialize)]
struct ClaudeMetaOnlyLine {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    uuid: Option<String>,
    #[serde(rename = "parentUuid", default)]
    parent_uuid: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
}

/// Lightweight metadata struct for assistant chunks without a `usage` object; extracts only
/// `message.id` and `requestRef` so parent-chain lookup skips intra-message chunks cleanly.
#[derive(Deserialize)]
struct ClaudeAssistantIdOnly {
    #[serde(default)]
    id: Option<String>,
}

#[derive(Deserialize)]
struct ClaudeAssistantMetaOnlyLine {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    uuid: Option<String>,
    #[serde(rename = "parentUuid", default)]
    parent_uuid: Option<String>,
    #[serde(rename = "requestRef", default)]
    request_ref: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    message: Option<ClaudeAssistantIdOnly>,
}

fn parse_claude_reader<R: BufRead>(
    mut reader: R,
    file_tag: &str,
    cutoff_ms: i64,
) -> Vec<ParsedRequestEvent> {
    let mut buf = Vec::new();
    let mut chain: HashMap<String, ClaudeChainNode> = HashMap::new();
    let mut api_requests: HashMap<String, i64> = HashMap::new();
    let mut last_boundary_ms: Option<i64> = None;
    let mut by_msg_id: HashMap<String, ClaudeMsgAgg> = HashMap::new();
    let mut msg_order: Vec<String> = Vec::new();
    let mut unkeyed_seq: u64 = 0;

    while let Some(ok_len) = read_capped_line(&mut reader, &mut buf) {
        if !ok_len {
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Fast path for non-assistant lines (skips multi-MB tool_result payloads with zero allocs)
        let has_assistant_token = trimmed.contains("\"assistant\"");
        let maybe_assistant = has_assistant_token && trimmed.contains("\"usage\"");
        if !maybe_assistant {
            if has_assistant_token {
                let Ok(meta) = serde_json::from_str::<ClaudeAssistantMetaOnlyLine>(trimmed) else {
                    continue;
                };
                let kind = meta.kind.as_deref().unwrap_or("");
                let ts_ms = meta.timestamp.as_deref().and_then(parse_rfc3339_ms);
                if kind == "api-request" {
                    if let (Some(id), Some(ts)) = (meta.id, ts_ms) {
                        api_requests.insert(id, ts);
                    }
                    if let Some(ts) = ts_ms {
                        last_boundary_ms = Some(ts);
                    }
                    continue;
                }
                let node_msg_key = (kind == "assistant")
                    .then(|| {
                        claude_canonical_msg_key(
                            meta.message.as_ref().and_then(|m| m.id.as_deref()),
                            meta.request_ref.as_deref(),
                        )
                    })
                    .flatten();
                if let Some(uuid) = meta.uuid {
                    chain.insert(
                        uuid,
                        ClaudeChainNode {
                            parent: meta.parent_uuid,
                            timestamp_ms: ts_ms,
                            is_attachment: kind == "attachment",
                            msg_key: node_msg_key,
                        },
                    );
                }
                if matches!(kind, "user" | "system") {
                    if let Some(ts) = ts_ms {
                        last_boundary_ms = Some(ts);
                    }
                } else if kind == "assistant" {
                    last_boundary_ms = None;
                }
                continue;
            }
            let Ok(meta) = serde_json::from_str::<ClaudeMetaOnlyLine>(trimmed) else {
                continue;
            };
            let kind = meta.kind.as_deref().unwrap_or("");
            let ts_ms = meta.timestamp.as_deref().and_then(parse_rfc3339_ms);
            if kind == "api-request" {
                if let (Some(id), Some(ts)) = (meta.id, ts_ms) {
                    api_requests.insert(id, ts);
                }
                if let Some(ts) = ts_ms {
                    last_boundary_ms = Some(ts);
                }
                continue;
            }
            if let Some(uuid) = meta.uuid {
                chain.insert(
                    uuid,
                    ClaudeChainNode {
                        parent: meta.parent_uuid,
                        timestamp_ms: ts_ms,
                        is_attachment: kind == "attachment",
                        msg_key: None,
                    },
                );
            }
            if matches!(kind, "user" | "system") {
                if let Some(ts) = ts_ms {
                    last_boundary_ms = Some(ts);
                }
            }
            continue;
        }

        let Ok(val) = serde_json::from_str::<ClaudeLineLight>(trimmed) else {
            continue;
        };

        let kind = val.kind.as_deref().unwrap_or("");
        let ts_ms = val.timestamp.as_deref().and_then(parse_rfc3339_ms);
        let canonical_msg_key = (kind == "assistant")
            .then(|| {
                claude_canonical_msg_key(
                    val.message.as_ref().and_then(|m| m.id.as_deref()),
                    val.request_ref.as_deref(),
                )
            })
            .flatten();

        if let Some(uuid) = val.uuid {
            chain.insert(
                uuid,
                ClaudeChainNode {
                    parent: val.parent_uuid.clone(),
                    timestamp_ms: ts_ms,
                    is_attachment: kind == "attachment",
                    msg_key: canonical_msg_key.clone(),
                },
            );
        }

        if kind != "assistant" {
            if matches!(kind, "user" | "system" | "api-request") {
                if kind == "api-request" {
                    if let (Some(id), Some(ts)) = (val.id, ts_ms) {
                        api_requests.insert(id, ts);
                    }
                }
                if let Some(ts) = ts_ms {
                    last_boundary_ms = Some(ts);
                }
            }
            continue;
        }

        let Some(message) = val.message else {
            last_boundary_ms = None;
            continue;
        };
        let Some(usage) = message.usage else {
            last_boundary_ms = None;
            continue;
        };
        let Some(ts) = ts_ms else {
            continue;
        };

        let raw_msg_model = message.model.as_deref().map(str::trim).unwrap_or("");
        if raw_msg_model.eq_ignore_ascii_case("<synthetic>") {
            continue;
        }
        let raw_req_model = val.requested_model.as_deref().map(str::trim).unwrap_or("");
        if raw_msg_model.is_empty() && raw_req_model.eq_ignore_ascii_case("<synthetic>") {
            continue;
        }
        let model = if !raw_msg_model.is_empty() {
            raw_msg_model.to_string()
        } else if !raw_req_model.is_empty() {
            raw_req_model.to_string()
        } else {
            "claude".to_string()
        };

        let raw_input = sane_tok(usage.input_tokens);
        let cache_create = sane_tok(usage.cache_creation_input_tokens);
        let cache_read = sane_tok(usage.cache_read_input_tokens);
        let raw_output = sane_tok(usage.output_tokens);
        let raw_reasoning = usage
            .output_tokens_details
            .as_ref()
            .map(|d| sane_tok(d.thinking_tokens))
            .unwrap_or(0);

        let input_tokens = raw_input.saturating_add(cache_create);
        let cached_input_tokens = cache_read;
        let reasoning_tokens = raw_reasoning.min(raw_output);
        let output_tokens = raw_output.saturating_sub(reasoning_tokens);
        let total_tokens = raw_input
            .saturating_add(cache_create)
            .saturating_add(cache_read)
            .saturating_add(raw_output);
        if total_tokens == 0 && canonical_msg_key.is_none() {
            continue;
        }

        let msg_key = canonical_msg_key.clone().unwrap_or_else(|| {
            unkeyed_seq += 1;
            format!("claude:{file_tag}:{unkeyed_seq}:{ts}")
        });

        let chunk_has_stop = message
            .stop_reason
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());

        let first_block_thinking_start = (|| -> Option<i64> {
            let dur = val.thinking_duration_ms?;
            if dur <= 0 {
                return None;
            }
            let ClaudeContentLight::Blocks(ref blocks) = message.content.as_ref()? else {
                return None;
            };
            let first = blocks.first()?;
            (first.kind.as_deref() == Some("thinking")).then(|| ts.saturating_sub(dur))
        })();

        let entry = by_msg_id.entry(msg_key.clone()).or_insert_with(|| {
            msg_order.push(msg_key.clone());
            let starts_at_first_block = val.api_block_index.is_none_or(|idx| idx == 0);
            // Consume fallback boundary when starting a new message so consecutive assistant
            // messages without a new user/system/api-request boundary don't share stale start times.
            let consumed_fallback = if starts_at_first_block {
                last_boundary_ms.take()
            } else {
                last_boundary_ms = None;
                None
            };
            ClaudeMsgAgg {
                request_id: msg_key,
                canonical_msg_key,
                model: model.clone(),
                input_tokens,
                cached_input_tokens,
                output_tokens,
                reasoning_tokens,
                total_tokens,
                first_parent: val.parent_uuid,
                request_ref: val.request_ref,
                fallback_start_ms: consumed_fallback,
                starts_at_first_block,
                has_stop_reason: chunk_has_stop,
                first_output_ms: if starts_at_first_block {
                    first_block_thinking_start
                } else {
                    None
                },
                end_ms: ts,
            }
        });

        let new_out = output_tokens.saturating_add(reasoning_tokens);
        let old_out = entry.output_tokens.saturating_add(entry.reasoning_tokens);
        if new_out > old_out || (new_out == old_out && total_tokens > entry.total_tokens) {
            entry.model = model;
            entry.input_tokens = input_tokens;
            entry.cached_input_tokens = cached_input_tokens;
            entry.output_tokens = output_tokens;
            entry.reasoning_tokens = reasoning_tokens;
            entry.total_tokens = total_tokens;
        }
        if chunk_has_stop {
            entry.has_stop_reason = true;
        }
        entry.end_ms = entry.end_ms.max(ts);
        if entry.first_output_ms.is_none() && entry.starts_at_first_block {
            entry.first_output_ms = first_block_thinking_start;
        }
    }

    let mut out = Vec::with_capacity(msg_order.len());
    for key in msg_order {
        let Some(agg) = by_msg_id.remove(&key) else {
            continue;
        };
        if agg.total_tokens == 0 || agg.end_ms < cutoff_ms {
            continue;
        }

        // Only estimate latency/TTFT for completed replies (non-null stop_reason) whose first block
        // was observed; incomplete/cancelled streaming chunks still record tokens with timing = none.
        let (latency_ms, ttft_ms) = if agg.has_stop_reason && agg.starts_at_first_block {
            let chain_start = resolve_claude_chain_start(
                &chain,
                agg.first_parent.as_deref(),
                agg.canonical_msg_key.as_deref(),
            );
            let api_start = agg
                .request_ref
                .as_deref()
                .and_then(|id| api_requests.get(id).copied());
            let authoritative_start = match (chain_start, api_start) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };

            let (start_opt, max_lat) = if let Some(s) = authoritative_start {
                (Some(s), MAX_PLAUSIBLE_LATENCY_MS)
            } else {
                (agg.fallback_start_ms, MAX_SEQUENTIAL_FALLBACK_LATENCY_MS)
            };

            let lat = start_opt.and_then(|s| clamp_latency(s, agg.end_ms, max_lat));
            let ttft = match (start_opt, agg.first_output_ms, lat) {
                (Some(s), Some(f), Some(l)) => clamp_ttft(s, f, l),
                _ => None,
            };
            (lat, ttft)
        } else {
            (None, None)
        };
        let timing_precision = if latency_ms.is_some() {
            PRECISION_ESTIMATED
        } else {
            PRECISION_NONE
        };

        out.push(ParsedRequestEvent {
            request_id: agg.request_id,
            provider: PROVIDER_CLAUDE,
            source: PROVIDER_CLAUDE,
            model: agg.model,
            ts_ms: agg.end_ms,
            input_tokens: agg.input_tokens,
            cached_input_tokens: agg.cached_input_tokens,
            output_tokens: agg.output_tokens,
            reasoning_tokens: agg.reasoning_tokens,
            total_tokens: agg.total_tokens,
            latency_ms,
            ttft_ms,
            decode_ms: None,
            timing_precision,
            model_calls: 1,
        });
    }
    out
}

fn parse_claude_requests(path: &Path, cutoff_ms: i64) -> Vec<ParsedRequestEvent> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let tag = stable_hash_hex(&path.to_string_lossy());
    parse_claude_reader(BufReader::with_capacity(64 * 1024, file), &tag, cutoff_ms)
}

// ============================================================================
// 4. Grok (`updates.jsonl` native `apiDurationMs` + `modelCalls`)
// ============================================================================

fn parse_grok_requests(
    cand: &grok_quota::GrokCandidateSession,
    cutoff_ms: i64,
) -> Vec<ParsedRequestEvent> {
    let meta = grok_quota::read_session_meta(&cand.session_dir);
    if meta.is_subagent_child {
        return Vec::new();
    }
    let default_model = meta
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("grok")
        .to_string();

    let Ok(file) = File::open(&cand.updates_path) else {
        return Vec::new();
    };
    let session_id = cand
        .session_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("grok")
        .to_string();

    parse_grok_reader(
        BufReader::with_capacity(64 * 1024, file),
        &session_id,
        &default_model,
        meta.inherited_prefix_len,
        cutoff_ms,
    )
}

fn parse_grok_reader<R: BufRead>(
    mut reader: R,
    session_id: &str,
    default_model: &str,
    inherited_prefix_len: usize,
    cutoff_ms: i64,
) -> Vec<ParsedRequestEvent> {
    let mut out = Vec::new();
    let mut buf = Vec::new();
    let mut current_model = default_model.to_string();
    let mut line_idx: usize = 0;
    let mut last_user_ts_ms: Option<i64> = None;
    let mut first_agent_ts_ms: Option<i64> = None;
    let mut turn_idx: u64 = 0;

    while let Some(ok_len) = read_capped_line(&mut reader, &mut buf) {
        let this_idx = line_idx;
        line_idx += 1;
        if !ok_len || this_idx < inherited_prefix_len {
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let ts_ms = grok_quota::parse_event_timestamp_ms(&v);
        let Some(update) = v.pointer("/params/update") else {
            continue;
        };
        if let Some(m) = update
            .pointer("/_meta/modelId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            current_model = m.to_string();
        }

        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("");
        match kind {
            "user_message_chunk" => {
                if let Some(ts) = ts_ms {
                    last_user_ts_ms = Some(ts);
                    first_agent_ts_ms = None;
                }
                continue;
            }
            "agent_thought_chunk" | "agent_message_chunk" => {
                if first_agent_ts_ms.is_none() {
                    first_agent_ts_ms = ts_ms;
                }
                continue;
            }
            "turn_completed" => {}
            _ => continue,
        }

        let Some(usage) = update.get("usage").filter(|u| u.is_object()) else {
            continue;
        };
        let Some(ts) = ts_ms else {
            continue;
        };
        if ts < cutoff_ms {
            last_user_ts_ms = None;
            first_agent_ts_ms = None;
            continue;
        }
        let local_date = DateTime::<Utc>::from_timestamp_millis(ts)
            .map(|dt| dt.with_timezone(&Local).date_naive())
            .unwrap_or_else(|| Local::now().date_naive());

        turn_idx += 1;
        let prompt_id = update
            .get("prompt_id")
            .or_else(|| update.get("promptId"))
            .and_then(Value::as_str)
            .or_else(|| v.pointer("/params/_meta/eventId").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let mut per_model: Vec<(String, &Value)> = Vec::new();
        if let Some(map) = usage.get("modelUsage").and_then(Value::as_object) {
            for (m, stats) in map {
                let name = if m.trim().is_empty() {
                    current_model.clone()
                } else {
                    m.trim().to_string()
                };
                per_model.push((name, stats));
            }
        }
        if per_model.is_empty() {
            per_model.push((current_model.clone(), usage));
        }

        for (model, stats) in per_model {
            let Some(rec) = grok_quota::normalize_grok_usage_block(local_date, model, stats) else {
                continue;
            };
            let api_ms = stats
                .get("apiDurationMs")
                .or_else(|| usage.get("apiDurationMs"))
                .and_then(Value::as_i64)
                .filter(|&ms| (MIN_PLAUSIBLE_LATENCY_MS..=MAX_PLAUSIBLE_LATENCY_MS).contains(&ms));
            let model_calls = rec.turns.clamp(1, 999) as u32;

            // Only infer coarse TTFT when single model call in the turn.
            let ttft_ms = if model_calls == 1 {
                match (last_user_ts_ms, first_agent_ts_ms, api_ms) {
                    (Some(u), Some(a), Some(lat)) => clamp_ttft(u, a, lat),
                    _ => None,
                }
            } else {
                None
            };
            let timing_precision = if api_ms.is_some() {
                PRECISION_ESTIMATED
            } else {
                PRECISION_NONE
            };

            let request_id = match prompt_id.as_deref() {
                Some(pid) => format!("grok:prompt:{pid}:{}", rec.model),
                None => format!("grok:{session_id}:t{turn_idx}:{}", rec.model),
            };

            out.push(ParsedRequestEvent {
                request_id,
                provider: PROVIDER_GROK,
                source: PROVIDER_GROK,
                model: rec.model,
                ts_ms: ts,
                input_tokens: rec.input_tokens,
                cached_input_tokens: rec.cached_input_tokens,
                output_tokens: rec.output_tokens,
                reasoning_tokens: rec.reasoning_tokens,
                total_tokens: rec.total_tokens,
                latency_ms: api_ms,
                ttft_ms,
                decode_ms: None,
                timing_precision,
                model_calls,
            });
        }

        last_user_ts_ms = None;
        first_agent_ts_ms = None;
    }

    out
}

// ============================================================================
// 5. Kimi Code (`wire.jsonl` native `llmFirstTokenLatencyMs` + `llmStreamDurationMs`)
// ============================================================================

fn normalize_kimi_model(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix("kimi-code/").unwrap_or(trimmed).trim();
    if stripped.is_empty() || matches!(stripped, "agent-loop" | "unknown") {
        None
    } else {
        Some(stripped.to_string())
    }
}

fn kimi_ts_ms(v: &Value) -> Option<i64> {
    let t = v.as_f64().filter(|x| x.is_finite() && *x > 0.0)?;
    let ms = if t < 1e12 { t * 1000.0 } else { t };
    (ms < i64::MAX as f64).then_some(ms as i64)
}

#[derive(Default)]
struct KimiStepState {
    uuid: String,
    turn_step: Option<String>,
    model: Option<String>,
    request_ms: Option<i64>,
    last_part_ms: Option<i64>,
    has_tools: bool,
    step_usage_records: Vec<ParsedRequestEvent>,
    saw_appended_usage: bool,
}

#[derive(Clone)]
struct KimiStepTiming {
    latency_ms: Option<i64>,
    ttft_ms: Option<i64>,
    decode_ms: Option<i64>,
    timing_precision: &'static str,
    request_ms: Option<i64>,
    model: Option<String>,
}

fn parse_kimi_usage_fields(u: &serde_json::Map<String, Value>) -> Option<(u64, u64, u64, u64, u64, (u64, u64, u64, u64))> {
    let in_other = sane_tok(u.get("inputOther").and_then(Value::as_u64));
    let cache_w = sane_tok(u.get("inputCacheCreation").and_then(Value::as_u64));
    let cache_r = sane_tok(u.get("inputCacheRead").and_then(Value::as_u64));
    let outp = sane_tok(u.get("output").and_then(Value::as_u64));
    let reas = sane_tok(
        u.get("reasoning")
            .or_else(|| u.get("thinking"))
            .and_then(Value::as_u64),
    );
    let input_tokens = in_other.saturating_add(cache_w);
    let total_tokens = input_tokens
        .saturating_add(cache_r)
        .saturating_add(outp)
        .saturating_add(reas);
    if total_tokens == 0 {
        return None;
    }
    Some((
        input_tokens,
        cache_r,
        outp,
        reas,
        total_tokens,
        (in_other, outp, cache_r, cache_w),
    ))
}

fn parse_kimi_reader<R: BufRead>(
    mut reader: R,
    agent: &str,
    session_key: &str,
    cutoff_ms: i64,
) -> Vec<ParsedRequestEvent> {
    let mut out = Vec::new();
    let mut buf = Vec::new();
    let mut step: Option<KimiStepState> = None;
    let mut usage_models: HashMap<(u64, u64, u64, u64), VecDeque<Option<String>>> = HashMap::new();
    let mut last_seen_model = "kimi".to_string();
    let mut timings_by_msg_id: HashMap<String, KimiStepTiming> = HashMap::new();
    let mut emitted_msg_ids: HashSet<String> = HashSet::new();
    let mut appended_events: Vec<(Option<String>, ParsedRequestEvent)> = Vec::new();
    let mut seq: u64 = 0;
    let is_main = agent == "main";

    let flush_step_usage = |st_opt: Option<KimiStepState>, out: &mut Vec<ParsedRequestEvent>| {
        if let Some(st) = st_opt {
            if !st.saw_appended_usage {
                out.extend(st.step_usage_records);
            }
        }
    };

    while let Some(ok_len) = read_capped_line(&mut reader, &mut buf) {
        if !ok_len {
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        if !line.contains("\"step.end\"")
            && !line.contains("\"usage.record\"")
            && !line.contains("\"llm.request\"")
            && !line.contains("\"step.begin\"")
            && !line.contains("\"tool.call\"")
            && !line.contains("\"content.part\"")
            && !line.contains("\"agent.")
            && !line.contains("\"human.agent.")
        {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if record
            .get("agentId")
            .and_then(Value::as_str)
            .is_some_and(|id| id != agent)
        {
            continue;
        }
        let rtype = record.get("type").and_then(Value::as_str).unwrap_or("");
        match rtype {
            "agent.switched" | "agent.turn.started" => {
                flush_step_usage(step.take(), &mut out);
                usage_models.clear();
            }
            "agent.message.appended" | "human.agent.message.appended" if is_main => {
                if record
                    .pointer("/message/message/role")
                    .and_then(Value::as_str)
                    != Some("assistant")
                {
                    continue;
                }
                let Some(meta) = record.pointer("/message/meta") else {
                    continue;
                };
                let Some(usage) = meta.get("usage").and_then(Value::as_object) else {
                    continue;
                };
                let Some((input_tokens, cache_r, outp, reas, total_tokens, _ukey)) =
                    parse_kimi_usage_fields(usage)
                else {
                    continue;
                };
                let Some(ts) = kimi_ts_ms(&record["time"]) else {
                    continue;
                };
                let model = meta
                    .pointer("/model/model")
                    .or_else(|| meta.get("model"))
                    .and_then(Value::as_str)
                    .and_then(normalize_kimi_model)
                    .unwrap_or_else(|| last_seen_model.clone());
                let msg_id = meta
                    .get("messageId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if let Some(st) = step.as_mut() {
                    st.saw_appended_usage = true;
                    st.step_usage_records.clear();
                }
                seq += 1;
                let request_id = match msg_id.as_deref() {
                    Some(mid) => format!("kimi:{agent}:{mid}"),
                    None => format!("kimi:{session_key}:{agent}:app:{seq}:{ts}"),
                };
                appended_events.push((
                    msg_id,
                    ParsedRequestEvent {
                        request_id,
                        provider: PROVIDER_KIMI,
                        source: PROVIDER_KIMI,
                        model,
                        ts_ms: ts,
                        input_tokens,
                        cached_input_tokens: cache_r,
                        output_tokens: outp,
                        reasoning_tokens: reas,
                        total_tokens,
                        latency_ms: None,
                        ttft_ms: None,
                        decode_ms: None,
                        timing_precision: PRECISION_NONE,
                        model_calls: 1,
                    },
                ));
            }
            "usage.record" => {
                let model_opt = record
                    .get("model")
                    .and_then(Value::as_str)
                    .and_then(normalize_kimi_model);
                if let Some(ref m) = model_opt {
                    last_seen_model = m.clone();
                }
                if let Some(u) = record.get("usage").and_then(Value::as_object) {
                    if let Some((input_tokens, cache_r, outp, reas, total_tokens, ukey)) =
                        parse_kimi_usage_fields(u)
                    {
                        usage_models
                            .entry(ukey)
                            .or_default()
                            .push_back(model_opt.clone());

                        if let Some(ts) = kimi_ts_ms(&record["time"]) {
                            if ts >= cutoff_ms {
                                seq += 1;
                                let ev = ParsedRequestEvent {
                                    request_id: format!("kimi:{session_key}:{agent}:ur:{seq}:{ts}"),
                                    provider: PROVIDER_KIMI,
                                    source: PROVIDER_KIMI,
                                    model: model_opt.unwrap_or_else(|| last_seen_model.clone()),
                                    ts_ms: ts,
                                    input_tokens,
                                    cached_input_tokens: cache_r,
                                    output_tokens: outp,
                                    reasoning_tokens: reas,
                                    total_tokens,
                                    latency_ms: None,
                                    ttft_ms: None,
                                    decode_ms: None,
                                    timing_precision: PRECISION_NONE,
                                    model_calls: 1,
                                };
                                if let Some(st) = step.as_mut() {
                                    st.step_usage_records.push(ev);
                                } else {
                                    // Legacy wire format without step.begin/step.end wrappers: retain directly.
                                    out.push(ev);
                                }
                            }
                        }
                    }
                }
            }
            "llm.request" => {
                if record
                    .get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(|k| k != "loop")
                {
                    continue;
                }
                if let Some(st) = step.as_mut() {
                    if let (Some(exp), Some(act)) = (
                        st.turn_step.as_deref(),
                        record.get("turnStep").and_then(Value::as_str),
                    ) {
                        if exp != act {
                            continue;
                        }
                    }
                    st.model = record
                        .get("model")
                        .and_then(Value::as_str)
                        .and_then(normalize_kimi_model);
                    if let Some(ref m) = st.model {
                        last_seen_model = m.clone();
                    }
                    st.request_ms = kimi_ts_ms(&record["time"]);
                    st.last_part_ms = None;
                    st.has_tools = false;
                }
            }
            "context.append_loop_event" => {
                let ev = &record["event"];
                match ev.get("type").and_then(Value::as_str) {
                    Some("step.begin") => {
                        flush_step_usage(step.take(), &mut out);
                        usage_models.clear();
                        step = ev.get("uuid").and_then(Value::as_str).map(|uuid| KimiStepState {
                            uuid: uuid.to_string(),
                            turn_step: ev
                                .get("turnId")
                                .and_then(Value::as_str)
                                .zip(ev.get("step").and_then(Value::as_u64))
                                .map(|(t, s)| format!("{t}.{s}")),
                            ..Default::default()
                        });
                    }
                    Some("content.part" | "tool.call") => {
                        if let Some(st) = step.as_mut() {
                            if ev.get("stepUuid").and_then(Value::as_str) != Some(st.uuid.as_str()) {
                                continue;
                            }
                            if ev["type"] == "tool.call" {
                                st.has_tools = true;
                            } else if let Some(ts) = kimi_ts_ms(&record["time"]) {
                                st.last_part_ms = st.last_part_ms.max(Some(ts));
                            }
                        }
                    }
                    Some("step.end") => {
                        if step
                            .as_ref()
                            .is_some_and(|st| ev.get("uuid").and_then(Value::as_str) != Some(st.uuid.as_str()))
                        {
                            continue;
                        }
                        let st = step.take().unwrap_or_default();
                        let mut step_models = std::mem::take(&mut usage_models);

                        let native_ttft = clamp_duration_f64(&ev["llmFirstTokenLatencyMs"]);
                        let native_stream = clamp_duration_f64(&ev["llmStreamDurationMs"]);
                        let (latency_ms, ttft_ms, decode_ms, timing_precision) =
                            match (native_ttft, native_stream) {
                                (Some(first), Some(stream))
                                    if first + stream >= MIN_PLAUSIBLE_LATENCY_MS
                                        && first + stream <= MAX_PLAUSIBLE_LATENCY_MS =>
                                {
                                    if stream > 0 {
                                        (
                                            Some(first + stream),
                                            Some(first),
                                            Some(stream),
                                            PRECISION_EXACT,
                                        )
                                    } else {
                                        (Some(first), None, None, PRECISION_EXACT)
                                    }
                                }
                                _ => {
                                    let end_ms = st.last_part_ms.or_else(|| {
                                        (!st.has_tools).then(|| kimi_ts_ms(&record["time"])).flatten()
                                    });
                                    let est_lat = st
                                        .request_ms
                                        .zip(end_ms)
                                        .and_then(|(s, e)| clamp_latency(s, e, MAX_PLAUSIBLE_LATENCY_MS));
                                    let est_ttft = native_ttft
                                        .zip(est_lat)
                                        .and_then(|(f, lat)| (f > 0 && f <= lat).then_some(f));
                                    let prec = if est_lat.is_some() {
                                        PRECISION_ESTIMATED
                                    } else {
                                        PRECISION_NONE
                                    };
                                    (est_lat, est_ttft, None, prec)
                                }
                            };

                        let msg_id_opt = ev
                            .get("messageId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);

                        if let Some(ref mid) = msg_id_opt {
                            timings_by_msg_id.insert(
                                mid.clone(),
                                KimiStepTiming {
                                    latency_ms,
                                    ttft_ms,
                                    decode_ms,
                                    timing_precision,
                                    request_ms: st.request_ms,
                                    model: st.model.clone(),
                                },
                            );
                        }

                        let Some(usage) = ev.get("usage").and_then(Value::as_object) else {
                            // `step.end` carried native timing without embedded usage (e.g. older Kimi
                            // main-agent wire): enrich buffered usage.record if not already covered by
                            // `agent.message.appended`, and always preserve timing for post-pass join.
                            if !st.saw_appended_usage && !st.step_usage_records.is_empty() {
                                let mut recs = st.step_usage_records;
                                if recs.len() == 1 {
                                    let rec = &mut recs[0];
                                    if let Some(ref mid) = msg_id_opt {
                                        rec.request_id = format!("kimi:{agent}:{mid}");
                                        emitted_msg_ids.insert(mid.clone());
                                    }
                                    if let Some(ref m) = st.model {
                                        rec.model = m.clone();
                                    }
                                    rec.latency_ms = latency_ms;
                                    rec.ttft_ms = ttft_ms;
                                    rec.decode_ms = decode_ms;
                                    rec.timing_precision = timing_precision;
                                    if let (Some(start), Some(lat)) = (st.request_ms, latency_ms) {
                                        rec.ts_ms = start.saturating_add(lat).min(rec.ts_ms);
                                    }
                                }
                                out.extend(recs);
                            }
                            continue;
                        };

                        let Some((input_tokens, cache_r, outp, reas, total_tokens, ukey)) =
                            parse_kimi_usage_fields(usage)
                        else {
                            continue;
                        };

                        let matched_model = step_models
                            .get_mut(&ukey)
                            .and_then(VecDeque::pop_front)
                            .flatten();
                        let model = st
                            .model
                            .or(matched_model)
                            .unwrap_or_else(|| last_seen_model.clone());

                        let Some(committed_ms) = kimi_ts_ms(&record["time"]) else {
                            continue;
                        };
                        let ts_ms = match (st.request_ms, latency_ms) {
                            (Some(start), Some(lat)) => start.saturating_add(lat).min(committed_ms),
                            _ => committed_ms,
                        };
                        if ts_ms < cutoff_ms {
                            continue;
                        }

                        let request_id = match msg_id_opt {
                            Some(mid) => {
                                emitted_msg_ids.insert(mid.clone());
                                format!("kimi:{agent}:{mid}")
                            }
                            None => {
                                seq += 1;
                                format!("kimi:{session_key}:{agent}:step:{seq}:{ts_ms}")
                            }
                        };

                        out.push(ParsedRequestEvent {
                            request_id,
                            provider: PROVIDER_KIMI,
                            source: PROVIDER_KIMI,
                            model,
                            ts_ms,
                            input_tokens,
                            cached_input_tokens: cache_r,
                            output_tokens: outp,
                            reasoning_tokens: reas,
                            total_tokens,
                            latency_ms,
                            ttft_ms,
                            decode_ms,
                            timing_precision,
                            model_calls: 1,
                        });
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    flush_step_usage(step.take(), &mut out);

    // Enrich any `agent.message.appended` events with `step.end` timings (even when step.end
    // appeared after the projection) without duplicating steps already emitted via step.end usage.
    for (msg_id_opt, mut ev) in appended_events {
        if let Some(ref mid) = msg_id_opt {
            if emitted_msg_ids.contains(mid) {
                continue;
            }
            if let Some(t) = timings_by_msg_id.get(mid) {
                ev.latency_ms = t.latency_ms;
                ev.ttft_ms = t.ttft_ms;
                ev.decode_ms = t.decode_ms;
                ev.timing_precision = t.timing_precision;
                if let Some(ref m) = t.model {
                    if ev.model == "kimi" {
                        ev.model = m.clone();
                    }
                }
                if let (Some(start), Some(lat)) = (t.request_ms, t.latency_ms) {
                    ev.ts_ms = start.saturating_add(lat).min(ev.ts_ms);
                }
            }
        }
        if ev.ts_ms >= cutoff_ms {
            out.push(ev);
        }
    }

    out
}

fn parse_kimi_requests(wire_path: &Path, cutoff_ms: i64) -> Vec<ParsedRequestEvent> {
    let Ok(file) = File::open(wire_path) else {
        return Vec::new();
    };
    let agent = wire_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("main");
    let session_key = stable_hash_hex(&wire_path.to_string_lossy());
    parse_kimi_reader(
        BufReader::with_capacity(64 * 1024, file),
        agent,
        &session_key,
        cutoff_ms,
    )
}

// ============================================================================
// 6. MiniMax (`runtime-state.sqlite` native `request_duration_ms` & `decode_duration_ms`)
// ============================================================================

fn sqlite_table_columns(conn: &Connection, table: &str) -> HashSet<String> {
    let mut cols = HashSet::new();
    let sql = format!("PRAGMA table_info({table})");
    if let Ok(mut stmt) = conn.prepare(&sql) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
            for name in rows.flatten() {
                cols.insert(name);
            }
        }
    }
    cols
}

fn query_minimax_requests_conn(
    conn: &Connection,
    table_name: &str,
    cutoff_ms: i64,
) -> Result<Vec<ParsedRequestEvent>, rusqlite::Error> {
    let usage_cols = sqlite_table_columns(conn, table_name);
    if usage_cols.is_empty() {
        return Ok(Vec::new());
    }
    let id_expr = if usage_cols.contains("id") {
        "id"
    } else {
        "rowid"
    };
    let turn_expr = if usage_cols.contains("turn_id") {
        "turn_id"
    } else {
        "NULL"
    };
    let model_expr = if usage_cols.contains("model") {
        "model"
    } else {
        "NULL"
    };
    let reas_expr = if usage_cols.contains("reasoning_tokens") {
        "reasoning_tokens"
    } else {
        "0"
    };
    let cache_r_expr = if usage_cols.contains("cache_read_tokens") {
        "cache_read_tokens"
    } else {
        "0"
    };
    let cache_w_expr = if usage_cols.contains("cache_write_tokens") {
        "cache_write_tokens"
    } else {
        "0"
    };

    let usage_sql = format!(
        "SELECT {id_expr}, session_id, {turn_expr}, {model_expr}, ts,
                input_tokens, output_tokens, {reas_expr}, {cache_r_expr}, {cache_w_expr}
         FROM {table_name}
         WHERE ts >= ?1
         ORDER BY {id_expr}"
    );
    let mut usage_stmt = match conn.prepare(&usage_sql) {
        Ok(s) => s,
        Err(e) => {
            if e.to_string().to_ascii_lowercase().contains("no such table") {
                return Ok(Vec::new());
            }
            return Err(e);
        }
    };

    // Single-pass preload of assistant timing rows in range: O(N + M) instead of N correlated scans.
    struct MmTimingCandidate {
        turn_id: Option<String>,
        created_at_ms: i64,
        req_ms: Option<f64>,
        dec_ms: Option<f64>,
        model: Option<String>,
    }
    let mut timing_index: HashMap<(String, i64, i64), Vec<MmTimingCandidate>> = HashMap::new();
    let mut hist_models: HashMap<(String, i64), String> = HashMap::new();

    if table_name == "local_runtime_token_usage" {
        let msg_cols = sqlite_table_columns(conn, "local_runtime_message_rows");
        if !msg_cols.is_empty() && msg_cols.contains("data_json") && msg_cols.contains("created_at_ms")
        {
            let msg_turn_expr = if msg_cols.contains("turn_id") {
                "turn_id"
            } else {
                "NULL"
            };
            let msg_sql = format!(
                "SELECT session_id, {msg_turn_expr}, created_at_ms,
                        json_extract(data_json, '$.usage.input_tokens'),
                        json_extract(data_json, '$.usage.output_tokens'),
                        json_extract(data_json, '$.usage.request_duration_ms'),
                        json_extract(data_json, '$.usage.decode_duration_ms'),
                        json_extract(data_json, '$.model')
                 FROM local_runtime_message_rows
                 WHERE role = 'assistant'
                   AND created_at_ms >= (?1 - 10000)
                   AND json_extract(data_json, '$.usage.request_duration_ms') IS NOT NULL"
            );
            if let Ok(mut msg_stmt) = conn.prepare(&msg_sql) {
                if let Ok(mrows) = msg_stmt.query_map([cutoff_ms], |m| {
                    Ok((
                        m.get::<_, String>(0).unwrap_or_default(),
                        m.get::<_, Option<String>>(1).unwrap_or(None),
                        m.get::<_, i64>(2).unwrap_or(0),
                        m.get::<_, Option<i64>>(3).unwrap_or(None),
                        m.get::<_, Option<i64>>(4).unwrap_or(None),
                        m.get::<_, Option<f64>>(5).unwrap_or(None),
                        m.get::<_, Option<f64>>(6).unwrap_or(None),
                        m.get::<_, Option<String>>(7).unwrap_or(None),
                    ))
                }) {
                    for mr in mrows.flatten() {
                        if let (Some(in_t), Some(out_t)) = (mr.3, mr.4) {
                            timing_index
                                .entry((mr.0, in_t, out_t))
                                .or_default()
                                .push(MmTimingCandidate {
                                    turn_id: mr.1,
                                    created_at_ms: mr.2,
                                    req_ms: mr.5,
                                    dec_ms: mr.6,
                                    model: mr.7,
                                });
                        }
                    }
                }
            }
        }

        if let Ok(mut hist_stmt) = conn.prepare(
            "SELECT session_id, created_at_ms, json_extract(data_json, '$.model')
             FROM local_runtime_pi_history_rows
             WHERE role = 'assistant' AND created_at_ms >= (?1 - 10000)",
        ) {
            if let Ok(hrows) = hist_stmt.query_map([cutoff_ms], |h| {
                Ok((
                    h.get::<_, String>(0).unwrap_or_default(),
                    h.get::<_, i64>(1).unwrap_or(0),
                    h.get::<_, Option<String>>(2).unwrap_or(None),
                ))
            }) {
                for (sid, ts, m_opt) in hrows.flatten() {
                    if let Some(m) = m_opt.filter(|s| !s.trim().is_empty()) {
                        hist_models.insert((sid, ts), m);
                    }
                }
            }
        }
    }

    let rows = usage_stmt.query_map([cutoff_ms], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1).unwrap_or_default(),
            row.get::<_, Option<String>>(2).unwrap_or(None),
            row.get::<_, Option<String>>(3).unwrap_or(None),
            row.get::<_, i64>(4).unwrap_or(0),
            row.get::<_, i64>(5).unwrap_or(0),
            row.get::<_, i64>(6).unwrap_or(0),
            row.get::<_, i64>(7).unwrap_or(0),
            row.get::<_, i64>(8).unwrap_or(0),
            row.get::<_, i64>(9).unwrap_or(0),
        ))
    })?;

    let mut out = Vec::new();
    for r in rows {
        let (_id, session_id, turn_id, model_raw, ts_ms, inp, outp, reas, cache_r, cache_w) = r?;
        if ts_ms < cutoff_ms {
            continue;
        }
        let inp_u = (inp.max(0) as u64).min(MAX_SANITY_TOKENS);
        let cw_u = (cache_w.max(0) as u64).min(MAX_SANITY_TOKENS);
        let cr_u = (cache_r.max(0) as u64).min(MAX_SANITY_TOKENS);
        let out_u = (outp.max(0) as u64).min(MAX_SANITY_TOKENS);
        let reas_u = (reas.max(0) as u64).min(MAX_SANITY_TOKENS);
        let input_tokens = inp_u.saturating_add(cw_u);
        let total_tokens = input_tokens
            .saturating_add(cr_u)
            .saturating_add(out_u)
            .saturating_add(reas_u);
        if total_tokens == 0 {
            continue;
        }

        let mut msg_model: Option<String> = None;
        let mut req_ms: Option<f64> = None;
        let mut dec_ms: Option<f64> = None;
        if let Some(cands) = timing_index.get(&(session_id.clone(), inp, outp)) {
            let best = cands
                .iter()
                .filter(|c| {
                    c.created_at_ms >= ts_ms - 5000
                        && c.created_at_ms <= ts_ms + 5000
                        && match (turn_id.as_deref(), c.turn_id.as_deref()) {
                            (Some(tid), Some(ctid)) => tid == ctid,
                            _ => true,
                        }
                })
                .min_by_key(|c| (c.created_at_ms - ts_ms).abs());
            if let Some(hit) = best {
                req_ms = hit.req_ms;
                dec_ms = hit.dec_ms;
                msg_model = hit.model.clone();
            }
        }

        let model_opt = model_raw
            .or(msg_model)
            .or_else(|| hist_models.get(&(session_id.clone(), ts_ms)).cloned());
        let model = minimax_quota::normalize_minimax_model(model_opt.as_deref());

        let (latency_ms, ttft_ms, decode_ms, timing_precision) = match req_ms {
            Some(r)
                if r.is_finite()
                    && r >= MIN_PLAUSIBLE_LATENCY_MS as f64
                    && r <= MAX_PLAUSIBLE_LATENCY_MS as f64 =>
            {
                let lat = r.round() as i64;
                match dec_ms {
                    Some(d) if d.is_finite() && d > 0.0 && d <= r => {
                        let dec = d.round() as i64;
                        if dec > 0 {
                            let ttft = (r - d).round().max(0.0) as i64;
                            (Some(lat), Some(ttft), Some(dec), PRECISION_EXACT)
                        } else {
                            (Some(lat), None, None, PRECISION_EXACT)
                        }
                    }
                    Some(d) if d.is_finite() && d == 0.0 => {
                        (Some(lat), None, None, PRECISION_EXACT)
                    }
                    _ => (Some(lat), None, None, PRECISION_ESTIMATED),
                }
            }
            _ => (None, None, None, PRECISION_NONE),
        };

        // Shared dedup key across v2 runtime-state.sqlite and legacy sqlite.db (mirrors minimax_quota.rs).
        let request_id = format!(
            "minimax:{}:{}:{}:{}:{}",
            session_id,
            turn_id.as_deref().unwrap_or(""),
            ts_ms,
            inp,
            outp
        );

        out.push(ParsedRequestEvent {
            request_id,
            provider: PROVIDER_MINIMAX,
            source: PROVIDER_MINIMAX,
            model,
            ts_ms,
            input_tokens,
            cached_input_tokens: cr_u,
            output_tokens: out_u,
            reasoning_tokens: reas_u,
            total_tokens,
            latency_ms,
            ttft_ms,
            decode_ms,
            timing_precision,
            model_calls: 1,
        });
    }
    Ok(out)
}

fn parse_minimax_db_requests(
    db_path: &Path,
    wal_path: &Path,
    table_name: &str,
    cutoff_ms: i64,
) -> (Vec<ParsedRequestEvent>, bool) {
    let Some((conn, is_immutable)) = open_ro_sqlite_safe(db_path, wal_path) else {
        return (Vec::new(), false);
    };
    match query_minimax_requests_conn(&conn, table_name, cutoff_ms) {
        Ok(events) => (events, true),
        Err(_) if is_immutable => {
            drop(conn);
            let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            if let Ok(normal) = Connection::open_with_flags(db_path, flags) {
                let _ = normal.busy_timeout(Duration::from_millis(250));
                if let Ok(events) = query_minimax_requests_conn(&normal, table_name, cutoff_ms) {
                    return (events, true);
                }
            }
            (Vec::new(), false)
        }
        Err(_) => (Vec::new(), false),
    }
}

// ============================================================================
// 7. CodeBuddy (reuses codebuddy_quota parser & messageId dedup; no native timing)
// ============================================================================

fn parse_codebuddy_reader<R: BufRead>(
    mut reader: R,
    file_tag: &str,
    cutoff_ms: i64,
) -> Vec<ParsedRequestEvent> {
    let mut buf = Vec::new();
    let mut keyed: HashMap<String, (i64, codebuddy_quota::CodebuddyUsageRecord)> = HashMap::new();
    let mut key_order: Vec<String> = Vec::new();
    let mut unkeyed: Vec<(String, i64, codebuddy_quota::CodebuddyUsageRecord)> = Vec::new();
    let mut seq: u64 = 0;

    while let Some(ok_len) = read_capped_line(&mut reader, &mut buf) {
        if !ok_len {
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        let Some((msg_id, ts_ms, rec)) = codebuddy_quota::parse_codebuddy_line_with_ts(line, cutoff_ms)
        else {
            continue;
        };

        if let Some(mid) = msg_id {
            match keyed.get_mut(&mid) {
                Some((existing_ts, existing_rec)) => {
                    if codebuddy_quota::codebuddy_record_wins(&rec, existing_rec) {
                        *existing_ts = ts_ms;
                        *existing_rec = rec;
                    }
                }
                None => {
                    key_order.push(mid.clone());
                    keyed.insert(mid, (ts_ms, rec));
                }
            }
        } else {
            seq += 1;
            unkeyed.push((format!("codebuddy:{file_tag}:seq{seq}:{ts_ms}"), ts_ms, rec));
        }
    }

    let mut out = Vec::with_capacity(key_order.len() + unkeyed.len());
    for mid in key_order {
        if let Some((ts_ms, rec)) = keyed.remove(&mid) {
            out.push(ParsedRequestEvent {
                request_id: format!("codebuddy:msg:{mid}"),
                provider: PROVIDER_CODEBUDDY,
                source: PROVIDER_CODEBUDDY,
                model: rec.model,
                ts_ms,
                input_tokens: rec.input_tokens,
                cached_input_tokens: rec.cached_input_tokens,
                output_tokens: rec.output_tokens,
                reasoning_tokens: rec.reasoning_tokens,
                total_tokens: rec.total_tokens,
                latency_ms: None,
                ttft_ms: None,
                decode_ms: None,
                timing_precision: PRECISION_NONE,
                model_calls: 1,
            });
        }
    }
    for (request_id, ts_ms, rec) in unkeyed {
        out.push(ParsedRequestEvent {
            request_id,
            provider: PROVIDER_CODEBUDDY,
            source: PROVIDER_CODEBUDDY,
            model: rec.model,
            ts_ms,
            input_tokens: rec.input_tokens,
            cached_input_tokens: rec.cached_input_tokens,
            output_tokens: rec.output_tokens,
            reasoning_tokens: rec.reasoning_tokens,
            total_tokens: rec.total_tokens,
            latency_ms: None,
            ttft_ms: None,
            decode_ms: None,
            timing_precision: PRECISION_NONE,
            model_calls: 1,
        });
    }
    out
}

fn parse_codebuddy_requests(path: &Path, cutoff_ms: i64) -> Vec<ParsedRequestEvent> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let tag = stable_hash_hex(&path.to_string_lossy());
    parse_codebuddy_reader(BufReader::with_capacity(64 * 1024, file), &tag, cutoff_ms)
}

// ============================================================================
// 8. Qoder & Qoder CN (reuses qoder_quota parser & migration ledger)
// ============================================================================

fn parse_qoder_requests(
    path: &Path,
    cutoff_ms: i64,
    ledger: &qoder_quota::QoderMigrationLedger,
) -> Vec<ParsedRequestEvent> {
    let tag = stable_hash_hex(&path.to_string_lossy());
    let parsed = qoder_quota::parse_qoder_jsonl_file_with_ts(path, None, Some(cutoff_ms), ledger);
    let mut seq = 0u64;
    parsed
        .into_iter()
        .map(|(msg_id, ts_ms, rec)| {
            seq += 1;
            let request_id = match msg_id {
                Some(mid) => format!("qoder:msg:{mid}"),
                None => format!("qoder:{tag}:seq{seq}:{ts_ms}"),
            };
            ParsedRequestEvent {
                request_id,
                provider: PROVIDER_QODER,
                source: PROVIDER_QODER,
                model: rec.model,
                ts_ms,
                input_tokens: rec.input_tokens,
                cached_input_tokens: rec.cached_input_tokens,
                output_tokens: rec.output_tokens,
                reasoning_tokens: rec.reasoning_tokens,
                total_tokens: rec.total_tokens,
                latency_ms: None,
                ttft_ms: None,
                decode_ms: None,
                timing_precision: PRECISION_NONE,
                model_calls: 1,
            }
        })
        .collect()
}

// ============================================================================
// 9. TRAE CLI (reuses codex-rs rollout timing & token parser)
// ============================================================================

fn parse_trae_requests(path: &Path, cutoff_ms: i64) -> Vec<ParsedRequestEvent> {
    let mut events = parse_codex_requests(path, cutoff_ms);
    for ev in &mut events {
        ev.provider = PROVIDER_TRAE;
        ev.source = PROVIDER_TRAE;
        if let Some(rest) = ev.request_id.strip_prefix("codex:") {
            ev.request_id = format!("trae:{rest}");
        } else {
            ev.request_id = format!("trae:{}", ev.request_id);
        }
        if ev.model == "codex" || ev.model == "codex-unknown" {
            ev.model = trae_quota::TRAE_DEFAULT_MODEL.to_string();
        }
    }
    events
}

// ============================================================================
// 10. Command Code (reuses commandcode_quota v3 active-branch parser)
// ============================================================================

fn parse_commandcode_requests(path: &Path, cutoff_ms: i64) -> Vec<ParsedRequestEvent> {
    let tag = stable_hash_hex(&path.to_string_lossy());
    let parsed = commandcode_quota::parse_commandcode_jsonl_file_with_ts(path, None, Some(cutoff_ms));
    let mut seq = 0u64;
    parsed
        .into_iter()
        .map(|(dedup_id, ts_ms, rec)| {
            seq += 1;
            let request_id = match dedup_id {
                Some(id) => format!("commandcode:entry:{id}"),
                None => format!("commandcode:{tag}:seq{seq}:{ts_ms}"),
            };
            ParsedRequestEvent {
                request_id,
                provider: PROVIDER_COMMANDCODE,
                source: PROVIDER_COMMANDCODE,
                model: rec.model,
                ts_ms,
                input_tokens: rec.input_tokens,
                cached_input_tokens: rec.cached_input_tokens,
                output_tokens: rec.output_tokens,
                reasoning_tokens: rec.reasoning_tokens,
                total_tokens: rec.total_tokens,
                latency_ms: None,
                ttft_ms: None,
                decode_ms: None,
                timing_precision: PRECISION_NONE,
                model_calls: 1,
            }
        })
        .collect()
}

// ============================================================================
// Query & Aggregation Engine
// ============================================================================

#[allow(dead_code)]
#[derive(Debug, Clone)]
struct DbRow {
    request_id: String,
    provider: String,
    source: String,
    model: String,
    ts_ms: i64,
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
    total_tokens: u64,
    latency_ms: Option<u64>,
    ttft_ms: Option<u64>,
    decode_ms: Option<u64>,
    timing_precision: String,
    model_calls: u32,
}

fn normalize_speed_mode(raw: Option<&str>) -> &'static str {
    match raw.unwrap_or(SPEED_MODE_E2E).trim().to_ascii_lowercase().as_str() {
        "decode" | "stream" | "streaming" => SPEED_MODE_DECODE,
        _ => SPEED_MODE_E2E,
    }
}

fn slow_speed_threshold_for_mode(speed_mode: &str) -> f64 {
    if speed_mode == SPEED_MODE_DECODE {
        60.0
    } else {
        35.0
    }
}

/// Pure native streaming decode speed `(tps, decode_ms)`.
/// Never falls back to TTFT-inclusive `latency_ms`.
fn compute_decode_sample(
    gen_tokens: u64,
    timing_precision: &str,
    decode_ms: Option<u64>,
    latency_ms: Option<u64>,
) -> Option<(f64, u64)> {
    if timing_precision != PRECISION_EXACT {
        return None;
    }
    let dec = decode_ms?;
    if gen_tokens < EXACT_SPEED_MIN_GEN_TOKENS || dec < EXACT_SPEED_MIN_DECODE_MS {
        return None;
    }
    let tps = (gen_tokens as f64 * 1000.0) / dec as f64;
    let collapsed_tail = latency_ms.is_some_and(|lat| {
        lat > 0
            && (dec as f64 / lat as f64) < EXACT_COLLAPSE_MIN_DECODE_RATIO
            && tps > EXACT_COLLAPSE_MAX_TPS
    });
    if tps.is_finite() && tps > 0.0 && tps <= SPEED_MAX_TPS && !collapsed_tail {
        Some((tps, dec))
    } else {
        None
    }
}

/// Unified end-to-end throughput `(tps, latency_ms, is_native_timing)`.
/// Uses total request duration (incl. TTFT) identically across all CLIs.
fn compute_e2e_sample(
    gen_tokens: u64,
    timing_precision: &str,
    latency_ms: Option<u64>,
) -> Option<(f64, u64, bool)> {
    if timing_precision != PRECISION_EXACT && timing_precision != PRECISION_ESTIMATED {
        return None;
    }
    let lat = latency_ms?;
    if gen_tokens < E2E_SPEED_MIN_GEN_TOKENS || lat < E2E_SPEED_MIN_LATENCY_MS {
        return None;
    }
    let tps = (gen_tokens as f64 * 1000.0) / lat as f64;
    if !tps.is_finite() || tps <= 0.0 || tps > SPEED_MAX_TPS {
        return None;
    }
    Some((tps, lat, timing_precision == PRECISION_EXACT))
}

fn compute_speed_sample_for_mode(
    speed_mode: &str,
    gen_tokens: u64,
    timing_precision: &str,
    decode_ms: Option<u64>,
    latency_ms: Option<u64>,
) -> Option<(f64, u64, bool)> {
    if speed_mode == SPEED_MODE_DECODE {
        compute_decode_sample(gen_tokens, timing_precision, decode_ms, latency_ms)
            .map(|(tps, dec)| (tps, dec, true))
    } else {
        compute_e2e_sample(gen_tokens, timing_precision, latency_ms)
    }
}

#[allow(clippy::too_many_arguments)]
fn row_matches_preset(
    preset: Option<&str>,
    speed_mode: &str,
    input_tokens: u64,
    cached_input_tokens: u64,
    gen_tokens: u64,
    latency_ms: Option<u64>,
    ttft_ms: Option<u64>,
    decode_ms: Option<u64>,
    timing_precision: &str,
) -> bool {
    match preset {
        None => true,
        Some("slow_ttft") => ttft_ms.is_some_and(|v| v >= 3_000),
        Some("slow_speed") => {
            let threshold = slow_speed_threshold_for_mode(speed_mode);
            compute_speed_sample_for_mode(
                speed_mode,
                gen_tokens,
                timing_precision,
                decode_ms,
                latency_ms,
            )
            .is_some_and(|(tps, _, _)| tps < threshold)
        }
        Some("large_output") => gen_tokens >= 4_000,
        Some("low_cache") => {
            let denom = input_tokens.saturating_add(cached_input_tokens);
            denom > 0 && ((cached_input_tokens as f64 * 100.0) / denom as f64) < 50.0
        }
        Some(_) => true,
    }
}

#[allow(dead_code)]
impl DbRow {
    fn gen_tokens(&self) -> u64 {
        self.output_tokens.saturating_add(self.reasoning_tokens)
    }

    fn speed_sample_for_mode(&self, speed_mode: &str) -> Option<(f64, u64, bool)> {
        compute_speed_sample_for_mode(
            speed_mode,
            self.gen_tokens(),
            &self.timing_precision,
            self.decode_ms,
            self.latency_ms,
        )
    }

    fn cache_hit_rate(&self) -> Option<f64> {
        let denom = self.input_tokens.saturating_add(self.cached_input_tokens);
        if denom == 0 {
            None
        } else {
            Some((self.cached_input_tokens as f64 / denom as f64) * 100.0)
        }
    }
}

fn percentile_u64(values: &mut [u64], pct: f64) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let n = values.len();
    if n == 1 {
        return Some(values[0]);
    }
    let idx = ((n - 1) as f64 * pct).round() as usize;
    Some(values[idx.min(n - 1)])
}

fn combine_precision(exact_n: u64, est_n: u64) -> String {
    match (exact_n > 0, est_n > 0) {
        (true, false) => PRECISION_EXACT.to_string(),
        (false, true) => PRECISION_ESTIMATED.to_string(),
        (true, true) => PRECISION_MIXED.to_string(),
        (false, false) => PRECISION_NONE.to_string(),
    }
}

#[derive(Default)]
struct SpeedAccumulator {
    total_requests: u64,
    timed_requests: u64,
    total_output_tokens: u64,
    visible_output_tokens: u64,
    reasoning_tokens: u64,
    cache_read: u64,
    cacheable_input: u64,
    decode_gen_tokens: u64,
    decode_ms_sum: u64,
    decode_samples: u64,
    e2e_gen_tokens: u64,
    e2e_latency_ms_sum: u64,
    e2e_exact_samples: u64,
    e2e_est_samples: u64,
    exact_ttfts: Vec<u64>,
    est_ttfts: Vec<u64>,
    exact_latency_samples: u64,
    est_latency_samples: u64,
    latencies: Vec<u64>,
    track_recent: bool,
    recent_samples: Vec<(i64, u64, u64)>,
}

impl SpeedAccumulator {
    fn with_recent_tracking() -> Self {
        Self {
            track_recent: true,
            ..Self::default()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_fields(
        &mut self,
        ts_ms: i64,
        speed_mode: &str,
        input_tokens: u64,
        cached_input_tokens: u64,
        output_tokens: u64,
        reasoning_tokens: u64,
        latency_ms: Option<u64>,
        ttft_ms: Option<u64>,
        decode_ms: Option<u64>,
        timing_precision: &str,
    ) {
        self.total_requests += 1;
        let gen = output_tokens.saturating_add(reasoning_tokens);
        self.total_output_tokens = self.total_output_tokens.saturating_add(gen);
        self.visible_output_tokens = self.visible_output_tokens.saturating_add(output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(reasoning_tokens);
        self.cache_read = self.cache_read.saturating_add(cached_input_tokens);
        self.cacheable_input = self
            .cacheable_input
            .saturating_add(input_tokens)
            .saturating_add(cached_input_tokens);

        if let Some(lat) = latency_ms {
            if lat > 0 {
                self.timed_requests += 1;
                self.latencies.push(lat);
                if timing_precision == PRECISION_EXACT {
                    self.exact_latency_samples += 1;
                } else if timing_precision == PRECISION_ESTIMATED {
                    self.est_latency_samples += 1;
                }
            }
        }

        let dec_sample = compute_decode_sample(gen, timing_precision, decode_ms, latency_ms);
        if let Some((_, dec_dur)) = dec_sample {
            self.decode_gen_tokens = self.decode_gen_tokens.saturating_add(gen);
            self.decode_ms_sum = self.decode_ms_sum.saturating_add(dec_dur);
            self.decode_samples += 1;
        }

        let e2e_sample = compute_e2e_sample(gen, timing_precision, latency_ms);
        if let Some((_, e2e_dur, is_native)) = e2e_sample {
            self.e2e_gen_tokens = self.e2e_gen_tokens.saturating_add(gen);
            self.e2e_latency_ms_sum = self.e2e_latency_ms_sum.saturating_add(e2e_dur);
            if is_native {
                self.e2e_exact_samples += 1;
            } else {
                self.e2e_est_samples += 1;
            }
        }

        if self.track_recent {
            let active_dur = if speed_mode == SPEED_MODE_DECODE {
                dec_sample.map(|(_, d)| d)
            } else {
                e2e_sample.map(|(_, d, _)| d)
            };
            if let Some(dur_ms) = active_dur {
                self.recent_samples.push((ts_ms, gen, dur_ms));
            }
        }

        if let Some(ttft) = ttft_ms {
            if timing_precision == PRECISION_EXACT {
                self.exact_ttfts.push(ttft);
            } else if timing_precision == PRECISION_ESTIMATED {
                self.est_ttfts.push(ttft);
            }
        }
    }

    #[allow(dead_code)]
    fn push(&mut self, row: &DbRow, speed_mode: &str) {
        self.push_fields(
            row.ts_ms,
            speed_mode,
            row.input_tokens,
            row.cached_input_tokens,
            row.output_tokens,
            row.reasoning_tokens,
            row.latency_ms,
            row.ttft_ms,
            row.decode_ms,
            &row.timing_precision,
        );
    }

    fn weighted_tps(tokens: u64, ms: u64) -> Option<f64> {
        if tokens == 0 || ms == 0 {
            return None;
        }
        let tps = (tokens as f64 * 1000.0) / ms as f64;
        (tps.is_finite() && tps > 0.0).then_some(tps)
    }

    fn compute_recent_speed(
        &mut self,
        total_mode_samples: u64,
        now_ms: i64,
    ) -> (Option<f64>, u64, String) {
        if !self.track_recent || self.recent_samples.is_empty() {
            return (None, 0, String::new());
        }
        let cutoff_15m = now_ms.saturating_sub(RECENT_SPEED_WINDOW_MS);
        let mut tok_15m: u64 = 0;
        let mut dur_15m: u64 = 0;
        let mut cnt_15m: u64 = 0;
        for &(ts, tok, dur) in &self.recent_samples {
            if ts >= cutoff_15m {
                tok_15m = tok_15m.saturating_add(tok);
                dur_15m = dur_15m.saturating_add(dur);
                cnt_15m += 1;
            }
        }
        if cnt_15m > 0 && cnt_15m < total_mode_samples {
            return (Self::weighted_tps(tok_15m, dur_15m), cnt_15m, "15m".to_string());
        }
        if cnt_15m == 0 && self.recent_samples.len() > RECENT_SPEED_FALLBACK_SAMPLES {
            self.recent_samples.sort_unstable_by(|a, b| b.0.cmp(&a.0));
            let take_n = RECENT_SPEED_FALLBACK_SAMPLES.min(self.recent_samples.len());
            let mut tok_n: u64 = 0;
            let mut dur_n: u64 = 0;
            for &(_, tok, dur) in self.recent_samples.iter().take(take_n) {
                tok_n = tok_n.saturating_add(tok);
                dur_n = dur_n.saturating_add(dur);
            }
            return (
                Self::weighted_tps(tok_n, dur_n),
                take_n as u64,
                "last20".to_string(),
            );
        }
        (None, 0, String::new())
    }

    fn finish(mut self, speed_mode: &str, now_ms: i64) -> RequestMetricsSummary {
        let decode_tps = Self::weighted_tps(self.decode_gen_tokens, self.decode_ms_sum);
        let e2e_tps = Self::weighted_tps(self.e2e_gen_tokens, self.e2e_latency_ms_sum);
        let e2e_speed_samples = self.e2e_exact_samples + self.e2e_est_samples;

        let (tps, speed_samples, exact_speed_samples, estimated_speed_samples, tps_precision) =
            if speed_mode == SPEED_MODE_DECODE {
                let prec = if self.decode_samples > 0 {
                    PRECISION_EXACT.to_string()
                } else {
                    PRECISION_NONE.to_string()
                };
                (decode_tps, self.decode_samples, self.decode_samples, 0, prec)
            } else {
                let prec = combine_precision(self.e2e_exact_samples, self.e2e_est_samples);
                (
                    e2e_tps,
                    e2e_speed_samples,
                    self.e2e_exact_samples,
                    self.e2e_est_samples,
                    prec,
                )
            };

        let (recent_tps, recent_samples, recent_window) =
            self.compute_recent_speed(speed_samples, now_ms);

        let exact_ttft_samples = self.exact_ttfts.len() as u64;
        let estimated_ttft_samples = self.est_ttfts.len() as u64;
        let ttft_precision = combine_precision(exact_ttft_samples, estimated_ttft_samples);
        let exact_ttft_p50_ms = percentile_u64(&mut self.exact_ttfts, 0.50);
        let estimated_ttft_p50_ms = percentile_u64(&mut self.est_ttfts, 0.50);
        // Keep exact native TTFT and log-estimated TTFT distributions strictly separate.
        let (ttft_p50_ms, ttft_p95_ms) = if !self.exact_ttfts.is_empty() {
            (exact_ttft_p50_ms, percentile_u64(&mut self.exact_ttfts, 0.95))
        } else {
            (estimated_ttft_p50_ms, percentile_u64(&mut self.est_ttfts, 0.95))
        };
        let latency_p50_ms = percentile_u64(&mut self.latencies, 0.50);
        let latency_precision =
            combine_precision(self.exact_latency_samples, self.est_latency_samples);

        let cache_hit_rate = if self.cacheable_input > 0 {
            Some((self.cache_read as f64 / self.cacheable_input as f64) * 100.0)
        } else {
            None
        };

        RequestMetricsSummary {
            speed_mode: speed_mode.to_string(),
            total_requests: self.total_requests,
            timed_requests: self.timed_requests,
            speed_samples,
            exact_speed_samples,
            estimated_speed_samples,
            tps,
            tps_precision,
            exact_tps: decode_tps,
            estimated_tps: e2e_tps,
            decode_tps,
            decode_speed_samples: self.decode_samples,
            e2e_tps,
            e2e_speed_samples,
            recent_tps,
            recent_samples,
            recent_window,
            ttft_samples: exact_ttft_samples + estimated_ttft_samples,
            exact_ttft_samples,
            estimated_ttft_samples,
            ttft_p50_ms,
            ttft_p95_ms,
            ttft_precision,
            exact_ttft_p50_ms,
            estimated_ttft_p50_ms,
            latency_p50_ms,
            latency_precision,
            total_output_tokens: self.total_output_tokens,
            visible_output_tokens: self.visible_output_tokens,
            reasoning_tokens: self.reasoning_tokens,
            cache_hit_rate,
        }
    }
}

fn normalize_range_key(raw: Option<&str>) -> &'static str {
    match raw.unwrap_or("24h").trim().to_ascii_lowercase().as_str() {
        "today" => "today",
        "7d" | "last_7d" => "7d",
        "30d" | "last_30d" => "30d",
        _ => "24h",
    }
}

fn normalize_scope_provider(raw: Option<&str>) -> String {
    let trimmed = raw.unwrap_or("all").trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "all" {
        return "all".to_string();
    }
    if ALL_PROVIDERS.contains(&trimmed.as_str()) {
        trimmed
    } else {
        "all".to_string()
    }
}

fn range_start_ms(range: &str, now_local: DateTime<Local>) -> i64 {
    match range {
        "today" => Local
            .from_local_datetime(&now_local.date_naive().and_hms_opt(0, 0, 0).unwrap())
            .earliest()
            .map(|dt| dt.timestamp_millis())
            .unwrap_or(0),
        "24h" => (now_local - ChronoDuration::hours(24)).timestamp_millis(),
        "7d" => {
            let start_date = now_local.date_naive() - ChronoDuration::days(6);
            Local
                .from_local_datetime(&start_date.and_hms_opt(0, 0, 0).unwrap())
                .earliest()
                .map(|dt| dt.timestamp_millis())
                .unwrap_or(0)
        }
        _ => {
            let start_date = now_local.date_naive() - ChronoDuration::days(29);
            Local
                .from_local_datetime(&start_date.and_hms_opt(0, 0, 0).unwrap())
                .earliest()
                .map(|dt| dt.timestamp_millis())
                .unwrap_or(0)
        }
    }
}

#[allow(dead_code)]
fn build_empty_buckets(range: &str, now_local: DateTime<Local>) -> Vec<(String, String)> {
    match range {
        "today" => {
            let cur_hour = now_local.hour();
            (0..=cur_hour)
                .map(|h| {
                    let key = format!("{}-{:02}", now_local.format("%Y-%m-%d"), h);
                    let label = format!("{h:02}:00");
                    (key, label)
                })
                .collect()
        }
        "24h" => {
            // `[now - 24h, now]` spans 25 local clock hours whenever not on an exact top-of-hour;
            // emit every calendar hour from floor(now - 24h) through floor(now) so KPIs and chart match.
            let start_dt = now_local - ChronoDuration::hours(24);
            let start_hour = start_dt
                .with_minute(0)
                .and_then(|d| d.with_second(0))
                .and_then(|d| d.with_nanosecond(0))
                .unwrap_or(start_dt);
            let end_hour = now_local
                .with_minute(0)
                .and_then(|d| d.with_second(0))
                .and_then(|d| d.with_nanosecond(0))
                .unwrap_or(now_local);
            let mut out: Vec<(String, String)> = Vec::with_capacity(26);
            let mut cur = start_hour;
            while cur <= end_hour {
                let key = cur.format("%Y-%m-%d-%H").to_string();
                let label = cur.format("%H:00").to_string();
                if out.last().map(|(k, _)| k) != Some(&key) {
                    out.push((key, label));
                }
                cur += ChronoDuration::hours(1);
            }
            out
        }
        "7d" => {
            let today = now_local.date_naive();
            (0..7)
                .rev()
                .map(|ago| {
                    let d = today - ChronoDuration::days(ago);
                    let key = d.format("%Y-%m-%d").to_string();
                    let label = format!("{}/{}", d.month(), d.day());
                    (key, label)
                })
                .collect()
        }
        _ => {
            let today = now_local.date_naive();
            (0..30)
                .rev()
                .map(|ago| {
                    let d = today - ChronoDuration::days(ago);
                    let key = d.format("%Y-%m-%d").to_string();
                    let label = format!("{}/{}", d.month(), d.day());
                    (key, label)
                })
                .collect()
        }
    }
}

#[allow(dead_code)]
fn bucket_key_for(range: &str, ts_ms: i64) -> Option<String> {
    let dt = DateTime::<Utc>::from_timestamp_millis(ts_ms)?.with_timezone(&Local);
    Some(match range {
        "today" | "24h" => dt.format("%Y-%m-%d-%H").to_string(),
        _ => dt.format("%Y-%m-%d").to_string(),
    })
}

struct BucketWindow {
    key: String,
    label: String,
    start_ms: i64,
    end_ms: i64,
}

fn build_bucket_windows(range: &str, now_local: DateTime<Local>) -> Vec<BucketWindow> {
    match range {
        "today" => {
            let today = now_local.date_naive();
            let cur_hour = now_local.hour();
            (0..=cur_hour)
                .filter_map(|h| {
                    let dt0 = Local
                        .from_local_datetime(&today.and_hms_opt(h, 0, 0)?)
                        .earliest()?;
                    let dt1 = dt0 + ChronoDuration::hours(1);
                    Some(BucketWindow {
                        key: format!("{}-{:02}", today.format("%Y-%m-%d"), h),
                        label: format!("{h:02}:00"),
                        start_ms: dt0.timestamp_millis(),
                        end_ms: dt1.timestamp_millis(),
                    })
                })
                .collect()
        }
        "24h" => {
            let start_dt = now_local - ChronoDuration::hours(24);
            let start_hour = start_dt
                .with_minute(0)
                .and_then(|d| d.with_second(0))
                .and_then(|d| d.with_nanosecond(0))
                .unwrap_or(start_dt);
            let end_hour = now_local
                .with_minute(0)
                .and_then(|d| d.with_second(0))
                .and_then(|d| d.with_nanosecond(0))
                .unwrap_or(now_local);
            let mut out: Vec<BucketWindow> = Vec::with_capacity(26);
            let mut cur = start_hour;
            while cur <= end_hour {
                let key = cur.format("%Y-%m-%d-%H").to_string();
                let label = cur.format("%H:00").to_string();
                let next = cur + ChronoDuration::hours(1);
                if out.last().map(|w| w.key.as_str()) != Some(key.as_str()) {
                    out.push(BucketWindow {
                        key,
                        label,
                        start_ms: cur.timestamp_millis(),
                        end_ms: next.timestamp_millis(),
                    });
                }
                cur = next;
            }
            out
        }
        "7d" => {
            let today = now_local.date_naive();
            (0..7)
                .rev()
                .filter_map(|ago| {
                    let d = today - ChronoDuration::days(ago);
                    let next_d = d + ChronoDuration::days(1);
                    let dt0 = Local.from_local_datetime(&d.and_hms_opt(0, 0, 0)?).earliest()?;
                    let dt1 = Local
                        .from_local_datetime(&next_d.and_hms_opt(0, 0, 0)?)
                        .earliest()?;
                    Some(BucketWindow {
                        key: d.format("%Y-%m-%d").to_string(),
                        label: format!("{}/{}", d.month(), d.day()),
                        start_ms: dt0.timestamp_millis(),
                        end_ms: dt1.timestamp_millis(),
                    })
                })
                .collect()
        }
        _ => {
            let today = now_local.date_naive();
            (0..30)
                .rev()
                .filter_map(|ago| {
                    let d = today - ChronoDuration::days(ago);
                    let next_d = d + ChronoDuration::days(1);
                    let dt0 = Local.from_local_datetime(&d.and_hms_opt(0, 0, 0)?).earliest()?;
                    let dt1 = Local
                        .from_local_datetime(&next_d.and_hms_opt(0, 0, 0)?)
                        .earliest()?;
                    Some(BucketWindow {
                        key: d.format("%Y-%m-%d").to_string(),
                        label: format!("{}/{}", d.month(), d.day()),
                        start_ms: dt0.timestamp_millis(),
                        end_ms: dt1.timestamp_millis(),
                    })
                })
                .collect()
        }
    }
}

fn find_bucket_idx(windows: &[BucketWindow], ts_ms: i64) -> Option<usize> {
    if windows.is_empty() || ts_ms < windows[0].start_ms {
        return None;
    }
    let idx = windows.partition_point(|w| w.end_ms <= ts_ms);
    if idx < windows.len() && ts_ms >= windows[idx].start_ms && ts_ms < windows[idx].end_ms {
        Some(idx)
    } else {
        None
    }
}

fn normalize_preset_key(raw: Option<&str>) -> Option<&'static str> {
    match raw.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "slow_ttft" => Some("slow_ttft"),
        "slow_speed" => Some("slow_speed"),
        "large_output" => Some("large_output"),
        "low_cache" => Some("low_cache"),
        _ => None,
    }
}

fn parse_bucket_window_ms(range: &str, key: &str, range_start: i64) -> Option<(i64, i64)> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return None;
    }
    match range {
        "today" | "24h" => {
            // Expected "YYYY-MM-DD-HH"
            let parts: Vec<&str> = trimmed.split('-').collect();
            if parts.len() != 4 {
                return None;
            }
            let year: i32 = parts[0].parse().ok()?;
            let month: u32 = parts[1].parse().ok()?;
            let day: u32 = parts[2].parse().ok()?;
            let hour: u32 = parts[3].parse().ok()?;
            let date = chrono::NaiveDate::from_ymd_opt(year, month, day)?;
            let dt0 = Local.from_local_datetime(&date.and_hms_opt(hour, 0, 0)?).earliest()?;
            let dt1 = dt0 + ChronoDuration::hours(1);
            let s = dt0.timestamp_millis().max(range_start);
            let e = dt1.timestamp_millis();
            (e > s).then_some((s, e))
        }
        _ => {
            // Expected "YYYY-MM-DD"
            let date = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").ok()?;
            let next_d = date + ChronoDuration::days(1);
            let dt0 = Local.from_local_datetime(&date.and_hms_opt(0, 0, 0)?).earliest()?;
            let dt1 = Local
                .from_local_datetime(&next_d.and_hms_opt(0, 0, 0)?)
                .earliest()?;
            let s = dt0.timestamp_millis().max(range_start);
            let e = dt1.timestamp_millis();
            (e > s).then_some((s, e))
        }
    }
}

fn sql_speed_expr_for_mode(speed_mode: &str) -> String {
    let gen = "(output_tokens + reasoning_tokens)";
    if speed_mode == SPEED_MODE_DECODE {
        let exact_tps = format!("({gen} * 1000.0 / decode_ms)");
        let not_collapsed = format!(
            "(latency_ms IS NULL OR latency_ms <= 0 OR (CAST(decode_ms AS REAL) / latency_ms) >= {EXACT_COLLAPSE_MIN_DECODE_RATIO} OR {exact_tps} <= {EXACT_COLLAPSE_MAX_TPS})"
        );
        format!(
            "(CASE \
                WHEN timing_precision = '{PRECISION_EXACT}' AND decode_ms IS NOT NULL \
                     AND decode_ms >= {EXACT_SPEED_MIN_DECODE_MS} \
                     AND {gen} >= {EXACT_SPEED_MIN_GEN_TOKENS} \
                     AND {exact_tps} <= {SPEED_MAX_TPS} \
                     AND {not_collapsed} \
                  THEN {exact_tps} \
                ELSE NULL END)"
        )
    } else {
        let e2e_tps = format!("({gen} * 1000.0 / latency_ms)");
        format!(
            "(CASE \
                WHEN timing_precision IN ('{PRECISION_EXACT}', '{PRECISION_ESTIMATED}') \
                     AND latency_ms IS NOT NULL AND latency_ms >= {E2E_SPEED_MIN_LATENCY_MS} \
                     AND {gen} >= {E2E_SPEED_MIN_GEN_TOKENS} \
                     AND {e2e_tps} <= {SPEED_MAX_TPS} \
                  THEN {e2e_tps} \
                ELSE NULL END)"
        )
    }
}

struct RowPageResult {
    total_rows: u64,
    rows: Vec<RequestLogRow>,
    page: usize,
    has_more: bool,
    next_cursor_ts_ms: Option<i64>,
    next_cursor_request_id: Option<String>,
}

struct SliceFilter<'a> {
    provider_scope: &'a str,
    hidden_providers: &'a [String],
    row_start_ms: i64,
    row_end_ms: Option<i64>,
    model_filter: Option<&'a str>,
    source_filter: Option<&'a str>,
    preset: Option<&'a str>,
    speed_mode: &'a str,
}

fn build_slice_where(filter: &SliceFilter<'_>) -> (String, Vec<rusqlite::types::Value>, String) {
    use rusqlite::types::Value as SqlVal;

    let mut clauses: Vec<String> = Vec::new();
    let mut base_params: Vec<SqlVal> = Vec::new();

    if filter.provider_scope != "all" {
        clauses.push("provider = ?".to_string());
        base_params.push(SqlVal::Text(filter.provider_scope.to_string()));
    } else if !filter.hidden_providers.is_empty() {
        let mut clean_hidden: Vec<String> = filter
            .hidden_providers
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        clean_hidden.sort();
        clean_hidden.dedup();
        if !clean_hidden.is_empty() {
            let placeholders = vec!["?"; clean_hidden.len()].join(",");
            clauses.push(format!("provider NOT IN ({placeholders})"));
            for h in clean_hidden {
                base_params.push(SqlVal::Text(h));
            }
        }
    }

    clauses.push("ts_ms >= ?".to_string());
    base_params.push(SqlVal::Integer(filter.row_start_ms));

    if let Some(end_ms) = filter.row_end_ms {
        clauses.push("ts_ms < ?".to_string());
        base_params.push(SqlVal::Integer(end_ms));
    }

    if let Some(m) = filter.model_filter {
        clauses.push("model = ?".to_string());
        base_params.push(SqlVal::Text(m.to_string()));
    }
    if let Some(s) = filter.source_filter {
        clauses.push("LOWER(source) = ?".to_string());
        base_params.push(SqlVal::Text(s.to_string()));
    }

    let speed_expr = sql_speed_expr_for_mode(filter.speed_mode);

    if let Some(p) = filter.preset {
        match p {
            "slow_ttft" => {
                clauses.push("ttft_ms IS NOT NULL AND ttft_ms >= 3000".to_string());
            }
            "slow_speed" => {
                let threshold = slow_speed_threshold_for_mode(filter.speed_mode);
                clauses.push(format!(
                    "{speed_expr} IS NOT NULL AND {speed_expr} < {threshold}"
                ));
            }
            "large_output" => {
                clauses.push("(output_tokens + reasoning_tokens) >= 4000".to_string());
            }
            "low_cache" => {
                clauses.push(
                    "(input_tokens + cached_input_tokens) > 0 \
                     AND (cached_input_tokens * 100.0 / (input_tokens + cached_input_tokens)) < 50.0"
                        .to_string(),
                );
            }
            _ => {}
        }
    }

    (clauses.join(" AND "), base_params, speed_expr)
}

fn query_summary_slice_from_conn(
    conn: &Connection,
    filter: &SliceFilter<'_>,
    now_ms: i64,
) -> Result<RequestMetricsSummary, String> {
    let (where_sql, params_vec, _) = build_slice_where(filter);
    let sql = format!(
        "SELECT ts_ms, input_tokens, cached_input_tokens, output_tokens, reasoning_tokens,
                latency_ms, ttft_ms, decode_ms, timing_precision
         FROM request_events
         WHERE {where_sql}"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("Failed preparing slice summary query: {e}"))?;
    let mut rows_cursor = stmt
        .query(rusqlite::params_from_iter(params_vec.iter()))
        .map_err(|e| format!("Failed querying slice summary rows: {e}"))?;

    let mut acc = SpeedAccumulator::with_recent_tracking();
    while let Some(r) = rows_cursor
        .next()
        .map_err(|e| format!("Failed iterating slice summary rows: {e}"))?
    {
        let ts_ms = r.get::<_, i64>(0).unwrap_or(0);
        let input_tokens = r.get::<_, i64>(1).unwrap_or(0).max(0) as u64;
        let cached_input_tokens = r.get::<_, i64>(2).unwrap_or(0).max(0) as u64;
        let output_tokens = r.get::<_, i64>(3).unwrap_or(0).max(0) as u64;
        let reasoning_tokens = r.get::<_, i64>(4).unwrap_or(0).max(0) as u64;
        let latency_ms = r
            .get::<_, Option<i64>>(5)
            .ok()
            .flatten()
            .filter(|&v| v > 0)
            .map(|v| v as u64);
        let ttft_ms = r
            .get::<_, Option<i64>>(6)
            .ok()
            .flatten()
            .filter(|&v| v >= 0)
            .map(|v| v as u64);
        let decode_ms = r
            .get::<_, Option<i64>>(7)
            .ok()
            .flatten()
            .filter(|&v| v > 0)
            .map(|v| v as u64);
        let prec = r
            .get_ref(8)
            .ok()
            .and_then(|v| v.as_str().ok())
            .unwrap_or(PRECISION_NONE);

        acc.push_fields(
            ts_ms,
            filter.speed_mode,
            input_tokens,
            cached_input_tokens,
            output_tokens,
            reasoning_tokens,
            latency_ms,
            ttft_ms,
            decode_ms,
            prec,
        );
    }
    Ok(acc.finish(filter.speed_mode, now_ms))
}

#[allow(clippy::too_many_arguments)]
fn query_rows_page_from_conn(
    conn: &Connection,
    filter: &SliceFilter<'_>,
    sort_by: &str,
    asc: bool,
    page_size: usize,
    req_page: Option<usize>,
    req_offset: Option<usize>,
    cursor_ts_ms: Option<i64>,
    cursor_request_id: Option<&str>,
) -> Result<RowPageResult, String> {
    use rusqlite::types::Value as SqlVal;

    let (where_sql, base_params, speed_expr) = build_slice_where(filter);
    let count_sql = format!("SELECT COUNT(*) FROM request_events WHERE {where_sql}");
    let total_rows: u64 = conn
        .query_row(
            &count_sql,
            rusqlite::params_from_iter(base_params.iter()),
            |r| r.get::<_, i64>(0),
        )
        .map_err(|e| format!("Failed counting filtered request rows: {e}"))?
        .max(0) as u64;

    if page_size == 0 || total_rows == 0 {
        return Ok(RowPageResult {
            total_rows,
            rows: Vec::new(),
            page: 0,
            has_more: false,
            next_cursor_ts_ms: None,
            next_cursor_request_id: None,
        });
    }

    let mut row_params = base_params;
    let mut row_where = where_sql;
    let use_keyset = sort_by == "time" && cursor_ts_ms.is_some();
    let dir = if asc { "ASC" } else { "DESC" };

    let effective_page;
    let effective_offset;

    if use_keyset {
        let c_ts = cursor_ts_ms.unwrap();
        let c_id = cursor_request_id.unwrap_or("");
        if asc {
            row_where.push_str(" AND (ts_ms > ? OR (ts_ms = ? AND request_id > ?))");
        } else {
            row_where.push_str(" AND (ts_ms < ? OR (ts_ms = ? AND request_id < ?))");
        }
        row_params.push(SqlVal::Integer(c_ts));
        row_params.push(SqlVal::Integer(c_ts));
        row_params.push(SqlVal::Text(c_id.to_string()));
        effective_page = 0;
        effective_offset = 0;
    } else if let Some(off) = req_offset {
        effective_offset = off;
        effective_page = off / page_size;
    } else {
        let total_pages = (total_rows as usize).div_ceil(page_size).max(1);
        effective_page = req_page.unwrap_or(0).min(total_pages - 1);
        effective_offset = effective_page * page_size;
    }

    let order_sql = match sort_by {
        "speed" => format!(
            "CASE WHEN {speed_expr} IS NULL THEN 1 ELSE 0 END ASC, \
             {speed_expr} {dir}, ts_ms DESC, request_id DESC"
        ),
        "ttft" => format!(
            "CASE WHEN ttft_ms IS NULL OR ttft_ms < 0 THEN 1 ELSE 0 END ASC, \
             ttft_ms {dir}, ts_ms DESC, request_id DESC"
        ),
        "latency" => format!(
            "CASE WHEN latency_ms IS NULL OR latency_ms <= 0 THEN 1 ELSE 0 END ASC, \
             latency_ms {dir}, ts_ms DESC, request_id DESC"
        ),
        "output" => format!(
            "(output_tokens + reasoning_tokens) {dir}, ts_ms DESC, request_id DESC"
        ),
        "total" => format!("total_tokens {dir}, ts_ms DESC, request_id DESC"),
        _ => format!("ts_ms {dir}, request_id {dir}"),
    };

    let fetch_limit = (page_size + 1) as i64;
    let select_sql = if use_keyset {
        row_params.push(SqlVal::Integer(fetch_limit));
        format!(
            "SELECT request_id, provider, source, model, ts_ms,
                    input_tokens, cached_input_tokens, output_tokens, reasoning_tokens, total_tokens,
                    latency_ms, ttft_ms, decode_ms, timing_precision, model_calls
             FROM request_events
             WHERE {row_where}
             ORDER BY {order_sql}
             LIMIT ?"
        )
    } else {
        row_params.push(SqlVal::Integer(fetch_limit));
        row_params.push(SqlVal::Integer(effective_offset as i64));
        format!(
            "SELECT request_id, provider, source, model, ts_ms,
                    input_tokens, cached_input_tokens, output_tokens, reasoning_tokens, total_tokens,
                    latency_ms, ttft_ms, decode_ms, timing_precision, model_calls
             FROM request_events
             WHERE {row_where}
             ORDER BY {order_sql}
             LIMIT ? OFFSET ?"
        )
    };

    let speed_mode = filter.speed_mode;
    let mut stmt = conn
        .prepare(&select_sql)
        .map_err(|e| format!("Failed preparing row page query: {e}"))?;
    let mapped = stmt
        .query_map(rusqlite::params_from_iter(row_params.iter()), |r| {
            let input_tokens = r.get::<_, i64>(5)?.max(0) as u64;
            let cached_input_tokens = r.get::<_, i64>(6)?.max(0) as u64;
            let output_tokens = r.get::<_, i64>(7)?.max(0) as u64;
            let reasoning_tokens = r.get::<_, i64>(8)?.max(0) as u64;
            let total_tokens = r.get::<_, i64>(9)?.max(0) as u64;
            let latency_ms = r.get::<_, Option<i64>>(10)?.filter(|&v| v > 0).map(|v| v as u64);
            let ttft_ms = r.get::<_, Option<i64>>(11)?.filter(|&v| v >= 0).map(|v| v as u64);
            let decode_ms = r.get::<_, Option<i64>>(12)?.filter(|&v| v > 0).map(|v| v as u64);
            let timing_precision: String = r.get(13)?;
            let gen = output_tokens.saturating_add(reasoning_tokens);
            let decode_tps =
                compute_decode_sample(gen, &timing_precision, decode_ms, latency_ms).map(|x| x.0);
            let e2e_sample = compute_e2e_sample(gen, &timing_precision, latency_ms);
            let e2e_tps = e2e_sample.map(|x| x.0);
            let (tps, tps_precision) = if speed_mode == SPEED_MODE_DECODE {
                match decode_tps {
                    Some(v) => (Some(v), PRECISION_EXACT.to_string()),
                    None => (None, PRECISION_NONE.to_string()),
                }
            } else {
                match e2e_sample {
                    Some((v, _, true)) => (Some(v), PRECISION_EXACT.to_string()),
                    Some((v, _, false)) => (Some(v), PRECISION_ESTIMATED.to_string()),
                    None => (None, PRECISION_NONE.to_string()),
                }
            };
            let denom = input_tokens.saturating_add(cached_input_tokens);
            let cache_hit_rate = if denom > 0 {
                Some((cached_input_tokens as f64 / denom as f64) * 100.0)
            } else {
                None
            };
            Ok(RequestLogRow {
                request_id: r.get(0)?,
                provider: r.get(1)?,
                source: r.get(2)?,
                model: r.get(3)?,
                ts_ms: r.get(4)?,
                input_tokens,
                cached_input_tokens,
                output_tokens,
                reasoning_tokens,
                total_tokens,
                latency_ms,
                ttft_ms,
                decode_ms,
                tps,
                decode_tps,
                e2e_tps,
                tps_precision,
                timing_precision,
                model_calls: r.get::<_, i64>(14)?.max(1) as u32,
                cache_hit_rate,
            })
        })
        .map_err(|e| format!("Failed executing row page query: {e}"))?;

    let mut rows: Vec<RequestLogRow> = Vec::with_capacity(page_size + 1);
    for item in mapped {
        rows.push(item.map_err(|e| format!("Failed reading row: {e}"))?);
    }

    let has_more = rows.len() > page_size;
    if has_more {
        rows.truncate(page_size);
    }
    let (next_cursor_ts_ms, next_cursor_request_id) = if has_more {
        rows.last()
            .map(|last| (Some(last.ts_ms), Some(last.request_id.clone())))
            .unwrap_or((None, None))
    } else {
        (None, None)
    };

    Ok(RowPageResult {
        total_rows,
        rows,
        page: effective_page,
        has_more,
        next_cursor_ts_ms,
        next_cursor_request_id,
    })
}

fn query_report_from_conn(
    conn: &Connection,
    req: &RequestMetricsQuery,
    scanned_at: String,
    scan_duration_ms: u64,
    cached: bool,
) -> Result<RequestMetricsReport, String> {
    let provider_scope = normalize_scope_provider(req.provider.as_deref());
    let range = normalize_range_key(req.range.as_deref());
    let speed_mode = normalize_speed_mode(req.speed_mode.as_deref());
    let model_filter = req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all")
        .map(str::to_string);
    let source_filter = req
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all")
        .map(|s| s.to_ascii_lowercase());
    let preset = normalize_preset_key(req.preset.as_deref()).map(str::to_string);

    let now_local = Local::now();
    let now_ms = now_local.timestamp_millis();
    let start_ms = range_start_ms(range, now_local);
    let parsed_bucket = req
        .bucket_key
        .as_deref()
        .and_then(|k| parse_bucket_window_ms(range, k, start_ms).map(|w| (k.trim().to_string(), w)));
    let active_bucket_key = parsed_bucket.as_ref().map(|(k, _)| k.clone());
    let (row_start_ms, row_end_ms) = match parsed_bucket {
        Some((_, (bs, be))) => (bs, Some(be)),
        None => (start_ms, None),
    };

    let page_size = req.page_size.unwrap_or(50).min(100);
    let sort_by = req
        .sort_by
        .as_deref()
        .unwrap_or("time")
        .trim()
        .to_ascii_lowercase();
    let asc = req
        .sort_dir
        .as_deref()
        .is_some_and(|d| d.eq_ignore_ascii_case("asc"));

    let slice_filter = SliceFilter {
        provider_scope: &provider_scope,
        hidden_providers: &req.hidden_providers,
        row_start_ms,
        row_end_ms,
        model_filter: model_filter.as_deref(),
        source_filter: source_filter.as_deref(),
        preset: preset.as_deref(),
        speed_mode,
    };

    // Fast path: rows-only query (load more, sort, bucket drill-down, anomaly preset).
    // When `include_summary` is true (bucket click / preset change), also recomputes the
    // slice-scoped summary directly from SQLite in milliseconds while keeping buckets/models intact.
    if req.rows_only {
        let page_res = query_rows_page_from_conn(
            conn,
            &slice_filter,
            &sort_by,
            asc,
            page_size,
            req.page,
            req.offset,
            req.cursor_ts_ms,
            req.cursor_request_id.as_deref(),
        )?;
        let summary = if req.include_summary {
            query_summary_slice_from_conn(conn, &slice_filter, now_ms)?
        } else {
            RequestMetricsSummary::default()
        };
        return Ok(RequestMetricsReport {
            scanned_at,
            scan_duration_ms,
            cached,
            provider: provider_scope,
            range: range.to_string(),
            speed_mode: speed_mode.to_string(),
            model_filter,
            bucket_key: active_bucket_key,
            preset,
            summary,
            buckets: Vec::new(),
            models: Vec::new(),
            page: page_res.page,
            page_size,
            total_rows: page_res.total_rows,
            has_more: page_res.has_more,
            next_cursor_ts_ms: page_res.next_cursor_ts_ms,
            next_cursor_request_id: page_res.next_cursor_request_id,
            rows: page_res.rows,
        });
    }

    // Streaming zero-Vec<DbRow> aggregation for summary, trend buckets, and per-model leaderboard.
    // Avoids allocating per-row `request_id` strings or formatting timestamps per row.
    let hidden_set: HashSet<String> = req
        .hidden_providers
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    let bucket_windows = build_bucket_windows(range, now_local);
    let mut bucket_accs: Vec<SpeedAccumulator> = (0..bucket_windows.len())
        .map(|_| SpeedAccumulator::default())
        .collect();
    let mut summary_acc = SpeedAccumulator::with_recent_tracking();
    // Keyed by interned (provider, source, model) so we only allocate ~30 model strings even on 150k rows.
    let mut model_key_to_idx: HashMap<(String, String, String), usize> = HashMap::new();
    let mut model_keys: Vec<(String, String, String)> = Vec::new();
    let mut model_accs: Vec<SpeedAccumulator> = Vec::new();

    // Small single-entry fast cache avoids HashMap lookup String alloc on consecutive same-model rows.
    let mut last_key: Option<(String, String, String, usize)> = None;

    let mut stmt = if provider_scope == "all" {
        conn.prepare(
            "SELECT provider, source, model, ts_ms,
                    input_tokens, cached_input_tokens, output_tokens, reasoning_tokens,
                    latency_ms, ttft_ms, decode_ms, timing_precision
             FROM request_events
             WHERE ts_ms >= ?1",
        )
        .map_err(|e| format!("Failed preparing metrics aggregation query: {e}"))?
    } else {
        conn.prepare(
            "SELECT provider, source, model, ts_ms,
                    input_tokens, cached_input_tokens, output_tokens, reasoning_tokens,
                    latency_ms, ttft_ms, decode_ms, timing_precision
             FROM request_events
             WHERE provider = ?1 AND ts_ms >= ?2",
        )
        .map_err(|e| format!("Failed preparing provider aggregation query: {e}"))?
    };

    let mut rows_cursor = if provider_scope == "all" {
        stmt.query([start_ms])
            .map_err(|e| format!("Failed querying metrics rows: {e}"))?
    } else {
        stmt.query(params![provider_scope, start_ms])
            .map_err(|e| format!("Failed querying provider metrics rows: {e}"))?
    };

    let model_filter_ref = model_filter.as_deref();
    let source_filter_ref = source_filter.as_deref();
    let preset_ref = preset.as_deref();

    while let Some(r) = rows_cursor
        .next()
        .map_err(|e| format!("Failed iterating metrics rows: {e}"))?
    {
        let prov = r.get_ref(0).ok().and_then(|v| v.as_str().ok()).unwrap_or("");
        if provider_scope == "all" && hidden_set.contains(prov) {
            continue;
        }
        let src = r.get_ref(1).ok().and_then(|v| v.as_str().ok()).unwrap_or("");
        let mdl = r.get_ref(2).ok().and_then(|v| v.as_str().ok()).unwrap_or("");
        let ts_ms = r.get::<_, i64>(3).unwrap_or(0);
        let input_tokens = r.get::<_, i64>(4).unwrap_or(0).max(0) as u64;
        let cached_input_tokens = r.get::<_, i64>(5).unwrap_or(0).max(0) as u64;
        let output_tokens = r.get::<_, i64>(6).unwrap_or(0).max(0) as u64;
        let reasoning_tokens = r.get::<_, i64>(7).unwrap_or(0).max(0) as u64;
        let latency_ms = r
            .get::<_, Option<i64>>(8)
            .ok()
            .flatten()
            .filter(|&v| v > 0)
            .map(|v| v as u64);
        let ttft_ms = r
            .get::<_, Option<i64>>(9)
            .ok()
            .flatten()
            .filter(|&v| v >= 0)
            .map(|v| v as u64);
        let decode_ms = r
            .get::<_, Option<i64>>(10)
            .ok()
            .flatten()
            .filter(|&v| v > 0)
            .map(|v| v as u64);
        let prec = r.get_ref(11).ok().and_then(|v| v.as_str().ok()).unwrap_or(PRECISION_NONE);

        // 1. Per-model breakdown (always reflects full CLI scope for dropdown stability)
        let m_idx = if let Some((ref lp, ref ls, ref lm, idx)) = last_key {
            if lp == prov && ls == src && lm == mdl {
                idx
            } else {
                let k = (prov.to_string(), src.to_string(), mdl.to_string());
                let idx = if let Some(&existing_idx) = model_key_to_idx.get(&k) {
                    existing_idx
                } else {
                    let new_idx = model_accs.len();
                    model_keys.push(k.clone());
                    model_accs.push(SpeedAccumulator::default());
                    model_key_to_idx.insert(k.clone(), new_idx);
                    new_idx
                };
                last_key = Some((k.0, k.1, k.2, idx));
                idx
            }
        } else {
            let k = (prov.to_string(), src.to_string(), mdl.to_string());
            let new_idx = model_accs.len();
            model_keys.push(k.clone());
            model_accs.push(SpeedAccumulator::default());
            model_key_to_idx.insert(k.clone(), new_idx);
            last_key = Some((k.0, k.1, k.2, new_idx));
            new_idx
        };
        model_accs[m_idx].push_fields(
            ts_ms,
            speed_mode,
            input_tokens,
            cached_input_tokens,
            output_tokens,
            reasoning_tokens,
            latency_ms,
            ttft_ms,
            decode_ms,
            prec,
        );

        // 2. Trend buckets (filtered by optional model + source) and summary (also tracks active bucket/preset slice)
        let model_matches = model_filter_ref.map_or(true, |target| mdl == target);
        let source_matches = source_filter_ref.map_or(true, |target| src.eq_ignore_ascii_case(target));
        if model_matches && source_matches {
            if let Some(b_idx) = find_bucket_idx(&bucket_windows, ts_ms) {
                bucket_accs[b_idx].push_fields(
                    ts_ms,
                    speed_mode,
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                    reasoning_tokens,
                    latency_ms,
                    ttft_ms,
                    decode_ms,
                    prec,
                );
            }
            let in_slice_window =
                ts_ms >= row_start_ms && row_end_ms.is_none_or(|end_ms| ts_ms < end_ms);
            let gen_tokens = output_tokens.saturating_add(reasoning_tokens);
            if in_slice_window
                && row_matches_preset(
                    preset_ref,
                    speed_mode,
                    input_tokens,
                    cached_input_tokens,
                    gen_tokens,
                    latency_ms,
                    ttft_ms,
                    decode_ms,
                    prec,
                )
            {
                summary_acc.push_fields(
                    ts_ms,
                    speed_mode,
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                    reasoning_tokens,
                    latency_ms,
                    ttft_ms,
                    decode_ms,
                    prec,
                );
            }
        }
    }
    drop(rows_cursor);
    drop(stmt);

    let mut models: Vec<ModelSpeedSummary> = model_keys
        .into_iter()
        .zip(model_accs)
        .map(|((provider, source, model), acc)| {
            let s = acc.finish(speed_mode, now_ms);
            ModelSpeedSummary {
                provider,
                source,
                model,
                requests: s.total_requests,
                output_tokens: s.total_output_tokens,
                visible_output_tokens: s.visible_output_tokens,
                reasoning_tokens: s.reasoning_tokens,
                speed_samples: s.speed_samples,
                exact_speed_samples: s.exact_speed_samples,
                estimated_speed_samples: s.estimated_speed_samples,
                tps: s.tps,
                estimated_tps: s.estimated_tps,
                decode_tps: s.decode_tps,
                decode_samples: s.decode_speed_samples,
                e2e_tps: s.e2e_tps,
                e2e_samples: s.e2e_speed_samples,
                tps_precision: s.tps_precision,
                ttft_samples: s.ttft_samples,
                ttft_p50_ms: s.ttft_p50_ms,
                ttft_p95_ms: s.ttft_p95_ms,
                ttft_precision: s.ttft_precision,
                latency_p50_ms: s.latency_p50_ms,
                latency_precision: s.latency_precision,
            }
        })
        .collect();
    models.sort_by(|a, b| {
        b.requests
            .cmp(&a.requests)
            .then_with(|| b.output_tokens.cmp(&a.output_tokens))
            .then_with(|| a.model.cmp(&b.model))
    });

    let summary = summary_acc.finish(speed_mode, now_ms);
    let buckets: Vec<RequestSpeedBucket> = bucket_windows
        .into_iter()
        .zip(bucket_accs)
        .map(|(w, acc)| {
            let s = acc.finish(speed_mode, now_ms);
            RequestSpeedBucket {
                key: w.key,
                label: w.label,
                requests: s.total_requests,
                speed_samples: s.speed_samples,
                exact_speed_samples: s.exact_speed_samples,
                estimated_speed_samples: s.estimated_speed_samples,
                tps: s.tps,
                tps_precision: s.tps_precision,
                ttft_samples: s.ttft_samples,
                ttft_p50_ms: s.ttft_p50_ms,
                ttft_precision: s.ttft_precision,
                output_tokens: s.total_output_tokens,
            }
        })
        .collect();

    // 3. Fetch only the requested page of rows directly via SQLite index (zero full-table sort!)
    let page_res = if page_size == 0 {
        RowPageResult {
            total_rows: summary.total_requests,
            rows: Vec::new(),
            page: 0,
            has_more: false,
            next_cursor_ts_ms: None,
            next_cursor_request_id: None,
        }
    } else {
        query_rows_page_from_conn(
            conn,
            &slice_filter,
            &sort_by,
            asc,
            page_size,
            req.page,
            req.offset,
            req.cursor_ts_ms,
            req.cursor_request_id.as_deref(),
        )?
    };

    Ok(RequestMetricsReport {
        scanned_at,
        scan_duration_ms,
        cached,
        provider: provider_scope,
        range: range.to_string(),
        speed_mode: speed_mode.to_string(),
        model_filter,
        bucket_key: active_bucket_key,
        preset,
        summary,
        buckets,
        models,
        page: page_res.page,
        page_size,
        total_rows: page_res.total_rows,
        has_more: page_res.has_more,
        next_cursor_ts_ms: page_res.next_cursor_ts_ms,
        next_cursor_request_id: page_res.next_cursor_request_id,
        rows: page_res.rows,
    })
}

#[allow(dead_code)]
fn cmp_opt_u64(a: Option<u64>, b: Option<u64>, asc: bool) -> std::cmp::Ordering {
    match (a, b) {
        (Some(va), Some(vb)) => {
            if asc {
                va.cmp(&vb)
            } else {
                vb.cmp(&va)
            }
        }
        // Always push missing values (`None`) to the bottom regardless of sort direction.
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

#[allow(dead_code)]
fn cmp_opt_f64(a: Option<f64>, b: Option<f64>, asc: bool) -> std::cmp::Ordering {
    match (a, b) {
        (Some(va), Some(vb)) => {
            let ord = va.partial_cmp(&vb).unwrap_or(std::cmp::Ordering::Equal);
            if asc { ord } else { ord.reverse() }
        }
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn push_varint_field(field: u64, val: u64, out: &mut Vec<u8>) {
        encode_varint(field << 3, out);
        encode_varint(val, out);
    }

    fn push_bytes_field(field: u64, data: &[u8], out: &mut Vec<u8>) {
        encode_varint((field << 3) | 2, out);
        encode_varint(data.len() as u64, out);
        out.extend_from_slice(data);
    }

    fn make_duration(secs: u64, nanos: u64) -> Vec<u8> {
        let mut b = Vec::new();
        if secs > 0 {
            push_varint_field(1, secs, &mut b);
        }
        if nanos > 0 {
            push_varint_field(2, nanos, &mut b);
        }
        b
    }

    #[test]
    fn antigravity_extracts_exact_ttft_decode_and_model() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, metadata BLOB);",
        )
        .unwrap();

        let mut inner = Vec::new();
        push_bytes_field(19, b"gemini-pro-orchestrator-neon", &mut inner);
        push_bytes_field(21, b"gemini-4-neon-high", &mut inner);
        push_bytes_field(11, &make_duration(2, 500_000_000), &mut inner); // 2500ms TTFT
        push_bytes_field(12, &make_duration(4, 0), &mut inner); // 4000ms decode
        let mut gen_blob = Vec::new();
        push_bytes_field(1, &inner, &mut gen_blob);
        conn.execute("INSERT INTO gen_metadata(idx, data) VALUES (0, ?1)", [&gen_blob])
            .unwrap();

        let ts_secs = Utc::now().timestamp() as u64;
        let mut usage_pb = Vec::new();
        push_varint_field(2, 1000, &mut usage_pb); // fresh input
        push_varint_field(5, 4000, &mut usage_pb); // cache read
        push_varint_field(9, 200, &mut usage_pb); // thinking
        push_varint_field(10, 600, &mut usage_pb); // visible output -> gen=800 -> 200 tok/s

        let mut gen_ref = Vec::new();
        push_bytes_field(4, b"sess-1", &mut gen_ref);

        let mut step_meta = Vec::new();
        push_bytes_field(1, &make_duration(ts_secs, 0), &mut step_meta);
        push_bytes_field(9, &usage_pb, &mut step_meta);
        push_bytes_field(20, &gen_ref, &mut step_meta);
        conn.execute(
            "INSERT INTO steps(idx, step_type, status, metadata) VALUES (1, 15, 3, ?1)",
            [&step_meta],
        )
        .unwrap();

        let events = parse_antigravity_db_conn(&conn, "sess-1", 0).unwrap();
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert_eq!(ev.model, "gemini-4-neon-high");
        assert_eq!(ev.timing_precision, PRECISION_EXACT);
        assert_eq!(ev.ttft_ms, Some(2500));
        assert_eq!(ev.decode_ms, Some(4000));
        assert_eq!(ev.latency_ms, Some(6500));
        assert_eq!(ev.output_tokens, 600);
        assert_eq!(ev.reasoning_tokens, 200);
    }

    #[test]
    fn claude_supports_official_and_domestic_models_with_and_without_thinking_duration() {
        let log = concat!(
            r#"{"type":"user","uuid":"u1","timestamp":"2026-12-07T10:00:00.000Z","message":{"role":"user","content":"hi"}}"#, "\n",
            r#"{"type":"api-request","id":"req1","timestamp":"2026-12-07T10:00:00.200Z"}"#, "\n",
            r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","requestRef":"req1","apiBlockIndex":0,"thinkingDurationMs":1500,"timestamp":"2026-12-07T10:00:03.200Z","message":{"id":"m1","model":"qwen/qwen4-35b-a3b","stop_reason":null,"content":[{"type":"thinking","thinking":"..."}],"usage":{"input_tokens":500,"cache_read_input_tokens":2000,"output_tokens":120}}}"#, "\n",
            r#"{"type":"assistant","uuid":"a2","parentUuid":"a1","requestRef":"req1","apiBlockIndex":1,"timestamp":"2026-12-07T10:00:06.200Z","message":{"id":"m1","model":"qwen/qwen4-35b-a3b","stop_reason":"end_turn","content":[{"type":"text","text":"done"}],"usage":{"input_tokens":500,"cache_read_input_tokens":2000,"output_tokens":600}}}"#, "\n",
            r#"{"type":"user","uuid":"u2","parentUuid":"a2","timestamp":"2026-12-07T10:00:10.000Z","message":{"role":"user","content":"next"}}"#, "\n",
            r#"{"type":"assistant","uuid":"a3","parentUuid":"u2","timestamp":"2026-12-07T10:00:15.000Z","message":{"id":"m2","model":"deepseek-v4.1-flash","stop_reason":"end_turn","content":[{"type":"text","text":"answer"}],"usage":{"input_tokens":300,"output_tokens":500}}}"#, "\n",
            // Simplified runner without parentUuid or api-request: sequential boundary fallback
            r#"{"type":"user","timestamp":"2026-12-07T10:01:00.000Z","message":{"role":"user","content":"fallback"}}"#, "\n",
            r#"{"type":"assistant","timestamp":"2026-12-07T10:01:04.000Z","message":{"id":"m3","model":"glm-5","stop_reason":"end_turn","content":[{"type":"text","text":"ok"}],"usage":{"input_tokens":200,"output_tokens":400}}}"#, "\n",
        );

        let events = parse_claude_reader(Cursor::new(log.as_bytes()), "test", 0);
        assert_eq!(events.len(), 3);

        // m1: Qwen via Claude Code with api-request + thinkingDurationMs
        assert_eq!(events[0].model, "qwen/qwen4-35b-a3b");
        assert_eq!(events[0].latency_ms, Some(6000)); // 06.200 - 00.200
        assert_eq!(events[0].ttft_ms, Some(1500)); // (03.200 - 1500) - 00.200 = 1500
        assert_eq!(events[0].output_tokens, 600);
        assert_eq!(events[0].timing_precision, PRECISION_ESTIMATED);

        // m2: DeepSeek via Claude Code with parentUuid chain only
        assert_eq!(events[1].model, "deepseek-v4.1-flash");
        assert_eq!(events[1].latency_ms, Some(5000));
        assert_eq!(events[1].ttft_ms, None);
        assert_eq!(events[1].timing_precision, PRECISION_ESTIMATED);

        // m3: Domestic model via simplified runner without parentUuid
        assert_eq!(events[2].model, "glm-5");
        assert_eq!(events[2].latency_ms, Some(4000));
        assert_eq!(events[2].timing_precision, PRECISION_ESTIMATED);
    }

    #[test]
    fn codex_extracts_latency_and_started_at_ttft() {
        let log = concat!(
            r#"{"type":"turn_context","timestamp":"2026-12-07T12:00:00.000Z","payload":{"model":"gpt-5.3-codex"}}"#, "\n",
            r#"{"type":"response_item","timestamp":"2026-12-07T12:00:00.500Z","payload":{"type":"message","role":"user"}}"#, "\n",
            r#"{"type":"response_item","timestamp":"2026-12-07T12:00:04.500Z","payload":{"type":"reasoning"}}"#, "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-07T12:00:04.500Z","payload":{"type":"item_completed","started_at_ms":1796644802000,"item":{"type":"Reasoning"}}}"#, "\n",
            r#"{"type":"token_usage_record","timestamp":"2026-12-07T12:00:06.500Z","payload":{"response_id":"resp_1","usage":{"input_tokens":1000,"cached_input_tokens":600,"output_tokens":450,"reasoning_output_tokens":150,"total_tokens":1450}}}"#, "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-07T12:00:06.600Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1000,"cached_input_tokens":600,"output_tokens":450,"reasoning_output_tokens":150,"total_tokens":1450}}}}"#, "\n",
        );

        let events = parse_codex_reader(Cursor::new(log.as_bytes()), "rollout-1", 0);
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert_eq!(ev.request_id, "codex:resp:resp_1");
        assert_eq!(ev.model, "gpt-5.3-codex");
        assert_eq!(ev.latency_ms, Some(6000)); // 06.500 - 00.500
        assert_eq!(ev.ttft_ms, Some(1500)); // 1796644802000 - 1796644800500
        assert_eq!(ev.output_tokens, 300);
        assert_eq!(ev.reasoning_tokens, 150);
    }

    #[test]
    fn kimi_extracts_exact_native_ttft_and_stream_duration() {
        let log = concat!(
            r#"{"type":"context.append_loop_event","time":1796644800000,"event":{"type":"step.begin","uuid":"s1","turnId":"t1","step":1}}"#, "\n",
            r#"{"type":"llm.request","time":1796644800100,"kind":"loop","turnStep":"t1.1","model":"kimi-code/k2.5"}"#, "\n",
            r#"{"type":"usage.record","time":1796644805000,"model":"kimi-code/k2.5","usage":{"inputOther":400,"inputCacheRead":1200,"inputCacheCreation":0,"output":500}}"#, "\n",
            r#"{"type":"context.append_loop_event","time":1796644805200,"event":{"type":"step.end","uuid":"s1","messageId":"km1","llmFirstTokenLatencyMs":1200,"llmStreamDurationMs":2500,"usage":{"inputOther":400,"inputCacheRead":1200,"inputCacheCreation":0,"output":500}}}"#, "\n",
        );

        let events = parse_kimi_reader(Cursor::new(log.as_bytes()), "main", "sess", 0);
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert_eq!(ev.model, "k2.5");
        assert_eq!(ev.timing_precision, PRECISION_EXACT);
        assert_eq!(ev.ttft_ms, Some(1200));
        assert_eq!(ev.decode_ms, Some(2500));
        assert_eq!(ev.latency_ms, Some(3700));
    }

    #[test]
    fn grok_extracts_native_api_duration_and_single_call_ttft() {
        let log = concat!(
            r#"{"timestamp":1796644800,"params":{"update":{"sessionUpdate":"user_message_chunk"}}}"#, "\n",
            r#"{"timestamp":1796644802,"params":{"update":{"sessionUpdate":"agent_thought_chunk"}}}"#, "\n",
            r#"{"timestamp":1796644808,"params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4.5-build":{"inputTokens":2000,"cachedReadTokens":1500,"outputTokens":400,"reasoningTokens":100,"apiDurationMs":6400,"modelCalls":1}}}}}}"#, "\n",
        );

        let events = parse_grok_reader(Cursor::new(log.as_bytes()), "gs1", "grok", 0, 0);
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert_eq!(ev.model, "grok-4.5-build");
        assert_eq!(ev.latency_ms, Some(6400));
        assert_eq!(ev.ttft_ms, Some(2000));
        assert_eq!(ev.timing_precision, PRECISION_ESTIMATED);
        assert_eq!(ev.output_tokens, 300);
        assert_eq!(ev.reasoning_tokens, 100);
    }

    #[test]
    fn minimax_extracts_exact_request_and_decode_duration() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE local_runtime_token_usage (
                id INTEGER PRIMARY KEY, session_id TEXT, turn_id TEXT, model TEXT, ts INTEGER,
                input_tokens INTEGER, output_tokens INTEGER, reasoning_tokens INTEGER,
                cache_read_tokens INTEGER, cache_write_tokens INTEGER
             );
             CREATE TABLE local_runtime_message_rows (
                id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, turn_id TEXT,
                created_at_ms INTEGER, data_json TEXT
             );",
        )
        .unwrap();
        let ts = Utc::now().timestamp_millis();
        conn.execute(
            "INSERT INTO local_runtime_token_usage VALUES (1,'ms1','t1','minimax/MiniMax-M4',?1,100,600,0,900,0)",
            [ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO local_runtime_message_rows VALUES (1,'ms1','assistant','t1',?1,?2)",
            params![
                ts + 50,
                r#"{"model":"minimax/MiniMax-M4","usage":{"input_tokens":100,"output_tokens":600,"request_duration_ms":5000,"decode_duration_ms":3000}}"#
            ],
        )
        .unwrap();

        let events = query_minimax_requests_conn(&conn, "local_runtime_token_usage", 0).unwrap();
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert_eq!(ev.model, "MiniMax-M4");
        assert_eq!(ev.timing_precision, PRECISION_EXACT);
        assert_eq!(ev.ttft_ms, Some(2000));
        assert_eq!(ev.decode_ms, Some(3000));
        assert_eq!(ev.latency_ms, Some(5000));
    }

    #[test]
    fn summary_uses_weighted_tps_and_median_ttft_without_short_request_distortion() {
        let mut acc = SpeedAccumulator::default();
        // Short exact request (50 tokens -> excluded from TPS, included in TTFT)
        acc.push(
            &DbRow {
                request_id: "r1".into(),
                provider: PROVIDER_ANTIGRAVITY.into(),
                source: PROVIDER_ANTIGRAVITY.into(),
                model: "m1".into(),
                ts_ms: 1000,
                input_tokens: 100,
                cached_input_tokens: 900,
                output_tokens: 50,
                reasoning_tokens: 0,
                total_tokens: 1050,
                latency_ms: Some(1100),
                ttft_ms: Some(1000),
                decode_ms: Some(100),
                timing_precision: PRECISION_EXACT.into(),
                model_calls: 1,
            },
            SPEED_MODE_DECODE,
        );
        // 200 tok in 2s decode (4s lat) + 1000 tok in 5s decode (8s lat)
        // decode weighted = 1200 / 7 = 171.43 tok/s; e2e weighted = 1200 / 12 = 100.0 tok/s
        acc.push(
            &DbRow {
                request_id: "r2".into(),
                provider: PROVIDER_ANTIGRAVITY.into(),
                source: PROVIDER_ANTIGRAVITY.into(),
                model: "m1".into(),
                ts_ms: 2000,
                input_tokens: 100,
                cached_input_tokens: 0,
                output_tokens: 200,
                reasoning_tokens: 0,
                total_tokens: 300,
                latency_ms: Some(4000),
                ttft_ms: Some(2000),
                decode_ms: Some(2000),
                timing_precision: PRECISION_EXACT.into(),
                model_calls: 1,
            },
            SPEED_MODE_DECODE,
        );
        acc.push(
            &DbRow {
                request_id: "r3".into(),
                provider: PROVIDER_ANTIGRAVITY.into(),
                source: PROVIDER_ANTIGRAVITY.into(),
                model: "m1".into(),
                ts_ms: 3000,
                input_tokens: 100,
                cached_input_tokens: 0,
                output_tokens: 1000,
                reasoning_tokens: 0,
                total_tokens: 1100,
                latency_ms: Some(8000),
                ttft_ms: Some(3000),
                decode_ms: Some(5000),
                timing_precision: PRECISION_EXACT.into(),
                model_calls: 1,
            },
            SPEED_MODE_DECODE,
        );

        let summary = acc.finish(SPEED_MODE_DECODE, 5000);
        assert_eq!(summary.total_requests, 3);
        assert_eq!(summary.speed_samples, 2);
        assert_eq!(summary.tps_precision, PRECISION_EXACT);
        assert!((summary.tps.unwrap() - (1200.0 / 7.0)).abs() < 0.01);
        assert!((summary.decode_tps.unwrap() - (1200.0 / 7.0)).abs() < 0.01);
        assert!((summary.e2e_tps.unwrap() - 100.0).abs() < 0.01);
        assert_eq!(summary.ttft_p50_ms, Some(2000));
        assert_eq!(summary.ttft_p95_ms, Some(3000));
    }

    #[test]
    fn burst_tps_and_forked_antigravity_steps_are_filtered_cleanly() {
        let mut acc = SpeedAccumulator::default();
        // 5000 tokens in 100ms decode / 1100ms lat -> > 1000 tok/s in both decode and e2e -> excluded
        acc.push(
            &DbRow {
                request_id: "burst".into(),
                provider: PROVIDER_KIMI.into(),
                source: PROVIDER_KIMI.into(),
                model: "k2.5".into(),
                ts_ms: 1000,
                input_tokens: 100,
                cached_input_tokens: 0,
                output_tokens: 5000,
                reasoning_tokens: 0,
                total_tokens: 5100,
                latency_ms: Some(1100),
                ttft_ms: Some(1000),
                decode_ms: Some(100),
                timing_precision: PRECISION_EXACT.into(),
                model_calls: 1,
            },
            SPEED_MODE_E2E,
        );
        let s = acc.finish(SPEED_MODE_E2E, 5000);
        assert_eq!(s.total_requests, 1);
        assert_eq!(s.speed_samples, 0);
        assert_eq!(s.tps, None);
        assert_eq!(s.decode_tps, None);
        assert_eq!(s.e2e_tps, None);
        assert_eq!(s.ttft_p50_ms, Some(1000));
    }

    #[test]
    fn manager_end_to_end_sync_filter_sort_hidden_and_pagination() {
        let tmp = std::env::temp_dir().join(format!(
            "vibebar_req_metrics_test_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".claude/projects/demo")).unwrap();
        fs::create_dir_all(tmp.join(".kimi-code/sessions/ws/s1/agents/main")).unwrap();

        let now = Utc::now();
        let t0 = (now - ChronoDuration::seconds(30)).to_rfc3339();
        let t1 = (now - ChronoDuration::seconds(24)).to_rfc3339();
        let claude_log = format!(
            concat!(
                "{{\"type\":\"user\",\"uuid\":\"u1\",\"timestamp\":\"{t0}\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n",
                "{{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"thinkingDurationMs\":2000,\"timestamp\":\"{t1}\",\"message\":{{\"id\":\"cm1\",\"model\":\"deepseek-v4.1-flash\",\"stop_reason\":\"end_turn\",\"content\":[{{\"type\":\"thinking\",\"thinking\":\"...\"}},{{\"type\":\"text\",\"text\":\"ok\"}}],\"usage\":{{\"input_tokens\":500,\"cache_read_input_tokens\":1500,\"output_tokens\":600}}}}}}\n"
            ),
            t0 = t0,
            t1 = t1
        );
        fs::write(tmp.join(".claude/projects/demo/s1.jsonl"), claude_log).unwrap();

        let k_ts = (now - ChronoDuration::seconds(10)).timestamp_millis();
        let kimi_log = format!(
            concat!(
                "{{\"type\":\"context.append_loop_event\",\"time\":{t_beg},\"event\":{{\"type\":\"step.begin\",\"uuid\":\"ks1\",\"turnId\":\"1\",\"step\":1}}}}\n",
                "{{\"type\":\"llm.request\",\"time\":{t_req},\"kind\":\"loop\",\"turnStep\":\"1.1\",\"model\":\"kimi-code/k2.5\"}}\n",
                "{{\"type\":\"context.append_loop_event\",\"time\":{t_end},\"event\":{{\"type\":\"step.end\",\"uuid\":\"ks1\",\"messageId\":\"km1\",\"llmFirstTokenLatencyMs\":1500,\"llmStreamDurationMs\":3000,\"usage\":{{\"inputOther\":200,\"inputCacheRead\":800,\"inputCacheCreation\":0,\"output\":600}}}}}}\n"
            ),
            t_beg = k_ts - 5000,
            t_req = k_ts - 4800,
            t_end = k_ts
        );
        fs::write(
            tmp.join(".kimi-code/sessions/ws/s1/agents/main/wire.jsonl"),
            kimi_log,
        )
        .unwrap();

        let db_path = tmp.join("metrics.sqlite");
        let roots = ScanRoots::under_home(&tmp);
        let mgr = RequestMetricsManager::with_config(db_path, roots);

        // Default speed_mode = "e2e": unified cross-CLI end-to-end throughput!
        // Kimi: 600 tok / 4500ms (133.3 tok/s exact latency) + Claude: 600 tok / 6000ms (100 tok/s est latency)
        // Combined unified e2e = 1200 / 10.5s = 114.29 tok/s (neither CLI is dropped!)
        let rep = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("24h".into()),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep.speed_mode, SPEED_MODE_E2E);
        assert_eq!(rep.summary.total_requests, 2);
        assert_eq!(rep.summary.tps_precision, PRECISION_MIXED);
        assert_eq!(rep.summary.exact_speed_samples, 1);
        assert_eq!(rep.summary.estimated_speed_samples, 1);
        assert!((rep.summary.tps.unwrap() - (1200.0 / 10.5)).abs() < 0.2);
        assert!((rep.summary.decode_tps.unwrap() - 200.0).abs() < 0.5);
        assert!((rep.summary.e2e_tps.unwrap() - (1200.0 / 10.5)).abs() < 0.2);
        assert_eq!(rep.summary.ttft_p50_ms, Some(1500));
        assert_eq!(rep.summary.estimated_ttft_p50_ms, Some(4000));
        assert_eq!(rep.models.len(), 2);

        // Explicit speed_mode = "decode": strictly pure native streaming decode (only Kimi's 200 tok/s, Claude row gets tps=None!)
        let rep_decode = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("24h".into()),
                speed_mode: Some(SPEED_MODE_DECODE.into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep_decode.speed_mode, SPEED_MODE_DECODE);
        assert_eq!(rep_decode.summary.tps_precision, PRECISION_EXACT);
        assert_eq!(rep_decode.summary.speed_samples, 1);
        assert!((rep_decode.summary.tps.unwrap() - 200.0).abs() < 0.5);
        let claude_row = rep_decode.rows.iter().find(|r| r.provider == PROVIDER_CLAUDE).unwrap();
        assert_eq!(claude_row.tps, None, "estimated-only Claude row must NOT show a speed in decode mode");
        assert!((claude_row.e2e_tps.unwrap() - 100.0).abs() < 0.5);
        let kimi_row = rep_decode.rows.iter().find(|r| r.provider == PROVIDER_KIMI).unwrap();
        assert!((kimi_row.tps.unwrap() - 200.0).abs() < 0.5);
        assert!((kimi_row.e2e_tps.unwrap() - (600.0 / 4.5)).abs() < 0.5);

        // Hidden provider filtering excludes Claude cleanly
        let rep_hidden = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                hidden_providers: vec![PROVIDER_CLAUDE.into()],
                range: Some("24h".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep_hidden.summary.total_requests, 1);
        assert_eq!(rep_hidden.summary.tps_precision, PRECISION_EXACT);
        assert_eq!(rep_hidden.rows[0].model, "k2.5");

        // Model filtering isolates DeepSeek under Claude Code
        let rep_ds = mgr
            .query(&RequestMetricsQuery {
                provider: Some(PROVIDER_CLAUDE.into()),
                range: Some("24h".into()),
                model: Some("deepseek-v4.1-flash".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep_ds.summary.total_requests, 1);
        assert_eq!(rep_ds.summary.tps_precision, PRECISION_ESTIMATED);
        assert_eq!(rep_ds.rows[0].ttft_ms, Some(4000));

        // Sort by speed desc puts 133.3 tok/s Kimi before 100 tok/s Claude in e2e mode
        let rep_sorted = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("24h".into()),
                sort_by: Some("speed".into()),
                sort_dir: Some("desc".into()),
                page: Some(0),
                page_size: Some(1),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep_sorted.total_rows, 2);
        assert_eq!(rep_sorted.rows.len(), 1);
        assert_eq!(rep_sorted.rows[0].provider, PROVIDER_KIMI);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn swr_cached_read_keyset_cursor_bucket_drilldown_and_anomaly_presets() {
        let tmp = std::env::temp_dir().join(format!(
            "vibebar_req_v2_features_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("metrics.sqlite");
        let mgr = RequestMetricsManager::with_config(db_path.clone(), ScanRoots::under_home(&tmp));

        // 1. Before DB exists, query_cached returns Ok(None) cleanly without blocking.
        let cold_cached = mgr
            .query_cached(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("24h".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(cold_cached.is_none());

        // Seed deterministic events spanning two local hours and multiple anomaly profiles.
        let conn = open_metrics_db(&db_path).unwrap();
        let now_local = Local::now();
        let cur_hour_start = Local
            .from_local_datetime(
                &now_local
                    .date_naive()
                    .and_hms_opt(now_local.hour(), 0, 0)
                    .unwrap(),
            )
            .earliest()
            .unwrap()
            .timestamp_millis();
        let prev_hour_start = cur_hour_start - 3_600_000;

        type SeedRow<'a> = (
            &'a str,
            &'a str,
            &'a str,
            i64,
            i64,
            i64,
            i64,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            &'a str,
        );
        let seed_rows: &[SeedRow<'_>] = &[
            // id, provider, model, ts_ms, input, cached, output, lat, ttft, dec, prec
            // Fast normal request in current hour (200 tok/s, 90% cache hit, 800ms ttft)
            ("r5", "antigravity", "Gemini 4 Neon", cur_hour_start + 5000, 100, 900, 600, Some(3800), Some(800), Some(3000), PRECISION_EXACT),
            // Slow TTFT + slow speed + low cache hit in current hour (20 tok/s, 10% cache, 4500ms ttft)
            ("r4", "antigravity", "Gemini 4 Neon", cur_hour_start + 4000, 900, 100, 400, Some(24500), Some(4500), Some(20000), PRECISION_EXACT),
            // Large output in current hour (5000 out, 100 tok/s, 80% cache)
            ("r3", "codex", "gpt-6.1-sol", cur_hour_start + 4000, 200, 800, 5000, Some(50000), Some(1200), Some(50000), PRECISION_ESTIMATED),
            // Previous hour request (fast, high cache)
            ("r2", "claude", "claude-opus-5-5", prev_hour_start + 2000, 50, 950, 800, Some(8000), Some(900), None, PRECISION_ESTIMATED),
            // Previous hour slow TTFT
            ("r1", "claude", "claude-opus-5-5", prev_hour_start + 1000, 800, 200, 300, Some(15000), Some(3500), None, PRECISION_ESTIMATED),
        ];
        for r in seed_rows {
            conn.execute(
                "INSERT INTO request_events (
                    request_id, provider, source, model, ts_ms,
                    input_tokens, cached_input_tokens, output_tokens, reasoning_tokens, total_tokens,
                    latency_ms, ttft_ms, decode_ms, timing_precision, model_calls, file_key
                 ) VALUES (?1,?2,?2,?3,?4,?5,?6,?7,0,?8,?9,?10,?11,?12,1,'seed')",
                params![r.0, r.1, r.2, r.3, r.4, r.5, r.6, r.4 + r.5 + r.6, r.7, r.8, r.9, r.10],
            )
            .unwrap();
        }
        drop(conn);

        // 2. SWR query_cached returns immediately with cached=true and full KPIs + buckets.
        let cached_rep = mgr
            .query_cached(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("24h".into()),
                page_size: Some(2),
                ..Default::default()
            })
            .unwrap()
            .expect("cached report should be Some");
        assert!(cached_rep.cached);
        assert_eq!(cached_rep.summary.total_requests, 5);
        assert_eq!(cached_rep.total_rows, 5);
        assert_eq!(cached_rep.rows.len(), 2);
        assert!(cached_rep.has_more);
        assert_eq!(cached_rep.rows[0].request_id, "r5");
        assert_eq!(cached_rep.rows[1].request_id, "r4"); // same ts_ms as r3, r4 > r3 desc

        // 3. Keyset cursor fetches next batch cleanly with zero overlap even if a newer row arrives!
        {
            let conn2 = open_metrics_db(&db_path).unwrap();
            conn2
                .execute(
                    "INSERT INTO request_events (
                        request_id, provider, source, model, ts_ms,
                        input_tokens, cached_input_tokens, output_tokens, reasoning_tokens, total_tokens,
                        latency_ms, ttft_ms, decode_ms, timing_precision, model_calls, file_key
                     ) VALUES ('r6','antigravity','antigravity','Gemini 4 Neon',?1,100,900,500,0,1500,2000,500,1500,'exact',1,'seed')",
                    [cur_hour_start + 9000],
                )
                .unwrap();
        }
        let batch2 = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("24h".into()),
                page_size: Some(2),
                cursor_ts_ms: cached_rep.next_cursor_ts_ms,
                cursor_request_id: cached_rep.next_cursor_request_id.clone(),
                rows_only: true,
                ..Default::default()
            })
            .unwrap();
        // Even though r6 was inserted at the top, keyset cursor continues strictly at r3, r2 (no duplicate r4!).
        assert_eq!(batch2.rows.len(), 2);
        assert_eq!(batch2.rows[0].request_id, "r3");
        assert_eq!(batch2.rows[1].request_id, "r2");
        assert!(batch2.has_more);
        assert!(batch2.buckets.is_empty(), "rows_only skips bucket aggregation");

        let batch3 = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("24h".into()),
                page_size: Some(2),
                cursor_ts_ms: batch2.next_cursor_ts_ms,
                cursor_request_id: batch2.next_cursor_request_id.clone(),
                rows_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(batch3.rows.len(), 1);
        assert_eq!(batch3.rows[0].request_id, "r1");
        assert!(!batch3.has_more);

        // 4. Bucket drill-down isolates only previous hour's 2 rows (r2, r1)
        let prev_key = bucket_key_for("24h", prev_hour_start + 500).unwrap();
        let drill = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("24h".into()),
                bucket_key: Some(prev_key.clone()),
                rows_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(drill.bucket_key.as_deref(), Some(prev_key.as_str()));
        assert_eq!(drill.total_rows, 2);
        assert_eq!(drill.rows.len(), 2);
        assert_eq!(drill.rows[0].request_id, "r2");
        assert_eq!(drill.rows[1].request_id, "r1");

        // 5. Anomaly presets filter cleanly via SQL
        let slow_ttft = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("24h".into()),
                preset: Some("slow_ttft".into()),
                rows_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(slow_ttft.total_rows, 2); // r4 (4500ms) + r1 (3500ms)

        let slow_speed = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("24h".into()),
                preset: Some("slow_speed".into()),
                rows_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(slow_speed.total_rows, 2); // r4 (20 tok/s exact) + r1 (20 tok/s est)

        let large_out = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("24h".into()),
                preset: Some("large_output".into()),
                rows_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(large_out.total_rows, 1);
        assert_eq!(large_out.rows[0].request_id, "r3");

        let low_cache = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("24h".into()),
                preset: Some("low_cache".into()),
                rows_only: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(low_cache.total_rows, 2); // r4 (10%) + r1 (20%)

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn progressive_horizon_sync_2d_then_35d_preserves_older_events() {
        let tmp = std::env::temp_dir().join(format!(
            "vibebar_req_horizon_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp);
        let proj = tmp.join(".claude/projects/demo");
        fs::create_dir_all(&proj).unwrap();

        let now = Utc::now();
        // Recent file (today)
        let recent_path = proj.join("recent.jsonl");
        let t0 = (now - ChronoDuration::seconds(30)).to_rfc3339();
        let t1 = (now - ChronoDuration::seconds(24)).to_rfc3339();
        fs::write(
            &recent_path,
            format!(
                concat!(
                    "{{\"type\":\"user\",\"uuid\":\"u1\",\"timestamp\":\"{t0}\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n",
                    "{{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"timestamp\":\"{t1}\",\"message\":{{\"id\":\"m_recent\",\"model\":\"claude-sonnet-4-5\",\"stop_reason\":\"end_turn\",\"content\":[{{\"type\":\"text\",\"text\":\"ok\"}}],\"usage\":{{\"input_tokens\":100,\"output_tokens\":400}}}}}}\n"
                ),
                t0 = t0,
                t1 = t1
            ),
        )
        .unwrap();

        // Older file (10 days ago, with mtime explicitly set to 10 days ago)
        let old_path = proj.join("old10d.jsonl");
        let old_ts = now - ChronoDuration::days(10);
        let ot0 = (old_ts - ChronoDuration::seconds(10)).to_rfc3339();
        let ot1 = old_ts.to_rfc3339();
        fs::write(
            &old_path,
            format!(
                concat!(
                    "{{\"type\":\"user\",\"uuid\":\"u2\",\"timestamp\":\"{ot0}\",\"message\":{{\"role\":\"user\",\"content\":\"old\"}}}}\n",
                    "{{\"type\":\"assistant\",\"uuid\":\"a2\",\"parentUuid\":\"u2\",\"timestamp\":\"{ot1}\",\"message\":{{\"id\":\"m_old10d\",\"model\":\"claude-sonnet-4-5\",\"stop_reason\":\"end_turn\",\"content\":[{{\"type\":\"text\",\"text\":\"ok\"}}],\"usage\":{{\"input_tokens\":100,\"output_tokens\":500}}}}}}\n"
                ),
                ot0 = ot0,
                ot1 = ot1
            ),
        )
        .unwrap();
        let ten_days_ago_sys = SystemTime::now() - Duration::from_secs(10 * 86_400);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&old_path)
            .unwrap()
            .set_modified(ten_days_ago_sys)
            .unwrap();

        let db_path = tmp.join("metrics.sqlite");
        let mgr = RequestMetricsManager::with_config(db_path.clone(), ScanRoots::under_home(&tmp));

        // 1. Cold 24H query only scans the 2-day horizon (skips 10-day-old file)
        let r24 = mgr
            .query(&RequestMetricsQuery {
                provider: Some(PROVIDER_CLAUDE.into()),
                range: Some("24h".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r24.summary.total_requests, 1);
        assert_eq!(r24.rows[0].request_id, "claude:m_recent");

        // 2. SWR query_cached for 30d returns None while DB horizon is only 2d (never flashes partial 30d)
        let c30 = mgr
            .query_cached(&RequestMetricsQuery {
                provider: Some(PROVIDER_CLAUDE.into()),
                range: Some("30d".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(c30.is_none());

        // 3. Expanding to 30d scans 35-day horizon and discovers the 10-day-old file too
        let r30 = mgr
            .query(&RequestMetricsQuery {
                provider: Some(PROVIDER_CLAUDE.into()),
                range: Some("30d".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r30.summary.total_requests, 2);

        // 4. Subsequent short 24h rescan must NOT prune the 10-day-old indexed file!
        mgr.mark_stale();
        let r24_again = mgr
            .query(&RequestMetricsQuery {
                provider: Some(PROVIDER_CLAUDE.into()),
                range: Some("24h".into()),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r24_again.summary.total_requests, 1);
        let c30_after = mgr
            .query_cached(&RequestMetricsQuery {
                provider: Some(PROVIDER_CLAUDE.into()),
                range: Some("30d".into()),
                ..Default::default()
            })
            .unwrap()
            .expect("30d horizon persisted across 24h rescan");
        assert_eq!(c30_after.summary.total_requests, 2);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn p0_1_kimi_hot_scan_rescan_and_deleted_file_cleanup() {
        let tmp = std::env::temp_dir().join(format!(
            "vibebar_req_p0_1_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp);
        let wire_dir = tmp.join(".kimi-code/sessions/ws/s1/agents/main");
        fs::create_dir_all(&wire_dir).unwrap();
        let wire_path = wire_dir.join("wire.jsonl");

        let now_ms = Utc::now().timestamp_millis();
        // Scan 1: usage.record flushed before step.end (hot file)
        let part1 = format!(
            concat!(
                "{{\"type\":\"context.append_loop_event\",\"time\":{t0},\"event\":{{\"type\":\"step.begin\",\"uuid\":\"s1\",\"turnId\":\"1\",\"step\":1}}}}\n",
                "{{\"type\":\"llm.request\",\"time\":{t1},\"kind\":\"loop\",\"turnStep\":\"1.1\",\"model\":\"kimi-code/k2.5\"}}\n",
                "{{\"type\":\"usage.record\",\"time\":{t2},\"model\":\"kimi-code/k2.5\",\"usage\":{{\"inputOther\":200,\"inputCacheRead\":0,\"inputCacheCreation\":0,\"output\":400}}}}\n"
            ),
            t0 = now_ms - 5000,
            t1 = now_ms - 4900,
            t2 = now_ms - 1000
        );
        fs::write(&wire_path, &part1).unwrap();

        let db_path = tmp.join("metrics.sqlite");
        let mgr = RequestMetricsManager::with_config(db_path.clone(), ScanRoots::under_home(&tmp));
        let r1 = mgr
            .query(&RequestMetricsQuery {
                provider: Some(PROVIDER_KIMI.into()),
                range: Some("24h".into()),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r1.summary.total_requests, 1);
        assert_eq!(r1.summary.tps_precision, PRECISION_NONE);

        // Scan 2: step.end flushes; old `:ur:` row must be purged so total_requests stays 1
        let part2 = format!(
            "{part1}{{\"type\":\"context.append_loop_event\",\"time\":{t3},\"event\":{{\"type\":\"step.end\",\"uuid\":\"s1\",\"messageId\":\"km_hot_1\",\"llmFirstTokenLatencyMs\":1000,\"llmStreamDurationMs\":2000,\"usage\":{{\"inputOther\":200,\"inputCacheRead\":0,\"inputCacheCreation\":0,\"output\":400}}}}}}\n",
            t3 = now_ms
        );
        fs::write(&wire_path, &part2).unwrap();
        mgr.mark_stale();
        let r2 = mgr
            .query(&RequestMetricsQuery {
                provider: Some(PROVIDER_KIMI.into()),
                range: Some("24h".into()),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r2.summary.total_requests, 1);
        assert_eq!(r2.summary.tps_precision, PRECISION_EXACT);
        assert!((r2.summary.tps.unwrap() - (400.0 / 3.0)).abs() < 0.5);
        assert!((r2.summary.decode_tps.unwrap() - 200.0).abs() < 0.5);

        // Scan 3: file deleted from disk -> both request_events and file_sync_state pruned
        fs::remove_file(&wire_path).unwrap();
        mgr.mark_stale();
        let r3 = mgr
            .query(&RequestMetricsQuery {
                provider: Some(PROVIDER_KIMI.into()),
                range: Some("24h".into()),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r3.summary.total_requests, 0);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn p0_2_grok_subagent_fork_and_subsecond_agent_timestamp_ms() {
        let tmp = std::env::temp_dir().join(format!(
            "vibebar_req_p0_2_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp);
        let base = tmp.join(".grok/sessions/proj1");
        let parent_dir = base.join("parent");
        let sub_dir = base.join("subagent");
        let fork_dir = base.join("forked");
        fs::create_dir_all(&parent_dir).unwrap();
        fs::create_dir_all(&sub_dir).unwrap();
        fs::create_dir_all(&fork_dir).unwrap();

        let now_s = Utc::now().timestamp() - 60;
        let base_ms = now_s * 1000;
        // Parent session: sub-second TTFT (450ms) via agentTimestampMs + legacy cacheReadTokens
        fs::write(
            parent_dir.join("summary.json"),
            r#"{"current_model_id":"grok-4.6"}"#,
        )
        .unwrap();
        let parent_updates = format!(
            concat!(
                "{{\"timestamp\":{s0},\"params\":{{\"_meta\":{{\"agentTimestampMs\":{m0}}},\"update\":{{\"sessionUpdate\":\"user_message_chunk\"}}}}}}\n",
                "{{\"timestamp\":{s0},\"params\":{{\"_meta\":{{\"agentTimestampMs\":{m1}}},\"update\":{{\"sessionUpdate\":\"agent_thought_chunk\"}}}}}}\n",
                "{{\"timestamp\":{s1},\"params\":{{\"_meta\":{{\"agentTimestampMs\":{m2}}},\"update\":{{\"sessionUpdate\":\"turn_completed\",\"prompt_id\":\"shared_p1\",\"usage\":{{\"inputTokens\":1000,\"cacheReadTokens\":600,\"outputTokens\":400,\"apiDurationMs\":2500,\"modelCalls\":1}}}}}}}}\n"
            ),
            s0 = now_s,
            s1 = now_s + 2,
            m0 = base_ms + 100,
            m1 = base_ms + 550, // 450ms TTFT (< 1s, same epoch second!)
            m2 = base_ms + 2600
        );
        fs::write(parent_dir.join("updates.jsonl"), &parent_updates).unwrap();

        // Subagent child session (real summary.json schema): must be excluded completely
        fs::write(
            sub_dir.join("summary.json"),
            r#"{"current_model_id":"grok-4.6","is_subagent":true,"parent_tool_call_id":"tc1"}"#,
        )
        .unwrap();
        fs::write(sub_dir.join("updates.jsonl"), &parent_updates).unwrap();

        // Forked session: inherited_prefix_len skips lines 0..3, plus duplicate prompt_id dedup
        fs::write(
            fork_dir.join("summary.json"),
            r#"{"current_model_id":"grok-4.6","forked_at":"2026-12-07T00:00:00Z","inherited_prefix_len":3}"#,
        )
        .unwrap();
        let fork_updates = format!(
            "{parent_updates}{{\"timestamp\":{s2},\"params\":{{\"_meta\":{{\"agentTimestampMs\":{m3}}},\"update\":{{\"sessionUpdate\":\"turn_completed\",\"prompt_id\":\"shared_p1\",\"usage\":{{\"inputTokens\":1000,\"cacheReadTokens\":600,\"outputTokens\":400,\"apiDurationMs\":2500,\"modelCalls\":1}}}}}}}}\n",
            s2 = now_s + 10,
            m3 = base_ms + 10_000
        );
        fs::write(fork_dir.join("updates.jsonl"), &fork_updates).unwrap();

        let mgr = RequestMetricsManager::with_config(
            tmp.join("metrics.sqlite"),
            ScanRoots::under_home(&tmp),
        );
        let rep = mgr
            .query(&RequestMetricsQuery {
                provider: Some(PROVIDER_GROK.into()),
                range: Some("24h".into()),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep.summary.total_requests, 1);
        assert_eq!(rep.rows[0].model, "grok-4.6");
        assert_eq!(rep.rows[0].cached_input_tokens, 600);
        assert_eq!(rep.rows[0].ttft_ms, Some(450));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn p0_3_codebuddy_dedups_message_id_and_supports_anthropic_and_cache_write() {
        let now_ms = Utc::now().timestamp_millis();
        let log = format!(
            concat!(
                // Multi-block response sharing providerData.messageId without stepSeq (must collapse to 1)
                "{{\"type\":\"message\",\"role\":\"assistant\",\"id\":\"item-1\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"cb-m1\",\"requestModelId\":\"glm-5.3\",\"rawUsage\":{{\"prompt_tokens\":1000,\"prompt_cache_hit_tokens\":200,\"prompt_cache_write_tokens\":300,\"completion_tokens\":100}}}}}}\n",
                "{{\"type\":\"function_call\",\"id\":\"item-2\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"cb-m1\",\"requestModelId\":\"glm-5.3\",\"rawUsage\":{{\"prompt_tokens\":1000,\"prompt_cache_hit_tokens\":200,\"prompt_cache_write_tokens\":300,\"completion_tokens\":250}}}}}}\n",
                // Anthropic rawUsage + RFC3339 timestamp
                "{{\"type\":\"message\",\"role\":\"assistant\",\"id\":\"item-3\",\"timestamp\":\"2026-12-07T12:00:00Z\",\"providerData\":{{\"messageId\":\"cb-m2\",\"requestModelId\":\"claude-sonnet-4\",\"rawUsage\":{{\"input_tokens\":500,\"cache_creation_input_tokens\":300,\"cache_read_input_tokens\":400,\"output_tokens\":200}}}}}}\n",
                // Normalized providerData.usage only
                "{{\"type\":\"message\",\"role\":\"assistant\",\"id\":\"item-4\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"cb-m3\",\"model\":\"deepseek-v4.1-flash\",\"usage\":{{\"inputTokens\":700,\"outputTokens\":300}}}}}}\n"
            ),
            ts = now_ms
        );
        let events = parse_codebuddy_reader(Cursor::new(log.as_bytes()), "cb", 0);
        assert_eq!(events.len(), 3);
        // cb-m1: winning completion_tokens=250, inclusive prompt=1000 with hit=200 & write=300 => net=500, input=net+write=800, cached=200
        assert_eq!(events[0].request_id, "codebuddy:msg:cb-m1");
        assert_eq!(events[0].input_tokens, 800);
        assert_eq!(events[0].cached_input_tokens, 200);
        assert_eq!(events[0].output_tokens, 250);
        assert_eq!(events[0].total_tokens, 1250);
        // cb-m2: Anthropic net input=500 + cache_create=300 => input=800, cached=400, output=200
        assert_eq!(events[1].model, "claude-sonnet-4");
        assert_eq!(events[1].input_tokens, 800);
        assert_eq!(events[1].cached_input_tokens, 400);
        assert_eq!(events[1].output_tokens, 200);
        // cb-m3: normalized providerData.usage
        assert_eq!(events[2].model, "deepseek-v4.1-flash");
        assert_eq!(events[2].input_tokens, 700);
        assert_eq!(events[2].output_tokens, 300);
    }

    #[test]
    fn p1_4_sqlite_upsert_binds_latency_and_file_key_to_token_winner() {
        let tmp = std::env::temp_dir().join(format!(
            "vibebar_req_p1_4_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".claude/projects/demo")).unwrap();
        let now = Utc::now();
        let t0 = (now - ChronoDuration::seconds(30)).to_rfc3339();
        let t_full = (now - ChronoDuration::seconds(20)).to_rfc3339(); // 10s latency
        let t_part = (now - ChronoDuration::seconds(28)).to_rfc3339(); // 2s latency

        // File A (complete reply: 800 output in 10s = 80 tok/s)
        let full = format!(
            concat!(
                "{{\"type\":\"user\",\"uuid\":\"u1\",\"timestamp\":\"{t0}\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n",
                "{{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"timestamp\":\"{t_full}\",\"message\":{{\"id\":\"shared_msg\",\"model\":\"claude-sonnet-4-5\",\"stop_reason\":\"end_turn\",\"content\":[{{\"type\":\"text\",\"text\":\"done\"}}],\"usage\":{{\"input_tokens\":100,\"output_tokens\":800}}}}}}\n"
            ),
            t0 = t0,
            t_full = t_full
        );
        fs::write(tmp.join(".claude/projects/demo/a_full.jsonl"), full).unwrap();

        let mgr = RequestMetricsManager::with_config(
            tmp.join("metrics.sqlite"),
            ScanRoots::under_home(&tmp),
        );
        let r1 = mgr
            .query(&RequestMetricsQuery {
                provider: Some(PROVIDER_CLAUDE.into()),
                range: Some("24h".into()),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r1.rows.len(), 1);
        assert_eq!(r1.rows[0].output_tokens, 800);
        assert_eq!(r1.rows[0].latency_ms, Some(10_000));

        // File B (fork partial snapshot: 50 output in 2s) scanned second
        let partial = format!(
            concat!(
                "{{\"type\":\"user\",\"uuid\":\"u1\",\"timestamp\":\"{t0}\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n",
                "{{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"timestamp\":\"{t_part}\",\"message\":{{\"id\":\"shared_msg\",\"model\":\"claude-sonnet-4-5\",\"stop_reason\":\"end_turn\",\"content\":[{{\"type\":\"text\",\"text\":\"hi\"}}],\"usage\":{{\"input_tokens\":100,\"output_tokens\":50}}}}}}\n"
            ),
            t0 = t0,
            t_part = t_part
        );
        fs::write(tmp.join(".claude/projects/demo/b_partial.jsonl"), partial).unwrap();
        mgr.mark_stale();

        let r2 = mgr
            .query(&RequestMetricsQuery {
                provider: Some(PROVIDER_CLAUDE.into()),
                range: Some("24h".into()),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r2.rows.len(), 1);
        assert_eq!(r2.rows[0].output_tokens, 800);
        // Must preserve 10_000ms (80 tok/s), never spliced with partial's 2_000ms (400 tok/s)
        assert_eq!(r2.rows[0].latency_ms, Some(10_000));
        assert!((r2.rows[0].tps.unwrap() - 80.0).abs() < 0.5);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn p1_5_claude_gates_non_first_block_cancelled_fallback_and_missing_msg_id() {
        let log = concat!(
            // 1) Block 0 has NO usage; block 1 has apiBlockIndex=1 -> starts_at_first_block=false -> no fake timing
            r#"{"type":"user","uuid":"u1","timestamp":"2026-12-07T10:00:00.000Z","message":{"role":"user","content":"q"}}"#, "\n",
            r#"{"type":"api-request","id":"r1","timestamp":"2026-12-07T10:00:00.100Z"}"#, "\n",
            r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","timestamp":"2026-12-07T10:00:08.000Z","message":{"id":"m_nofirst","model":"claude-sonnet-4-5","content":[{"type":"thinking"}]}}"#, "\n",
            r#"{"type":"assistant","uuid":"a2","parentUuid":"a1","requestRef":"r1","apiBlockIndex":1,"timestamp":"2026-12-07T10:00:09.000Z","message":{"id":"m_nofirst","model":"claude-sonnet-4-5","stop_reason":"end_turn","content":[{"type":"text"}],"usage":{"input_tokens":100,"output_tokens":500}}}"#, "\n",
            // 2) Cancelled / streaming incomplete reply (stop_reason=null) -> tokens kept, timing=none
            r#"{"type":"user","uuid":"u2","parentUuid":"a2","timestamp":"2026-12-07T10:01:00.000Z","message":{"role":"user","content":"q2"}}"#, "\n",
            r#"{"type":"assistant","uuid":"a3","parentUuid":"u2","timestamp":"2026-12-07T10:01:02.000Z","message":{"id":"m_cancel","model":"deepseek-flash","stop_reason":null,"content":[{"type":"text"}],"usage":{"input_tokens":100,"output_tokens":300}}}"#, "\n",
            // 3) Simplified runner without parentUuid: consecutive assistant replies must NOT reuse stale user ts
            r#"{"type":"user","timestamp":"2026-12-07T10:02:00.000Z","message":{"role":"user","content":"q3"}}"#, "\n",
            r#"{"type":"assistant","timestamp":"2026-12-07T10:02:05.000Z","message":{"id":"m_seq1","model":"glm-5","stop_reason":"end_turn","usage":{"input_tokens":100,"output_tokens":400}}}"#, "\n",
            r#"{"type":"assistant","timestamp":"2026-12-07T10:02:20.000Z","message":{"id":"m_seq2","model":"glm-5","stop_reason":"end_turn","usage":{"input_tokens":100,"output_tokens":400}}}"#, "\n",
            // 4) Domestic gateway omitting message.id but providing shared requestRef -> collapsed to 1 event
            r#"{"type":"api-request","id":"gw_req_9","timestamp":"2026-12-07T10:03:00.000Z"}"#, "\n",
            r#"{"type":"assistant","requestRef":"gw_req_9","apiBlockIndex":0,"timestamp":"2026-12-07T10:03:02.000Z","message":{"model":"qwen4","stop_reason":null,"usage":{"input_tokens":100,"output_tokens":120}}}"#, "\n",
            r#"{"type":"assistant","requestRef":"gw_req_9","apiBlockIndex":1,"timestamp":"2026-12-07T10:03:05.000Z","message":{"model":"qwen4","stop_reason":"end_turn","usage":{"input_tokens":100,"output_tokens":500}}}"#, "\n",
        );

        let events = parse_claude_reader(Cursor::new(log.as_bytes()), "t", 0);
        assert_eq!(events.len(), 5);
        assert_eq!(events[0].request_id, "claude:m_nofirst");
        assert_eq!(events[0].latency_ms, None);
        assert_eq!(events[0].timing_precision, PRECISION_NONE);

        assert_eq!(events[1].request_id, "claude:m_cancel");
        assert_eq!(events[1].output_tokens, 300);
        assert_eq!(events[1].latency_ms, None);
        assert_eq!(events[1].timing_precision, PRECISION_NONE);

        assert_eq!(events[2].request_id, "claude:m_seq1");
        assert_eq!(events[2].latency_ms, Some(5000));
        assert_eq!(events[3].request_id, "claude:m_seq2");
        assert_eq!(events[3].latency_ms, None);

        assert_eq!(events[4].request_id, "claude:req:gw_req_9");
        assert_eq!(events[4].output_tokens, 500);
        assert_eq!(events[4].latency_ms, Some(5000));
    }

    #[test]
    fn p1_6_kimi_preserves_legacy_turns_and_attaches_step_end_timing_without_usage() {
        let log = concat!(
            // Legacy turn 1: usage.record outside step wrapper (must NOT be dropped when session upgrades)
            r#"{"type":"usage.record","time":1796644700000,"model":"kimi-code/k2","usage":{"inputOther":100,"inputCacheRead":0,"inputCacheCreation":0,"output":250}}"#, "\n",
            // Turn 2: agent.message.appended + step.end carrying timing only (no embedded usage)
            r#"{"type":"context.append_loop_event","time":1796644800000,"event":{"type":"step.begin","uuid":"s2","turnId":"2","step":1}}"#, "\n",
            r#"{"type":"llm.request","time":1796644800100,"kind":"loop","turnStep":"2.1","model":"kimi-code/k2.5"}"#, "\n",
            r#"{"type":"agent.message.appended","time":1796644804000,"message":{"message":{"role":"assistant"},"meta":{"messageId":"km_app_2","model":{"model":"kimi-code/k2.5"},"usage":{"inputOther":200,"inputCacheRead":500,"inputCacheCreation":0,"output":600}}}}"#, "\n",
            r#"{"type":"context.append_loop_event","time":1796644804100,"event":{"type":"step.end","uuid":"s2","messageId":"km_app_2","llmFirstTokenLatencyMs":1100,"llmStreamDurationMs":2400}}"#, "\n",
            // Turn 3: modern step.end with embedded usage and no messageId -> session_key in fallback ID
            r#"{"type":"context.append_loop_event","time":1796644900000,"event":{"type":"step.begin","uuid":"s3","turnId":"3","step":1}}"#, "\n",
            r#"{"type":"context.append_loop_event","time":1796644904000,"event":{"type":"step.end","uuid":"s3","llmFirstTokenLatencyMs":900,"llmStreamDurationMs":2100,"usage":{"inputOther":300,"inputCacheRead":0,"inputCacheCreation":0,"output":420}}}"#, "\n",
        );

        let events = parse_kimi_reader(Cursor::new(log.as_bytes()), "main", "sess_abc", 0);
        assert_eq!(events.len(), 3);
        // Turn 1 retained
        assert_eq!(events[0].model, "k2");
        assert_eq!(events[0].output_tokens, 250);
        // Turn 3 modern step.end (with session_key in fallback id)
        let t3 = events.iter().find(|e| e.output_tokens == 420).unwrap();
        assert!(t3.request_id.contains("sess_abc"));
        assert_eq!(t3.timing_precision, PRECISION_EXACT);
        // Turn 2 agent.message.appended enriched with step.end native timing
        let t2 = events.iter().find(|e| e.request_id == "kimi:main:km_app_2").unwrap();
        assert_eq!(t2.timing_precision, PRECISION_EXACT);
        assert_eq!(t2.ttft_ms, Some(1100));
        assert_eq!(t2.decode_ms, Some(2400));
        assert_eq!(t2.latency_ms, Some(3500));
    }

    #[test]
    fn p1_7_codex_handles_fork_thread_model_switch_compaction_and_usage_record_only() {
        let log = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-07T12:00:00.000Z","payload":{"id":"child_tid","model":"gpt-5.2"}}"#, "\n",
            // Inherited parent-thread usage_record + paired token_count -> must be skipped
            r#"{"type":"token_usage_record","timestamp":"2026-12-07T12:00:01.000Z","payload":{"thread_id":"parent_tid","response_id":"r_parent","usage":{"input_tokens":500,"cached_input_tokens":0,"output_tokens":300,"reasoning_output_tokens":0,"total_tokens":800}}}"#, "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-07T12:00:01.100Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":500,"cached_input_tokens":0,"output_tokens":300,"reasoning_output_tokens":0,"total_tokens":800},"total_token_usage":{"input_tokens":500,"cached_input_tokens":0,"output_tokens":300,"reasoning_output_tokens":0,"total_tokens":800}}}}"#, "\n",
            // Model switched via /model -> payload.thread_settings.model
            r#"{"type":"event_msg","timestamp":"2026-12-07T12:00:02.000Z","payload":{"type":"thread_settings_applied","thread_settings":{"model":"gpt-5.4-codex"}}}"#, "\n",
            // Remote compaction: token_usage_record followed by zero last_token_usage token_count -> must flush!
            r#"{"type":"response_item","timestamp":"2026-12-07T12:00:02.500Z","payload":{"type":"message","role":"user"}}"#, "\n",
            r#"{"type":"token_usage_record","timestamp":"2026-12-07T12:00:06.500Z","payload":{"thread_id":"child_tid","response_id":"r_compact","usage":{"input_tokens":800,"cached_input_tokens":400,"output_tokens":250,"reasoning_output_tokens":0,"total_tokens":1050}}}"#, "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-07T12:00:06.600Z","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":0},"total_token_usage":{"input_tokens":500,"cached_input_tokens":0,"output_tokens":300,"reasoning_output_tokens":0,"total_tokens":800}}}}"#, "\n",
            // Trailing token_usage_record-only at EOF -> must flush!
            r#"{"type":"token_usage_record","timestamp":"2026-12-07T12:00:12.000Z","payload":{"thread_id":"child_tid","response_id":"r_eof","usage":{"input_tokens":600,"cached_input_tokens":200,"output_tokens":400,"reasoning_output_tokens":0,"total_tokens":1000}}}"#, "\n",
        );

        let events = parse_codex_reader(Cursor::new(log.as_bytes()), "rollout-fork", 0);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].request_id, "codex:resp:r_compact");
        assert_eq!(events[0].model, "gpt-5.4-codex");
        assert_eq!(events[0].latency_ms, Some(4000));
        assert_eq!(events[1].request_id, "codex:resp:r_eof");
        assert_eq!(events[1].model, "gpt-5.4-codex");
        assert_eq!(events[1].output_tokens, 400);
    }

    #[test]
    fn p1_8_minimax_handles_missing_turn_id_legacy_table_and_model_names() {
        let conn = Connection::open_in_memory().unwrap();
        // Legacy-schema local_runtime_token_usage WITHOUT turn_id column
        conn.execute_batch(
            "CREATE TABLE local_runtime_token_usage (
                id INTEGER PRIMARY KEY, session_id TEXT, model TEXT, ts INTEGER,
                input_tokens INTEGER, output_tokens INTEGER, reasoning_tokens INTEGER,
                cache_read_tokens INTEGER, cache_write_tokens INTEGER
             );
             CREATE TABLE token_usage (
                id INTEGER PRIMARY KEY, session_id TEXT, model TEXT, ts INTEGER,
                input_tokens INTEGER, output_tokens INTEGER
             );",
        )
        .unwrap();
        let ts = Utc::now().timestamp_millis();
        conn.execute(
            "INSERT INTO local_runtime_token_usage VALUES (1,'s1','openrouter/deepseek-v4',?1,100,400,0,0,0)",
            [ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO token_usage VALUES (1,'s2',NULL,?1,200,300)",
            [ts],
        )
        .unwrap();

        let v2_events =
            query_minimax_requests_conn(&conn, "local_runtime_token_usage", 0).unwrap();
        assert_eq!(v2_events.len(), 1);
        assert_eq!(v2_events[0].model, "openrouter/deepseek-v4");

        let leg_events = query_minimax_requests_conn(&conn, "token_usage", 0).unwrap();
        assert_eq!(leg_events.len(), 1);
        assert_eq!(leg_events[0].model, "MiniMax");
    }

    #[test]
    fn p1_9_gemini_jsonl_handles_set_upsert_and_rewind() {
        let tmp = std::env::temp_dir().join(format!(
            "vibebar_req_p1_9_{}_{}.jsonl",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let log = concat!(
            r#"{"$set":{"sessionId":"gs_9","messages":[{"id":"m1","type":"gemini","model":"models/gemini-2.5-pro","timestamp":"2026-12-07T10:00:00Z","tokens":{"input":500,"cached":200,"output":100,"thoughts":50}},{"id":"m2","type":"gemini","model":"models/gemini-2.5-pro","timestamp":"2026-12-07T10:01:00Z","tokens":{"input":400,"cached":0,"output":200,"thoughts":0}}]}}"#, "\n",
            r#"{"$rewindTo":"m2"}"#, "\n",
            r#"{"id":"m1","type":"gemini","model":"models/gemini-2.5-pro","timestamp":"2026-12-07T10:00:05Z","tokens":{"input":500,"cached":200,"output":300,"thoughts":50}}"#, "\n",
        );
        fs::write(&tmp, log).unwrap();
        let events = parse_gemini_requests(&tmp, 0);
        let _ = fs::remove_file(&tmp);

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].request_id, "gemini:gs_9:m1");
        assert_eq!(events[0].model, "gemini-2.5-pro");
        assert_eq!(events[0].output_tokens, 300);
        assert_eq!(events[0].reasoning_tokens, 50);
    }

    #[test]
    fn p1_10_24h_buckets_cover_earliest_partial_hour_and_antigravity_rejects_partial_timing() {
        // 24H at 23:48 local time must include yesterday's 23:00 bucket (25 buckets total)
        let now_local = Local.with_ymd_and_hms(2026, 12, 7, 23, 48, 0).unwrap();
        let start_ms = range_start_ms("24h", now_local);
        let earliest_key = bucket_key_for("24h", start_ms + 1_000).unwrap();
        let buckets = build_empty_buckets("24h", now_local);
        assert_eq!(buckets.len(), 25);
        assert_eq!(buckets[0].0, earliest_key);

        // Antigravity gen_metadata with ONLY f11 (missing f12) must NOT fabricate exact latency
        let mut inner = Vec::new();
        push_bytes_field(21, b"gemini-4-neon-high", &mut inner);
        push_bytes_field(11, &make_duration(2, 0), &mut inner);
        let mut gen_blob = Vec::new();
        push_bytes_field(1, &inner, &mut gen_blob);
        let rec = decode_antigravity_gen_record(&gen_blob).unwrap();
        assert_eq!(rec.model.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(rec.latency_ms, None);
        assert_eq!(rec.ttft_ms, None);
        assert_eq!(rec.decode_ms, None);
    }

    #[test]
    fn p1_11_and_p2_13_source_filter_disambiguates_and_corrupt_db_self_heals() {
        let tmp = std::env::temp_dir().join(format!(
            "vibebar_req_p2_13_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join(".claude/projects/demo")).unwrap();
        fs::create_dir_all(tmp.join(".codebuddy/projects/demo")).unwrap();

        let now = Utc::now();
        let t0 = (now - ChronoDuration::seconds(20)).to_rfc3339();
        let t1 = (now - ChronoDuration::seconds(15)).to_rfc3339();
        let claude_log = format!(
            concat!(
                "{{\"type\":\"user\",\"uuid\":\"u1\",\"timestamp\":\"{t0}\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n",
                "{{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"timestamp\":\"{t1}\",\"message\":{{\"id\":\"cm_glm\",\"model\":\"glm-5\",\"stop_reason\":\"end_turn\",\"content\":[{{\"type\":\"text\",\"text\":\"ok\"}}],\"usage\":{{\"input_tokens\":200,\"output_tokens\":500}}}}}}\n"
            ),
            t0 = t0,
            t1 = t1
        );
        fs::write(tmp.join(".claude/projects/demo/s1.jsonl"), claude_log).unwrap();

        let cb_log = format!(
            "{{\"type\":\"message\",\"role\":\"assistant\",\"id\":\"cb1\",\"timestamp\":{ts},\"providerData\":{{\"messageId\":\"cb_glm\",\"requestModelId\":\"glm-5\",\"rawUsage\":{{\"prompt_tokens\":300,\"completion_tokens\":200}}}}}}\n",
            ts = now.timestamp_millis()
        );
        fs::write(tmp.join(".codebuddy/projects/demo/s1.jsonl"), cb_log).unwrap();

        // Corrupt the derived SQLite file beforehand -> manager must self-heal and rebuild
        let db_path = tmp.join("corrupt.sqlite");
        fs::write(&db_path, b"THIS IS NOT A VALID SQLITE DATABASE FILE").unwrap();

        let mgr = RequestMetricsManager::with_config(db_path, ScanRoots::under_home(&tmp));
        let rep_all = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("24h".into()),
                model: Some("glm-5".into()),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep_all.summary.total_requests, 2);

        // Drilling down with source = "claude" isolates only Claude's glm-5 request
        let rep_claude_only = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("24h".into()),
                model: Some("glm-5".into()),
                source: Some(PROVIDER_CLAUDE.into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep_claude_only.summary.total_requests, 1);
        assert_eq!(rep_claude_only.rows[0].source, PROVIDER_CLAUDE);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn antigravity_buffered_tool_calls_short_summaries_and_hidden_thinking_degrade_to_e2e() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE steps (
                idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER,
                metadata BLOB, step_payload BLOB
             );",
        )
        .unwrap();

        let make_gen = |model: &[u8], ttft_ms: u64, dec_ms: u64| -> Vec<u8> {
            let mut inner = Vec::new();
            push_bytes_field(21, model, &mut inner);
            push_bytes_field(
                11,
                &make_duration(ttft_ms / 1000, (ttft_ms % 1000) * 1_000_000),
                &mut inner,
            );
            push_bytes_field(
                12,
                &make_duration(dec_ms / 1000, (dec_ms % 1000) * 1_000_000),
                &mut inner,
            );
            let mut blob = Vec::new();
            push_bytes_field(1, &inner, &mut blob);
            blob
        };

        let make_payload = |has_text: bool, has_tsum: bool, has_tool: bool| -> Vec<u8> {
            let mut f20 = Vec::new();
            if has_text {
                push_bytes_field(1, b"Here is the answer.", &mut f20);
            }
            if has_tsum {
                push_bytes_field(3, b"Checking files first.", &mut f20);
            }
            if has_tool {
                push_bytes_field(7, b"edit_file", &mut f20);
            }
            let mut root = Vec::new();
            push_bytes_field(20, &f20, &mut root);
            root
        };

        let ts_secs = Utc::now().timestamp() as u64;
        let insert_step = |idx: i64,
                           model: &[u8],
                           ttft_ms: u64,
                           dec_ms: u64,
                           vis_out: u64,
                           thinking: u64,
                           payload: Vec<u8>| {
            let gblob = make_gen(model, ttft_ms, dec_ms);
            conn.execute(
                "INSERT INTO gen_metadata(idx, data) VALUES (?1, ?2)",
                params![idx, gblob],
            )
            .unwrap();
            let mut usage_pb = Vec::new();
            push_varint_field(2, 1000, &mut usage_pb);
            push_varint_field(9, thinking, &mut usage_pb);
            push_varint_field(10, vis_out, &mut usage_pb);
            let mut gen_ref = Vec::new();
            push_varint_field(3, idx as u64, &mut gen_ref);
            push_bytes_field(4, b"sess-buf", &mut gen_ref);
            let mut meta = Vec::new();
            push_bytes_field(1, &make_duration(ts_secs + idx as u64, 0), &mut meta);
            push_bytes_field(9, &usage_pb, &mut meta);
            push_bytes_field(20, &gen_ref, &mut meta);
            conn.execute(
                "INSERT INTO steps(idx, step_type, status, metadata, step_payload) VALUES (?1, 15, 3, ?2, ?3)",
                params![idx, meta, payload],
            )
            .unwrap();
        };

        // 0: Gemini pure buffered tool call (2901 tok, f11=16.0s, f12=1.356s) -> ttft & decode cleared
        insert_step(0, b"gemini-4-neon-xhigh", 15_985, 1_356, 2_501, 400, make_payload(false, false, true));
        // 1: Gemini short thinking stream (< 4000ms, e.g. 2.8s thinking buffer inflation) -> decode cleared, TTFT kept
        insert_step(1, b"gemini-4-neon-xhigh", 5_000, 2_800, 300, 350, make_payload(false, true, true));
        // 2: Gemini long streaming thinking summary (>= 4000ms) -> stays clean exact decode
        insert_step(2, b"gemini-4-neon-xhigh", 4_000, 4_500, 400, 350, make_payload(false, true, true));
        // 3: Gemini hidden reasoning prose (txt=1, tsum=0, reas=500, out=200) -> decode cleared
        insert_step(3, b"gemini-4-neon-xhigh", 6_000, 4_500, 200, 500, make_payload(true, false, false));
        // 4: Claude model in Antigravity with pure tool call -> streams tool args, stays exact even < 4s
        insert_step(4, b"claude-opus-4-6-thinking", 2_000, 2_500, 600, 0, make_payload(false, false, true));
        // 5: Zero-decode single flush (f12 = 0) -> keeps exact latency, clears ttft & decode
        insert_step(5, b"gemini-4-neon-xhigh", 7_000, 0, 500, 200, make_payload(true, false, false));
        // 6: Gemini non-thinking prose (reas=0, tsum=0, txt=1, dec=1800ms) -> stays exact decode
        insert_step(6, b"gemini-4-neon-xhigh", 2_000, 1_800, 360, 0, make_payload(true, false, false));

        let events = parse_antigravity_db_conn(&conn, "sess-buf", 0).unwrap();
        assert_eq!(events.len(), 7);

        // 0: Pure buffered tool call -> exact latency 17341ms, ttft=None, decode=None -> None in decode mode, 167.3 in e2e mode
        assert_eq!(events[0].timing_precision, PRECISION_EXACT);
        assert_eq!(events[0].latency_ms, Some(17_341));
        assert_eq!(events[0].ttft_ms, None);
        assert_eq!(events[0].decode_ms, None);
        assert_eq!(
            compute_decode_sample(2_901, PRECISION_EXACT, None, Some(17_341)),
            None,
            "buffered tool call must NOT leak into decode mode"
        );
        let e0 = compute_e2e_sample(2_901, PRECISION_EXACT, Some(17_341)).unwrap();
        assert!(e0.2, "Antigravity buffered tool call still has exact native total latency");
        assert!((e0.0 - 167.29).abs() < 0.2);

        // 1: Short thinking stream (< 4000ms) -> ttft kept, decode cleared to prevent 200+ tok/s inflation
        assert_eq!(events[1].timing_precision, PRECISION_EXACT);
        assert_eq!(events[1].ttft_ms, Some(5_000));
        assert_eq!(events[1].decode_ms, None);
        assert_eq!(events[1].latency_ms, Some(7_800));

        // 2: Clean streaming thinking summary >= 4000ms -> remains exact decode
        assert_eq!(events[2].timing_precision, PRECISION_EXACT);
        assert_eq!(events[2].ttft_ms, Some(4_000));
        assert_eq!(events[2].decode_ms, Some(4_500));
        let d2 = compute_decode_sample(750, PRECISION_EXACT, Some(4_500), Some(8_500)).unwrap();
        assert!((d2.0 - (750.0 / 4.5)).abs() < 0.1);

        // 3: Hidden reasoning prose -> decode cleared, TTFT kept
        assert_eq!(events[3].timing_precision, PRECISION_EXACT);
        assert_eq!(events[3].ttft_ms, Some(6_000));
        assert_eq!(events[3].decode_ms, None);

        // 4: Claude in Antigravity -> exact preserved even when decode < 4s
        assert_eq!(events[4].timing_precision, PRECISION_EXACT);
        assert_eq!(events[4].ttft_ms, Some(2_000));
        assert_eq!(events[4].decode_ms, Some(2_500));

        // 5: Zero decode -> latency kept, ttft & decode cleared
        assert_eq!(events[5].timing_precision, PRECISION_EXACT);
        assert_eq!(events[5].latency_ms, Some(7_000));
        assert_eq!(events[5].ttft_ms, None);
        assert_eq!(events[5].decode_ms, None);

        // 6: Non-thinking Gemini prose (reas=0, tsum=0) -> exact decode preserved
        assert_eq!(events[6].timing_precision, PRECISION_EXACT);
        assert_eq!(events[6].ttft_ms, Some(2_000));
        assert_eq!(events[6].decode_ms, Some(1_800));
    }

    #[test]
    fn claude_parent_chain_skips_zero_token_and_usage_less_same_message_chunks() {
        let log = concat!(
            // Cause 1: Zero-token first thinking chunk -> second chunk's parentUuid points to chunk 1
            r#"{"type":"user","uuid":"u1","timestamp":"2026-12-08T10:00:00.000Z","message":{"role":"user","content":"refactor"}}"#, "\n",
            r#"{"type":"assistant","uuid":"a1_zero","parentUuid":"u1","timestamp":"2026-12-08T10:02:20.000Z","message":{"id":"m_zero_lead","model":"claude-opus-4-6","stop_reason":null,"content":[{"type":"thinking","thinking":"..."}],"usage":{"input_tokens":0,"output_tokens":0}}}"#, "\n",
            r#"{"type":"assistant","uuid":"a1_final","parentUuid":"a1_zero","timestamp":"2026-12-08T10:02:20.188Z","message":{"id":"m_zero_lead","model":"claude-opus-4-6","stop_reason":"end_turn","content":[{"type":"text","text":"done"}],"usage":{"input_tokens":500,"output_tokens":21800}}}"#, "\n",
            // Cause 2: Usage-less first assistant chunk -> second chunk (no apiBlockIndex) points to chunk 1
            r#"{"type":"user","uuid":"u2","parentUuid":"a1_final","timestamp":"2026-12-08T10:05:00.000Z","message":{"role":"user","content":"next"}}"#, "\n",
            r#"{"type":"assistant","uuid":"a2_nousage","parentUuid":"u2","timestamp":"2026-12-08T10:05:09.800Z","message":{"id":"m_nousage_lead","model":"claude-sonnet-4-6","content":[{"type":"thinking","thinking":"..."}]}}"#, "\n",
            r#"{"type":"assistant","uuid":"a2_final","parentUuid":"a2_nousage","timestamp":"2026-12-08T10:05:10.000Z","message":{"id":"m_nousage_lead","model":"claude-sonnet-4-6","stop_reason":"end_turn","content":[{"type":"text","text":"ok"}],"usage":{"input_tokens":400,"output_tokens":900}}}"#, "\n",
            // Orphan zero-token assistant line must NOT be emitted
            r#"{"type":"assistant","uuid":"a3_orphan","parentUuid":"a2_final","timestamp":"2026-12-08T10:06:00.000Z","message":{"id":"m_orphan_zero","model":"claude-sonnet-4-6","stop_reason":"end_turn","usage":{"input_tokens":0,"output_tokens":0}}}"#, "\n",
        );

        let events = parse_claude_reader(Cursor::new(log.as_bytes()), "chain", 0);
        assert_eq!(events.len(), 2);

        // Must measure full 140,188ms from u1 (≈155.5 tok/s), NEVER 188ms (115,957 tok/s)!
        assert_eq!(events[0].request_id, "claude:m_zero_lead");
        assert_eq!(events[0].latency_ms, Some(140_188));
        assert_eq!(events[0].output_tokens, 21_800);

        // Must walk past a2_nousage (same msg_key) to u2 -> 10,000ms (≈90 tok/s), NEVER 200ms!
        assert_eq!(events[1].request_id, "claude:m_nousage_lead");
        assert_eq!(events[1].latency_ms, Some(10_000));
        assert_eq!(events[1].output_tokens, 900);
    }

    #[test]
    fn kimi_zero_stream_and_minimax_upper_bound_and_latency_floor() {
        // Kimi llmStreamDurationMs == 0 preserves exact latency_ms and clears ttft/decode
        let kimi_log = concat!(
            r#"{"type":"context.append_loop_event","time":1796644800000,"event":{"type":"step.begin","uuid":"s0","turnId":"t0","step":1}}"#, "\n",
            r#"{"type":"context.append_loop_event","time":1796644803000,"event":{"type":"step.end","uuid":"s0","messageId":"km_zero","llmFirstTokenLatencyMs":2500,"llmStreamDurationMs":0,"usage":{"inputOther":200,"inputCacheRead":0,"inputCacheCreation":0,"output":400}}}"#, "\n",
        );
        let k_events = parse_kimi_reader(Cursor::new(kimi_log.as_bytes()), "main", "sess", 0);
        assert_eq!(k_events.len(), 1);
        assert_eq!(k_events[0].timing_precision, PRECISION_EXACT);
        assert_eq!(k_events[0].latency_ms, Some(2500));
        assert_eq!(k_events[0].ttft_ms, None);
        assert_eq!(k_events[0].decode_ms, None);

        // MiniMax: reject candidate > ts_ms + 5000, reject req_ms < 100ms, handle dec_ms == 0
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE local_runtime_token_usage (
                id INTEGER PRIMARY KEY, session_id TEXT, turn_id TEXT, model TEXT, ts INTEGER,
                input_tokens INTEGER, output_tokens INTEGER, reasoning_tokens INTEGER,
                cache_read_tokens INTEGER, cache_write_tokens INTEGER
             );
             CREATE TABLE local_runtime_message_rows (
                id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, turn_id TEXT,
                created_at_ms INTEGER, data_json TEXT
             );",
        )
        .unwrap();
        let ts = Utc::now().timestamp_millis();
        // Row 1: only timing candidate is 60s in the future -> must NOT match
        conn.execute(
            "INSERT INTO local_runtime_token_usage VALUES (1,'s1',NULL,'MiniMax-M4',?1,100,500,0,0,0)",
            [ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO local_runtime_message_rows VALUES (1,'s1','assistant',NULL,?1,?2)",
            params![
                ts + 60_000,
                r#"{"model":"MiniMax-M4","usage":{"input_tokens":100,"output_tokens":500,"request_duration_ms":4000,"decode_duration_ms":2000}}"#
            ],
        )
        .unwrap();
        // Row 2: sub-100ms request_duration_ms -> rejected to PRECISION_NONE
        conn.execute(
            "INSERT INTO local_runtime_token_usage VALUES (2,'s2','t2','MiniMax-M4',?1,100,400,0,0,0)",
            [ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO local_runtime_message_rows VALUES (2,'s2','assistant','t2',?1,?2)",
            params![
                ts + 10,
                r#"{"model":"MiniMax-M4","usage":{"input_tokens":100,"output_tokens":400,"request_duration_ms":45,"decode_duration_ms":20}}"#
            ],
        )
        .unwrap();
        // Row 3: decode_duration_ms == 0 -> exact latency preserved, ttft/decode cleared
        conn.execute(
            "INSERT INTO local_runtime_token_usage VALUES (3,'s3','t3','MiniMax-M4',?1,100,600,0,0,0)",
            [ts],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO local_runtime_message_rows VALUES (3,'s3','assistant','t3',?1,?2)",
            params![
                ts + 10,
                r#"{"model":"MiniMax-M4","usage":{"input_tokens":100,"output_tokens":600,"request_duration_ms":3000,"decode_duration_ms":0}}"#
            ],
        )
        .unwrap();

        let mm = query_minimax_requests_conn(&conn, "local_runtime_token_usage", 0).unwrap();
        assert_eq!(mm.len(), 3);
        assert_eq!(mm[0].timing_precision, PRECISION_NONE);
        assert_eq!(mm[0].latency_ms, None);
        assert_eq!(mm[1].timing_precision, PRECISION_NONE);
        assert_eq!(mm[1].latency_ms, None);
        assert_eq!(mm[2].timing_precision, PRECISION_EXACT);
        assert_eq!(mm[2].latency_ms, Some(3000));
        assert_eq!(mm[2].ttft_ms, None);
        assert_eq!(mm[2].decode_ms, None);
    }

    #[test]
    fn rust_compute_speed_sample_and_sql_speed_expr_stay_in_exact_parity() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE request_events (
                request_id TEXT PRIMARY KEY,
                output_tokens INTEGER NOT NULL,
                reasoning_tokens INTEGER NOT NULL,
                latency_ms INTEGER,
                decode_ms INTEGER,
                timing_precision TEXT NOT NULL
             );",
        )
        .unwrap();

        // id, out, reas, lat, dec, prec, expected_decode_some, expected_e2e_exact_flag
        type ParityCase<'a> = (
            &'a str,
            u64,
            u64,
            Option<u64>,
            Option<u64>,
            &'a str,
            bool,
            Option<bool>,
        );
        let cases: &[ParityCase<'_>] = &[
            ("exact_ok", 400, 100, Some(5_000), Some(2_500), PRECISION_EXACT, true, Some(true)),
            ("exact_buf_none_dec", 2_500, 400, Some(17_341), None, PRECISION_EXACT, false, Some(true)),
            ("exact_short_dec", 300, 0, Some(4_000), Some(300), PRECISION_EXACT, false, Some(true)),
            ("exact_small_150_tok", 150, 0, Some(4_000), Some(300), PRECISION_EXACT, false, Some(true)),
            ("exact_too_few_80_tok", 80, 0, Some(4_000), Some(1_000), PRECISION_EXACT, false, None),
            ("exact_collapsed_tail", 500, 0, Some(10_000), Some(1_000), PRECISION_EXACT, false, Some(true)),
            ("exact_fast_high_ratio_ok", 800, 0, Some(3_000), Some(2_000), PRECISION_EXACT, true, Some(true)),
            ("exact_over_max_decode", 1_200, 0, Some(6_000), Some(1_000), PRECISION_EXACT, false, Some(true)),
            ("exact_over_max_even_e2e", 5_000, 0, Some(1_100), Some(100), PRECISION_EXACT, false, None),
            ("est_ok", 400, 200, Some(6_000), None, PRECISION_ESTIMATED, false, Some(false)),
            ("est_150_tok_ok", 150, 0, Some(3_000), None, PRECISION_ESTIMATED, false, Some(false)),
            ("est_too_few_tok", 80, 0, Some(3_000), None, PRECISION_ESTIMATED, false, None),
            ("est_too_fast", 2_000, 0, Some(1_500), None, PRECISION_ESTIMATED, false, None),
            ("none_prec", 1_000, 0, Some(5_000), Some(2_000), PRECISION_NONE, false, None),
        ];

        for &(id, out, reas, lat, dec, prec, _, _) in cases {
            conn.execute(
                "INSERT INTO request_events VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    id,
                    out as i64,
                    reas as i64,
                    lat.map(|v| v as i64),
                    dec.map(|v| v as i64),
                    prec
                ],
            )
            .unwrap();
        }

        for mode in [SPEED_MODE_E2E, SPEED_MODE_DECODE] {
            let sql = format!(
                "SELECT request_id, {} FROM request_events",
                sql_speed_expr_for_mode(mode)
            );
            let mut stmt = conn.prepare(&sql).unwrap();
            let sql_map: HashMap<String, Option<f64>> = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<f64>>(1)?)))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();

            for &(id, out, reas, lat, dec, prec, exp_dec, exp_e2e) in cases {
                let rust_sample = compute_speed_sample_for_mode(mode, out + reas, prec, dec, lat);
                if mode == SPEED_MODE_DECODE {
                    assert_eq!(rust_sample.is_some(), exp_dec, "decode mode case {id} mismatch");
                } else {
                    assert_eq!(
                        rust_sample.map(|s| s.2),
                        exp_e2e,
                        "e2e mode case {id} is_native mismatch"
                    );
                }
                let rust_tps = rust_sample.map(|s| s.0);
                let sql_tps = sql_map[id];
                match (rust_tps, sql_tps) {
                    (Some(a), Some(b)) => assert!(
                        (a - b).abs() < 1e-9,
                        "mode={mode} case {id} parity mismatch: rust={a} sql={b}"
                    ),
                    (None, None) => {}
                    (a, b) => panic!("mode={mode} case {id} Some/None mismatch: rust={a:?} sql={b:?}"),
                }
            }
        }
    }

    #[test]
    fn recent_live_speed_and_slice_summary_drilldown_link_accurately() {
        let now_local = Local::now();
        let now_ms = now_local.timestamp_millis();
        // 1. Recent speed prefers last 15m when newer samples exist alongside older samples
        let mut acc_15m = SpeedAccumulator::with_recent_tracking();
        // Old request 2 hours ago: 1000 tok / 20s = 50 tok/s
        acc_15m.push_fields(
            now_ms - 2 * 3_600_000,
            SPEED_MODE_E2E,
            100,
            0,
            1000,
            0,
            Some(20_000),
            Some(5_000),
            Some(15_000),
            PRECISION_EXACT,
        );
        // Recent request 2 min ago: 1000 tok / 10s = 100 tok/s
        acc_15m.push_fields(
            now_ms - 120_000,
            SPEED_MODE_E2E,
            100,
            0,
            1000,
            0,
            Some(10_000),
            Some(2_000),
            Some(8_000),
            PRECISION_EXACT,
        );
        let s15 = acc_15m.finish(SPEED_MODE_E2E, now_ms);
        assert_eq!(s15.recent_window, "15m");
        assert_eq!(s15.recent_samples, 1);
        assert!((s15.recent_tps.unwrap() - 100.0).abs() < 0.1);
        assert!((s15.tps.unwrap() - (2000.0 / 30.0)).abs() < 0.1);

        // 2. When no samples in last 15m and > 20 samples exist, falls back to last 20 samples
        let mut acc_20 = SpeedAccumulator::with_recent_tracking();
        for i in 0..25_i64 {
            let is_newer = i >= 5; // last 20 are 100 tok/s, oldest 5 are 20 tok/s
            let lat = if is_newer { 10_000 } else { 50_000 };
            acc_20.push_fields(
                now_ms - (30 - i) * 60_000 - 3_600_000,
                SPEED_MODE_E2E,
                100,
                0,
                1000,
                0,
                Some(lat),
                Some(2_000),
                Some(lat - 2_000),
                PRECISION_EXACT,
            );
        }
        let s20 = acc_20.finish(SPEED_MODE_E2E, now_ms);
        assert_eq!(s20.recent_window, "last20");
        assert_eq!(s20.recent_samples, 20);
        assert!((s20.recent_tps.unwrap() - 100.0).abs() < 0.1);

        // 3. rows_only + include_summary updates summary for bucket_key & preset slice directly from SQLite
        let tmp = std::env::temp_dir().join(format!(
            "vibebar_req_slice_summary_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("metrics.sqlite");
        let conn = open_metrics_db(&db_path).unwrap();

        let cur_hour_dt = now_local
            .with_minute(0)
            .and_then(|d| d.with_second(0))
            .and_then(|d| d.with_nanosecond(0))
            .unwrap();
        let prev_hour_dt = cur_hour_dt - ChronoDuration::hours(1);
        let cur_ts = cur_hour_dt.timestamp_millis() + 60_000;
        let prev_ts = prev_hour_dt.timestamp_millis() + 60_000;
        let prev_bucket_key = prev_hour_dt.format("%Y-%m-%d-%H").to_string();

        // Previous hour: slow 20 tok/s (200 tok / 10s), slow TTFT 8s
        conn.execute(
            "INSERT INTO request_events VALUES ('r_prev','antigravity','antigravity','Gemini 4 Neon',?1,100,900,150,50,1200,10000,8000,2000,'exact',1,'f1')",
            [prev_ts],
        ).unwrap();
        // Current hour: fast 100 tok/s (1000 tok / 10s), fast TTFT 1s
        conn.execute(
            "INSERT INTO request_events VALUES ('r_cur','antigravity','antigravity','Gemini 4 Neon',?1,100,900,800,200,2000,10000,1000,9000,'exact',1,'f1')",
            [cur_ts],
        ).unwrap();

        let rep_slice = query_report_from_conn(
            &conn,
            &RequestMetricsQuery {
                provider: Some("antigravity".into()),
                range: Some("24h".into()),
                speed_mode: Some(SPEED_MODE_E2E.into()),
                bucket_key: Some(prev_bucket_key),
                rows_only: true,
                include_summary: true,
                ..Default::default()
            },
            Utc::now().to_rfc3339(),
            1,
            true,
        )
        .unwrap();
        assert_eq!(rep_slice.total_rows, 1);
        assert_eq!(rep_slice.summary.total_requests, 1);
        assert!((rep_slice.summary.tps.unwrap() - 20.0).abs() < 0.1);
        assert_eq!(rep_slice.summary.ttft_p50_ms, Some(8000));
        assert_eq!(rep_slice.summary.visible_output_tokens, 150);
        assert_eq!(rep_slice.summary.reasoning_tokens, 50);

        // Preset slow_speed in e2e mode (< 35 tok/s) isolates r_prev and updates KPI summary too
        let rep_preset = query_report_from_conn(
            &conn,
            &RequestMetricsQuery {
                provider: Some("antigravity".into()),
                range: Some("24h".into()),
                speed_mode: Some(SPEED_MODE_E2E.into()),
                preset: Some("slow_speed".into()),
                rows_only: true,
                include_summary: true,
                ..Default::default()
            },
            Utc::now().to_rfc3339(),
            1,
            true,
        )
        .unwrap();
        assert_eq!(rep_preset.total_rows, 1);
        assert_eq!(rep_preset.summary.total_requests, 1);
        assert!((rep_preset.summary.tps.unwrap() - 20.0).abs() < 0.1);

        drop(conn);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn qoder_trae_commandcode_request_metrics_end_to_end() {
        let tmp = std::env::temp_dir().join(format!(
            "vibebar_req_qtc_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp);
        let home = tmp.join("home");
        fs::create_dir_all(&home).unwrap();
        let db_path = tmp.join("metrics.sqlite");

        let now = Utc::now();
        let ts0 = (now - ChronoDuration::seconds(10)).to_rfc3339();
        let ts1 = (now - ChronoDuration::seconds(8)).to_rfc3339();
        let ts2 = (now - ChronoDuration::seconds(4)).to_rfc3339();
        let old_ts = (now - ChronoDuration::hours(2)).to_rfc3339();
        let imported_at_ms = (now - ChronoDuration::hours(1)).timestamp_millis();

        // 1. Qoder CN native + Qoder migrated Codex session (imported line skipped)
        let qoder_cn_file = home.join(".qoder-cn/projects/p1/sess-cn.jsonl");
        fs::create_dir_all(qoder_cn_file.parent().unwrap()).unwrap();
        fs::write(
            &qoder_cn_file,
            format!(
                r#"{{"type":"assistant","uuid":"q1","timestamp":"{ts2}","message":{{"id":"qm_1","role":"assistant","model":"qoder-cn/qwen3-coder-plus","content":[{{"type":"text","text":"ok"}}],"usage":{{"input_tokens":1000,"cache_creation_input_tokens":200,"cache_read_input_tokens":800,"output_tokens":400}}}}}}"#,
                ts2 = ts2
            ),
        )
        .unwrap();

        let qoder_mig_file = home.join(".qoder/projects/p2/mig-sess.jsonl");
        fs::create_dir_all(qoder_mig_file.parent().unwrap()).unwrap();
        fs::write(
            &qoder_mig_file,
            format!(
                concat!(
                    r#"{{"type":"assistant","uuid":"imp-a","timestamp":"{old_ts}","message":{{"id":"imp_1","role":"assistant","model":"gpt-5","content":[{{"type":"text","text":"skip"}}],"usage":{{"input_tokens":80000,"output_tokens":5000}}}}}}"#,
                    "\n"
                ),
                old_ts = old_ts
            ),
        )
        .unwrap();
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
                "INSERT INTO migration_ledger VALUES ('codex', 'src-1', 'mig-sess', ?1, ?2, 'imported', 1)",
                rusqlite::params![qoder_mig_file.to_string_lossy().as_ref(), imported_at_ms],
            )
            .unwrap();
        }

        // 2. TRAE CLI rollout reusing Codex timing parser (user -> assistant -> token_count)
        let trae_file = home.join(".trae/cli/sessions/2026/12/09/rollout-2026-12-09-trae.jsonl");
        fs::create_dir_all(trae_file.parent().unwrap()).unwrap();
        fs::write(
            &trae_file,
            format!(
                concat!(
                    r#"{{"timestamp":"{ts0}","type":"turn_context","payload":{{"model":"doubao-seed-code"}}}}"#,
                    "\n",
                    r#"{{"timestamp":"{ts0}","type":"event_msg","payload":{{"type":"user_message","message":"hello"}}}}"#,
                    "\n",
                    r#"{{"timestamp":"{ts1}","type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"first token"}}]}}}}"#,
                    "\n",
                    r#"{{"timestamp":"{ts2}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":3000,"cached_input_tokens":1000,"output_tokens":600,"reasoning_output_tokens":100,"total_tokens":3600}},"last_token_usage":{{"input_tokens":3000,"cached_input_tokens":1000,"output_tokens":600,"reasoning_output_tokens":100,"total_tokens":3600}}}}}}}}"#,
                    "\n"
                ),
                ts0 = ts0,
                ts1 = ts1,
                ts2 = ts2
            ),
        )
        .unwrap();

        // 3. Command Code v3 transcript + sidecar exclusion
        let cc_ts_ms = (now - ChronoDuration::seconds(5)).timestamp_millis();
        let cc_file = home.join(".commandcode/projects/p3/sess-cc.jsonl");
        fs::create_dir_all(cc_file.parent().unwrap()).unwrap();
        let cc_body = format!(
            concat!(
                r#"{{"type":"session","version":3,"id":"sess-cc"}}"#,
                "\n",
                r#"{{"type":"model_change","id":"m1","parentId":null,"model":"anthropic/claude-sonnet-4-5"}}"#,
                "\n",
                r#"{{"type":"message","id":"a1","parentId":"m1","timestamp":{ts_ms},"message":{{"role":"assistant","content":"hi"}},"usage":{{"inputTokens":1000,"cacheReadTokens":600,"cacheWriteTokens":100,"outputTokens":250}}}}"#,
                "\n"
            ),
            ts_ms = cc_ts_ms
        );
        fs::write(&cc_file, &cc_body).unwrap();
        fs::write(
            home.join(".commandcode/projects/p3/sess-cc.checkpoints.jsonl"),
            &cc_body,
        )
        .unwrap();

        let mgr = RequestMetricsManager::with_config(db_path.clone(), ScanRoots::under_home(&home));
        let rep_all = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("7d".into()),
                page: Some(0),
                page_size: Some(20),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep_all.summary.total_requests, 3);
        assert_eq!(rep_all.summary.total_output_tokens, 400 + 600 + 250);
        let all_row_tokens: u64 = rep_all.rows.iter().map(|r| r.total_tokens).sum();
        assert_eq!(all_row_tokens, 2400 + 3600 + 1250);

        let rep_qoder = mgr
            .query(&RequestMetricsQuery {
                provider: Some("qoder".into()),
                range: Some("7d".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep_qoder.summary.total_requests, 1);
        assert_eq!(rep_qoder.summary.total_output_tokens, 400);
        assert_eq!(rep_qoder.rows[0].total_tokens, 2400);

        let rep_trae = mgr
            .query(&RequestMetricsQuery {
                provider: Some("trae".into()),
                range: Some("7d".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep_trae.summary.total_requests, 1);
        assert_eq!(rep_trae.summary.total_output_tokens, 600);
        assert_eq!(rep_trae.rows.len(), 1);
        assert_eq!(rep_trae.rows[0].total_tokens, 3600);
        assert!(
            rep_trae.rows[0].latency_ms.is_some(),
            "TRAE CLI should inherit Codex timing extraction"
        );

        let rep_cc = mgr
            .query(&RequestMetricsQuery {
                provider: Some("commandcode".into()),
                range: Some("7d".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep_cc.summary.total_requests, 1);
        assert_eq!(rep_cc.summary.total_output_tokens, 250);
        assert_eq!(rep_cc.rows[0].total_tokens, 1250);

        // Hidden provider filtering excludes hidden CLIs from All scope.
        let rep_hidden = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                hidden_providers: vec!["qoder".into(), "commandcode".into()],
                range: Some("7d".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep_hidden.summary.total_requests, 1);
        assert_eq!(rep_hidden.summary.total_output_tokens, 600);
        assert_eq!(rep_hidden.rows[0].total_tokens, 3600);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn commandcode_fork_survives_rewind_of_original_session_in_request_metrics() {
        let tmp = std::env::temp_dir().join(format!(
            "vibebar_req_cc_fork_rewind_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp);
        let home = tmp.join("home");
        let proj = home.join(".commandcode/projects/proj-cc");
        fs::create_dir_all(&proj).unwrap();
        let db_path = tmp.join("metrics.sqlite");

        let now = Utc::now();
        let ts1 = (now - ChronoDuration::seconds(30)).timestamp_millis();
        let ts2 = (now - ChronoDuration::seconds(20)).timestamp_millis();
        let ts3 = (now - ChronoDuration::seconds(10)).timestamp_millis();
        let ts4 = (now - ChronoDuration::seconds(5)).timestamp_millis();

        let orig = proj.join("orig.jsonl");
        let fork = proj.join("fork.jsonl");

        // Phase 1: orig has e2 -> e3; fork copies e2 -> e3 and adds e5.
        let orig_v1 = format!(
            concat!(
                r#"{{"type":"session","version":3,"id":"orig"}}"#,
                "\n",
                r#"{{"type":"model_change","id":"m1","parentId":null,"model":"anthropic/claude-sonnet-4-5"}}"#,
                "\n",
                r#"{{"type":"message","id":"e2","parentId":"m1","timestamp":{ts1},"message":{{"role":"assistant","content":"ok"}},"usage":{{"inputTokens":1000,"outputTokens":200,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                "\n",
                r#"{{"type":"message","id":"e3","parentId":"e2","timestamp":{ts2},"message":{{"role":"assistant","content":"shared"}},"usage":{{"inputTokens":1500,"outputTokens":300,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                "\n"
            ),
            ts1 = ts1,
            ts2 = ts2
        );
        let fork_body = format!(
            concat!(
                r#"{{"type":"session","version":3,"id":"fork"}}"#,
                "\n",
                r#"{{"type":"model_change","id":"m1","parentId":null,"model":"anthropic/claude-sonnet-4-5"}}"#,
                "\n",
                r#"{{"type":"message","id":"e2","parentId":"m1","timestamp":{ts1},"message":{{"role":"assistant","content":"ok"}},"usage":{{"inputTokens":1000,"outputTokens":200,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                "\n",
                r#"{{"type":"message","id":"e3","parentId":"e2","timestamp":{ts2},"message":{{"role":"assistant","content":"shared"}},"usage":{{"inputTokens":1500,"outputTokens":300,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                "\n",
                r#"{{"type":"message","id":"e5","parentId":"e3","timestamp":{ts3},"message":{{"role":"assistant","content":"forked"}},"usage":{{"inputTokens":900,"outputTokens":100,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                "\n"
            ),
            ts1 = ts1,
            ts2 = ts2,
            ts3 = ts3
        );
        fs::write(&orig, &orig_v1).unwrap();
        fs::write(&fork, &fork_body).unwrap();
        // Backdate both files so neither is hot on first scan.
        let backdate = SystemTime::now() - Duration::from_secs(60);
        for p in [&orig, &fork] {
            if let Ok(f) = fs::File::options().write(true).open(p) {
                let _ = f.set_modified(backdate);
            }
        }

        let mgr = RequestMetricsManager::with_config(db_path.clone(), ScanRoots::under_home(&home));
        let rep1 = mgr
            .query(&RequestMetricsQuery {
                provider: Some("commandcode".into()),
                range: Some("7d".into()),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep1.summary.total_requests, 3, "e2, e3 (deduped), e5");

        // Phase 2: user /rewinds orig.jsonl back to e2 and creates e4 (dropping e3 from orig).
        // fork.jsonl is untouched, yet e3 MUST remain alive in SQLite!
        let orig_v2 = format!(
            concat!(
                "{orig_v1}",
                r#"{{"type":"message","id":"e4","parentId":"e2","timestamp":{ts4},"message":{{"role":"assistant","content":"rewound branch"}},"usage":{{"inputTokens":700,"outputTokens":150,"cacheReadTokens":0,"cacheWriteTokens":0}}}}"#,
                "\n"
            ),
            orig_v1 = orig_v1,
            ts4 = ts4
        );
        fs::write(&orig, &orig_v2).unwrap();
        mgr.mark_stale();

        let rep2 = mgr
            .query(&RequestMetricsQuery {
                provider: Some("commandcode".into()),
                range: Some("7d".into()),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            rep2.summary.total_requests, 4,
            "e2, e3 (surviving in untouched fork.jsonl), e4, e5 must all be present"
        );
        assert_eq!(
            rep2.summary.total_output_tokens,
            200 + 300 + 100 + 150,
            "e3 output tokens must not be lost when orig.jsonl rewinds past e3"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn qoder_migration_db_runtime_creation_multi_db_and_wal_invalidate_cache() {
        let tmp = std::env::temp_dir().join(format!(
            "vibebar_req_qoder_mig_wal_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp);
        let home = tmp.join("home");
        let db_path = tmp.join("metrics.sqlite");

        let now = Utc::now();
        let ts = (now - ChronoDuration::seconds(60)).to_rfc3339();
        let imported_at_ms = now.timestamp_millis();

        let global_file = home.join(".qoder/projects/p1/imp-global.jsonl");
        let cn_file = home.join(".qoder-cn/projects/p2/imp-cn.jsonl");
        for f in [&global_file, &cn_file] {
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(
                f,
                format!(
                    r#"{{"type":"assistant","uuid":"u1","timestamp":"{ts}","message":{{"id":"m_{name}","role":"assistant","model":"gpt-5","content":[{{"type":"text","text":"imported"}}],"usage":{{"input_tokens":5000,"output_tokens":500}}}}}}"#,
                    ts = ts,
                    name = f.file_stem().unwrap().to_string_lossy()
                ),
            )
            .unwrap();
            let backdate = SystemTime::now() - Duration::from_secs(60);
            if let Ok(file) = fs::File::options().write(true).open(f) {
                let _ = file.set_modified(backdate);
            }
        }

        // Manager constructed BEFORE any sessionMigration.sqlite exists!
        let mgr = RequestMetricsManager::with_config(db_path.clone(), ScanRoots::under_home(&home));
        let rep0 = mgr
            .query(&RequestMetricsQuery {
                provider: Some("qoder".into()),
                range: Some("7d".into()),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep0.summary.total_requests, 2);

        // Step 1: Global DB created at runtime -> must be discovered and skip imp-global.jsonl.
        let global_db =
            home.join("Library/Application Support/com.qoder.app.stable/sessionMigration.sqlite");
        fs::create_dir_all(global_db.parent().unwrap()).unwrap();
        {
            let conn = rusqlite::Connection::open(&global_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE migration_ledger (
                    source_product TEXT NOT NULL,
                    source_ref TEXT NOT NULL,
                    target_session_id TEXT NOT NULL,
                    target_jsonl_path TEXT NOT NULL,
                    imported_at INTEGER NOT NULL,
                    status TEXT NOT NULL,
                    emitted_line_count INTEGER NOT NULL DEFAULT 0
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO migration_ledger VALUES ('codex','s1','imp-global',?1,?2,'imported',1)",
                rusqlite::params![global_file.to_string_lossy().as_ref(), imported_at_ms],
            )
            .unwrap();
        }
        let backdate = SystemTime::now() - Duration::from_secs(60);
        if let Ok(f) = fs::File::options().write(true).open(&global_db) {
            let _ = f.set_modified(backdate);
        }

        mgr.mark_stale();
        let rep1 = mgr
            .query(&RequestMetricsQuery {
                provider: Some("qoder".into()),
                range: Some("7d".into()),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            rep1.summary.total_requests, 1,
            "runtime-created Global migration DB must invalidate cache and drop imp-global"
        );

        // Step 2: Second DB (CN) created in WAL mode; keep an open reader so a subsequent insert
        // stays in `-wal` without checkpointing the main `.sqlite` file!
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
        if let Ok(f) = fs::File::options().write(true).open(&cn_db) {
            let _ = f.set_modified(backdate);
        }
        // Sync once with empty CN DB so its base stamp is recorded.
        mgr.mark_stale();
        let rep_empty_cn = mgr
            .query(&RequestMetricsQuery {
                provider: Some("qoder".into()),
                range: Some("7d".into()),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rep_empty_cn.summary.total_requests, 1);

        // Hold an active WAL snapshot reader and write a new migration row into `-wal` only.
        let wal_pin = rusqlite::Connection::open(&cn_db).unwrap();
        wal_pin.execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM migration_ledger;").unwrap();
        let writer = rusqlite::Connection::open(&cn_db).unwrap();
        writer.execute_batch("PRAGMA wal_autocheckpoint = 0;").unwrap();
        writer
            .execute(
                "INSERT INTO migration_ledger VALUES ('codex','s2','imp-cn',?1,?2,'imported',1)",
                rusqlite::params![cn_file.to_string_lossy().as_ref(), imported_at_ms],
            )
            .unwrap();

        mgr.mark_stale();
        let rep2 = mgr
            .query(&RequestMetricsQuery {
                provider: Some("qoder".into()),
                range: Some("7d".into()),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            rep2.summary.total_requests, 0,
            "second migration DB (CN) uncheckpointed -wal write must invalidate cache and skip imp-cn"
        );

        drop(writer);
        drop(wal_pin);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    #[ignore = "scans real local CLI logs on this machine into a temp SQLite DB"]
    fn live_smoke_real_local_request_metrics() {
        let tmp_db = std::env::temp_dir().join(format!(
            "vibebar_live_req_metrics_{}.sqlite",
            std::process::id()
        ));
        let _ = fs::remove_file(&tmp_db);
        let mgr = RequestMetricsManager::with_config(tmp_db.clone(), ScanRoots::from_env());

        // Cold 30D sync across all real local CLI logs
        let t0 = Instant::now();
        let rep_all = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("30d".into()),
                page: Some(0),
                page_size: Some(10),
                force: true,
                ..Default::default()
            })
            .unwrap();
        let cold_ms = t0.elapsed().as_millis();

        // Warm query (freshness cache hit + SQLite read)
        let t1 = Instant::now();
        let rep_24h = mgr
            .query(&RequestMetricsQuery {
                provider: Some("all".into()),
                range: Some("24h".into()),
                page: Some(0),
                page_size: Some(10),
                force: false,
                ..Default::default()
            })
            .unwrap();
        let warm_ms = t1.elapsed().as_millis();

        println!(
            "=== LIVE 30D ALL (cold={}ms) === total={} timed={} speed_samples={} tps={:?} ({}) ttft_p50={:?}ms ttft_p95={:?}ms ({})",
            cold_ms,
            rep_all.summary.total_requests,
            rep_all.summary.timed_requests,
            rep_all.summary.speed_samples,
            rep_all.summary.tps.map(|v| (v * 10.0).round() / 10.0),
            rep_all.summary.tps_precision,
            rep_all.summary.ttft_p50_ms,
            rep_all.summary.ttft_p95_ms,
            rep_all.summary.ttft_precision,
        );
        println!(
            "=== LIVE 24H ALL (warm={}ms) === total={} timed={} tps={:?} ({}) ttft_p50={:?}ms",
            warm_ms,
            rep_24h.summary.total_requests,
            rep_24h.summary.timed_requests,
            rep_24h.summary.tps.map(|v| (v * 10.0).round() / 10.0),
            rep_24h.summary.tps_precision,
            rep_24h.summary.ttft_p50_ms,
        );

        for &prov in ALL_PROVIDERS {
            let p_rep = mgr
                .query(&RequestMetricsQuery {
                    provider: Some(prov.into()),
                    range: Some("30d".into()),
                    page: Some(0),
                    page_size: Some(0),
                    force: false,
                    ..Default::default()
                })
                .unwrap();
            let top_models: Vec<String> = p_rep
                .models
                .iter()
                .take(4)
                .map(|m| {
                    format!(
                        "{}(n={},tps={:?},ttft={:?})",
                        m.model,
                        m.requests,
                        m.tps.map(|v| v.round() as u64),
                        m.ttft_p50_ms
                    )
                })
                .collect();
            println!(
                "  [{prov:11}] reqs={:5} speed_n={:4} tps={:?} ({:9}) ttft_p50={:?}ms | top={:?}",
                p_rep.summary.total_requests,
                p_rep.summary.speed_samples,
                p_rep.summary.tps.map(|v| (v * 10.0).round() / 10.0),
                p_rep.summary.tps_precision,
                p_rep.summary.ttft_p50_ms,
                top_models
            );
        }

        let _ = fs::remove_file(&tmp_db);
        let _ = fs::remove_file(tmp_db.with_extension("sqlite-wal"));
        let _ = fs::remove_file(tmp_db.with_extension("sqlite-shm"));
    }
}
