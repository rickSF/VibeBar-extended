//! 额外接入的本地用量来源：WorkBuddy、豆包工作（Doubao Work）、DeepSeek Harness（dsh），
//! 以及一个可扩展的「自定义 Agent」聚合器。
//!
//! 全部数据都在本机原生解析，不依赖任何外部采集程序：
//! - WorkBuddy：`~/.workbuddy/projects/**/*.jsonl` 的 `providerData.rawUsage`
//! - dsh：`~/.dsh/sessions/**/session*.jsonl(.zstd)` 多帧 zstd，读 `assistant/message` 的 usage
//! - 豆包工作：`%LOCALAPPDATA%\DoubaoWork\User Data\<profile>\IndexedDB\chrome_doubaowork-chat*.indexeddb.leveldb`
//!   的 LevelDB（.ldb 表 + .log WAL）→ V8 structured-clone → `context_window_usage`
//! - 自定义 Agent：用户在设置里登记的安装路径，递归扫 jsonl（支持 .jsonl.zstd）
//!
//! 自定义 Agent 名单来自 `%APPDATA%\vibebar\custom-agents.json`。

use chrono::{Local, NaiveDate, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

pub const PROVIDER_WORKBUDDY: &str = "workbuddy";
pub const PROVIDER_DOUBAOWORK: &str = "doubaowork";
pub const PROVIDER_DSH: &str = "dsh";
pub const PROVIDER_CUSTOM: &str = "custom";

/// 已经作为独立供应商展示的来源，不再进「自定义 Agent」聚合。
const KNOWN_SOURCES: &[&str] = &[
    "antigravity",
    "codex",
    "claude",
    "grok",
    "kimi",
    "minimax",
    "codebuddy",
    "qoder",
    "trae",
    "commandcode",
    "workbuddy",
    "doubaowork",
    "dsh",
];

#[derive(Debug, Clone)]
pub struct ExtraUsageRecord {
    pub local_date: NaiveDate,
    pub model: String,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub turns: u64,
}

/// 一条原始用量事件。
#[derive(Debug, Clone)]
pub struct Ev {
    pub model: String,
    pub ts_ms: i64,
    pub session: Option<String>,
    pub input: u64,
    pub cached: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
    pub total: u64,
}

impl Ev {
    fn date(&self) -> Option<NaiveDate> {
        Local
            .timestamp_opt(self.ts_ms / 1000, ((self.ts_ms % 1000).max(0) as u32) * 1_000_000)
            .single()
            .map(|dt| dt.date_naive())
    }
}

pub fn has_local_logs() -> bool {
    workbuddy_root().is_some() || dsh_root().is_some() || doubaowork_roots().has_dirs()
}

// ---------------------------------------------------------------- 自定义 Agent 配置

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomAgent {
    pub id: String,
    pub name: String,
    pub path: String,
    pub enabled: bool,
}

impl Default for CustomAgent {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            path: String::new(),
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomAgentFile {
    pub agents: Vec<CustomAgent>,
}

pub fn custom_agents_config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("vibebar").join("custom-agents.json"))
}

pub fn load_custom_agents() -> Vec<CustomAgent> {
    let Some(path) = custom_agents_config_path() else {
        return Vec::new();
    };
    let Ok(raw) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_json::from_str::<CustomAgentFile>(&raw)
        .map(|f| {
            f.agents
                .into_iter()
                .filter(|a| !a.id.trim().is_empty())
                .collect()
        })
        .unwrap_or_default()
}

pub fn save_custom_agents(agents: &[CustomAgent]) -> Result<(), String> {
    let Some(path) = custom_agents_config_path() else {
        return Err("无法定位配置目录".to_string());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let file = CustomAgentFile {
        agents: agents.to_vec(),
    };
    let raw = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    fs::write(&path, raw).map_err(|e| e.to_string())
}

/// 自动扫描：本机存在、且确实有用量日志的候选 Agent 目录。
/// （内置的 13 个供应商已经由各自解析器覆盖，这里只找用户自己装的第三方 Agent。）
pub fn discovered_custom_sources() -> Vec<(String, u64, u64)> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let candidates: Vec<(String, PathBuf)> = vec![
        ("openclaw".into(), home.join(".openclaw")),
        ("crush".into(), home.join(".crush")),
        ("hermes".into(), home.join(".hermes")),
        ("opencode".into(), home.join(".local/share/opencode")),
        ("zcode".into(), home.join(".zcode")),
        ("pi".into(), home.join(".pi")),
    ];
    let mut out = Vec::new();
    for (id, dir) in candidates {
        if !dir.is_dir() {
            continue;
        }
        let events = scan_generic_dir(&dir);
        if events.is_empty() {
            continue;
        }
        let total: u64 = events.iter().map(|e| e.total).sum();
        out.push((id, events.len() as u64, total));
    }
    out
}

/// 当前参与「自定义 Agent」聚合的 (source, 展示名, 路径) 列表。
fn custom_source_pairs() -> Vec<(String, String, PathBuf)> {
    let configured: Vec<CustomAgent> = load_custom_agents()
        .into_iter()
        .filter(|a| a.enabled && !KNOWN_SOURCES.contains(&a.id.as_str()))
        .collect();
    if !configured.is_empty() {
        return configured
            .into_iter()
            .filter_map(|a| {
                let label = if a.name.trim().is_empty() {
                    a.id.clone()
                } else {
                    a.name.trim().to_string()
                };
                let path = agent_root(&a.path)?;
                Some((a.id, label, path))
            })
            .collect();
    }
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    discovered_custom_sources()
        .into_iter()
        .map(|(id, _, _)| {
            let dir = match id.as_str() {
                "openclaw" => home.join(".openclaw"),
                "crush" => home.join(".crush"),
                "hermes" => home.join(".hermes"),
                "opencode" => home.join(".local/share/opencode"),
                "zcode" => home.join(".zcode"),
                "pi" => home.join(".pi"),
                _ => home.join(format!(".{id}")),
            };
            (id.clone(), id, dir)
        })
        .collect()
}

/// 用户填的路径可能是二进制文件，解析到所在目录。
fn agent_root(path: &str) -> Option<PathBuf> {
    let p = PathBuf::from(path.trim());
    if p.as_os_str().is_empty() {
        return None;
    }
    if p.is_dir() {
        return Some(p);
    }
    if p.is_file() {
        return p.parent().map(|d| d.to_path_buf());
    }
    None
}

// ---------------------------------------------------------------- 扫描与聚合

struct SourceCache {
    at: Instant,
    events: Vec<Ev>,
}

