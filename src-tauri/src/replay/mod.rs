//! Read-only, on-demand calendar year replay. Only statistics cross IPC.
mod pricing;
mod stories;

use crate::{storage::ALL_PROVIDERS, token_index::TokenIndexManager, token_usage::TokenTotals};
use chrono::{Datelike, Local, NaiveDate};
use serde::{Serialize, Serializer};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};
use tauri::State;

pub(super) fn decimal<T: ToString, S: Serializer>(n: &T, ser: S) -> Result<S::Ok, S::Error> {
    ser.serialize_str(&n.to_string())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Report {
    year: i32,
    through: NaiveDate,
    first: Option<NaiveDate>,
    last: Option<NaiveDate>,
    pub active_days: usize,
    pub totals: TokenTotals,
    #[serde(serialize_with = "decimal")]
    exact_tokens: u64,
    months: [u64; 12],
    peak: Option<(NaiveDate, u64)>,
    sources: Vec<Source>,
    models: Vec<RankedModel>,
    rate_date: &'static str,
    estimate: pricing::Estimate,
    moments: stories::Moments,
    incomplete: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Source {
    id: &'static str,
    active_days: usize,
    tokens: u64,
}

#[derive(Serialize)]
struct RankedModel {
    model: String,
    source: &'static str,
    #[serde(serialize_with = "decimal")]
    tokens: u64,
    rank: usize,
}

// Only display model identifiers. Keep paths, unlabelled usage and provider
// placeholders in annual totals, never promote them to the winning model.
fn model_id(raw: &str) -> Option<String> {
    let raw = raw.trim().to_ascii_lowercase();
    let id = match raw.split_once('/') {
        Some(("openai" | "anthropic" | "google" | "models" | "kimi-code" | "xai", id)) => id,
        Some(_) => return None,
        None => &raw,
    };
    if id.is_empty()
        || id.len() > 80
        || id.starts_with("model_placeholder_")
        || id.ends_with("-unknown")
        || id.starts_with("sk-")
        || id.starts_with("xai-")
        || matches!(
            id,
            "unknown" | "default" | "auto" | "other" | "gemini" | "claude-code" | "kimi-code"
        )
        || ALL_PROVIDERS.contains(&id)
        || !id.as_bytes()[0].is_ascii_alphanumeric()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-:[]".contains(&b))
    {
        return None;
    }
    Some(id.to_owned())
}

fn rank_models(counts: BTreeMap<String, BTreeMap<&'static str, u64>>) -> Vec<RankedModel> {
    let mut models: Vec<_> = counts
        .into_iter()
        .map(|(model, by_source)| RankedModel {
            model,
            // Use the most active source's logo when multiple clients share a model.
            source: by_source.iter().max_by_key(|(_, n)| **n).unwrap().0,
            tokens: by_source.values().sum(),
            rank: 0,
        })
        .collect();
    models.sort_by_key(|m| std::cmp::Reverse(m.tokens));
    let mut rank = 0;
    let mut prev = 0;
    for (i, row) in models.iter_mut().enumerate() {
        if row.tokens != prev {
            rank = i + 1;
        }
        row.rank = rank;
        prev = row.tokens;
    }
    models
}

pub(crate) struct Scan {
    models: BTreeMap<String, BTreeMap<&'static str, u64>>,
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub estimate: pricing::Estimate,
    pub moments: stories::Moments,
    pub stories: bool,
    pub incomplete: bool,
    days: BTreeMap<NaiveDate, u64>,
    sources: BTreeMap<&'static str, BTreeMap<NaiveDate, u64>>,
    totals: TokenTotals,
    cancelled: Arc<AtomicBool>,
}

impl Scan {
    fn new(
        year: i32,
        today: NaiveDate,
        stories: bool,
        cancelled: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        if !(2022..=today.year()).contains(&year) {
            return Err("Invalid replay year".into());
        }
        Ok(Self {
            start: NaiveDate::from_ymd_opt(year, 1, 1).unwrap(),
            end: today.min(NaiveDate::from_ymd_opt(year, 12, 31).unwrap()),
            estimate: Default::default(),
            moments: Default::default(),
            days: Default::default(),
            sources: Default::default(),
            models: Default::default(),
            totals: Default::default(),
            incomplete: false,
            stories,
            cancelled,
        })
    }

    pub fn check(&self) -> Result<(), String> {
        if self.cancelled.load(Ordering::Relaxed) {
            Err("Cancelled".into())
        } else {
            Ok(())
        }
    }

    pub fn record(
        &mut self,
        date: NaiveDate,
        source: &'static str,
        model: &str,
        tokens: &TokenTotals,
    ) {
        if !(self.start..=self.end).contains(&date) || tokens.total_tokens == 0 {
            return;
        }
        if let Some(id) = model_id(model) {
            *self
                .models
                .entry(id)
                .or_default()
                .entry(source)
                .or_default() += tokens.total_tokens;
        }
        *self.days.entry(date).or_default() += tokens.total_tokens;
        *self
            .sources
            .entry(source)
            .or_default()
            .entry(date)
            .or_default() += tokens.total_tokens;
        self.totals.add(tokens);
    }

    fn finish(self) -> Report {
        let mut sources: Vec<_> = self
            .sources
            .into_iter()
            .map(|(id, days)| Source {
                id,
                active_days: days.len(),
                tokens: days.values().sum(),
            })
            .collect();
        sources.sort_by_key(|s| std::cmp::Reverse((s.active_days, s.tokens)));
        let mut months = [0; 12];
        for (day, tokens) in &self.days {
            months[day.month0() as usize] += tokens;
        }
        Report {
            year: self.start.year(),
            through: self.end,
            first: self.days.keys().next().copied(),
            last: self.days.keys().next_back().copied(),
            active_days: self.days.len(),
            exact_tokens: self.totals.total_tokens,
            totals: self.totals,
            months,
            peak: self.days.into_iter().max_by_key(|(_, tokens)| *tokens),
            sources,
            models: rank_models(self.models),
            rate_date: pricing::AS_OF,
            estimate: self.estimate,
            moments: self.moments,
            incomplete: self.incomplete,
        }
    }
}

#[derive(Default, Clone)]
pub(crate) struct ReplayControl(Arc<Mutex<Option<Arc<AtomicBool>>>>);

#[tauri::command]
pub(crate) fn cancel_replay(control: State<'_, ReplayControl>) {
    if let Some(flag) = control.0.lock().unwrap().as_ref() {
        flag.store(true, Ordering::Relaxed);
    }
}

#[tauri::command]
pub(crate) async fn build_replay(
    year: i32,
    providers: Vec<String>,
    stories: bool,
    manager: State<'_, TokenIndexManager>,
    control: State<'_, ReplayControl>,
) -> Result<Report, String> {
    let selected = selected_sources(&providers)?;
    let flag = Arc::new(AtomicBool::new(false));
    let mut scan = Scan::new(year, Local::now().date_naive(), stories, flag.clone())?;
    let manager = manager.inner().clone();
    let control = control.inner().clone();
    {
        let mut running = control.0.lock().unwrap();
        if running.is_some() {
            return Err("Busy".into());
        }
        *running = Some(flag);
    }
    let result = tauri::async_runtime::spawn_blocking(move || {
        manager.scan_replay(&mut scan, &selected)?;
        scan.check()?;
        Ok(scan.finish())
    })
    .await;
    control.0.lock().unwrap().take();
    result.map_err(|_| "Replay worker failed".to_string())?
}

fn selected_sources(providers: &[String]) -> Result<Vec<&'static str>, String> {
    if providers.is_empty()
        || providers
            .iter()
            .any(|p| !ALL_PROVIDERS.contains(&p.as_str()))
    {
        return Err("Invalid replay sources".into());
    }
    Ok(ALL_PROVIDERS
        .iter()
        .copied()
        .filter(|id| providers.iter().any(|p| p == id))
        .collect())
}

const MAX_VIDEO: usize = 256 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct ReplayVideo {
    pending: Mutex<Option<Upload>>,
    saved: Mutex<Option<(String, PathBuf)>>,
}

struct Upload {
    id: String,
    total: usize,
    bytes: Vec<u8>,
}

impl ReplayVideo {
    // The webview may fall back to JSON IPC. Keep at most one bounded upload,
    // and never create a file until every byte has arrived in order.
    fn append(
        &self,
        id: &str,
        offset: usize,
        total: usize,
        chunk: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        if !(32..=MAX_VIDEO).contains(&total)
            || id.is_empty()
            || id.len() > 64
            || chunk.len() > 1024 * 1024
        {
            return Err("Invalid video size or ID".into());
        }
        let data = crate::decode_base64_bytes(chunk)?;
        if data.is_empty() || data.len() > total.saturating_sub(offset) {
            return Err("Invalid video chunk".into());
        }
        let mut pending = self
            .pending
            .lock()
            .map_err(|_| "Video buffer unavailable")?;
        if offset == 0 {
            *pending = Some(Upload {
                id: id.to_owned(),
                total,
                bytes: Vec::new(),
            });
        }
        let upload = pending
            .as_mut()
            .filter(|u| u.id == id && u.total == total && u.bytes.len() == offset)
            .ok_or("Out-of-order video chunk")?;
        upload.bytes.extend_from_slice(&data);
        if upload.bytes.len() == total {
            Ok(pending.take().map(|u| u.bytes))
        } else {
            Ok(None)
        }
    }

    // Only the native save operation supplies a path. A stale button must
    // never reveal a different export or open an arbitrary webview path.
    fn saved_path(&self, id: &str) -> Result<PathBuf, String> {
        self.saved
            .lock()
            .map_err(|_| "Video state unavailable")?
            .as_ref()
            .filter(|(saved_id, _)| saved_id == id)
            .map(|(_, path)| path.clone())
            .ok_or_else(|| "Missing".into())
    }
}

fn save_video(dir: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let ext = match bytes.len() {
        32..=MAX_VIDEO if &bytes[4..8] == b"ftyp" => "mp4",
        32..=MAX_VIDEO if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) => "webm",
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid replay video",
            ))
        }
    };
    fs::create_dir_all(dir)?;
    let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
    for i in 1..=999 {
        let path = dir.join(format!("VibeBar-Replay-{stamp}-{i}.{ext}"));
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            result => result?,
        };
        if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(path);
            return Err(error);
        }
        return Ok(path);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "Replay exists",
    ))
}

