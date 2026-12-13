//! 额外接入的本地用量来源：WorkBuddy、豆包工作（Doubao Work）、DeepSeek Harness（dsh），
//! 以及一个可扩展的「自定义 Agent」聚合器。
//!
//! 数据统一来自 Agent Meter 的归一化库 `~/.agent-meter/meter.db`（events 表），口径与其面板一致。
//! 自定义 Agent 的名单来自 `%APPDATA%\vibebar\custom-agents.json`，未登记时自动把 meter.db 里
//! 出现过的、非内置的 source 视作自定义 Agent。

use chrono::{Local, NaiveDate, TimeZone};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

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

fn meter_db_path() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let path = home.join(".agent-meter").join("meter.db");
    path.is_file().then_some(path)
}

pub fn has_local_logs() -> bool {
    meter_db_path().is_some()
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
    let Ok(raw) = std::fs::read_to_string(&path) else {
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
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let file = CustomAgentFile {
        agents: agents.to_vec(),
    };
    let raw = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    std::fs::write(&path, raw).map_err(|e| e.to_string())
}

/// meter.db 里出现过、但还不是内置供应商的来源 id。
pub fn discovered_custom_sources() -> Vec<(String, u64, u64)> {
    let Some(db_path) = meter_db_path() else {
        return Vec::new();
    };
    let Ok(conn) = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT source, COUNT(*), COALESCE(SUM(total), 0) FROM events GROUP BY source",
    ) else {
        return Vec::new();
    };
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)? as u64,
            row.get::<_, i64>(2)? as u64,
        ))
    });
    let Ok(rows) = rows else {
        return Vec::new();
    };
    rows.flatten()
        .filter(|(source, _, _)| !KNOWN_SOURCES.contains(&source.as_str()))
        .collect()
}

/// 当前参与「自定义 Agent」聚合的 (source, 展示名) 列表。
fn custom_source_pairs() -> Vec<(String, String)> {
    let configured: Vec<CustomAgent> = load_custom_agents()
        .into_iter()
        .filter(|a| a.enabled && !KNOWN_SOURCES.contains(&a.id.as_str()))
        .collect();
    if !configured.is_empty() {
        return configured
            .into_iter()
            .map(|a| {
                let label = if a.name.trim().is_empty() {
                    a.id.clone()
                } else {
                    a.name.trim().to_string()
                };
                (a.id, label)
            })
            .collect();
    }
    discovered_custom_sources()
        .into_iter()
        .map(|(id, _, _)| (id.clone(), id))
        .collect()
}

// ---------------------------------------------------------------- 扫描

/// 返回 (会话数, 事件记录)。按 (本地日期, 模型) 聚合。
/// `custom` 会把所有自定义 Agent 的事件合并，模型名带上 Agent 展示名做区分。
pub fn scan_local_usage(
    provider: &str,
    cutoff_date: NaiveDate,
    cutoff_sys: SystemTime,
) -> (usize, Vec<ExtraUsageRecord>) {
    let Some(db_path) = meter_db_path() else {
        return (0, Vec::new());
    };
    let pairs: Vec<(String, String)> = if provider == PROVIDER_CUSTOM {
        custom_source_pairs()
    } else {
        vec![(provider.to_string(), provider.to_string())]
    };
    if pairs.is_empty() {
        return (0, Vec::new());
    }
    let labels: HashMap<&str, &str> = pairs
        .iter()
        .map(|(id, label)| (id.as_str(), label.as_str()))
        .collect();

    let cutoff_ts = cutoff_sys
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64;

    let conn = match Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(c) => c,
        Err(_) => return (0, Vec::new()),
    };

    let mut stmt = match conn.prepare(
        "SELECT source, model, ts, session, input, cached, output, reasoning, total \
         FROM events WHERE ts >= ?1",
    ) {
        Ok(s) => s,
        Err(_) => return (0, Vec::new()),
    };

    let rows = stmt.query_map(params![cutoff_ts], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            row.get::<_, i64>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<i64>>(4)?.unwrap_or(0),
            row.get::<_, Option<i64>>(5)?.unwrap_or(0),
            row.get::<_, Option<i64>>(6)?.unwrap_or(0),
            row.get::<_, Option<i64>>(7)?.unwrap_or(0),
            row.get::<_, Option<i64>>(8)?.unwrap_or(0),
        ))
    });

    let Ok(rows) = rows else {
        return (0, Vec::new());
    };

    let mut sessions: HashSet<String> = HashSet::new();
    let mut grouped: HashMap<(NaiveDate, String), ExtraUsageRecord> = HashMap::new();

    for row in rows.flatten() {
        let (source, model, ts, session, input, cached, output, reasoning, total) = row;
        let Some(label) = labels.get(source.as_str()) else {
            continue;
        };
        // Agent Meter 的 ts 为毫秒（本机），统一归一到秒
        let ts_secs = if ts > 100_000_000_000 { ts / 1000 } else { ts };
        if ts_secs < cutoff_ts {
            continue;
        }
        let Some(dt) = Local.timestamp_opt(ts_secs, 0).single() else {
            continue;
        };
        let date = dt.date_naive();
        if date < cutoff_date || total <= 0 {
            continue;
        }
        if let Some(s) = session {
            sessions.insert(format!("{source}:{s}"));
        }
        let display_model = if provider == PROVIDER_CUSTOM {
            format!("{label} · {model}")
        } else {
            model.clone()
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
        entry.input_tokens += input.max(0) as u64;
        entry.cached_input_tokens += cached.max(0) as u64;
        entry.output_tokens += output.max(0) as u64;
        entry.reasoning_tokens += reasoning.max(0) as u64;
        entry.total_tokens += total.max(0) as u64;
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
        return Err("未找到 Agent Meter 用量库（~/.agent-meter/meter.db）。先运行一次 AgentMeter.exe scan，或启动 Agent Meter 面板。".to_string());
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