fn cache() -> &'static Mutex<HashMap<String, SourceCache>> {
    static CACHE: OnceLock<Mutex<HashMap<String, SourceCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

const CACHE_TTL: Duration = Duration::from_secs(600);

fn provider_events(provider: &str) -> Vec<Ev> {
    let Ok(mut guard) = cache().lock() else {
        return Vec::new();
    };
    if let Some(entry) = guard.get(provider) {
        if entry.at.elapsed() < CACHE_TTL {
            return entry.events.clone();
        }
    }
    let events = match provider {
        PROVIDER_WORKBUDDY => scan_workbuddy(),
        PROVIDER_DOUBAOWORK => scan_doubaowork(),
        PROVIDER_DSH => scan_dsh(),
        PROVIDER_CUSTOM => scan_custom_agents(),
        _ => Vec::new(),
    };
    guard.insert(
        provider.to_string(),
        SourceCache {
            at: Instant::now(),
            events: events.clone(),
        },
    );
    events
}

/// 返回 (会话数, 事件记录)。按 (本地日期, 模型) 聚合。
pub fn scan_local_usage(
    provider: &str,
    cutoff_date: NaiveDate,
    cutoff_sys: SystemTime,
) -> (usize, Vec<ExtraUsageRecord>) {
    let events = provider_events(provider);
    aggregate(events, provider, cutoff_date, cutoff_sys)
}

fn aggregate(
    events: Vec<Ev>,
    provider: &str,
    cutoff_date: NaiveDate,
    cutoff_sys: SystemTime,
) -> (usize, Vec<ExtraUsageRecord>) {
    let cutoff_ms = cutoff_sys
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as i64;
    let labels: HashMap<String, String> = if provider == PROVIDER_CUSTOM {
        custom_source_pairs()
            .into_iter()
            .map(|(id, label, _)| (id, label))
            .collect()
    } else {
        HashMap::new()
    };

    let mut sessions: HashSet<String> = HashSet::new();
    let mut grouped: HashMap<(NaiveDate, String), ExtraUsageRecord> = HashMap::new();

    for ev in events {
        if ev.ts_ms < cutoff_ms || ev.total == 0 {
            continue;
        }
        let Some(date) = ev.date() else { continue };
        if date < cutoff_date {
            continue;
        }
        if let Some(s) = ev.session.as_ref().filter(|s| !s.is_empty()) {
            if provider == PROVIDER_CUSTOM {
                // custom 的会话键已在采集侧带上 agent id
                sessions.insert(s.clone());
            } else {
                sessions.insert(format!("{provider}:{s}"));
            }
        }
        let display_model = if provider == PROVIDER_CUSTOM {
            let multi = labels.len() > 1;
            match ev.session.as_deref().and_then(|s| s.split_once(':').map(|x| x.0)) {
                Some(agent) if multi => {
                    let label = labels.get(agent).cloned().unwrap_or_else(|| agent.to_string());
                    format!("{label} · {}", ev.model)
                }
                _ => ev.model.clone(),
            }
        } else {
            ev.model.clone()
        };
        let key = (date, display_model.clone());
        let entry = grouped.entry(key).or_insert_with(|| ExtraUsageRecord {
            local_date: date,
            model: display_model,
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            total_tokens: 0,
            turns: 0,
        });
        entry.input_tokens += ev.input;
        entry.cached_input_tokens += ev.cached;
        entry.output_tokens += ev.output;
        entry.reasoning_tokens += ev.reasoning;
        entry.total_tokens += ev.total;
        entry.turns += 1;
    }

    let mut records: Vec<ExtraUsageRecord> = grouped.into_values().collect();
    records.sort_by(|a, b| a.local_date.cmp(&b.local_date).then(a.model.cmp(&b.model)));
    (sessions.len(), records)
}

/// 构造一个「本地 Token 模式」快照：没有账号、没有额度窗口，界面走本地日志卡片。
pub fn fetch_local_quota(
    provider: &str,
    _timeout: Duration,
) -> Result<crate::pty_quota::QuotaSnapshot, String> {
    if !has_local_logs() {
        return Err(format!(
            "未找到 {provider} 的本地日志。确认对应 Agent 已在本机运行过，或稍后再试。"
        ));
    }
    Ok(crate::pty_quota::QuotaSnapshot {
        provider: provider.to_string(),
        source: format!("official_{provider}_local"),
        agy_binary: String::new(),
        cli_version: None,
        account: None,
        plan: Some("Local Tokens".to_string()),
        fetched_at: chrono::Utc::now().to_rfc3339(),
        cached: false,
        groups: Vec::new(),
    })
}

// ---------------------------------------------------------------- WorkBuddy

fn workbuddy_root() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".workbuddy").join("projects"))
}

fn wb_index_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("vibebar").join("workbuddy-index.json"))
}

#[derive(Default, Serialize, Deserialize)]
struct WbIndex {
    /// path -> [mtime_secs, parsed_bytes]
    files: HashMap<String, [u64; 2]>,
    /// [ts_ms, model, session, input, cached, cache_write, output, reasoning, total]
    events: Vec<Vec<Value>>,
}

