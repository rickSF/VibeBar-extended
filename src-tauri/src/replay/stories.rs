//! Optional user-message timeline. Never return text, message IDs or paths.
use super::Scan;
use chrono::{DateTime, Local, Timelike};
use serde::Serialize;
use serde_json::Value;
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};

#[derive(Default, Serialize)]
pub(crate) struct Moments {
    night: Option<Night>,
    longest: Option<Thread>,
}
#[derive(Serialize)]
struct Night {
    source: &'static str,
    time: String,
    date: String,
}
#[derive(Serialize)]
struct Thread {
    source: &'static str,
    messages: usize,
}

fn is_user(source: &str, v: &Value) -> bool {
    if source == "codex" {
        return v["type"] == "event_msg" && v["payload"]["type"] == "user_message";
    }
    if v["type"] != "user"
        || v["message"]["role"] != "user"
        || v["isSidechain"] == true
        || v["isMeta"] == true
    {
        return false;
    }
    match &v["message"]["content"] {
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(blocks) => {
            blocks.iter().any(|b| b["type"] == "text")
                && !blocks.iter().any(|b| b["type"] == "tool_result")
        }
        _ => false,
    }
}

impl Scan {
    pub fn read_moments(&mut self, source: &'static str, path: &Path) -> Result<(), String> {
        if source == "claude"
            && path
                .components()
                .any(|part| part.as_os_str() == "subagents")
        {
            return Ok(());
        }
        let Ok(file) = File::open(path) else {
            self.incomplete = true;
            return Ok(());
        };
        let reader: Box<dyn Read> = if crate::codex_quota::is_zstd_rollout_file(path) {
            let Ok(decoder) = zstd::stream::read::Decoder::new(file) else {
                self.incomplete = true;
                return Ok(());
            };
            Box::new(decoder)
        } else {
            Box::new(file)
        };
        self.count_messages(source, BufReader::new(reader))
    }

    fn count_messages(
        &mut self,
        source: &'static str,
        mut reader: impl BufRead,
    ) -> Result<(), String> {
        let mut messages = 0;
        let mut buf = Vec::new();
        loop {
            self.check()?;
            buf.clear();
            // Bound memory even for inline images. Skip huge lines entirely.
            let Ok(n) = (&mut reader)
                .take(2 * 1024 * 1024)
                .read_until(b'\n', &mut buf)
            else {
                self.incomplete = true;
                break;
            };
            if n == 0 {
                break;
            }
            if n == 2 * 1024 * 1024 && !buf.ends_with(b"\n") {
                self.incomplete = true;
                if reader.skip_until(b'\n').is_err() {
                    break;
                }
                continue;
            }
            if !buf.windows(4).any(|s| s == b"user" || s == b"sess") {
                continue;
            }
            let Ok(v) = serde_json::from_slice::<Value>(&buf) else {
                continue;
            };
            // Forks can replay inherited history. A task assigned by a parent
            // agent isn't evidence the user was awake at that time.
            if source == "codex" && v["type"] == "session_meta" {
                let meta = &v["payload"];
                if !meta["source"]["subagent"].is_null()
                    || meta["source"] == "subagent"
                    || !meta["forked_from_id"].is_null()
                    || !meta["forked_from_thread_id"].is_null()
                    || !meta["forked_from"].is_null()
                {
                    return Ok(());
                }
            }
            if !is_user(source, &v) {
                continue;
            }
            let Some(ts) = v["timestamp"]
                .as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            else {
                continue;
            };
            let local = ts.with_timezone(&Local);
            if !(self.start..=self.end).contains(&local.date_naive()) {
                continue;
            }
            messages += 1;
            if local.hour() < 5 {
                let time = local.format("%H:%M").to_string();
                if self.moments.night.as_ref().is_none_or(|n| time > n.time) {
                    self.moments.night = Some(Night {
                        source,
                        time,
                        date: local.format("%m/%d").to_string(),
                    });
                }
            }
        }
        if messages > 0
            && self
                .moments
                .longest
                .as_ref()
                .is_none_or(|t| messages > t.messages)
        {
            self.moments.longest = Some(Thread { source, messages });
        }
        Ok(())
    }
}
