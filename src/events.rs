use crate::agent::{Agent, State};
use crate::hooks::now_ms;
use crate::session;
use anyhow::Result;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

const LOG_MAX: u64 = 2 << 20;
const QUICK_DISMISS_MS: u64 = 3000;
const LONG_UNSEEN_MS: u64 = 10 * 60 * 1000;

fn path() -> PathBuf {
    crate::config::state_dir().join("events.jsonl")
}

#[derive(Default)]
pub struct Log {
    file: Option<File>,
}

fn append(path: &PathBuf) -> Option<File> {
    if fs::metadata(path).is_ok_and(|m| m.len() > LOG_MAX) {
        let _ = fs::rename(path, path.with_extension("jsonl.1"));
    }
    OpenOptions::new().create(true).append(true).open(path).ok()
}

impl Log {
    pub fn open() -> Self {
        if session::ensure_state_dir().is_err() {
            return Self::default();
        }
        let mut log = Self {
            file: append(&path()),
        };
        log.write(json!({"t": now_ms(), "pane": 0, "kind": "start"}));
        log
    }

    fn write(&mut self, line: serde_json::Value) {
        let Some(file) = &mut self.file else {
            return;
        };
        let _ = writeln!(file, "{line}");
        if file.metadata().is_ok_and(|m| m.len() > LOG_MAX) {
            self.file = append(&path());
        }
    }

    pub fn alert(&mut self, pane: u64, reason: &str) {
        self.write(json!({"t": now_ms(), "pane": pane, "kind": "alert", "reason": reason}));
    }

    pub fn clear(&mut self, pane: u64, cause: &str) {
        self.write(json!({"t": now_ms(), "pane": pane, "kind": "clear", "cause": cause}));
    }

    pub fn state(&mut self, pane: u64, agent: Agent, state: &State) {
        self.write(json!({
            "t": now_ms(),
            "pane": pane,
            "kind": "state",
            "agent": agent.name(),
            "state": state.name(),
            "reason": state.reason(),
        }));
    }
}

#[derive(Deserialize)]
struct Line {
    t: u64,
    pane: u64,
    kind: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    cause: Option<String>,
}

#[derive(Debug, Default, PartialEq)]
pub struct Stats {
    pub alerts: usize,
    pub waits_ms: Vec<u64>,
    pub quick_dismissals: usize,
    pub long_unseen_done: usize,
    pub open: usize,
}

pub fn compute(text: &str, now: u64) -> Stats {
    let mut stats = Stats::default();
    let mut open: HashMap<u64, (u64, String)> = HashMap::new();
    for line in text
        .lines()
        .filter_map(|l| serde_json::from_str::<Line>(l).ok())
    {
        match line.kind.as_str() {
            "start" => open.clear(),
            "alert" => {
                stats.alerts += 1;
                open.insert(line.pane, (line.t, line.reason.unwrap_or_default()));
            }
            "clear" => {
                let Some((at, reason)) = open.remove(&line.pane) else {
                    continue;
                };
                let wait = line.t.saturating_sub(at);
                stats.waits_ms.push(wait);
                if line.cause.as_deref() == Some("dismissed") && wait < QUICK_DISMISS_MS {
                    stats.quick_dismissals += 1;
                }
                if reason == "done" && wait > LONG_UNSEEN_MS {
                    stats.long_unseen_done += 1;
                }
            }
            _ => {}
        }
    }
    for (at, reason) in open.values() {
        stats.open += 1;
        if reason == "done" && now.saturating_sub(*at) > LONG_UNSEEN_MS {
            stats.long_unseen_done += 1;
        }
    }
    stats
}

fn duration(ms: u64) -> String {
    match ms / 1000 {
        s if s < 60 => format!("{s} s"),
        s if s < 3600 => format!("{} min {} s", s / 60, s % 60),
        s => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}

pub fn stats() -> Result<String> {
    let path = path();
    let mut text = fs::read_to_string(path.with_extension("jsonl.1")).unwrap_or_default();
    text.push_str(&fs::read_to_string(&path).unwrap_or_default());
    let stats = compute(&text, now_ms());
    if stats.alerts == 0 {
        return Ok(format!("No alerts recorded yet ({}).", path.display()));
    }
    let mut waits = stats.waits_ms.clone();
    waits.sort_unstable();
    let median = waits.get(waits.len() / 2).copied().unwrap_or(0);
    let mut out = vec![
        format!("Alerts: {}", stats.alerts),
        format!("Median wait for you: {}", duration(median)),
        format!(
            "Alerts dismissed with a in under 3 s (possibly wrong): {}",
            stats.quick_dismissals
        ),
        format!(
            "Finished agents left unseen for more than 10 min: {}",
            stats.long_unseen_done
        ),
    ];
    if stats.open > 0 {
        out.push(format!("Alerts still open: {}", stats.open));
    }
    out.push(format!("Source: {}", path.display()));
    Ok(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_dismissals_and_unseen_done() {
        let text = [
            r#"{"t":1000,"pane":1,"kind":"alert","reason":"needs_you:permission"}"#,
            r#"{"t":5000,"pane":1,"kind":"clear","cause":"seen"}"#,
            r#"{"t":6000,"pane":2,"kind":"alert","reason":"prompt"}"#,
            r#"{"t":7000,"pane":2,"kind":"clear","cause":"dismissed"}"#,
            r#"{"t":7500,"pane":4,"kind":"alert","reason":"done"}"#,
            r#"{"t":7600,"pane":0,"kind":"start"}"#,
            r#"{"t":8000,"pane":3,"kind":"alert","reason":"done"}"#,
            r#"{"t":9000,"pane":3,"kind":"state","agent":"claude","state":"idle"}"#,
            "not json",
        ]
        .join("\n");
        let stats = compute(&text, 8000 + LONG_UNSEEN_MS + 1);
        assert_eq!(stats.alerts, 4);
        assert_eq!(stats.waits_ms, vec![4000, 1000]);
        assert_eq!(stats.quick_dismissals, 1);
        assert_eq!(stats.long_unseen_done, 1);
        assert_eq!(stats.open, 1);
    }
}