fn load_wb_index() -> Option<WbIndex> {
    let path = wb_index_path()?;
    let raw = fs::read(&path).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn save_wb_index(idx: &WbIndex) {
    let Some(path) = wb_index_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(raw) = serde_json::to_vec(idx) {
        let _ = fs::write(path, raw);
    }
}

fn scan_workbuddy() -> Vec<Ev> {
    use std::io::{Read, Seek, SeekFrom};
    let Some(root) = workbuddy_root() else {
        return Vec::new();
    };
    let mut files = Vec::new();
    walk(&root, 8, &mut |p| {
        if p.extension().map(|e| e == "jsonl").unwrap_or(false) {
            files.push(p.to_path_buf());
        }
    });
    let mut idx = load_wb_index().unwrap_or_default();
    let mut changed = false;
    for file in &files {
        let key = file.to_string_lossy().to_string();
        let Ok(meta) = fs::metadata(file) else { continue };
        let size = meta.len();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let (from, skip) = match idx.files.get(&key) {
            Some(&[pm, ps]) if pm == mtime && ps == size => (size, true),
            Some(&[_, ps]) if size > ps => (ps, false),
            _ => (0, false),
        };
        if skip {
            continue;
        }
        changed = true;
        let mut buf = Vec::new();
        if let Ok(mut f) = fs::File::open(file) {
            if f.seek(SeekFrom::Start(from)).is_ok() {
                let _ = f.read_to_end(&mut buf);
            }
        }
        if size > from {
            if let Some(last) = buf.iter().rposition(|b| *b == b'\n') {
                buf.truncate(last + 1);
            } else {
                buf.clear();
            }
        }
        let text = String::from_utf8_lossy(&buf);
        for line in text.lines() {
            if let Some(ev) = parse_workbuddy_line(line) {
                idx.events.push(wb_event_to_vec(&ev));
            }
        }
        let parsed = from + buf.len() as u64;
        idx.files.insert(key, [mtime, parsed]);
    }
    if changed {
        // 去重（同一文件被重写时可能重复）
        let mut seen: HashSet<String> = HashSet::new();
        idx.events.retain(|row| {
            let key = format!(
                "{}|{}|{}|{}",
                row.first().and_then(|v| v.as_i64()).unwrap_or(0),
                row.get(2).and_then(|v| v.as_str()).unwrap_or(""),
                row.last().and_then(|v| v.as_i64()).unwrap_or(0),
                row.get(1).and_then(|v| v.as_str()).unwrap_or("")
            );
            seen.insert(key)
        });
        save_wb_index(&idx);
    }
    idx.events.iter().filter_map(wb_event_from_vec).collect()
}

fn wb_event_to_vec(ev: &Ev) -> Vec<Value> {
    vec![
        Value::from(ev.ts_ms),
        Value::String(ev.model.clone()),
        ev.session
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
        Value::from(ev.input),
        Value::from(ev.cached),
        Value::from(ev.cache_write),
        Value::from(ev.output),
        Value::from(ev.reasoning),
        Value::from(ev.total),
    ]
}

fn wb_event_from_vec(row: &Vec<Value>) -> Option<Ev> {
    Some(Ev {
        ts_ms: row.first()?.as_i64()?,
        model: row.get(1)?.as_str()?.to_string(),
        session: row.get(2).and_then(|v| v.as_str()).map(|s| s.to_string()),
        input: row.get(3).and_then(as_u64).unwrap_or(0),
        cached: row.get(4).and_then(as_u64).unwrap_or(0),
        cache_write: row.get(5).and_then(as_u64).unwrap_or(0),
        output: row.get(6).and_then(as_u64).unwrap_or(0),
        reasoning: row.get(7).and_then(as_u64).unwrap_or(0),
        total: row.get(8).and_then(as_u64).unwrap_or(0),
    })
}

fn parse_workbuddy_line(line: &str) -> Option<Ev> {
    if !line.contains("\"rawUsage\"") {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    let ts = v.get("timestamp").and_then(as_i64).unwrap_or(0);
    let session = v
        .get("sessionId")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    let pd = v.get("providerData")?;
    let ru = pd.get("rawUsage")?;
    let input = ru.get("prompt_tokens").and_then(as_u64).unwrap_or(0);
    let output = ru.get("completion_tokens").and_then(as_u64).unwrap_or(0);
    if input == 0 && output == 0 {
        return None;
    }
    let cached = ru
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(as_u64)
        .unwrap_or(0);
    let cache_write = ru
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cache_write_tokens"))
        .and_then(as_u64)
        .unwrap_or(0);
    let reasoning = ru
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(as_u64)
        .unwrap_or(0);
    let total = ru
        .get("total_tokens")
        .and_then(as_u64)
        .unwrap_or(input + output);
    let model = pd
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or("workbuddy")
        .to_string();
    Some(Ev {
        model,
        ts_ms: ts,
        session,
        input,
        cached,
        cache_write,
        output,
        reasoning,
        total,
    })
}

fn parse_workbuddy_file(file: &Path, events: &mut Vec<Ev>) {
    let Ok(text) = fs::read_to_string(file) else {
        return;
    };
    for line in text.lines() {
        if let Some(ev) = parse_workbuddy_line(line) {
            events.push(ev);
        }
    }
}

// ---------------------------------------------------------------- DeepSeek Harness (dsh)

fn dsh_root() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".dsh").join("sessions"))
}

fn scan_dsh() -> Vec<Ev> {
    let Some(root) = dsh_root() else {
        return Vec::new();
    };
    let mut files = Vec::new();
    walk(&root, 10, &mut |p| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.ends_with(".jsonl") || name.ends_with(".jsonl.zstd") || name.ends_with(".zst") {
            files.push(p.to_path_buf());
        }
    });
    let mut events = Vec::new();
    for file in files {
        let Ok(buf) = fs::read(&file) else { continue };
        let text = decode_maybe_zstd(&buf);
        let session = file
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(|s| s.to_string());
        let mut current_model: Option<String> = None;
        for line in text.lines() {
            let line = line.trim();
            if !line.starts_with('{') {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
            let data = v.get("data").cloned().unwrap_or(Value::Null);
            if let Some(m) = data.get("model").and_then(|m| m.as_str()) {
                if ty == "model/selection" {
                    current_model = Some(m.to_string());
                }
            }
            if let Some(m) = data
                .get("message")
                .and_then(|m| m.get("source"))
                .and_then(|s| s.get("model"))
                .and_then(|m| m.as_str())
            {
                current_model = Some(m.to_string());
            }
            if ty != "assistant/message" {
                continue;
            }
            let Some(u) = deep_usage(&data, 0) else {
                continue;
            };
            let ts = v.get("time").and_then(as_i64).unwrap_or(0);
            if ts == 0 {
                continue;
            }
            events.push(Ev {
                model: current_model.clone().unwrap_or_else(|| "dsh".to_string()),
                ts_ms: ts,
                session: session.clone(),
                input: u.input,
                cached: u.cached,
                cache_write: u.cache_write,
                output: u.output,
                reasoning: u.reasoning,
                total: u.total,
            });
        }
    }
    events
}

#[derive(Debug, Default, Clone, Copy)]
struct Usage {
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
    total: u64,
}

