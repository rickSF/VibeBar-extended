use chrono::{DateTime, Datelike, Duration as ChronoDuration, Local, NaiveDate, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub(crate) const SCAN_DAYS: i64 = 30;
pub const LONG_RANGE_DAYS: i64 = 180;
/// 27 full ISO weeks (189 days) cleanly covers 30D (5 ISO weeks), 90D (13 ISO weeks),
/// 180D (26 ISO weeks = 176..182 days) in Share Studio, and exact 180-day Overview/Models ranges.
pub const HEATMAP_SCAN_DAYS: i64 = 189;
pub const HEATMAP_SCHEMA_VERSION: u32 = 8;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenTotals {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub turns: u64,
}

impl TokenTotals {
    pub(crate) fn add(&mut self, other: &TokenTotals) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(other.cached_input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.turns = self.turns.saturating_add(other.turns);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelUsageRow {
    pub model: String,
    pub source: String,
    pub totals: TokenTotals,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyUsagePoint {
    pub date: String,
    pub total_tokens: u64,
    pub antigravity_tokens: u64,
    pub gemini_tokens: u64,
    pub codex_tokens: u64,
    pub claude_tokens: u64,
    #[serde(default)]
    pub grok_tokens: u64,
    #[serde(default)]
    pub kimi_tokens: u64,
    #[serde(default)]
    pub minimax_tokens: u64,
    #[serde(default)]
    pub codebuddy_tokens: u64,
    #[serde(default)]
    pub qoder_tokens: u64,
    #[serde(default)]
    pub trae_tokens: u64,
    #[serde(default)]
    pub commandcode_tokens: u64,
    #[serde(default)]
    pub totals: TokenTotals,
    #[serde(default)]
    pub antigravity: TokenTotals,
    #[serde(default)]
    pub gemini: TokenTotals,
    #[serde(default)]
    pub codex: TokenTotals,
    #[serde(default)]
    pub claude: TokenTotals,
    #[serde(default)]
    pub grok: TokenTotals,
    #[serde(default)]
    pub kimi: TokenTotals,
    #[serde(default)]
    pub minimax: TokenTotals,
    #[serde(default)]
    pub codebuddy: TokenTotals,
    #[serde(default)]
    pub qoder: TokenTotals,
    #[serde(default)]
    pub trae: TokenTotals,
    #[serde(default)]
    pub commandcode: TokenTotals,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RangeUsageSummary {
    pub totals: TokenTotals,
    pub antigravity: TokenTotals,
    pub gemini: TokenTotals,
    pub codex: TokenTotals,
    pub claude: TokenTotals,
    #[serde(default)]
    pub grok: TokenTotals,
    #[serde(default)]
    pub kimi: TokenTotals,
    #[serde(default)]
    pub minimax: TokenTotals,
    #[serde(default)]
    pub codebuddy: TokenTotals,
    #[serde(default)]
    pub qoder: TokenTotals,
    #[serde(default)]
    pub trae: TokenTotals,
    #[serde(default)]
    pub commandcode: TokenTotals,
    pub models: Vec<ModelUsageRow>,
    pub daily: Vec<DailyUsagePoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalTokenUsageReport {
    pub provider_filter: String,
    pub scanned_at: String,
    pub scan_duration_ms: u64,
    pub antigravity_sessions: u64,
    pub gemini_sessions: u64,
    pub codex_sessions: u64,
    pub claude_sessions: u64,
    #[serde(default)]
    pub grok_sessions: u64,
    #[serde(default)]
    pub kimi_sessions: u64,
    #[serde(default)]
    pub minimax_sessions: u64,
    #[serde(default)]
    pub codebuddy_sessions: u64,
    #[serde(default)]
    pub qoder_sessions: u64,
    #[serde(default)]
    pub trae_sessions: u64,
    #[serde(default)]
    pub commandcode_sessions: u64,
    #[serde(default)]
    pub workbuddy_sessions: u64,
    #[serde(default)]
    pub doubaowork_sessions: u64,
    #[serde(default)]
    pub dsh_sessions: u64,
    #[serde(default)]
    pub custom_sessions: u64,
    pub today: RangeUsageSummary,
    pub last_7d: RangeUsageSummary,
    pub last_30d: RangeUsageSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalTokenRangeReport {
    pub provider_filter: String,
    pub days: u32,
    pub scanned_at: String,
    pub scan_duration_ms: u64,
    pub summary: RangeUsageSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeatmapDayPoint {
    pub date: String,
    pub totals: TokenTotals,
    pub antigravity: TokenTotals,
    pub gemini: TokenTotals,
    pub codex: TokenTotals,
    pub claude: TokenTotals,
    #[serde(default)]
    pub grok: TokenTotals,
    #[serde(default)]
    pub kimi: TokenTotals,
    #[serde(default)]
    pub minimax: TokenTotals,
    #[serde(default)]
    pub codebuddy: TokenTotals,
    #[serde(default)]
    pub qoder: TokenTotals,
    #[serde(default)]
    pub trae: TokenTotals,
    #[serde(default)]
    pub commandcode: TokenTotals,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeatmapUsageReport {
    #[serde(default)]
    pub schema_version: u32,
    pub today: String,
    pub days_scanned: u32,
    pub scanned_at: String,
    pub scan_duration_ms: u64,
    pub daily: Vec<HeatmapDayPoint>,
    #[serde(default)]
    pub models_30d: Vec<ModelUsageRow>,
    #[serde(default)]
    pub models_90d: Vec<ModelUsageRow>,
    #[serde(default)]
    pub models_180d: Vec<ModelUsageRow>,
}

#[derive(Debug, Clone)]
pub(crate) struct UsageEvent {
    pub local_date: NaiveDate,
    pub source: &'static str,
    pub model: String,
    pub totals: TokenTotals,
}

#[derive(Debug, Clone, Default)]
struct AgyGenInfo {
    model: Option<String>,
    last_step_index: Option<i64>,
    uncached_input: u64,
    cached_input: u64,
    billed_output: u64,
    text_output: Option<u64>,
    reasoning_output: u64,
    has_usage_metadata: bool,
}

#[derive(Debug, Clone)]
struct AgyStepUsage {
    local_date: NaiveDate,
    model: Option<String>,
    totals: TokenTotals,
}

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

/// Safe ceiling to filter sentinel values (e.g. u64::MAX) occasionally written by Antigravity.
fn safe_tok(v: Option<u64>) -> Option<u64> {
    v.filter(|&x| x <= 1_000_000_000)
}

fn resolve_antigravity_model(inner: &[(u64, ProtoVal<'_>)]) -> Option<String> {
    let base = find_bytes(inner, 19)
        .map(|b| String::from_utf8_lossy(b).trim().to_string())
        .filter(|s| !s.is_empty());
    let tiered = find_bytes(inner, 21)
        .map(|b| String::from_utf8_lossy(b).trim().to_string())
        .filter(|s| !s.is_empty());

    // Map known Antigravity orchestrator aliases to concrete model identifiers.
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
}

/// Parse Antigravity protobuf `StepUsage` (used in both `gen_metadata` f4 and `steps.metadata` f9):
/// - tag 1: Model Enum ID (NOT tokens — intentionally ignored!)
/// - tag 2: fresh prompt input tokens
/// - tag 3: billed total output tokens (fallback when tag 10 is absent)
/// - tag 4: cache creation (write) tokens (folded into uncached input like Claude)
/// - tag 5: cache read tokens
/// - tag 9: thinking / reasoning output tokens
/// - tag 10: visible response output tokens
fn parse_antigravity_step_usage(
    usage_bytes: &[u8],
) -> Option<(u64, u64, u64, Option<u64>, u64)> {
    let f = parse_proto_fields(usage_bytes)?;
    let prompt_input = safe_tok(find_varint(&f, 2));
    let billed_output = safe_tok(find_varint(&f, 3));
    let cache_write = safe_tok(find_varint(&f, 4));
    let cache_read = safe_tok(find_varint(&f, 5));
    let thinking = safe_tok(find_varint(&f, 9));
    let response_output = safe_tok(find_varint(&f, 10));

    if prompt_input.is_none()
        && billed_output.is_none()
        && cache_write.is_none()
        && cache_read.is_none()
        && thinking.is_none()
        && response_output.is_none()
    {
        return None;
    }

    let uncached_input = prompt_input
        .unwrap_or(0)
        .saturating_add(cache_write.unwrap_or(0));
    let cached_input = cache_read.unwrap_or(0);
    Some((
        uncached_input,
        cached_input,
        billed_output.unwrap_or(0),
        response_output,
        thinking.unwrap_or(0),
    ))
}

fn build_antigravity_totals(
    uncached_input: u64,
    cached_input: u64,
    billed_output: u64,
    text_output: Option<u64>,
    reasoning_output: u64,
) -> Option<TokenTotals> {
    let (output, reasoning) = match text_output {
        Some(vis) => (vis, reasoning_output),
        None => {
            let clamped_reasoning = reasoning_output.min(billed_output);
            (billed_output.saturating_sub(clamped_reasoning), clamped_reasoning)
        }
    };
    let total = uncached_input
        .saturating_add(cached_input)
        .saturating_add(output)
        .saturating_add(reasoning);
    if total == 0 {
        return None;
    }
    Some(TokenTotals {
        input_tokens: uncached_input,
        cached_input_tokens: cached_input,
        output_tokens: output,
        reasoning_tokens: reasoning,
        total_tokens: total,
        turns: 1,
    })
}

/// Extract native usage metadata from Antigravity SQLite `gen_metadata.data` protobuf blobs.
fn extract_antigravity_gen_info(buf: &[u8]) -> Option<AgyGenInfo> {
    let root = parse_proto_fields(buf)?;
    let f1 = find_bytes(&root, 1)?;
    let inner = parse_proto_fields(f1)?;

    let mut info = AgyGenInfo {
        model: resolve_antigravity_model(&inner),
        ..Default::default()
    };

    for (num, val) in &inner {
        if *num != 20 {
            continue;
        }
        let ProtoVal::Bytes(kv_bytes) = val else {
            continue;
        };
        if let Some(kv) = parse_proto_fields(kv_bytes) {
            if let (Some(k), Some(v)) = (find_bytes(&kv, 1), find_bytes(&kv, 2)) {
                if k == b"last_step_index" {
                    if let Ok(parsed) = String::from_utf8_lossy(v).trim().parse::<i64>() {
                        info.last_step_index = Some(parsed);
                    }
                }
            }
        }
    }

    if let Some(f4_bytes) = find_bytes(&inner, 4) {
        if let Some((uncached_input, cached_input, billed_output, text_output, reasoning_output)) =
            parse_antigravity_step_usage(f4_bytes)
        {
            info.has_usage_metadata = true;
            info.uncached_input = uncached_input;
            info.cached_input = cached_input;
            info.billed_output = billed_output;
            info.text_output = text_output;
            info.reasoning_output = reasoning_output;
        }
    }

    if info.has_usage_metadata || info.model.is_some() {
        Some(info)
    } else {
        None
    }
}

fn has_active_wal_or_shm(path: &Path) -> bool {
    let wal_or_shm_active = |p: &Path| {
        let mut wal_os = p.as_os_str().to_os_string();
        wal_os.push("-wal");
        if fs::metadata(PathBuf::from(wal_os))
            .map(|m| m.len() > 0)
            .unwrap_or(false)
        {
            return true;
        }
        let mut shm_os = p.as_os_str().to_os_string();
        shm_os.push("-shm");
        fs::metadata(PathBuf::from(shm_os)).is_ok()
    };
    if wal_or_shm_active(path) {
        return true;
    }
    path.canonicalize()
        .ok()
        .filter(|canonical| canonical != path)
        .is_some_and(|canonical| wal_or_shm_active(&canonical))
}

fn encode_sqlite_file_uri(abs_path: &Path) -> Option<String> {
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
    uri.push_str("?immutable=1");
    Some(uri)
}

fn is_sqlite_retryable_read_err(err: &rusqlite::Error, is_immutable: bool) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(e, _)
            if matches!(
                e.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) || (is_immutable && e.code == rusqlite::ErrorCode::DatabaseCorrupt)
    )
}

fn open_antigravity_db_normal(db_path: &Path) -> Result<Connection, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags)
        .map_err(|e| format!("Failed to open Antigravity DB {}: {e}", db_path.display()))?;
    let _ = conn.busy_timeout(Duration::from_millis(500));
    conn.prepare("SELECT 1 FROM sqlite_master LIMIT 1")
        .map_err(|e| format!("Antigravity DB unreadable {}: {e}", db_path.display()))?;
    Ok(conn)
}

/// Open an Antigravity conversation SQLite DB read-only.
/// Uses `immutable=1` URI when no active `-wal` or `-shm` exists so SQLite never creates or
/// touches `-wal`/`-shm` sibling files on read. Returns `(Connection, is_immutable)` so callers
/// can retry via normal read-only open if a concurrent writer triggers `SQLITE_CORRUPT`.
fn open_antigravity_db(db_path: &Path) -> Result<(Connection, bool), String> {
    if !db_path.is_file() {
        return Err(format!("Antigravity DB not found: {}", db_path.display()));
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;

    // Fast, side-effect-free path: when no active WAL/SHM exists, open with `immutable=1`
    // first so SQLite NEVER creates/touches/deletes `-wal` or `-shm` files on read
    // (preserving file mtime stamps for incremental indexing & avoiding disk writes).
    if !has_active_wal_or_shm(db_path) {
        let abs = if db_path.is_absolute() {
            Some(db_path.to_path_buf())
        } else {
            std::env::current_dir().ok().map(|cwd| cwd.join(db_path))
        };
        if let Some(uri) = abs.as_deref().and_then(encode_sqlite_file_uri) {
            if let Ok(conn) = Connection::open_with_flags(&uri, flags | OpenFlags::SQLITE_OPEN_URI) {
                let _ = conn.busy_timeout(Duration::ZERO);
                if conn.prepare("SELECT 1 FROM sqlite_master LIMIT 1").is_ok() {
                    return Ok((conn, true));
                }
            }
        }
    }

    Ok((open_antigravity_db_normal(db_path)?, false))
}

fn parse_proto_timestamp_local_date(ts_bytes: &[u8]) -> Option<NaiveDate> {
    let fields = parse_proto_fields(ts_bytes)?;
    let secs = find_varint(&fields, 1)? as i64;
    if secs <= 0 {
        return None;
    }
    let nanos = find_varint(&fields, 2).unwrap_or(0).min(999_999_999) as u32;
    DateTime::<Utc>::from_timestamp(secs, nanos).map(|dt| dt.with_timezone(&Local).date_naive())
}

/// Primary Antigravity extraction path: reads completed planner steps (`step_type=15 AND status=3`)
/// directly from `steps.metadata`, skipping forked steps (`source_session != session_id`) and
/// joining `gen_metadata` by generation index for exact model attribution.
fn read_antigravity_steps_table(
    conn: &Connection,
    session_uuid: &str,
    gen_models: &HashMap<i64, String>,
    is_immutable: bool,
) -> Result<Option<Vec<AgyStepUsage>>, String> {
    let mut stmt = match conn
        .prepare("SELECT metadata FROM steps WHERE step_type=15 AND status=3 ORDER BY idx")
    {
        Ok(stmt) => stmt,
        Err(e) if is_sqlite_retryable_read_err(&e, is_immutable) => {
            return Err(format!("Antigravity steps prepare retryable: {e}"));
        }
        Err(_) => return Ok(None),
    };
    let rows = match stmt.query_map([], |row| row.get::<_, Option<Vec<u8>>>(0)) {
        Ok(rows) => rows,
        Err(e) if is_sqlite_retryable_read_err(&e, is_immutable) => {
            return Err(format!("Antigravity steps query retryable: {e}"));
        }
        Err(_) => return Ok(None),
    };

    let mut out = Vec::new();
    let mut saw_any_step_usage = false;

    for row_res in rows {
        let blob_opt = match row_res {
            Ok(v) => v,
            Err(e) if is_sqlite_retryable_read_err(&e, is_immutable) => {
                return Err(format!("Antigravity steps row retryable: {e}"));
            }
            Err(_) => continue,
        };
        let Some(blob) = blob_opt else {
            continue;
        };
        let Some(meta) = parse_proto_fields(&blob) else {
            continue;
        };
        let Some(usage_bytes) = find_bytes(&meta, 9) else {
            continue;
        };
        let Some((uncached_input, cached_input, billed_output, text_output, reasoning_output)) =
            parse_antigravity_step_usage(usage_bytes)
        else {
            continue;
        };
        saw_any_step_usage = true;

        // Skip forked steps replayed from another session.
        let mut model: Option<String> = None;
        if let Some(gen_ref_bytes) = find_bytes(&meta, 20) {
            if let Some(gen_ref) = parse_proto_fields(gen_ref_bytes) {
                if let Some(src_bytes) = find_bytes(&gen_ref, 4) {
                    let src = String::from_utf8_lossy(src_bytes).trim().to_string();
                    if !src.is_empty() && !src.eq_ignore_ascii_case(session_uuid) {
                        continue;
                    }
                }
                // Protobuf v3 omits scalar fields equal to default `0`, so an absent
                // tag 3 inside `gen_ref` (tag 20) refers to generation index 0.
                let gen_idx = find_varint(&gen_ref, 3).unwrap_or(0);
                if let Ok(idx_i64) = i64::try_from(gen_idx) {
                    model = gen_models.get(&idx_i64).cloned();
                }
            }
        }

        let Some(created_bytes) = find_bytes(&meta, 1) else {
            continue;
        };
        let Some(local_date) = parse_proto_timestamp_local_date(created_bytes) else {
            continue;
        };
        let Some(totals) = build_antigravity_totals(
            uncached_input,
            cached_input,
            billed_output,
            text_output,
            reasoning_output,
        ) else {
            continue;
        };

        out.push(AgyStepUsage {
            local_date,
            model,
            totals,
        });
    }

    if saw_any_step_usage {
        Ok(Some(out))
    } else {
        Ok(None)
    }
}

fn read_antigravity_gen_metadata(
    conn: &Connection,
    is_immutable: bool,
) -> Result<(HashMap<i64, String>, HashMap<i64, AgyGenInfo>), String> {
    let mut gen_models = HashMap::new();
    let mut step_map = HashMap::new();

    let mut stmt = match conn.prepare("SELECT idx, data FROM gen_metadata ORDER BY idx") {
        Ok(stmt) => stmt,
        Err(e) if is_sqlite_retryable_read_err(&e, is_immutable) => {
            return Err(format!("Antigravity gen_metadata prepare retryable: {e}"));
        }
        Err(_) => return Ok((gen_models, step_map)),
    };
    let rows = match stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))) {
        Ok(rows) => rows,
        Err(e) if is_sqlite_retryable_read_err(&e, is_immutable) => {
            return Err(format!("Antigravity gen_metadata query retryable: {e}"));
        }
        Err(_) => return Ok((gen_models, step_map)),
    };

    for row_res in rows {
        let (idx, blob) = match row_res {
            Ok(pair) => pair,
            Err(e) if is_sqlite_retryable_read_err(&e, is_immutable) => {
                return Err(format!("Antigravity gen_metadata row retryable: {e}"));
            }
            Err(_) => continue,
        };
        if let Some(info) = extract_antigravity_gen_info(&blob) {
            if let Some(ref m) = info.model {
                gen_models.insert(idx, m.clone());
            }
            if info.has_usage_metadata {
                if let Some(last_step) = info.last_step_index {
                    step_map.insert(last_step + 1, info);
                }
            }
        }
    }

    Ok((gen_models, step_map))
}

pub(crate) fn pretty_model_name(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return "Unknown".to_string();
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("model_placeholder_") {
        return s.to_string();
    }
    // Strip verbose prefixes/suffixes cleanly while keeping model family & variant recognizable
    s.strip_prefix("models/").unwrap_or(s).to_string()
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

fn any_recently_modified(paths: &[PathBuf], cutoff: SystemTime) -> bool {
    paths.iter().any(|p| file_recently_modified(p, cutoff))
}

fn collect_antigravity_roots(home: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let gemini = home.join(".gemini");
    for sub in [
        "antigravity",
        "antigravity-cli",
        "antigravity-ide",
        "antigravity-insiders",
        "antigravity-acp",
    ] {
        let base = gemini.join(sub);
        if base.join("conversations").is_dir() || base.join("brain").is_dir() {
            roots.push(base);
        }
    }

    // Also include T3 Code Antigravity ACP profiles (userdata & dev) if present
    for t3_tier in ["userdata", "dev"] {
        let t3_parent = home
            .join(".t3")
            .join(t3_tier)
            .join("providers")
            .join("antigravity");
        if let Ok(entries) = fs::read_dir(&t3_parent) {
            for entry in entries.flatten() {
                let base = entry.path().join("antigravity-acp");
                if base.join("conversations").is_dir() || base.join("brain").is_dir() {
                    roots.push(base);
                }
            }
        }
    }

    // Deduplicate by canonical path
    let mut seen = HashSet::new();
    roots.retain(|base| {
        let key = fs::canonicalize(base).unwrap_or_else(|_| base.clone());
        seen.insert(key)
    });
    roots
}

#[derive(Debug, Clone)]
pub(crate) struct AntigravityCandidate {
    pub uuid: String,
    pub key: String,
    pub db_path: PathBuf,
    pub wal_path: PathBuf,
    pub transcript_full: PathBuf,
    pub transcript_compact: PathBuf,
}

pub(crate) fn collect_antigravity_candidates(
    home: &Path,
    cutoff_sys: SystemTime,
) -> Vec<AntigravityCandidate> {
    let mut seen_sessions: HashSet<String> = HashSet::new();
    let mut worklist: Vec<AntigravityCandidate> = Vec::new();

    for base_dir in collect_antigravity_roots(home) {
        let conv_dir = base_dir.join("conversations");
        let brain_dir = base_dir.join("brain");

        // Collect all session UUIDs present in conversations/*.db or brain/<uuid>.
        let mut uuids: Vec<String> = Vec::new();
        let mut local_seen: HashSet<String> = HashSet::new();

        if let Ok(entries) = fs::read_dir(&conv_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let is_db = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("db"));
                if is_db && path.is_file() {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        let key = stem.to_ascii_lowercase();
                        if local_seen.insert(key) {
                            uuids.push(stem.to_string());
                        }
                    }
                }
            }
        }

        if let Ok(entries) = fs::read_dir(&brain_dir) {
            for entry in entries.flatten() {
                if let Ok(ft) = entry.file_type() {
                    if ft.is_dir() {
                        if let Some(name) = entry.file_name().to_str() {
                            let key = name.to_ascii_lowercase();
                            if local_seen.insert(key) {
                                uuids.push(name.to_string());
                            }
                        }
                    }
                }
            }
        }

        uuids.sort_by_cached_key(|u| u.to_ascii_lowercase());

        for uuid in uuids {
            let db_path = conv_dir.join(format!("{uuid}.db"));
            let mut wal_os = db_path.as_os_str().to_os_string();
            wal_os.push("-wal");
            let wal_path = PathBuf::from(wal_os);
            let logs_dir = brain_dir.join(&uuid).join(".system_generated").join("logs");
            let transcript_full = logs_dir.join("transcript_full.jsonl");
            let transcript_compact = logs_dir.join("transcript.jsonl");

            if !any_recently_modified(
                &[
                    db_path.clone(),
                    wal_path.clone(),
                    transcript_full.clone(),
                    transcript_compact.clone(),
                ],
                cutoff_sys,
            ) {
                continue;
            }

            let uuid_key = uuid.to_ascii_lowercase();
            if !seen_sessions.insert(uuid_key.clone()) {
                continue;
            }

            worklist.push(AntigravityCandidate {
                uuid,
                key: uuid_key,
                db_path,
                wal_path,
                transcript_full,
                transcript_compact,
            });
        }
    }

    worklist
}

pub(crate) fn try_scan_single_antigravity_session(
    uuid: &str,
    db_path: &Path,
    transcript_full: &Path,
    transcript_compact: &Path,
    cutoff_date: NaiveDate,
) -> Result<Vec<UsageEvent>, String> {
    let mut out = Vec::new();
    if !db_path.is_file() {
        return Ok(out);
    }
    let (conn, is_immutable) = open_antigravity_db(db_path)?;
    let read_from_conn = |c: &Connection, imm: bool| -> Result<(HashMap<i64, AgyGenInfo>, Option<Vec<AgyStepUsage>>), String> {
        let (gen_models, step_map) = read_antigravity_gen_metadata(c, imm)?;
        let steps = read_antigravity_steps_table(c, uuid, &gen_models, imm)?;
        Ok((step_map, steps))
    };
    let (step_map, steps_opt) = match read_from_conn(&conn, is_immutable) {
        Ok(res) => res,
        Err(_) if is_immutable => {
            drop(conn);
            let normal = open_antigravity_db_normal(db_path)?;
            read_from_conn(&normal, false)?
        }
        Err(e) => return Err(e),
    };

    let mut current_model = String::from("antigravity");

    // Preferred path: completed steps from SQLite `steps` table (fork-safe, per-step
    // exact counters, works even when transcripts were not exported).
    if let Some(steps) = steps_opt {
        for step in steps {
            if let Some(ref m) = step.model {
                current_model = pretty_model_name(m);
            }
            if step.local_date < cutoff_date {
                continue;
            }
            out.push(UsageEvent {
                local_date: step.local_date,
                source: "antigravity",
                model: current_model.clone(),
                totals: step.totals,
            });
        }
    } else if !step_map.is_empty() {
        // Legacy fallback: join transcript_full.jsonl (preferred) or transcript.jsonl
        // with `gen_metadata`, keeping the latest completed entry per `step_index`.
        let transcript_path = if transcript_full.is_file() {
            transcript_full
        } else if transcript_compact.is_file() {
            transcript_compact
        } else {
            return Ok(out);
        };
        let Ok(raw) = fs::read_to_string(transcript_path) else {
            return Ok(out);
        };

        let mut latest_by_step: BTreeMap<i64, NaiveDate> = BTreeMap::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || !trimmed.contains("PLANNER_RESPONSE") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if v.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
                continue;
            }
            if let Some(status) = v.get("status").and_then(Value::as_str) {
                if status != "DONE" {
                    continue;
                }
            }
            let Some(step_idx) = v.get("step_index").and_then(Value::as_i64) else {
                continue;
            };
            let Some(ts) = v.get("created_at").and_then(Value::as_str) else {
                continue;
            };
            let Some(local_date) = parse_rfc3339_local_date(ts) else {
                continue;
            };
            latest_by_step.insert(step_idx, local_date);
        }

        for (step_idx, local_date) in latest_by_step {
            let Some(turn) = step_map.get(&step_idx) else {
                continue;
            };
            if let Some(ref m) = turn.model {
                current_model = pretty_model_name(m);
            }
            if local_date < cutoff_date {
                continue;
            }
            let Some(totals) = build_antigravity_totals(
                turn.uncached_input,
                turn.cached_input,
                turn.billed_output,
                turn.text_output,
                turn.reasoning_output,
            ) else {
                continue;
            };

            out.push(UsageEvent {
                local_date,
                source: "antigravity",
                model: current_model.clone(),
                totals,
            });
        }
    }

    Ok(out)
}

pub(crate) fn scan_single_antigravity_session(
    uuid: &str,
    db_path: &Path,
    transcript_full: &Path,
    transcript_compact: &Path,
    cutoff_date: NaiveDate,
) -> Vec<UsageEvent> {
    try_scan_single_antigravity_session(
        uuid,
        db_path,
        transcript_full,
        transcript_compact,
        cutoff_date,
    )
    .unwrap_or_default()
}

fn scan_antigravity_sessions(
    home: &Path,
    cutoff_date: NaiveDate,
    cutoff_sys: SystemTime,
    events: &mut Vec<UsageEvent>,
) -> u64 {
    let worklist = collect_antigravity_candidates(home, cutoff_sys);

    let worker_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(1, 4)
        .min(worklist.len().max(1));

    let mut sessions_counted: u64 = 0;

    if worker_count <= 1 || worklist.len() < 8 {
        for cand in &worklist {
            let evs = scan_single_antigravity_session(
                &cand.uuid,
                &cand.db_path,
                &cand.transcript_full,
                &cand.transcript_compact,
                cutoff_date,
            );
            if !evs.is_empty() {
                sessions_counted += 1;
                events.extend(evs);
            }
        }
    } else {
        let chunk_size = worklist.len().div_ceil(worker_count);
        let parts: Vec<(u64, Vec<UsageEvent>)> = std::thread::scope(|s| {
            let handles: Vec<_> = worklist
                .chunks(chunk_size)
                .map(|chunk| {
                    s.spawn(move || {
                        let mut local_sessions = 0u64;
                        let mut local_events = Vec::new();
                        for cand in chunk {
                            let evs = scan_single_antigravity_session(
                                &cand.uuid,
                                &cand.db_path,
                                &cand.transcript_full,
                                &cand.transcript_compact,
                                cutoff_date,
                            );
                            if !evs.is_empty() {
                                local_sessions += 1;
                                local_events.extend(evs);
                            }
                        }
                        (local_sessions, local_events)
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| h.join().ok())
                .collect()
        });
        for (s_cnt, evs) in parts {
            sessions_counted += s_cnt;
            events.extend(evs);
        }
    }

    sessions_counted
}

fn val_u64(obj: &Value, key: &str) -> u64 {
    obj.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn is_gemini_session_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !name.starts_with("session-") {
        return false;
    }
    match path.extension().and_then(|e| e.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("jsonl") => true,
        Some(ext) if ext.eq_ignore_ascii_case("json") => !path.with_extension("jsonl").exists(),
        _ => false,
    }
}

#[derive(Default)]
struct GeminiMessageLog {
    messages: Vec<Value>,
    index: HashMap<String, usize>,
}

impl GeminiMessageLog {
    fn upsert(&mut self, msg: Value) {
        let Some(id) = msg.get("id").and_then(Value::as_str).map(str::to_string) else {
            return;
        };
        match self.index.get(&id) {
            Some(&i) => self.messages[i] = msg,
            None => {
                self.index.insert(id, self.messages.len());
                self.messages.push(msg);
            }
        }
    }

    fn rewind_to(&mut self, id: &str) {
        let len = self.index.get(id).copied().unwrap_or(0);
        self.messages.truncate(len);
        self.index.retain(|_, i| *i < len);
    }

    fn reset(&mut self, list: Vec<Value>) {
        self.messages.clear();
        self.index.clear();
        for msg in list {
            self.upsert(msg);
        }
    }
}

/// Parse either a legacy Gemini CLI `session-*.json` document or a modern `session-*.jsonl`
/// append-only log (supporting `$set`, `$rewindTo`, and per-`id` message upserts).
pub(crate) fn parse_gemini_session_document(data: &str) -> Option<Value> {
    if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(data) {
        map.entry("messages")
            .or_insert_with(|| Value::Array(Vec::new()));
        return Some(Value::Object(map));
    }

    let mut metadata = serde_json::Map::new();
    let mut log = GeminiMessageLog::default();
    let mut seen_record = false;

    for line in data.lines() {
        let Ok(Value::Object(mut record)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        seen_record = true;
        if let Some(id) = record.get("$rewindTo").and_then(Value::as_str) {
            log.rewind_to(id);
        } else if record.get("id").is_some_and(Value::is_string) {
            log.upsert(Value::Object(record));
        } else if let Some(Value::Object(mut set)) = record.remove("$set") {
            if let Some(Value::Array(list)) = set.remove("messages") {
                log.reset(list);
            }
            metadata.extend(set);
        } else if record.get("sessionId").is_some_and(Value::is_string) {
            if let Some(Value::Array(list)) = record.remove("messages") {
                for msg in list {
                    log.upsert(msg);
                }
            }
            metadata.extend(record);
        }
    }

    if !seen_record {
        return None;
    }
    metadata.insert("messages".to_string(), Value::Array(log.messages));
    Some(Value::Object(metadata))
}

#[derive(Debug, Clone)]
pub(crate) struct GeminiParsedTurn {
    pub local_date: NaiveDate,
    pub msg_id: Option<String>,
    pub model: String,
    pub totals: TokenTotals,
}

pub(crate) fn collect_gemini_candidates(home: &Path, cutoff_sys: SystemTime) -> Vec<PathBuf> {
    let tmp_dir = home.join(".gemini").join("tmp");
    let Ok(projects) = fs::read_dir(&tmp_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for proj in projects.flatten() {
        let chats_dir = proj.path().join("chats");
        let Ok(files) = fs::read_dir(&chats_dir) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if path.is_file()
                && is_gemini_session_file(&path)
                && file_recently_modified(&path, cutoff_sys)
            {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

pub(crate) fn parse_gemini_candidate_file(
    path: &Path,
    cutoff_date: NaiveDate,
) -> (String, Vec<GeminiParsedTurn>) {
    let Ok(raw) = fs::read_to_string(path) else {
        return (String::new(), Vec::new());
    };
    let Some(root) = parse_gemini_session_document(&raw) else {
        return (String::new(), Vec::new());
    };
    let session_id = root
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let Some(messages) = root.get("messages").and_then(Value::as_array) else {
        return (session_id, Vec::new());
    };

    let mut turns = Vec::new();
    let mut last_model = String::from("gemini");

    for msg in messages {
        if let Some(msg_type) = msg.get("type").and_then(Value::as_str) {
            if msg_type != "gemini" {
                continue;
            }
        }
        if let Some(m) = msg.get("model").and_then(Value::as_str) {
            if !m.trim().is_empty() {
                last_model = pretty_model_name(m);
            }
        }
        let Some(tok) = msg.get("tokens").filter(|v| v.is_object()) else {
            continue;
        };
        let msg_id = msg
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let Some(ts) = msg.get("timestamp").and_then(Value::as_str) else {
            continue;
        };
        let Some(local_date) = parse_rfc3339_local_date(ts) else {
            continue;
        };
        if local_date < cutoff_date {
            continue;
        }

        let raw_input = val_u64(tok, "input");
        let cached = val_u64(tok, "cached").min(raw_input);
        let mut uncached_input = raw_input.saturating_sub(cached);
        let output = val_u64(tok, "output");
        let reasoning = val_u64(tok, "thoughts");
        let mut total = uncached_input
            .saturating_add(cached)
            .saturating_add(output)
            .saturating_add(reasoning);
        if total == 0 {
            let fallback = val_u64(tok, "tool").max(val_u64(tok, "total"));
            if fallback == 0 {
                continue;
            }
            uncached_input = fallback;
            total = fallback;
        }

        turns.push(GeminiParsedTurn {
            local_date,
            msg_id,
            model: last_model.clone(),
            totals: TokenTotals {
                input_tokens: uncached_input,
                cached_input_tokens: cached,
                output_tokens: output,
                reasoning_tokens: reasoning,
                total_tokens: total,
                turns: 1,
            },
        });
    }

    (session_id, turns)
}

fn scan_gemini_cli_sessions(
    home: &Path,
    cutoff_date: NaiveDate,
    cutoff_sys: SystemTime,
    events: &mut Vec<UsageEvent>,
) -> u64 {
    let files = collect_gemini_candidates(home, cutoff_sys);
    let mut sessions_counted: u64 = 0;
    let mut seen_msg_keys: HashSet<(String, String)> = HashSet::new();

    for path in files {
        let (session_id, turns) = parse_gemini_candidate_file(&path, cutoff_date);
        let mut session_has_event = false;
        for turn in turns {
            if let Some(msg_id) = turn.msg_id {
                if !session_id.is_empty()
                    && !seen_msg_keys.insert((session_id.clone(), msg_id))
                {
                    continue;
                }
            }
            session_has_event = true;
            events.push(UsageEvent {
                local_date: turn.local_date,
                source: "gemini",
                model: turn.model,
                totals: turn.totals,
            });
        }
        if session_has_event {
            sessions_counted += 1;
        }
    }

    sessions_counted
}

pub(crate) fn aggregate_range(events: &[UsageEvent], today: NaiveDate, days: i64) -> RangeUsageSummary {
    let start_date = today - ChronoDuration::days(days - 1);
    let mut totals = TokenTotals::default();
    let mut antigravity = TokenTotals::default();
    let mut gemini = TokenTotals::default();
    let mut codex = TokenTotals::default();
    let mut claude = TokenTotals::default();
    let mut grok = TokenTotals::default();
    let mut kimi = TokenTotals::default();
    let mut minimax = TokenTotals::default();
    let mut codebuddy = TokenTotals::default();
    let mut qoder = TokenTotals::default();
    let mut trae = TokenTotals::default();
    let mut commandcode = TokenTotals::default();
    let mut by_model: HashMap<(String, String), TokenTotals> = HashMap::new();
    let mut by_day: BTreeMap<NaiveDate, [TokenTotals; 11]> = BTreeMap::new();

    for d in 0..days {
        let day = start_date + ChronoDuration::days(d);
        by_day.insert(day, std::array::from_fn(|_| TokenTotals::default()));
    }

    for ev in events {
        if ev.local_date < start_date || ev.local_date > today {
            continue;
        }
        totals.add(&ev.totals);
        match ev.source {
            "antigravity" => antigravity.add(&ev.totals),
            "gemini" => gemini.add(&ev.totals),
            "codex" => codex.add(&ev.totals),
            "claude" => claude.add(&ev.totals),
            "grok" => grok.add(&ev.totals),
            "kimi" => kimi.add(&ev.totals),
            "minimax" => minimax.add(&ev.totals),
            "codebuddy" => codebuddy.add(&ev.totals),
            "qoder" => qoder.add(&ev.totals),
            "trae" => trae.add(&ev.totals),
            "commandcode" => commandcode.add(&ev.totals),
            _ => {}
        }
        by_model
            .entry((ev.source.to_string(), ev.model.clone()))
            .or_default()
            .add(&ev.totals);

        if let Some(entry) = by_day.get_mut(&ev.local_date) {
            match ev.source {
                "antigravity" => entry[0].add(&ev.totals),
                "gemini" => entry[1].add(&ev.totals),
                "codex" => entry[2].add(&ev.totals),
                "claude" => entry[3].add(&ev.totals),
                "grok" => entry[4].add(&ev.totals),
                "kimi" => entry[5].add(&ev.totals),
                "minimax" => entry[6].add(&ev.totals),
                "codebuddy" => entry[7].add(&ev.totals),
                "qoder" => entry[8].add(&ev.totals),
                "trae" => entry[9].add(&ev.totals),
                "commandcode" => entry[10].add(&ev.totals),
                _ => {}
            }
        }
    }

    let mut by_source_models: HashMap<String, Vec<ModelUsageRow>> = HashMap::new();
    for ((source, model), totals) in by_model {
        by_source_models
            .entry(source.clone())
            .or_default()
            .push(ModelUsageRow {
                model,
                source,
                totals,
            });
    }

    let per_source_limit = if days > SCAN_DAYS { 12 } else { 8 };
    let mut models: Vec<ModelUsageRow> = Vec::new();
    for mut rows in by_source_models.into_values() {
        rows.sort_by(|a, b| {
            b.totals
                .total_tokens
                .cmp(&a.totals.total_tokens)
                .then_with(|| a.model.cmp(&b.model))
        });
        rows.truncate(per_source_limit);
        models.extend(rows);
    }
    models.sort_by(|a, b| {
        b.totals
            .total_tokens
            .cmp(&a.totals.total_tokens)
            .then_with(|| a.model.cmp(&b.model))
            .then_with(|| a.source.cmp(&b.source))
    });

    let daily = by_day
        .into_iter()
        .map(
            |(
                d,
                [
                    agy_tot,
                    gem_tot,
                    codex_tot,
                    claude_tot,
                    grok_tot,
                    kimi_tot,
                    minimax_tot,
                    codebuddy_tot,
                    qoder_tot,
                    trae_tot,
                    commandcode_tot,
                ],
            )| {
                let mut day_totals = TokenTotals::default();
                day_totals.add(&agy_tot);
                day_totals.add(&gem_tot);
                day_totals.add(&codex_tot);
                day_totals.add(&claude_tot);
                day_totals.add(&grok_tot);
                day_totals.add(&kimi_tot);
                day_totals.add(&minimax_tot);
                day_totals.add(&codebuddy_tot);
                day_totals.add(&qoder_tot);
                day_totals.add(&trae_tot);
                day_totals.add(&commandcode_tot);
                DailyUsagePoint {
                    date: d.format("%Y-%m-%d").to_string(),
                    total_tokens: day_totals.total_tokens,
                    antigravity_tokens: agy_tot.total_tokens,
                    gemini_tokens: gem_tot.total_tokens,
                    codex_tokens: codex_tot.total_tokens,
                    claude_tokens: claude_tot.total_tokens,
                    grok_tokens: grok_tot.total_tokens,
                    kimi_tokens: kimi_tot.total_tokens,
                    minimax_tokens: minimax_tot.total_tokens,
                    codebuddy_tokens: codebuddy_tot.total_tokens,
                    qoder_tokens: qoder_tot.total_tokens,
                    trae_tokens: trae_tot.total_tokens,
                    commandcode_tokens: commandcode_tot.total_tokens,
                    totals: day_totals,
                    antigravity: agy_tot,
                    gemini: gem_tot,
                    codex: codex_tot,
                    claude: claude_tot,
                    grok: grok_tot,
                    kimi: kimi_tot,
                    minimax: minimax_tot,
                    codebuddy: codebuddy_tot,
                    qoder: qoder_tot,
                    trae: trae_tot,
                    commandcode: commandcode_tot,
                }
            },
        )
        .collect();

    RangeUsageSummary {
        totals,
        antigravity,
        gemini,
        codex,
        claude,
        grok,
        kimi,
        minimax,
        codebuddy,
        qoder,
        trae,
        commandcode,
        models,
        daily,
    }
}

pub(crate) fn normalize_provider_filter(provider_filter: Option<&str>) -> &'static str {
    match provider_filter
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("antigravity") => "antigravity",
        Some("codex") => "codex",
        Some("claude") => "claude",
        Some("grok") => "grok",
        Some("kimi") => "kimi",
        Some("minimax") | Some("mmx") => "minimax",
        Some("codebuddy") | Some("cbc") => "codebuddy",
        Some("workbuddy") | Some("wb") => "workbuddy",
        Some("doubaowork") | Some("doubao") | Some("doubao-work") => "doubaowork",
        Some("dsh") | Some("deepseek-harness") | Some("deepseek") => "dsh",
        Some("custom") | Some("extra") | Some("extra-agents") | Some("agents") => "custom",
        Some("qoder") | Some("qodercli") | Some("qodercn") | Some("qoderclicn")
        | Some("qoder-cn") => "qoder",
        Some("trae") | Some("traecli") | Some("trae-cli") | Some("traex") => "trae",
        Some("commandcode") | Some("command-code") | Some("cmdc") => "commandcode",
        _ => "all",
    }
}

/// Pure offline scan of local CLI logs (Antigravity, Gemini, Codex, Claude Code, Grok) —
/// zero network, zero credentials.
#[allow(dead_code)]
pub fn scan_local_token_usage_for(provider_filter: Option<&str>) -> LocalTokenUsageReport {
    let started = std::time::Instant::now();
    let filter = normalize_provider_filter(provider_filter);
    let today = Local::now().date_naive();
    let cutoff_date = today - ChronoDuration::days(SCAN_DAYS - 1);
    let cutoff_sys = SystemTime::now()
        .checked_sub(Duration::from_secs((SCAN_DAYS as u64 + 1) * 86_400))
        .unwrap_or(SystemTime::UNIX_EPOCH);

    let mut events: Vec<UsageEvent> = Vec::new();
    let mut agy_sessions = 0;
    let mut gem_sessions = 0;
    let mut codex_sessions = 0;
    let mut claude_sessions = 0;
    let mut grok_sessions = 0;
    let mut kimi_sessions = 0;
    let mut minimax_sessions = 0;
    let mut codebuddy_sessions = 0;
    let mut qoder_sessions = 0;
    let mut trae_sessions = 0;
    let mut commandcode_sessions = 0;
    let mut workbuddy_sessions = 0;
    let mut doubaowork_sessions = 0;
    let mut dsh_sessions = 0;
    let mut custom_sessions = 0;

    let want_agy = filter == "all" || filter == "antigravity";
    let want_codex = filter == "all" || filter == "codex";
    let want_claude = filter == "all" || filter == "claude";
    let want_grok = filter == "all" || filter == "grok";
    let want_kimi = filter == "all" || filter == "kimi";
    let want_minimax = filter == "all" || filter == "minimax";
    let want_codebuddy = filter == "all" || filter == "codebuddy";
    let want_qoder = filter == "all" || filter == "qoder";
    let want_trae = filter == "all" || filter == "trae";
    let want_commandcode = filter == "all" || filter == "commandcode";
    let want_workbuddy = filter == "all" || filter == "workbuddy";
    let want_doubaowork = filter == "all" || filter == "doubaowork";
    let want_dsh = filter == "all" || filter == "dsh";
    let want_custom = filter == "all" || filter == "custom";

    std::thread::scope(|s| {
        let agy_handle = want_agy.then(|| {
            s.spawn(move || {
                let mut evs = Vec::new();
                let mut agy_s = 0;
                let mut gem_s = 0;
                if let Some(home) = dirs::home_dir() {
                    agy_s = scan_antigravity_sessions(&home, cutoff_date, cutoff_sys, &mut evs);
                    gem_s = scan_gemini_cli_sessions(&home, cutoff_date, cutoff_sys, &mut evs);
                }
                (agy_s, gem_s, evs)
            })
        });
        let codex_handle = want_codex
            .then(|| s.spawn(move || crate::codex_quota::scan_local_usage(cutoff_date, cutoff_sys)));
        let claude_handle = want_claude
            .then(|| s.spawn(move || crate::claude_quota::scan_local_usage(cutoff_date, cutoff_sys)));
        let grok_handle = want_grok
            .then(|| s.spawn(move || crate::grok_quota::scan_local_usage(cutoff_date, cutoff_sys)));
        let kimi_handle = want_kimi
            .then(|| s.spawn(move || crate::kimi_quota::scan_local_usage(cutoff_date, cutoff_sys)));
        let minimax_handle = want_minimax.then(|| {
            s.spawn(move || crate::minimax_quota::scan_local_usage(cutoff_date, cutoff_sys))
        });
        let codebuddy_handle = want_codebuddy.then(|| {
            s.spawn(move || crate::codebuddy_quota::scan_local_usage(cutoff_date, cutoff_sys))
        });
        let qoder_handle = want_qoder
            .then(|| s.spawn(move || crate::qoder_quota::scan_local_usage(cutoff_date, cutoff_sys)));
        let trae_handle = want_trae
            .then(|| s.spawn(move || crate::trae_quota::scan_local_usage(cutoff_date, cutoff_sys)));
        let commandcode_handle = want_commandcode.then(|| {
            s.spawn(move || crate::commandcode_quota::scan_local_usage(cutoff_date, cutoff_sys))
        });
        let workbuddy_handle = want_workbuddy.then(|| {
            s.spawn(move || crate::extra_usage::scan_local_usage("workbuddy", cutoff_date, cutoff_sys))
        });
        let doubaowork_handle = want_doubaowork.then(|| {
            s.spawn(move || crate::extra_usage::scan_local_usage("doubaowork", cutoff_date, cutoff_sys))
        });
        let dsh_handle = want_dsh.then(|| {
            s.spawn(move || crate::extra_usage::scan_local_usage("dsh", cutoff_date, cutoff_sys))
        });
        let custom_handle = want_custom.then(|| {
            s.spawn(move || crate::extra_usage::scan_local_usage("custom", cutoff_date, cutoff_sys))
        });

        if let Some(h) = agy_handle {
            if let Ok((a, g, evs)) = h.join() {
                agy_sessions = a;
                gem_sessions = g;
                events.extend(evs);
            }
        }
        if let Some(h) = codex_handle {
            if let Ok((sessions, records)) = h.join() {
                codex_sessions = sessions;
                for rec in records {
                    if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                        continue;
                    }
                    events.push(UsageEvent {
                        local_date: rec.local_date,
                        source: "codex",
                        model: pretty_model_name(&rec.model),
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
        }
        if let Some(h) = claude_handle {
            if let Ok((sessions, records)) = h.join() {
                claude_sessions = sessions;
                for rec in records {
                    if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                        continue;
                    }
                    events.push(UsageEvent {
                        local_date: rec.local_date,
                        source: "claude",
                        model: pretty_model_name(&rec.model),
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
        }
        if let Some(h) = grok_handle {
            if let Ok((sessions, records)) = h.join() {
                grok_sessions = sessions;
                for rec in records {
                    if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                        continue;
                    }
                    events.push(UsageEvent {
                        local_date: rec.local_date,
                        source: "grok",
                        model: pretty_model_name(&rec.model),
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
        }
        if let Some(h) = kimi_handle {
            if let Ok((sessions, records)) = h.join() {
                kimi_sessions = sessions;
                for rec in records {
                    if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                        continue;
                    }
                    events.push(UsageEvent {
                        local_date: rec.local_date,
                        source: "kimi",
                        model: pretty_model_name(&rec.model),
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
        }
        if let Some(h) = minimax_handle {
            if let Ok((sessions, records)) = h.join() {
                minimax_sessions = sessions;
                for rec in records {
                    if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                        continue;
                    }
                    events.push(UsageEvent {
                        local_date: rec.local_date,
                        source: "minimax",
                        model: pretty_model_name(&rec.model),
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
        }
        if let Some(h) = codebuddy_handle {
            if let Ok((sessions, records)) = h.join() {
                codebuddy_sessions = sessions;
                for rec in records {
                    if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                        continue;
                    }
                    events.push(UsageEvent {
                        local_date: rec.local_date,
                        source: "codebuddy",
                        model: pretty_model_name(&rec.model),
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
        }
        if let Some(h) = qoder_handle {
            if let Ok((sessions, records)) = h.join() {
                qoder_sessions = sessions;
                for rec in records {
                    if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                        continue;
                    }
                    events.push(UsageEvent {
                        local_date: rec.local_date,
                        source: "qoder",
                        model: pretty_model_name(&rec.model),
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
        }
        if let Some(h) = trae_handle {
            if let Ok((sessions, records)) = h.join() {
                trae_sessions = sessions;
                for rec in records {
                    if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                        continue;
                    }
                    events.push(UsageEvent {
                        local_date: rec.local_date,
                        source: "trae",
                        model: pretty_model_name(&rec.model),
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
        }
        if let Some(h) = commandcode_handle {
            if let Ok((sessions, records)) = h.join() {
                commandcode_sessions = sessions;
                for rec in records {
                    if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                        continue;
                    }
                    events.push(UsageEvent {
                        local_date: rec.local_date,
                        source: "commandcode",
                        model: pretty_model_name(&rec.model),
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
        }
        for (handle, source) in [
            (workbuddy_handle, "workbuddy"),
            (doubaowork_handle, "doubaowork"),
            (dsh_handle, "dsh"),
            (custom_handle, "custom"),
        ] {
            if let Some(h) = handle {
                if let Ok((extra_sessions, records)) = h.join() {
                    match source {
                        "workbuddy" => workbuddy_sessions = extra_sessions as u64,
                        "doubaowork" => doubaowork_sessions = extra_sessions as u64,
                        "dsh" => dsh_sessions = extra_sessions as u64,
                        _ => custom_sessions = extra_sessions as u64,
                    }
                    for rec in records {
                        if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                            continue;
                        }
                        events.push(UsageEvent {
                            local_date: rec.local_date,
                            source,
                            model: pretty_model_name(&rec.model),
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
            }
        }
    });

    LocalTokenUsageReport {
        provider_filter: filter.to_string(),
        scanned_at: Utc::now().to_rfc3339(),
        scan_duration_ms: started.elapsed().as_millis() as u64,
        antigravity_sessions: agy_sessions,
        gemini_sessions: gem_sessions,
        codex_sessions,
        claude_sessions,
        grok_sessions,
        kimi_sessions,
        minimax_sessions,
        codebuddy_sessions,
        qoder_sessions,
        trae_sessions,
        commandcode_sessions,
        workbuddy_sessions,
        doubaowork_sessions,
        dsh_sessions,
        custom_sessions,
        today: aggregate_range(&events, today, 1),
        last_7d: aggregate_range(&events, today, 7),
        last_30d: aggregate_range(&events, today, SCAN_DAYS),
    }
}

/// Pure offline scan across all local CLI logs — zero network, zero credentials.
#[allow(dead_code)]
pub fn scan_local_token_usage() -> LocalTokenUsageReport {
    scan_local_token_usage_for(None)
}

pub(crate) fn today_cutoff_system_time(today: NaiveDate) -> SystemTime {
    let midnight_utc = today
        .and_hms_opt(0, 0, 0)
        .and_then(|naive| Local.from_local_datetime(&naive).earliest())
        .map(|dt| dt.with_timezone(&Utc));
    match midnight_utc {
        Some(utc) => {
            // Subtract a 1-hour safety buffer for DST transitions and filesystem mtime skew.
            let secs = utc.timestamp().saturating_sub(3600).max(0) as u64;
            SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
        }
        None => SystemTime::now()
            .checked_sub(Duration::from_secs(26 * 3600))
            .unwrap_or(SystemTime::UNIX_EPOCH),
    }
}

/// Lightweight offline scan of today's total local tokens across all CLIs
/// (Antigravity, Gemini CLI, Codex, Claude Code, Grok).
/// Uses the exact same parsers and aggregation semantics as `scan_local_token_usage_for(None).today`
/// while pruning files unmodified since local midnight for millisecond-level background refresh.
#[allow(dead_code)]
pub fn scan_today_total_tokens() -> (String, u64) {
    let today = Local::now().date_naive();
    let cutoff_date = today;
    let cutoff_sys = today_cutoff_system_time(today);
    let mut total_tokens: u64 = 0;

    std::thread::scope(|s| {
        let agy_handle = s.spawn(move || {
            let mut evs = Vec::new();
            if let Some(home) = dirs::home_dir() {
                let _ = scan_antigravity_sessions(&home, cutoff_date, cutoff_sys, &mut evs);
                let _ = scan_gemini_cli_sessions(&home, cutoff_date, cutoff_sys, &mut evs);
            }
            evs.into_iter()
                .filter(|ev| ev.local_date == today)
                .fold(0u64, |acc, ev| acc.saturating_add(ev.totals.total_tokens))
        });
        let codex_handle =
            s.spawn(move || crate::codex_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let claude_handle =
            s.spawn(move || crate::claude_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let grok_handle =
            s.spawn(move || crate::grok_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let kimi_handle =
            s.spawn(move || crate::kimi_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let minimax_handle =
            s.spawn(move || crate::minimax_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let codebuddy_handle =
            s.spawn(move || crate::codebuddy_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let qoder_handle =
            s.spawn(move || crate::qoder_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let trae_handle =
            s.spawn(move || crate::trae_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let commandcode_handle =
            s.spawn(move || crate::commandcode_quota::scan_local_usage(cutoff_date, cutoff_sys));

        if let Ok(sum) = agy_handle.join() {
            total_tokens = total_tokens.saturating_add(sum);
        }
        if let Ok((_, records)) = codex_handle.join() {
            for rec in records {
                if rec.local_date == today {
                    total_tokens = total_tokens.saturating_add(rec.total_tokens);
                }
            }
        }
        if let Ok((_, records)) = claude_handle.join() {
            for rec in records {
                if rec.local_date == today {
                    total_tokens = total_tokens.saturating_add(rec.total_tokens);
                }
            }
        }
        if let Ok((_, records)) = grok_handle.join() {
            for rec in records {
                if rec.local_date == today {
                    total_tokens = total_tokens.saturating_add(rec.total_tokens);
                }
            }
        }
        if let Ok((_, records)) = kimi_handle.join() {
            for rec in records {
                if rec.local_date == today {
                    total_tokens = total_tokens.saturating_add(rec.total_tokens);
                }
            }
        }
        if let Ok((_, records)) = minimax_handle.join() {
            for rec in records {
                if rec.local_date == today {
                    total_tokens = total_tokens.saturating_add(rec.total_tokens);
                }
            }
        }
        if let Ok((_, records)) = codebuddy_handle.join() {
            for rec in records {
                if rec.local_date == today {
                    total_tokens = total_tokens.saturating_add(rec.total_tokens);
                }
            }
        }
        if let Ok((_, records)) = qoder_handle.join() {
            for rec in records {
                if rec.local_date == today {
                    total_tokens = total_tokens.saturating_add(rec.total_tokens);
                }
            }
        }
        if let Ok((_, records)) = trae_handle.join() {
            for rec in records {
                if rec.local_date == today {
                    total_tokens = total_tokens.saturating_add(rec.total_tokens);
                }
            }
        }
        if let Ok((_, records)) = commandcode_handle.join() {
            for rec in records {
                if rec.local_date == today {
                    total_tokens = total_tokens.saturating_add(rec.total_tokens);
                }
            }
        }
    });

    (today.format("%Y-%m-%d").to_string(), total_tokens)
}

pub(crate) fn aggregate_heatmap_daily(
    events: &[UsageEvent],
    today: NaiveDate,
    days: i64,
) -> Vec<HeatmapDayPoint> {
    let start_date = today - ChronoDuration::days(days - 1);
    let mut by_day: BTreeMap<NaiveDate, [TokenTotals; 11]> = BTreeMap::new();

    for d in 0..days {
        let day = start_date + ChronoDuration::days(d);
        by_day.insert(day, std::array::from_fn(|_| TokenTotals::default()));
    }

    for ev in events {
        if ev.local_date < start_date || ev.local_date > today {
            continue;
        }
        if let Some(entry) = by_day.get_mut(&ev.local_date) {
            match ev.source {
                "antigravity" => entry[0].add(&ev.totals),
                "gemini" => entry[1].add(&ev.totals),
                "codex" => entry[2].add(&ev.totals),
                "claude" => entry[3].add(&ev.totals),
                "grok" => entry[4].add(&ev.totals),
                "kimi" => entry[5].add(&ev.totals),
                "minimax" => entry[6].add(&ev.totals),
                "codebuddy" => entry[7].add(&ev.totals),
                "qoder" => entry[8].add(&ev.totals),
                "trae" => entry[9].add(&ev.totals),
                "commandcode" => entry[10].add(&ev.totals),
                _ => {}
            }
        }
    }

    by_day
        .into_iter()
        .map(
            |(
                d,
                [
                    agy_tot,
                    gem_tot,
                    codex_tot,
                    claude_tot,
                    grok_tot,
                    kimi_tot,
                    minimax_tot,
                    codebuddy_tot,
                    qoder_tot,
                    trae_tot,
                    commandcode_tot,
                ],
            )| {
                let mut day_totals = TokenTotals::default();
                day_totals.add(&agy_tot);
                day_totals.add(&gem_tot);
                day_totals.add(&codex_tot);
                day_totals.add(&claude_tot);
                day_totals.add(&grok_tot);
                day_totals.add(&kimi_tot);
                day_totals.add(&minimax_tot);
                day_totals.add(&codebuddy_tot);
                day_totals.add(&qoder_tot);
                day_totals.add(&trae_tot);
                day_totals.add(&commandcode_tot);
                HeatmapDayPoint {
                    date: d.format("%Y-%m-%d").to_string(),
                    totals: day_totals,
                    antigravity: agy_tot,
                    gemini: gem_tot,
                    codex: codex_tot,
                    claude: claude_tot,
                    grok: grok_tot,
                    kimi: kimi_tot,
                    minimax: minimax_tot,
                    codebuddy: codebuddy_tot,
                    qoder: qoder_tot,
                    trae: trae_tot,
                    commandcode: commandcode_tot,
                }
            },
        )
        .collect()
}

pub(crate) fn iso_weeks_start_date(today: NaiveDate, weeks: i64) -> NaiveDate {
    let dow = i64::from(today.weekday().num_days_from_monday());
    today - ChronoDuration::days((weeks - 1) * 7 + dow)
}

pub(crate) fn aggregate_top_models(
    events: &[UsageEvent],
    start_date: NaiveDate,
    today: NaiveDate,
) -> Vec<ModelUsageRow> {
    aggregate_top_models_with_limit(events, start_date, today, 8)
}

pub(crate) fn aggregate_top_models_with_limit(
    events: &[UsageEvent],
    start_date: NaiveDate,
    today: NaiveDate,
    per_source_limit: usize,
) -> Vec<ModelUsageRow> {
    let mut by_model: HashMap<(String, String), TokenTotals> = HashMap::new();
    for ev in events {
        if ev.local_date < start_date || ev.local_date > today {
            continue;
        }
        by_model
            .entry((ev.source.to_string(), ev.model.clone()))
            .or_default()
            .add(&ev.totals);
    }

    let mut by_source: HashMap<String, Vec<ModelUsageRow>> = HashMap::new();
    for ((source, model), totals) in by_model {
        by_source
            .entry(source.clone())
            .or_default()
            .push(ModelUsageRow {
                model,
                source,
                totals,
            });
    }

    let mut models: Vec<ModelUsageRow> = Vec::new();
    for mut rows in by_source.into_values() {
        rows.sort_by(|a, b| {
            b.totals
                .total_tokens
                .cmp(&a.totals.total_tokens)
                .then_with(|| a.model.cmp(&b.model))
        });
        rows.truncate(per_source_limit);
        models.extend(rows);
    }
    models.sort_by(|a, b| {
        b.totals
            .total_tokens
            .cmp(&a.totals.total_tokens)
            .then_with(|| a.model.cmp(&b.model))
            .then_with(|| a.source.cmp(&b.source))
    });
    models
}

/// Pure offline scan across all 4 local CLI log sources for 14 full ISO weeks (98 days)
/// to power the Share Studio 30D & 90D calendar heatmap and Top Models leaderboard —
/// zero network, zero credentials.
#[allow(dead_code)]
pub fn scan_heatmap_token_usage() -> HeatmapUsageReport {
    let started = std::time::Instant::now();
    let today = Local::now().date_naive();
    let cutoff_date = today - ChronoDuration::days(HEATMAP_SCAN_DAYS - 1);
    let cutoff_sys = SystemTime::now()
        .checked_sub(Duration::from_secs((HEATMAP_SCAN_DAYS as u64 + 2) * 86_400))
        .unwrap_or(SystemTime::UNIX_EPOCH);

    let mut events: Vec<UsageEvent> = Vec::new();

    std::thread::scope(|s| {
        let agy_handle = s.spawn(move || {
            let mut evs = Vec::new();
            if let Some(home) = dirs::home_dir() {
                let _ = scan_antigravity_sessions(&home, cutoff_date, cutoff_sys, &mut evs);
                let _ = scan_gemini_cli_sessions(&home, cutoff_date, cutoff_sys, &mut evs);
            }
            evs
        });
        let codex_handle =
            s.spawn(move || crate::codex_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let claude_handle =
            s.spawn(move || crate::claude_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let grok_handle =
            s.spawn(move || crate::grok_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let kimi_handle =
            s.spawn(move || crate::kimi_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let minimax_handle =
            s.spawn(move || crate::minimax_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let codebuddy_handle =
            s.spawn(move || crate::codebuddy_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let qoder_handle =
            s.spawn(move || crate::qoder_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let trae_handle =
            s.spawn(move || crate::trae_quota::scan_local_usage(cutoff_date, cutoff_sys));
        let commandcode_handle =
            s.spawn(move || crate::commandcode_quota::scan_local_usage(cutoff_date, cutoff_sys));

        if let Ok(evs) = agy_handle.join() {
            events.extend(evs);
        }
        if let Ok((_, codex_records)) = codex_handle.join() {
            for rec in codex_records {
                if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                    continue;
                }
                events.push(UsageEvent {
                    local_date: rec.local_date,
                    source: "codex",
                    model: pretty_model_name(&rec.model),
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
        if let Ok((_, claude_records)) = claude_handle.join() {
            for rec in claude_records {
                if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                    continue;
                }
                events.push(UsageEvent {
                    local_date: rec.local_date,
                    source: "claude",
                    model: pretty_model_name(&rec.model),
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
        if let Ok((_, grok_records)) = grok_handle.join() {
            for rec in grok_records {
                if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                    continue;
                }
                events.push(UsageEvent {
                    local_date: rec.local_date,
                    source: "grok",
                    model: pretty_model_name(&rec.model),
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
        if let Ok((_, kimi_records)) = kimi_handle.join() {
            for rec in kimi_records {
                if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                    continue;
                }
                events.push(UsageEvent {
                    local_date: rec.local_date,
                    source: "kimi",
                    model: pretty_model_name(&rec.model),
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
        if let Ok((_, minimax_records)) = minimax_handle.join() {
            for rec in minimax_records {
                if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                    continue;
                }
                events.push(UsageEvent {
                    local_date: rec.local_date,
                    source: "minimax",
                    model: pretty_model_name(&rec.model),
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
        if let Ok((_, codebuddy_records)) = codebuddy_handle.join() {
            for rec in codebuddy_records {
                if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                    continue;
                }
                events.push(UsageEvent {
                    local_date: rec.local_date,
                    source: "codebuddy",
                    model: pretty_model_name(&rec.model),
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
        if let Ok((_, qoder_records)) = qoder_handle.join() {
            for rec in qoder_records {
                if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                    continue;
                }
                events.push(UsageEvent {
                    local_date: rec.local_date,
                    source: "qoder",
                    model: pretty_model_name(&rec.model),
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
        if let Ok((_, trae_records)) = trae_handle.join() {
            for rec in trae_records {
                if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                    continue;
                }
                events.push(UsageEvent {
                    local_date: rec.local_date,
                    source: "trae",
                    model: pretty_model_name(&rec.model),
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
        if let Ok((_, commandcode_records)) = commandcode_handle.join() {
            for rec in commandcode_records {
                if rec.local_date < cutoff_date || rec.total_tokens == 0 {
                    continue;
                }
                events.push(UsageEvent {
                    local_date: rec.local_date,
                    source: "commandcode",
                    model: pretty_model_name(&rec.model),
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
    });

    HeatmapUsageReport {
        schema_version: HEATMAP_SCHEMA_VERSION,
        today: today.format("%Y-%m-%d").to_string(),
        days_scanned: HEATMAP_SCAN_DAYS as u32,
        scanned_at: Utc::now().to_rfc3339(),
        scan_duration_ms: started.elapsed().as_millis() as u64,
        daily: aggregate_heatmap_daily(&events, today, HEATMAP_SCAN_DAYS),
        models_30d: aggregate_top_models(&events, today - ChronoDuration::days(29), today),
        models_90d: aggregate_top_models(&events, iso_weeks_start_date(today, 13), today),
        models_180d: aggregate_top_models_with_limit(
            &events,
            iso_weeks_start_date(today, 26),
            today,
            12,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn push_varint_field(num: u64, val: u64, out: &mut Vec<u8>) {
        encode_varint(num << 3, out);
        encode_varint(val, out);
    }

    fn push_bytes_field(num: u64, bytes: &[u8], out: &mut Vec<u8>) {
        encode_varint((num << 3) | 2, out);
        encode_varint(bytes.len() as u64, out);
        out.extend_from_slice(bytes);
    }

    #[test]
    fn decodes_antigravity_gen_metadata_protobuf() {
        let mut f4 = Vec::new();
        push_varint_field(1, 1532, &mut f4); // model enum ID — MUST be ignored!
        push_varint_field(2, 800, &mut f4); // fresh prompt input
        push_varint_field(3, 950, &mut f4); // billed total output fallback
        push_varint_field(4, 200, &mut f4); // cache write (folded into uncached input)
        push_varint_field(5, 5000, &mut f4); // cache read
        push_varint_field(9, 350, &mut f4); // thinking / reasoning output
        push_varint_field(10, 600, &mut f4); // visible response output

        let mut kv = Vec::new();
        push_bytes_field(1, b"last_step_index", &mut kv);
        push_bytes_field(2, b"4", &mut kv);

        let mut inner = Vec::new();
        push_bytes_field(4, &f4, &mut inner);
        push_bytes_field(19, b"gemini-pro-orchestrator-neon", &mut inner);
        push_bytes_field(20, &kv, &mut inner);

        let mut root = Vec::new();
        push_bytes_field(1, &inner, &mut root);

        let info = extract_antigravity_gen_info(&root).expect("should decode protobuf");
        // Orchestrator alias should resolve to concrete model name
        assert_eq!(info.model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(info.last_step_index, Some(4));
        // uncached_input = prompt(800) + cache_write(200) = 1000 (model enum 1532 ignored!)
        assert_eq!(info.uncached_input, 1000);
        assert_eq!(info.cached_input, 5000);
        assert_eq!(info.text_output, Some(600));
        assert_eq!(info.reasoning_output, 350);

        let totals = build_antigravity_totals(
            info.uncached_input,
            info.cached_input,
            info.billed_output,
            info.text_output,
            info.reasoning_output,
        )
        .expect("totals");
        assert_eq!(totals.input_tokens, 1000);
        assert_eq!(totals.cached_input_tokens, 5000);
        assert_eq!(totals.output_tokens, 600);
        assert_eq!(totals.reasoning_tokens, 350);
        assert_eq!(totals.total_tokens, 6950);
    }

    #[test]
    fn replays_gemini_cli_jsonl_with_upsert_rewind_and_set() {
        let jsonl = [
            r#"{"sessionId":"sess-1","projectHash":"abc"}"#,
            r#"{"id":"m1","type":"gemini","model":"gemini-2.5-pro","timestamp":"2026-12-01T10:00:00Z","tokens":{"input":1000,"cached":600,"output":100,"thoughts":40,"tool":250,"total":1390}}"#,
            // Upsert same id m1 with updated output
            r#"{"id":"m1","type":"gemini","model":"gemini-2.5-pro","timestamp":"2026-12-01T10:00:05Z","tokens":{"input":1000,"cached":600,"output":200,"thoughts":50,"tool":250,"total":1500}}"#,
            r#"{"id":"m2","type":"gemini","model":"gemini-2.5-pro","timestamp":"2026-12-01T10:01:00Z","tokens":{"input":500,"cached":0,"output":50,"thoughts":0,"total":550}}"#,
            // Rewind removes m2
            r#"{"$rewindTo":"m2"}"#,
        ]
        .join("\n");

        let doc = parse_gemini_session_document(&jsonl).expect("should parse jsonl");
        assert_eq!(doc.get("sessionId").and_then(Value::as_str), Some("sess-1"));
        let msgs = doc.get("messages").and_then(Value::as_array).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].get("id").and_then(Value::as_str), Some("m1"));
        assert_eq!(
            msgs[0]
                .get("tokens")
                .and_then(|t| t.get("output"))
                .and_then(Value::as_u64),
            Some(200)
        );
    }

    #[test]
    fn aggregates_ranges_and_models_cleanly() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let events = vec![
            UsageEvent {
                local_date: today,
                source: "antigravity",
                model: "gemini-4-neon-high".to_string(),
                totals: TokenTotals {
                    input_tokens: 1000,
                    cached_input_tokens: 4000,
                    output_tokens: 500,
                    reasoning_tokens: 200,
                    total_tokens: 5700,
                    turns: 1,
                },
            },
            UsageEvent {
                local_date: today - ChronoDuration::days(3),
                source: "gemini",
                model: "gemini-2.5-pro".to_string(),
                totals: TokenTotals {
                    input_tokens: 300,
                    cached_input_tokens: 0,
                    output_tokens: 100,
                    reasoning_tokens: 50,
                    total_tokens: 450,
                    turns: 1,
                },
            },
        ];

        let r1 = aggregate_range(&events, today, 1);
        assert_eq!(r1.totals.total_tokens, 5700);
        assert_eq!(r1.antigravity.total_tokens, 5700);
        assert_eq!(r1.gemini.total_tokens, 0);

        let r7 = aggregate_range(&events, today, 7);
        assert_eq!(r7.totals.total_tokens, 6150);
        assert_eq!(r7.models.len(), 2);
        assert_eq!(r7.models[0].model, "gemini-4-neon-high");
        assert_eq!(r7.daily.len(), 7);
    }

    #[test]
    fn aggregates_all_four_sources_and_normalizes_provider_filters() {
        assert_eq!(normalize_provider_filter(None), "all");
        assert_eq!(normalize_provider_filter(Some("all")), "all");
        assert_eq!(normalize_provider_filter(Some("ANTIGRAVITY")), "antigravity");
        assert_eq!(normalize_provider_filter(Some("codex")), "codex");
        assert_eq!(normalize_provider_filter(Some("claude")), "claude");
        assert_eq!(normalize_provider_filter(Some("unknown")), "all");

        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let events = vec![
            UsageEvent {
                local_date: today,
                source: "codex",
                model: "gpt-5.4".to_string(),
                totals: TokenTotals {
                    input_tokens: 1000,
                    cached_input_tokens: 2000,
                    output_tokens: 300,
                    reasoning_tokens: 150,
                    total_tokens: 3300,
                    turns: 2,
                },
            },
            UsageEvent {
                local_date: today,
                source: "claude",
                model: "claude-opus-4-6".to_string(),
                totals: TokenTotals {
                    input_tokens: 500,
                    cached_input_tokens: 1500,
                    output_tokens: 400,
                    reasoning_tokens: 100,
                    total_tokens: 2400,
                    turns: 1,
                },
            },
        ];

        let r1 = aggregate_range(&events, today, 1);
        assert_eq!(r1.totals.total_tokens, 5700);
        assert_eq!(r1.codex.total_tokens, 3300);
        assert_eq!(r1.claude.total_tokens, 2400);
        assert_eq!(r1.antigravity.total_tokens, 0);
        assert_eq!(r1.gemini.total_tokens, 0);
        assert_eq!(r1.daily.len(), 1);
        assert_eq!(r1.daily[0].codex_tokens, 3300);
        assert_eq!(r1.daily[0].claude_tokens, 2400);
        assert_eq!(r1.daily[0].total_tokens, 5700);
        assert_eq!(r1.daily[0].totals.input_tokens, 1500);
        assert_eq!(r1.daily[0].totals.cached_input_tokens, 3500);
        assert_eq!(r1.daily[0].totals.output_tokens, 700);
        assert_eq!(r1.daily[0].totals.reasoning_tokens, 250);
        assert_eq!(r1.daily[0].totals.turns, 3);
        assert_eq!(r1.daily[0].codex.cached_input_tokens, 2000);
        assert_eq!(r1.daily[0].claude.cached_input_tokens, 1500);
        assert_eq!(r1.models.len(), 2);
        assert_eq!(r1.models[0].source, "codex");
    }

    #[test]
    fn retains_top_eight_models_per_source_without_starving_secondary_sources() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let mut events = Vec::new();
        for i in 1..=10u64 {
            events.push(UsageEvent {
                local_date: today,
                source: "codex",
                model: format!("codex-model-{i:02}"),
                totals: TokenTotals {
                    input_tokens: i * 1000,
                    cached_input_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                    total_tokens: i * 1000,
                    turns: 1,
                },
            });
        }
        for (name, tok) in [("claude-opus-4-6", 500u64), ("claude-sonnet-4-6", 200u64)] {
            events.push(UsageEvent {
                local_date: today,
                source: "claude",
                model: name.to_string(),
                totals: TokenTotals {
                    input_tokens: tok,
                    cached_input_tokens: 0,
                    output_tokens: 0,
                    reasoning_tokens: 0,
                    total_tokens: tok,
                    turns: 1,
                },
            });
        }

        let summary = aggregate_range(&events, today, 1);
        assert_eq!(summary.models.len(), 10);
        let codex_models: Vec<_> = summary
            .models
            .iter()
            .filter(|m| m.source == "codex")
            .collect();
        let claude_models: Vec<_> = summary
            .models
            .iter()
            .filter(|m| m.source == "claude")
            .collect();
        assert_eq!(codex_models.len(), 8);
        assert_eq!(codex_models[0].model, "codex-model-10");
        assert_eq!(codex_models[7].model, "codex-model-03");
        assert_eq!(claude_models.len(), 2);
        assert_eq!(claude_models[0].model, "claude-opus-4-6");
        assert_eq!(claude_models[1].model, "claude-sonnet-4-6");
        // Verify global descending sort order across retained union.
        for pair in summary.models.windows(2) {
            assert!(pair[0].totals.total_tokens >= pair[1].totals.total_tokens);
        }
    }

    #[test]
    fn aggregates_heatmap_daily_with_iso_dates_and_per_source_totals() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let events = vec![
            UsageEvent {
                local_date: today - ChronoDuration::days(150),
                source: "kimi",
                model: "kimi-k2.5".to_string(),
                totals: TokenTotals {
                    input_tokens: 2000,
                    cached_input_tokens: 8000,
                    output_tokens: 1200,
                    reasoning_tokens: 300,
                    total_tokens: 11500,
                    turns: 4,
                },
            },
            UsageEvent {
                local_date: today - ChronoDuration::days(60),
                source: "claude",
                model: "claude-opus-4-6".to_string(),
                totals: TokenTotals {
                    input_tokens: 1000,
                    cached_input_tokens: 9000,
                    output_tokens: 400,
                    reasoning_tokens: 100,
                    total_tokens: 10500,
                    turns: 5,
                },
            },
            UsageEvent {
                local_date: today,
                source: "antigravity",
                model: "gemini-4-neon".to_string(),
                totals: TokenTotals {
                    input_tokens: 500,
                    cached_input_tokens: 1500,
                    output_tokens: 200,
                    reasoning_tokens: 0,
                    total_tokens: 2200,
                    turns: 2,
                },
            },
            UsageEvent {
                local_date: today,
                source: "codex",
                model: "gpt-5.4".to_string(),
                totals: TokenTotals {
                    input_tokens: 300,
                    cached_input_tokens: 700,
                    output_tokens: 100,
                    reasoning_tokens: 50,
                    total_tokens: 1150,
                    turns: 1,
                },
            },
        ];

        let daily = aggregate_heatmap_daily(&events, today, HEATMAP_SCAN_DAYS);
        assert_eq!(daily.len(), HEATMAP_SCAN_DAYS as usize);
        assert_eq!(daily.last().unwrap().date, "2026-12-01");
        assert_eq!(daily.last().unwrap().totals.total_tokens, 3350);
        assert_eq!(daily.last().unwrap().antigravity.total_tokens, 2200);
        assert_eq!(daily.last().unwrap().codex.total_tokens, 1150);

        let older = daily
            .iter()
            .find(|d| d.date == "2026-10-02")
            .expect("60 days prior should be present");
        assert_eq!(older.claude.total_tokens, 10500);
        assert_eq!(older.claude.cached_input_tokens, 9000);
        assert_eq!(older.totals.total_tokens, 10500);

        // Verify top model aggregation respects 30D (exact 30 days) vs 90D (13 ISO weeks) windows
        let m30 = aggregate_top_models(&events, today - ChronoDuration::days(29), today);
        assert_eq!(m30.len(), 2);
        assert_eq!(m30[0].model, "gemini-4-neon");
        assert_eq!(m30[1].model, "gpt-5.4");

        let m90 = aggregate_top_models(&events, iso_weeks_start_date(today, 13), today);
        assert_eq!(m90.len(), 3);
        assert_eq!(m90[0].model, "claude-opus-4-6");
        assert_eq!(m90[0].totals.total_tokens, 10500);

        let m180 = aggregate_top_models_with_limit(
            &events,
            iso_weeks_start_date(today, 26),
            today,
            12,
        );
        assert_eq!(m180.len(), 4);
        assert_eq!(m180[0].model, "kimi-k2.5");
        assert_eq!(m180[0].totals.total_tokens, 11500);

        let older150 = daily
            .iter()
            .find(|d| d.date == "2026-07-04")
            .expect("150 days prior should be present");
        assert_eq!(older150.kimi.total_tokens, 11500);
    }

    #[test]
    fn antigravity_proto3_omitted_gen_idx_zero_resolves_to_gen_metadata_zero() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "vibebar-agy-gen0-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).expect("create temp dir");
        let db_path = tmp_dir.join("sess-gen0.db");

        let conn = Connection::open(&db_path).expect("create test sqlite db");
        conn.execute_batch(
            "CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, metadata BLOB);",
        )
        .expect("create schema");

        // gen_metadata[0] => gemini-pro-orchestrator -> gemini-4-carbon
        let mut inner0 = Vec::new();
        push_bytes_field(19, b"gemini-pro-orchestrator", &mut inner0);
        let mut root0 = Vec::new();
        push_bytes_field(1, &inner0, &mut root0);
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)",
            rusqlite::params![0i64, root0],
        )
        .expect("insert gen_metadata 0");

        // gen_metadata[1] => claude-opus-4-6
        let mut inner1 = Vec::new();
        push_bytes_field(19, b"claude-opus-4-6", &mut inner1);
        let mut root1 = Vec::new();
        push_bytes_field(1, &inner1, &mut root1);
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)",
            rusqlite::params![1i64, root1],
        )
        .expect("insert gen_metadata 1");

        let now_secs = Utc::now().timestamp() as u64;
        let make_step_meta = |input: u64, output: u64, gen_ref: &[u8]| {
            let mut ts = Vec::new();
            push_varint_field(1, now_secs, &mut ts);
            let mut usage = Vec::new();
            push_varint_field(2, input, &mut usage);
            push_varint_field(10, output, &mut usage);
            let mut meta = Vec::new();
            push_bytes_field(1, &ts, &mut meta);
            push_bytes_field(9, &usage, &mut meta);
            push_bytes_field(20, gen_ref, &mut meta);
            meta
        };

        // Step 0: gen_ref has tag 4 = current session_uuid, and OMITS tag 3 (proto3 default 0).
        let mut gen_ref_0 = Vec::new();
        push_bytes_field(4, b"sess-gen0", &mut gen_ref_0);
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, metadata) VALUES (0, 15, 3, ?1)",
            rusqlite::params![make_step_meta(1000, 250, &gen_ref_0)],
        )
        .expect("insert step 0");

        // Step 1: gen_ref is completely empty (both default src and default gen_idx == 0).
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, metadata) VALUES (1, 15, 3, ?1)",
            rusqlite::params![make_step_meta(400, 100, &[])],
        )
        .expect("insert step 1");

        // Step 2: explicit gen_idx == 1 -> resolves to claude-opus-4-6.
        let mut gen_ref_1 = Vec::new();
        push_varint_field(3, 1, &mut gen_ref_1);
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, metadata) VALUES (2, 15, 3, ?1)",
            rusqlite::params![make_step_meta(500, 200, &gen_ref_1)],
        )
        .expect("insert step 2");

        // Step 3: forked step from another session -> must be skipped.
        let mut gen_ref_fork = Vec::new();
        push_bytes_field(4, b"other-parent-session", &mut gen_ref_fork);
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, metadata) VALUES (3, 15, 3, ?1)",
            rusqlite::params![make_step_meta(9999, 9999, &gen_ref_fork)],
        )
        .expect("insert forked step");
        drop(conn);

        let cutoff = Local::now().date_naive() - ChronoDuration::days(1);
        let missing = tmp_dir.join("missing.jsonl");
        let events = try_scan_single_antigravity_session(
            "sess-gen0",
            &db_path,
            &missing,
            &missing,
            cutoff,
        )
        .expect("scan should succeed");

        assert_eq!(events.len(), 3);
        assert_eq!(events[0].model, "gemini-4-carbon");
        assert_eq!(events[0].totals.total_tokens, 1250);
        assert_eq!(events[1].model, "gemini-4-carbon");
        assert_eq!(events[1].totals.total_tokens, 500);
        assert_eq!(events[2].model, "claude-opus-4-6");
        assert_eq!(events[2].totals.total_tokens, 700);

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn gemini_cli_enforces_four_part_sum_invariant_for_tool_and_total_only_turns() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "vibebar-gemini-sum-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).expect("create temp dir");
        let path = tmp_dir.join("session-sum.jsonl");

        let ts = Utc::now().to_rfc3339();
        let jsonl = [
            r#"{"sessionId":"sess-sum"}"#.to_string(),
            format!(
                r#"{{"id":"m1","type":"gemini","model":"gemini-2.5-pro","timestamp":"{ts}","tokens":{{"input":1000,"cached":600,"output":100,"thoughts":40,"tool":250,"total":1390}}}}"#
            ),
            format!(
                r#"{{"id":"m2","type":"gemini","model":"gemini-2.5-pro","timestamp":"{ts}","tokens":{{"input":0,"cached":0,"output":0,"thoughts":0,"tool":250,"total":250}}}}"#
            ),
            format!(
                r#"{{"id":"m3","type":"gemini","model":"gemini-2.5-pro","timestamp":"{ts}","tokens":{{"input":0,"cached":0,"output":0,"thoughts":0,"total":320}}}}"#
            ),
            format!(
                r#"{{"id":"m4","type":"gemini","model":"gemini-2.5-pro","timestamp":"{ts}","tokens":{{"input":0,"cached":0,"output":0,"thoughts":0,"tool":0,"total":0}}}}"#
            ),
        ]
        .join("\n");
        fs::write(&path, jsonl).expect("write test jsonl");

        let cutoff = Local::now().date_naive() - ChronoDuration::days(1);
        let (sid, turns) = parse_gemini_candidate_file(&path, cutoff);
        assert_eq!(sid, "sess-sum");
        assert_eq!(turns.len(), 3, "zero-token turn m4 must be skipped");

        for turn in &turns {
            let t = &turn.totals;
            assert_eq!(
                t.input_tokens + t.cached_input_tokens + t.output_tokens + t.reasoning_tokens,
                t.total_tokens,
                "4-part sum invariant must hold for turn {:?}",
                turn.msg_id
            );
        }

        // m1: 400 uncached + 600 cached + 100 output + 40 reasoning = 1140
        assert_eq!(turns[0].totals.input_tokens, 400);
        assert_eq!(turns[0].totals.cached_input_tokens, 600);
        assert_eq!(turns[0].totals.output_tokens, 100);
        assert_eq!(turns[0].totals.reasoning_tokens, 40);
        assert_eq!(turns[0].totals.total_tokens, 1140);

        // m2: tool-only remainder attributed into input_tokens
        assert_eq!(turns[1].totals.input_tokens, 250);
        assert_eq!(turns[1].totals.total_tokens, 250);

        // m3: total-only remainder attributed into input_tokens
        assert_eq!(turns[2].totals.input_tokens, 320);
        assert_eq!(turns[2].totals.total_tokens, 320);

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    #[ignore = "scans real local ~/.gemini, ~/.codex, ~/.claude, ~/.grok logs"]
    fn live_smoke_full_token_scan_and_heatmap() {
        let rep = scan_local_token_usage_for(None);
        println!(
            "30D SCAN ({}ms): agy_sess={} gem_sess={} codex_sess={} claude_sess={} grok_sess={}",
            rep.scan_duration_ms,
            rep.antigravity_sessions,
            rep.gemini_sessions,
            rep.codex_sessions,
            rep.claude_sessions,
            rep.grok_sessions
        );
        println!(
            "  30D totals={} (agy={} gem={} codex={} claude={} grok={})",
            rep.last_30d.totals.total_tokens,
            rep.last_30d.antigravity.total_tokens,
            rep.last_30d.gemini.total_tokens,
            rep.last_30d.codex.total_tokens,
            rep.last_30d.claude.total_tokens,
            rep.last_30d.grok.total_tokens
        );
        for m in rep.last_30d.models.iter().take(8) {
            let prompt = m.totals.input_tokens + m.totals.cached_input_tokens;
            let hit = if prompt > 0 {
                (m.totals.cached_input_tokens as f64 / prompt as f64) * 100.0
            } else {
                0.0
            };
            println!(
                "  30D model [{}] {}: total={} in={} cache={} out={} reason={} hit={:.1}%",
                m.source,
                m.model,
                m.totals.total_tokens,
                m.totals.input_tokens,
                m.totals.cached_input_tokens,
                m.totals.output_tokens,
                m.totals.reasoning_tokens,
                hit
            );
        }

        let hm = scan_heatmap_token_usage();
        let hm_sum: u64 = hm.daily.iter().map(|d| d.totals.total_tokens).sum();
        println!(
            "189D HEATMAP ({}ms): days={} total_tokens={} models_30d={} models_90d={} models_180d={}",
            hm.scan_duration_ms,
            hm.daily.len(),
            hm_sum,
            hm.models_30d.len(),
            hm.models_90d.len(),
            hm.models_180d.len()
        );

        let today_started = std::time::Instant::now();
        let (today_ymd, today_fast) = scan_today_total_tokens();
        let today_ms = today_started.elapsed().as_millis();
        println!(
            "TODAY FAST SCAN ({today_ms}ms): date={today_ymd} fast={today_fast} full_today={}",
            rep.today.totals.total_tokens
        );
        // Re-scan if live logs grew during the test; fast scan should be >= earlier full scan
        // and equal to a back-to-back full scan when no new turn landed in between.
        assert!(today_fast >= rep.today.totals.total_tokens);
    }
}