#[tauri::command]
pub(crate) async fn save_replay_video(
    video: State<'_, ReplayVideo>,
    upload_id: String,
    offset: usize,
    total: usize,
    chunk: String,
) -> Result<Option<String>, String> {
    let Some(bytes) = video.append(&upload_id, offset, total, &chunk)? else {
        return Ok(None);
    };
    let path = tauri::async_runtime::spawn_blocking(move || {
        let dir = dirs::download_dir()
            .or_else(dirs::desktop_dir)
            .ok_or("Downloads unavailable")?;
        save_video(&dir, &bytes).map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Video worker failed")??;
    let display = path.to_string_lossy().into_owned();
    *video.saved.lock().map_err(|_| "Video state unavailable")? = Some((upload_id, path));
    Ok(Some(display))
}

fn reveal_command(path: &Path) -> Result<Command, String> {
    if !path.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
        return Err("Missing".into());
    }
    #[cfg(target_os = "macos")]
    {
        let mut command = Command::new("/usr/bin/open");
        command.arg("-R").arg(path);
        Ok(command)
    }
    #[cfg(windows)]
    {
        let mut command = Command::new("explorer.exe");
        command.arg("/select,").arg(path);
        Ok(command)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let mut command = crate::linux_env::host_command("xdg-open");
        command.arg(path.parent().ok_or("Missing")?);
        Ok(command)
    }
}

#[tauri::command]
pub(crate) async fn reveal_replay_video(
    video: State<'_, ReplayVideo>,
    upload_id: String,
) -> Result<(), String> {
    let path = video.saved_path(&upload_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        let mut command = reveal_command(&path)?;
        // Explorer can outlive the request and doesn't reliably return zero.
        #[cfg(windows)]
        command.spawn().map_err(|e| e.to_string())?;
        #[cfg(not(windows))]
        if !command.status().map_err(|e| e.to_string())?.success() {
            return Err("Could not open file manager".to_owned());
        }
        Ok(())
    })
    .await
    .map_err(|_| "Video worker failed")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token_index::ScanRoots;
    use chrono::TimeZone;
    use serde_json::json;
    use std::time::Duration;

    fn time(y: i32, m: u32, d: u32, h: u32) -> String {
        Local
            .with_ymd_and_hms(y, m, d, h, 17, 0)
            .earliest()
            .unwrap()
            .to_rfc3339()
    }

    fn scan(stories: bool) -> Scan {
        Scan::new(
            2024,
            NaiveDate::from_ymd_opt(2025, 1, 12).unwrap(),
            stories,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap()
    }

    #[test]
    fn calendar_year_uses_deduplicated_requests_and_excludes_unpriced_cost() {
        let home = std::env::temp_dir().join(format!("vibebar-replay-{}", std::process::id()));
        let codex = home.join(".codex/sessions");
        let archive = home.join(".codex/archived_sessions");
        let claude = home.join(".claude/projects/test");
        for dir in [&codex, &archive, &claude] {
            fs::create_dir_all(dir).unwrap();
        }
        let first = time(2024, 1, 1, 3);
        let last = time(2024, 12, 31, 10);
        let future = time(2025, 1, 1, 10);
        let previous = time(2023, 12, 31, 23);
        let context =
            json!({"timestamp":first,"type":"turn_context","payload":{"model":"gpt-5.4"}});
        let request = |ts: &str, id: &str| {
            json!({"type":"token_usage_record","timestamp":ts,"payload":{"response_id":id,
            "usage":{"input_tokens":2000,"cached_input_tokens":1000,"output_tokens":300,"reasoning_output_tokens":120,"total_tokens":2300}}})
        };
        let user = json!({"type":"event_msg","timestamp":first,"payload":{"type":"user_message","message":"private text"}});
        let raw = format!(
            "{context}\n{user}\n{}\n{}\n{}\n{}\n",
            request(&previous, "old"),
            request(&first, "first"),
            request(&last, "last"),
            request(&future, "next")
        );
        fs::write(codex.join("rollout-x.jsonl"), &raw).unwrap();
        fs::write(
            archive.join("rollout-x.jsonl.zst"),
            zstd::encode_all(raw.as_bytes(), 1).unwrap(),
        )
        .unwrap();
        fs::write(
            archive.join("copy.jsonl"),
            format!("{context}\n{}\n", request(&first, "first")),
        )
        .unwrap();
        let cumulative = json!({"type":"event_msg","timestamp":last,"payload":{"type":"token_count",
            "info":{"total_token_usage":{"input_tokens":300000,"output_tokens":100,"total_tokens":300100}}}});
        fs::write(
            codex.join("rollout-cumulative.jsonl"),
            format!("{context}\n{cumulative}\n"),
        )
        .unwrap();
        let assistant = |ts: &str, id: &str, model: &str| {
            json!({"timestamp":ts,"type":"assistant","message":{
            "id":id,"role":"assistant","model":model,"usage":{"input_tokens":100,"cache_creation_input_tokens":400,
            "cache_creation":{"ephemeral_5m_input_tokens":100,"ephemeral_1h_input_tokens":300},
            "cache_read_input_tokens":50,"output_tokens":60,"output_tokens_details":{"thinking_tokens":20}}}})
        };
        let response = assistant(&last, "msg", "claude-sonnet-4-6");
        fs::write(
            claude.join("a.jsonl"),
            format!(
                "{}\n{}\n{response}\n{response}\n{}\n",
                assistant(&previous, "cross", "private model"),
                assistant(&first, "cross", "private model"),
                assistant(&time(2024, 2, 29, 12), "unknown", "private model")
            ),
        )
        .unwrap();
        let index_path = home.join("index.zst");
        let manager = TokenIndexManager::with_config(
            index_path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::ZERO,
        );
        let mut full = scan(true);
        manager
            .scan_replay(&mut full, &["codex", "claude"])
            .unwrap();
        let report = full.finish();
        assert_eq!(report.active_days, 3);
        assert_eq!(report.models[0].tokens, 4600 + 300100);
        assert_eq!(report.models[1].tokens, 610);
        assert_eq!(report.months[0], 2300);
        assert_eq!(report.months[1], 610);
        assert_eq!(report.months[11], 2300 + 300100 + 610);
        assert_eq!(report.totals.total_tokens, 4600 + 1220 + 300100);
        assert_eq!(report.estimate.priced_tokens, 4600 + 610);
        assert_eq!(report.estimate.unmatched_tokens, 610);
        assert_eq!(
            report.estimate.low_nanos,
            2 * 7_250_000 + 300_000 + 375_000 + 1_800_000 + 15_000 + 900_000
        );
        assert_eq!(report.estimate.low_nanos, report.estimate.high_nanos);
        let wire = serde_json::to_string(&report).unwrap();
        assert!(wire.contains("03:17") && wire.contains("305920"));
        assert!(!wire.contains("private") && !wire.contains("rollout"));
        let mut limited = scan(false);
        manager.scan_replay(&mut limited, &["codex"]).unwrap();
        let limited = limited.finish();
        assert_eq!(limited.exact_tokens, 4600 + 300100);
        assert!(!serde_json::to_string(&limited).unwrap().contains("03:17"));
        assert!(!index_path.exists());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn retained_summary_survives_missing_raw_but_live_transcript_wins() {
        use crate::token_index::{DailyModelTotals, IndexedEntry, IndexedPayload, TokenIndex};
        let home =
            std::env::temp_dir().join(format!("vibebar-archived-replay-{}", std::process::id()));
        let dir = home.join(".claude/projects/renamed");
        fs::create_dir_all(&dir).unwrap();
        let mut index = TokenIndex::default();
        let rows = &mut index.providers.get_mut("claude").unwrap().entries;
        for key in [
            "moved.jsonl",
            "gone.jsonl",
            "empty.jsonl",
            "session-a/subagents/agent-1.jsonl",
        ] {
            rows.insert(
                format!("old/{key}"),
                IndexedEntry {
                    stamp: vec![],
                    mtime_secs: 1,
                    mtime_nanos: 0,
                    hot_on_last_scan: false,
                    payload: IndexedPayload::CompactedDaily {
                        source: "claude".into(),
                        session_key: key.into(),
                        daily: vec![DailyModelTotals {
                            local_date: NaiveDate::from_ymd_opt(2024, 1, 1).unwrap(),
                            model: "claude-sonnet-4-6".into(),
                            totals: TokenTotals {
                                input_tokens: 500,
                                total_tokens: 500,
                                turns: 1,
                                ..Default::default()
                            },
                        }],
                    },
                },
            );
        }
        let data = serde_json::to_vec(&index).unwrap();
        let path = home.join("index.zst");
        let compressed = zstd::encode_all(data.as_slice(), 1).unwrap();
        fs::write(&path, &compressed).unwrap();
        let live = json!({"timestamp":time(2024,1,1,11),"type":"assistant","message":{"id":"move","role":"assistant",
            "model":"claude-sonnet-4-6","usage":{"input_tokens":800,"output_tokens":30}}});
        fs::write(dir.join("moved.jsonl"), live.to_string()).unwrap();
        fs::write(dir.join("empty.jsonl"), "").unwrap();
        let other = dir.join("session-b/subagents");
        fs::create_dir_all(&other).unwrap();
        let mut agent = live;
        agent["message"]["id"] = json!("another");
        fs::write(other.join("agent-1.jsonl"), agent.to_string()).unwrap();
        let manager = TokenIndexManager::with_config(
            path.clone(),
            Some(ScanRoots::under_home(&home)),
            Duration::ZERO,
        );
        let mut replay = scan(false);
        manager.scan_replay(&mut replay, &["claude"]).unwrap();
        let report = replay.finish();
        assert_eq!(report.exact_tokens, 3 * 500 + 2 * 830);
        assert_eq!(report.estimate.priced_tokens, 2 * 830);
        assert_eq!(report.estimate.unmatched_tokens, 0);
        assert_eq!(fs::read(&path).unwrap(), compressed);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn ranks_across_agents_before_pricing_and_keeps_unidentified_usage_in_total() {
        let mut s = scan(false);
        for (source, model, n) in [
            ("codex", "GPT-5.4", 150),
            ("trae", "openai/gpt-5.4", 80),
            ("claude", "claude-opus-4-6", 190),
            ("kimi", "kimi-k2", 190),
            ("grok", "grok-4", 20),
            ("codex", "codex", 900),
            ("codex", "Unknown", 130),
            ("trae", "trae-unknown", 300),
            ("commandcode", "commandcode-unknown", 400),
            ("claude", "/tmp/private", 10),
        ] {
            s.record(
                s.start,
                source,
                model,
                &TokenTotals {
                    total_tokens: n,
                    ..Default::default()
                },
            );
        }
        let report = s.finish();
        assert_eq!(report.exact_tokens, 2370);
        let rows = report
            .models
            .iter()
            .map(|r| (r.model.as_str(), r.tokens, r.rank))
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            vec![
                ("gpt-5.4", 230, 1),
                ("claude-opus-4-6", 190, 2),
                ("kimi-k2", 190, 2),
                ("grok-4", 20, 4)
            ]
        );
        assert_eq!(report.models[0].source, "codex");
        assert_eq!(report.estimate.priced_tokens, 0);
    }

    #[test]
    fn validates_scope_and_cancellation_and_transmits_exact_large_totals() {
        assert!(selected_sources(&[]).is_err());
        assert!(selected_sources(&["other".into()]).is_err());
        assert_eq!(
            selected_sources(&["codex".into(), "codex".into()]).unwrap(),
            vec!["codex"]
        );
        let mut scan = scan(false);
        scan.record(
            scan.start,
            "codex",
            "gpt-5.4",
            &TokenTotals {
                total_tokens: 9_007_199_254_740_993,
                ..Default::default()
            },
        );
        scan.cancelled.store(true, Ordering::Relaxed);
        assert!(scan.check().is_err());
        assert_eq!(
            serde_json::to_value(scan.finish()).unwrap()["exactTokens"],
            "9007199254740993"
        );
    }

    #[test]
    fn video_chunks_are_bounded_ordered_and_isolated_by_upload() {
        let video = ReplayVideo::default();
        let chunk = "YWJj".repeat(6);
        let append = |id: &str, offset, total| video.append(id, offset, total, &chunk);
        assert!(append("a", 0, MAX_VIDEO + 1).is_err());
        assert!(append("a", 0, 36).unwrap().is_none());
        assert!(append("a", 17, 36).is_err());
        assert!(append("a", 18, 35).is_err());
        assert!(append("b", 0, 36).unwrap().is_none());
        assert!(append("a", 18, 36).is_err());
        assert_eq!(append("b", 18, 36).unwrap().unwrap(), b"abc".repeat(12));
        assert!(append("b", 18, 36).is_err());
    }

    #[test]
    fn reveal_targets_only_the_matching_completed_video() {
        let dir = std::env::temp_dir().join(format!("VibeBar 下载 {}", std::process::id()));
        let video = ReplayVideo::default();
        assert!(video.saved_path("current").is_err());
        let mut bytes = [0u8; 64];
        bytes[4..8].copy_from_slice(b"ftyp");
        let path = save_video(&dir, &bytes).unwrap();
        *video.saved.lock().unwrap() = Some(("current".into(), path.clone()));
        assert!(video.saved_path("previous").is_err());
        assert!(video.saved_path(&path.to_string_lossy()).is_err());
        let saved = video.saved_path("current").unwrap();
        assert_eq!(saved, path);
        let command = reveal_command(&saved).unwrap();
        let args: Vec<_> = command.get_args().collect();
        #[cfg(target_os = "macos")]
        assert_eq!(args, [std::ffi::OsStr::new("-R"), path.as_os_str()]);
        #[cfg(windows)]
        assert_eq!(args, [std::ffi::OsStr::new("/select,"), path.as_os_str()]);
        #[cfg(not(any(target_os = "macos", windows)))]
        assert_eq!(args, [dir.as_os_str()]);
        fs::remove_file(&path).unwrap();
        assert_eq!(reveal_command(&saved).unwrap_err(), "Missing");
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn video_save_rejects_invalid_bytes_and_never_replaces_an_existing_file() {
        let dir = std::env::temp_dir().join(format!("vibebar-film-{}", std::process::id()));
        assert!(save_video(&dir, b"not a movie").is_err());
        let mut video = [0u8; 64];
        video[4..8].copy_from_slice(b"ftyp");
        let a = save_video(&dir, &video).unwrap();
        let b = save_video(&dir, &video).unwrap();
        assert_ne!(a, b);
        assert_eq!(fs::read(a).unwrap(), video);
        video[..8].copy_from_slice(&[0x1a, 0x45, 0xdf, 0xa3, 0, 0, 0, 0]);
        assert_eq!(
            save_video(&dir, &video).unwrap().extension().unwrap(),
            "webm"
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