fn deep_usage(v: &Value, depth: usize) -> Option<Usage> {
    if depth > 7 {
        return None;
    }
    match v {
        Value::Object(map) => {
            let has_keys = map.keys().any(|k| {
                matches!(
                    k.as_str(),
                    "input"
                        | "output"
                        | "inputTokens"
                        | "outputTokens"
                        | "input_tokens"
                        | "output_tokens"
                        | "prompt_tokens"
                        | "completion_tokens"
                )
            });
            if has_keys {
                if let Some(u) = usage_from(v) {
                    return Some(u);
                }
            }
            for (k, child) in map {
                if matches!(k.as_str(), "content" | "arguments" | "text") {
                    continue;
                }
                if let Some(u) = deep_usage(child, depth + 1) {
                    return Some(u);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(|i| deep_usage(i, depth + 1)),
        _ => None,
    }
}

const INPUT_KEYS: &[&str] = &[
    "input",
    "inputTokens",
    "input_tokens",
    "prompt_tokens",
    "promptTokens",
    "uncached_input_tokens",
];
const CACHED_KEYS: &[&str] = &[
    "cacheRead",
    "cache_read",
    "cachedInput",
    "cached_input",
    "cached_input_tokens",
    "inputCacheRead",
    "cache_read_input_tokens",
    "cached_tokens",
];
const CACHE_WRITE_KEYS: &[&str] = &[
    "cacheWrite",
    "cache_write",
    "cache_creation_input_tokens",
    "inputCacheCreation",
    "cache_write_input_tokens",
];
const OUTPUT_KEYS: &[&str] = &[
    "output",
    "outputTokens",
    "output_tokens",
    "completion_tokens",
    "completionTokens",
];
const REASONING_KEYS: &[&str] = &[
    "reasoning",
    "reasoningTokens",
    "reasoning_tokens",
    "reasoning_output_tokens",
];
const TOTAL_KEYS: &[&str] = &["total", "totalTokens", "total_tokens"];

fn pick(obj: &Value, keys: &[&str]) -> u64 {
    for k in keys {
        if let Some(val) = obj.get(*k) {
            if let Some(n) = as_u64(val) {
                if n > 0 {
                    return n;
                }
            }
            if val.is_object() {
                if let Some(u) = usage_from(val) {
                    if u.input + u.output > 0 {
                        return if *k == "output" { u.output } else { u.input };
                    }
                }
            }
        }
    }
    0
}

fn usage_from(v: &Value) -> Option<Usage> {
    let input = pick(v, INPUT_KEYS);
    let output = pick(v, OUTPUT_KEYS);
    if input == 0 && output == 0 {
        return None;
    }
    Some(Usage {
        input,
        cached: pick(v, CACHED_KEYS),
        cache_write: pick(v, CACHE_WRITE_KEYS),
        output,
        reasoning: pick(v, REASONING_KEYS),
        total: {
            let t = pick(v, TOTAL_KEYS);
            if t > 0 {
                t
            } else {
                input + output
            }
        },
    })
}

// ---------------------------------------------------------------- 豆包工作（IndexedDB）

struct DoubaoRoots {
    dirs: Vec<PathBuf>,
}

impl DoubaoRoots {
    fn has_dirs(&self) -> bool {
        !self.dirs.is_empty()
    }
}

fn doubaowork_roots() -> DoubaoRoots {
    let mut dirs = Vec::new();
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let user_data = PathBuf::from(local).join("DoubaoWork").join("User Data");
        if let Ok(entries) = fs::read_dir(&user_data) {
            for e in entries.flatten() {
                let idx = e.path().join("IndexedDB");
                if idx.is_dir() {
                    dirs.push(e.path());
                }
            }
        }
    }
    DoubaoRoots { dirs }
}

/// 豆包工作自身只在任务进行中保留 usage 记录，任务结束后即删除，历史会丢。
/// 若本机还留着旧采集器写下的 `~/.tokenmeter/tokenmeter.db`（纯本地文件，不启动任何程序），
/// 就把其中同来源的历史事件并进来；没有该文件也能正常工作。
fn doubao_backfill() -> Vec<Ev> {
    use rusqlite::{Connection, OpenFlags};
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let db = home.join(".tokenmeter").join("tokenmeter.db");
    if !db.is_file() {
        return Vec::new();
    }
    let Ok(conn) = Connection::open_with_flags(
        &db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT ts, model, session_id, input_tokens, cached_input, cache_write, output_tokens, \
         reasoning_tokens, total_tokens FROM events WHERE tool = 'doubaowork'",
    ) else {
        return Vec::new();
    };
    let rows = stmt.query_map([], |row| {
        Ok(Ev {
            ts_ms: row.get::<_, i64>(0).unwrap_or(0),
            model: row
                .get::<_, Option<String>>(1)
                .unwrap_or_default()
                .unwrap_or_else(|| "doubao".to_string()),
            session: row.get::<_, Option<String>>(2).unwrap_or_default(),
            input: row.get::<_, Option<i64>>(3).ok().flatten().unwrap_or(0).max(0) as u64,
            cached: row.get::<_, Option<i64>>(4).ok().flatten().unwrap_or(0).max(0) as u64,
            cache_write: row.get::<_, Option<i64>>(5).ok().flatten().unwrap_or(0).max(0) as u64,
            output: row.get::<_, Option<i64>>(6).ok().flatten().unwrap_or(0).max(0) as u64,
            reasoning: row.get::<_, Option<i64>>(7).ok().flatten().unwrap_or(0).max(0) as u64,
            total: row.get::<_, Option<i64>>(8).ok().flatten().unwrap_or(0).max(0) as u64,
        })
    });
    let Ok(rows) = rows else {
        return Vec::new();
    };
    let mut out: Vec<Ev> = rows.flatten().collect();
    for ev in out.iter_mut() {
        if ev.total == 0 {
            ev.total = ev.input + ev.output;
        }
    }
    out
}

fn scan_doubaowork() -> Vec<Ev> {
    let roots = doubaowork_roots();
    let mut events = Vec::new();
    let mut seen: HashSet<u64> = HashSet::new();
    for profile in roots.dirs {
        let idx = profile.join("IndexedDB");
        let Ok(entries) = fs::read_dir(&idx) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.contains("chat") || !name.contains("indexeddb") {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                for file in fs::read_dir(&path).into_iter().flatten().flatten() {
                    let f = file.path();
                    let ext = f
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("")
                        .to_string();
                    if ext == "ldb" || ext == "log" {
                        read_doubao_file(&f, &mut events, &mut seen);
                    }
                }
                let blob_dir = PathBuf::from(format!("{}.blob", path.to_string_lossy()));
                if blob_dir.is_dir() {
                    for file in fs::read_dir(&blob_dir).into_iter().flatten().flatten() {
                        let f = file.path();
                        if f.is_file() {
                            read_doubao_blob(&f, &mut events, &mut seen);
                        }
                    }
                }
            }
        }
    }
    for ev in doubao_backfill() {
        let key = dedupe_key(&ev);
        if seen.insert(key) {
            events.push(ev);
        }
    }
    events
}

fn read_doubao_file(path: &Path, events: &mut Vec<Ev>, seen: &mut HashSet<u64>) {
    let Ok(buf) = fs::read(path) else { return };
    let kind = if is_level_table(&buf) {
        LevelKind::Table
    } else if path.extension().and_then(|e| e.to_str()) == Some("log") {
        LevelKind::Wal
    } else {
        return;
    };
    for raw in leveldb_values(&buf, kind) {
        extract_doubao_value(&raw, true, events, seen);
    }
}

fn read_doubao_blob(path: &Path, events: &mut Vec<Ev>, seen: &mut HashSet<u64>) {
    let Ok(buf) = fs::read(path) else { return };
    extract_doubao_value(&buf, false, events, seen);
}

fn extract_doubao_value(raw: &[u8], prefixed: bool, events: &mut Vec<Ev>, seen: &mut HashSet<u64>) {
    use std::sync::atomic::Ordering;
    DBG_VALUES.fetch_add(1, Ordering::Relaxed);
    let Some(bytes) = unwrap_indexeddb_value(raw, prefixed) else {
        return;
    };
    if !contains(&bytes, b"context_window_usage") {
        return;
    }
    DBG_WITH_CWU.fetch_add(1, Ordering::Relaxed);
    let Some(off) = v8_payload_offset(&bytes) else {
        return;
    };
    let Ok(root) = parse_ssv(&bytes, off) else {
        return;
    };
    DBG_SSV_OK.fetch_add(1, Ordering::Relaxed);
    let mut chains: Vec<Vec<&Value>> = Vec::new();
    collect_cwu_chains(&root, &mut Vec::new(), &mut chains);
    DBG_CHAINS.fetch_add(chains.len(), Ordering::Relaxed);
    for chain in chains {
        let Some(ev) = doubao_event(&chain) else {
            continue;
        };
        let key = dedupe_key(&ev);
        if seen.insert(key) {
            events.push(ev);
        }
    }
}

fn doubao_event(chain: &[&Value]) -> Option<Ev> {
    let ext = chain.first()?;
    let usage = doubao_usage(ext.get("context_window_usage")?)?;
    let chain_iter = || chain.iter().copied();
    let ts = chain_iter().find_map(find_time)?;
    let conversation = chain_iter().find_map(find_conversation);
    let model = model_of(&chain[..chain.len().min(2)]);
    Some(Ev {
        model,
        ts_ms: ts,
        session: conversation,
        input: usage,
        cached: 0,
        cache_write: 0,
        output: 0,
        reasoning: 0,
        total: usage,
    })
}

fn doubao_usage(v: &Value) -> Option<u64> {
    let obj = match v {
        Value::String(s) => serde_json::from_str::<Value>(s).ok()?,
        other => other.clone(),
    };
    let mut sum = 0u64;
    for k in ["system_prompt", "messages", "skills", "tools"] {
        if let Some(n) = obj.get(k).and_then(as_u64) {
            sum += n;
        }
    }
    if let Some(n) = obj
        .get("total_tokens")
        .and_then(as_u64)
        .or_else(|| obj.get("used_tokens").and_then(as_u64))
    {
        return (n > 0).then_some(n);
    }
    (sum > 0).then_some(sum)
}

fn find_time(v: &Value) -> Option<i64> {
    for k in ["create_time_ms", "create_time", "createTime", "update_time_ms", "querySendTimestamp"] {
        if let Some(x) = v.get(k) {
            if let Some(ms) = to_millis(x) {
                return Some(ms);
            }
        }
    }
    None
}

fn find_conversation(v: &Value) -> Option<String> {
    for k in ["conversation_id", "local_conversation_id", "conversationId", "message_id", "uniqueId"] {
        if let Some(s) = v.get(k).and_then(id_string) {
            return Some(s);
        }
    }
    None
}

fn model_of(chain: &[&Value]) -> String {
    for v in chain {
        for k in ["model_id", "llm_model_type", "model_type", "model_name"] {
            if let Some(s) = v.get(k).and_then(id_string) {
                return if s.chars().all(|c| c.is_ascii_digit()) {
                    format!("doubao-model-{s}")
                } else {
                    s
                };
            }
        }
    }
    "doubao".to_string()
}

fn collect_cwu_chains<'a>(v: &'a Value, chain: &mut Vec<&'a Value>, out: &mut Vec<Vec<&'a Value>>) {
    if chain.len() > 200 {
        return;
    }
    match v {
        Value::Object(map) => {
            let mut next = Vec::with_capacity(chain.len() + 1);
            next.push(v);
            next.extend(chain.iter().copied());
            if map.contains_key("context_window_usage") {
                out.push(next.clone());
            }
            for child in map.values() {
                collect_cwu_chains(child, &mut next, out);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_cwu_chains(child, chain, out);
            }
        }
        _ => {}
    }
}

pub static DBG_VALUES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub static DBG_WITH_CWU: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub static DBG_SSV_OK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub static DBG_CHAINS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn dedupe_key(ev: &Ev) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    ev.ts_ms.hash(&mut h);
    ev.session.hash(&mut h);
    ev.total.hash(&mut h);
    h.finish()
}

fn to_millis(v: &Value) -> Option<i64> {
    let n = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.parse::<f64>().ok()?,
        _ => return None,
    };
    if n <= 0.0 {
        return None;
    }
    let ms = if n > 1e14 {
        n / 1000.0
    } else if n < 1e11 {
        n * 1000.0
    } else {
        n
    };
    (ms > 0.0).then_some(ms as i64)
}

// ---------------------------------------------------------------- 自定义 Agent

fn scan_custom_agents() -> Vec<Ev> {
    let pairs = custom_source_pairs();
    let mut events = Vec::new();
    for (id, _label, dir) in pairs {
        let mut found = scan_generic_dir(&dir);
        for ev in found.iter_mut() {
            let sid = ev
                .session
                .clone()
                .unwrap_or_else(|| format!("{}-anon", ev.ts_ms));
            ev.session = Some(format!("{id}:{sid}"));
        }
        events.extend(found);
    }
    events
}

/// 通用 jsonl 扫描：任意 Agent 的会话日志，只要能找出 input/output token 与时间即可。
fn scan_generic_dir(dir: &Path) -> Vec<Ev> {
    let mut files = Vec::new();
    walk(dir, 10, &mut |p| {
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.ends_with(".jsonl") {
            files.push(p.to_path_buf());
        }
    });
    let mut events = Vec::new();
    for file in files.into_iter().take(4000) {
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        for line in text.lines() {
            if !line.starts_with('{') || !line.contains("token") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(u) = deep_usage(&v, 0) else { continue };
            let ts = find_any(&v, &["timestamp", "time", "ts", "created_at", "createdAt"])
                .and_then(to_millis)
                .unwrap_or(0);
            if ts == 0 {
                continue;
            }
            let session = find_any(&v, &["sessionId", "session_id", "conversation_id", "thread_id"])
                .and_then(id_string);
            let model = find_any(&v, &["model", "model_name", "modelId"])
                .and_then(|x| x.as_str().map(|s| s.to_string()))
                .unwrap_or_else(|| "custom".to_string());
            events.push(Ev {
                model,
                ts_ms: ts,
                session,
                input: u.input,
                cached: u.cached,
                cache_write: u.cache_write,
                output: u.output,
                reasoning: u.reasoning,
                total: u.total,
            });
        }
    }
    events
}

fn find_any<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    for k in keys {
        if let Some(x) = v.get(*k) {
            if !x.is_null() {
                return Some(x);
            }
        }
    }
    None
}

// ---------------------------------------------------------------- 通用工具

fn walk(dir: &Path, depth: usize, visit: &mut dyn FnMut(&Path)) {
    if depth == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let path = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if name == "node_modules" || name == ".git" {
            continue;
        }
        if path.is_dir() {
            walk(&path, depth - 1, visit);
        } else {
            visit(&path);
        }
    }
}

fn decode_maybe_zstd(buf: &[u8]) -> String {
    if buf.len() > 4 && buf[..4] == [0x28, 0xb5, 0x2f, 0xfd] {
        let mut out = String::new();
        for frame in zstd_frames(buf) {
            if let Ok(bytes) = zstd::stream::decode_all(frame) {
                out.push_str(&String::from_utf8_lossy(&bytes));
                out.push('\n');
            }
        }
        out
    } else {
        String::from_utf8_lossy(buf).to_string()
    }
}

fn zstd_frames(buf: &[u8]) -> Vec<&[u8]> {
    let magic = [0x28u8, 0xb5, 0x2f, 0xfd];
    let mut offsets = Vec::new();
    let mut i = 0usize;
    while i + 4 <= buf.len() {
        if buf[i..i + 4] == magic {
            offsets.push(i);
            i += 4;
        } else {
            i += 1;
        }
    }
    if offsets.is_empty() || offsets[0] != 0 {
        return vec![buf];
    }
    let mut frames = Vec::new();
    for (idx, start) in offsets.iter().enumerate() {
        let end = offsets.get(idx + 1).copied().unwrap_or(buf.len());
        frames.push(&buf[*start..end]);
    }
    frames
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn as_u64(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().map(|f| f as u64)),
        Value::String(s) => s.parse::<u64>().ok(),
        _ => None,
    }
}

fn as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.parse::<i64>().ok(),
        _ => None,
    }
}

fn id_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

// ---------------------------------------------------------------- LevelDB 只读解码

#[derive(Clone, Copy)]
enum LevelKind {
    Table,
    Wal,
}

fn read_varint(buf: &[u8], mut pos: usize) -> Option<(u64, usize)> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        let b = *buf.get(pos)?;
        pos += 1;
        result |= ((b & 0x7f) as u64) << shift;
        shift += 7;
        if shift > 63 {
            return None;
        }
        if b & 0x80 == 0 {
            return Some((result, pos));
        }
    }
}

fn snappy_decompress(buf: &[u8]) -> Option<Vec<u8>> {
    let (out_len, mut pos) = read_varint(buf, 0)?;
    let out_len = out_len as usize;
    if out_len > 64 * 1024 * 1024 {
        return None;
    }
    let mut out = Vec::with_capacity(out_len);
    while pos < buf.len() {
        let tag = *buf.get(pos)?;
        pos += 1;
        match tag & 3 {
            0 => {
                let mut len = (tag >> 2) as usize;
                if len >= 60 {
                    let nb = len - 59;
                    if pos + nb > buf.len() {
                        return None;
                    }
                    len = 0;
                    for i in 0..nb {
                        len |= (buf[pos + i] as usize) << (8 * i);
                    }
                    pos += nb;
                }
                len += 1;
                if pos + len > buf.len() {
                    return None;
                }
                out.extend_from_slice(&buf[pos..pos + len]);
                pos += len;
            }
            kind => {
                let (len, offset) = if kind == 1 {
                    let len = 4 + ((tag >> 2) & 7) as usize;
                    let lo = *buf.get(pos)? as usize;
                    pos += 1;
                    (len, (((tag >> 5) as usize) << 8) | lo)
                } else if kind == 2 {
                    if pos + 2 > buf.len() {
                        return None;
                    }
                    let off = u16::from_le_bytes([buf[pos], buf[pos + 1]]) as usize;
                    pos += 2;
                    (1 + (tag >> 2) as usize, off)
                } else {
                    if pos + 4 > buf.len() {
                        return None;
                    }
                    let off =
                        u32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]])
                            as usize;
                    pos += 4;
                    (1 + (tag >> 2) as usize, off)
                };
                if offset == 0 || offset > out.len() {
                    return None;
                }
                for i in 0..len {
                    let b = *out.get(out.len() - offset + i)?;
                    out.push(b);
                }
            }
        }
        if out.len() > out_len {
            return None;
        }
    }
    (out.len() == out_len).then_some(out)
}

const TABLE_MAGIC: [u8; 8] = [0x57, 0xfb, 0x80, 0x8b, 0x24, 0x75, 0x47, 0xdb];

fn is_level_table(buf: &[u8]) -> bool {
    buf.len() >= 48 && buf[buf.len() - 8..] == TABLE_MAGIC
}

fn read_block(buf: &[u8], off: usize, size: usize) -> Option<Vec<u8>> {
    if off + size + 5 > buf.len() {
        return None;
    }
    let data = buf[off..off + size].to_vec();
    match buf[off + size] {
        0 => Some(data),
        1 => snappy_decompress(&data),
        _ => None,
    }
}

fn block_entries(block: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if block.len() < 4 {
        return out;
    }
    let num_restarts = u32::from_le_bytes([
        block[block.len() - 4],
        block[block.len() - 3],
        block[block.len() - 2],
        block[block.len() - 1],
    ]) as usize;
    let Some(end) = block.len().checked_sub(4 + num_restarts * 4) else {
        return out;
    };
    let mut p = 0usize;
    while p < end {
        let Some((_shared, np)) = read_varint(block, p) else { break };
        let Some((non_shared, np2)) = read_varint(block, np) else { break };
        let Some((val_len, np3)) = read_varint(block, np2) else { break };
        p = np3 + non_shared as usize;
        let val_len = val_len as usize;
        if p + val_len > end {
            break;
        }
        out.push(block[p..p + val_len].to_vec());
        p += val_len;
    }
    out
}

fn read_table_blocks(buf: &[u8]) -> Vec<Vec<u8>> {
    let mut blocks = Vec::new();
    if !is_level_table(buf) {
        return blocks;
    }
    let footer = &buf[buf.len() - 48..];
    let mut p = 0usize;
    let Some((_a, np)) = read_varint(footer, p) else { return blocks };
    p = np;
    let Some((_b, np2)) = read_varint(footer, p) else { return blocks };
    p = np2;
    let Some((ioff, np3)) = read_varint(footer, p) else { return blocks };
    p = np3;
    let Some((isz, _)) = read_varint(footer, p) else { return blocks };
    let Some(index) = read_block(buf, ioff as usize, isz as usize) else {
        return blocks;
    };
    for handle in block_entries(&index) {
        let mut q = 0usize;
        let Some((off, q1)) = read_varint(&handle, q) else { continue };
        q = q1;
        let Some((size, _)) = read_varint(&handle, q) else { continue };
        if let Some(block) = read_block(buf, off as usize, size as usize) {
            blocks.push(block);
        }
    }
    blocks
}

fn wal_records(buf: &[u8]) -> Vec<Vec<u8>> {
    const WAL_BLOCK: usize = 32768;
    const WAL_HEADER: usize = 7;
    let mut out = Vec::new();
    let mut frags: Vec<u8> = Vec::new();
    let mut base = 0usize;
    while base < buf.len() {
        let mut p = base;
        let end = (base + WAL_BLOCK).min(buf.len());
        while end.saturating_sub(p) >= WAL_HEADER {
            let len = u16::from_le_bytes([buf[p + 4], buf[p + 5]]) as usize;
            let ty = buf[p + 6];
            p += WAL_HEADER;
            if ty == 0 {
                break;
            }
            if p + len > end {
                return out;
            }
            let payload = &buf[p..p + len];
            p += len;
            match ty {
                1 => out.push(payload.to_vec()),
                2 => frags = payload.to_vec(),
                3 => {
                    if !frags.is_empty() {
                        frags.extend_from_slice(payload);
                    }
                }
                4 => {
                    if !frags.is_empty() {
                        frags.extend_from_slice(payload);
                        out.push(std::mem::take(&mut frags));
                    }
                }
                _ => return out,
            }
        }
        base += WAL_BLOCK;
    }
    out
}

fn batch_values(rec: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if rec.len() < 12 {
        return out;
    }
    let mut p = 12usize;
    while p < rec.len() {
        let ty = rec[p];
        p += 1;
        let Some((klen, np)) = read_varint(rec, p) else { break };
        p = np + klen as usize;
        if p > rec.len() {
            break;
        }
        match ty {
            1 => {
                let Some((vlen, np2)) = read_varint(rec, p) else { break };
                p = np2;
                let vlen = vlen as usize;
                if p + vlen > rec.len() {
                    break;
                }
                out.push(rec[p..p + vlen].to_vec());
                p += vlen;
            }
            0 => {}
            _ => break,
        }
    }
    out
}

fn leveldb_values(buf: &[u8], kind: LevelKind) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    match kind {
        LevelKind::Table => {
            for block in read_table_blocks(buf) {
                out.extend(block_entries(&block));
            }
        }
        LevelKind::Wal => {
            for rec in wal_records(buf) {
                out.extend(batch_values(&rec));
            }
        }
    }
    out
}

fn unwrap_indexeddb_value(raw: &[u8], prefixed: bool) -> Option<Vec<u8>> {
    let mut p = 0usize;
    if prefixed {
        p = read_varint(raw, 0)?.1;
    }
    if raw.get(p) == Some(&0xff) && raw.get(p + 1) == Some(&0x11) {
        if raw.get(p + 2) == Some(&0x02) {
            return snappy_decompress(&raw[p + 3..]);
        }
        return None;
    }
    Some(raw.to_vec())
}

fn v8_payload_offset(value: &[u8]) -> Option<usize> {
    let mut i = 0usize;
    while i + 2 < value.len() {
        if value[i] == 0xff {
            let v = value[i + 1];
            if (13..=15).contains(&v) {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

// ---------------------------------------------------------------- V8 structured-clone

struct SsvReader<'a> {
    buf: &'a [u8],
    pos: usize,
    version: u8,
    objects: Vec<Value>,
    depth: usize,
}

type SsvResult<T> = Result<T, String>;

impl<'a> SsvReader<'a> {
    fn byte(&mut self) -> SsvResult<u8> {
        let b = *self.buf.get(self.pos).ok_or("ssv truncated")?;
        self.pos += 1;
        Ok(b)
    }

    fn bytes(&mut self, n: usize) -> SsvResult<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return Err("ssv truncated".into());
        }
        let b = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(b)
    }

    fn varint(&mut self) -> SsvResult<u64> {
        let (v, p) = read_varint(self.buf, self.pos).ok_or("ssv varint truncated")?;
        self.pos = p;
        Ok(v)
    }

    fn double(&mut self) -> SsvResult<f64> {
        if self.pos + 8 > self.buf.len() {
            return Err("ssv truncated".into());
        }
        let arr: [u8; 8] = self.buf[self.pos..self.pos + 8].try_into().unwrap();
        self.pos += 8;
        Ok(f64::from_le_bytes(arr))
    }

    fn tag(&mut self) -> SsvResult<u8> {
        loop {
            let t = self.byte()?;
            if t != 0x00 {
                return Ok(t);
            }
        }
    }

    fn value(&mut self) -> SsvResult<Value> {
        let t = self.tag()?;
        self.read(t)
    }

    fn register(&mut self, v: Value) -> Value {
        self.objects.push(v.clone());
        v
    }

    fn read(&mut self, t: u8) -> SsvResult<Value> {
        self.depth += 1;
        if self.depth > 256 {
            return Err("ssv nesting too deep".into());
        }
        let r = self.read_inner(t);
        self.depth -= 1;
        r
    }

    fn read_inner(&mut self, t: u8) -> SsvResult<Value> {
        match t {
            0x3f => {
                self.varint()?;
                self.value()
            }
            0x5f | 0x2d => Ok(Value::Null),
            0x30 => Ok(Value::Null),
            0x54 => Ok(Value::Bool(true)),
            0x46 => Ok(Value::Bool(false)),
            0x49 => {
                let v = self.varint()?;
                let n = if v % 2 == 1 {
                    -((v as i64 + 1) / 2)
                } else {
                    (v / 2) as i64
                };
                Ok(Value::from(n))
            }
            0x55 => {
                let v = self.varint()?;
                Ok(Value::from(v))
            }
            0x4e => {
                let d = self.double()?;
                Ok(number(d))
            }
            0x5a => Ok(Value::Null),
            0x22 => {
                let n = self.varint()? as usize;
                let b = self.bytes(n)?;
                Ok(Value::String(
                    b.iter().map(|x| *x as char).collect::<String>(),
                ))
            }
            0x53 => {
                let n = self.varint()? as usize;
                let b = self.bytes(n)?;
                Ok(Value::String(String::from_utf8_lossy(b).to_string()))
            }
            0x63 => {
                let n = self.varint()? as usize;
                let b = self.bytes(n)?;
                let units: Vec<u16> = b
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                Ok(Value::String(String::from_utf16_lossy(&units)))
            }
            0x5e => {
                let id = self.varint()? as usize;
                self.objects
                    .get(id)
                    .cloned()
                    .ok_or_else(|| "ssv dangling object reference".to_string())
            }
            0x6f => {
                let obj = self.register(Value::Object(Default::default()));
                self.properties(obj, 0x7b, 1)
            }
            0x61 => {
                self.varint()?;
                let arr = self.register(Value::Array(Vec::new()));
                self.properties(arr, 0x40, 2)
            }
            0x41 => {
                let len = self.varint()? as usize;
                let mut arr: Vec<Value> = Vec::new();
                self.register(Value::Array(arr.clone()));
                for _ in 0..len {
                    arr.push(self.value()?);
                }
                let v = Value::Array(arr.clone());
                if let Some(last) = self.objects.last_mut() {
                    *last = v.clone();
                }
                self.properties(v, 0x24, 2)
            }
            0x44 => {
                let d = self.double()?;
                Ok(self.register(number(d)))
            }
            0x79 => Ok(self.register(Value::Bool(true))),
            0x78 => Ok(self.register(Value::Bool(false))),
            0x6e => {
                let d = self.double()?;
                Ok(self.register(number(d)))
            }
            0x7a => {
                self.varint()?;
                Ok(self.register(Value::Null))
            }
            0x73 => {
                let v = self.value()?;
                Ok(self.register(v))
            }
            0x52 => {
                let _pattern = self.value()?;
                self.varint()?;
                Ok(self.register(Value::Null))
            }
            0x3b => {
                let m = self.register(Value::Object(Default::default()));
                loop {
                    let k = self.tag()?;
                    if k == 0x3a {
                        break;
                    }
                    let key = self.value_with(k)?;
                    let val = self.value()?;
                    let key_str = match &key {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    if let Value::Object(map) = m.clone() {
                        let mut map = map;
                        map.insert(key_str, val);
                        let v = Value::Object(map);
                        self.replace_last(&v);
                    }
                }
                self.varint()?;
                Ok(self.objects.last().cloned().unwrap_or(m))
            }
            0x27 => {
                let m = self.register(Value::Array(Vec::new()));
                loop {
                    let k = self.tag()?;
                    if k == 0x2c {
                        break;
                    }
                    let item = self.value_with(k)?;
                    if let Value::Array(arr) = m.clone() {
                        let mut arr = arr;
                        arr.push(item);
                        let v = Value::Array(arr);
                        self.replace_last(&v);
                    }
                }
                self.varint()?;
                Ok(self.objects.last().cloned().unwrap_or(m))
            }
            0x42 => {
                let n = self.varint()? as usize;
                let _b = self.bytes(n)?;
                Ok(self.register(Value::Null))
            }
            0x7e => {
                let n = self.varint()? as usize;
                self.varint()?;
                let _b = self.bytes(n)?;
                Ok(self.register(Value::Null))
            }
            0x74 | 0x75 => {
                self.varint()?;
                Ok(self.register(Value::Null))
            }
            _ => Err(format!("ssv unknown tag 0x{t:x}")),
        }
    }

    fn value_with(&mut self, t: u8) -> SsvResult<Value> {
        self.depth += 1;
        if self.depth > 256 {
            return Err("ssv nesting too deep".into());
        }
        let r = self.read_inner(t);
        self.depth -= 1;
        r
    }

    fn replace_last(&mut self, v: &Value) {
        if let Some(last) = self.objects.last_mut() {
            *last = v.clone();
        }
    }

    fn properties(&mut self, target: Value, end_tag: u8, counts: usize) -> SsvResult<Value> {
        let mut map: serde_json::Map<String, Value> = match target {
            Value::Object(m) => m,
            _ => Default::default(),
        };
        loop {
            let t = self.tag()?;
            if t == end_tag {
                break;
            }
            let key = self.value_with(t)?;
            let val = self.value()?;
            let key_str = match &key {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            map.insert(key_str, val);
        }
        for _ in 0..counts {
            self.varint()?;
        }
        let v = Value::Object(map);
        self.replace_last(&v);
        Ok(v)
    }
}

fn number(d: f64) -> Value {
    serde_json::Number::from_f64(d)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

fn parse_ssv(buf: &[u8], pos: usize) -> SsvResult<Value> {
    if buf.get(pos) != Some(&0xff) {
        return Err("ssv header missing".into());
    }
    let (ver, mut p) = read_varint(buf, pos + 1).ok_or("ssv version truncated")?;
    if !(13..=15).contains(&ver) {
        return Err(format!("ssv version {ver} unsupported"));
    }
    p += 0; // keep p
    let mut r = SsvReader {
        buf,
        pos: p,
        version: ver as u8,
        objects: Vec::new(),
        depth: 0,
    };
    r.value()
}

/// 调试用：打印某来源解析出的原始事件数 / 总量 / 会话数。
pub fn debug_scan(provider: &str) -> (usize, u64, usize) {
    let events = match provider {
        PROVIDER_WORKBUDDY => scan_workbuddy(),
        PROVIDER_DOUBAOWORK => scan_doubaowork(),
        PROVIDER_DSH => scan_dsh(),
        PROVIDER_CUSTOM => scan_custom_agents(),
        _ => Vec::new(),
    };
    let total: u64 = events.iter().map(|e| e.total).sum();
    let sessions: HashSet<String> = events.iter().filter_map(|e| e.session.clone()).collect();
    if provider == PROVIDER_DOUBAOWORK {
        use std::sync::atomic::Ordering;
        eprintln!(
            "doubao debug: values={} with_cwu={} ssv_ok={} chains={}",
            DBG_VALUES.load(Ordering::Relaxed),
            DBG_WITH_CWU.load(Ordering::Relaxed),
            DBG_SSV_OK.load(Ordering::Relaxed),
            DBG_CHAINS.load(Ordering::Relaxed)
        );
    }
    (events.len(), total, sessions.len())
}



