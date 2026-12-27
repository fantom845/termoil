use crate::agent::{valid_session, Agent, HookEvent};
use crate::config;
use crate::proto::{self, ToServer};
use crate::pty::PANE_ENV;
use anyhow::{bail, Context, Result};
use nix::poll::{poll, PollFd, PollFlags};
use serde_json::{json, Map, Value};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MARK: &str = "termoil notify";
const STDIN_MAX: usize = 64 * 1024;
const STDIN_WAIT: Duration = Duration::from_millis(100);
const SEND_WAIT: Duration = Duration::from_millis(200);
const DETAIL_MAX: usize = 200;

const CLAUDE_EVENTS: &[(&str, Option<&str>)] = &[
    ("SessionStart", None),
    ("SessionEnd", None),
    ("UserPromptSubmit", None),
    ("PermissionRequest", None),
    ("Notification", Some("elicitation_dialog")),
    ("PreToolUse", Some("AskUserQuestion|ExitPlanMode")),
    ("Stop", None),
    ("StopFailure", None),
];

const CODEX_EVENTS: &[(&str, Option<&str>)] = &[
    ("SessionStart", None),
    ("SessionEnd", None),
    ("UserPromptSubmit", None),
    ("PermissionRequest", None),
    ("Stop", None),
];

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn monotonic_ms() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1000 + now.tv_nsec as u64 / 1_000_000
}

pub fn notify(agent: Agent, event: &str) {
    let Some(pane) = std::env::var(PANE_ENV).ok().and_then(|v| v.parse().ok()) else {
        return;
    };
    let at_ms = monotonic_ms();
    let input = read_stdin_json();
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    let detail_key = match event {
        "Notification" => "notification_type",
        "PreToolUse" | "PermissionRequest" => "tool_name",
        "StopFailure" => "error",
        "SessionStart" => "source",
        "SessionEnd" => "reason",
        _ => "",
    };
    let payload = HookEvent {
        pane,
        agent,
        event: event.to_string(),
        at_ms,
        session: text("session_id")
            .filter(|s| valid_session(s))
            .map(str::to_string),
        detail: text(detail_key)
            .map(|d| crate::pty::sanitize(d).chars().take(DETAIL_MAX).collect()),
    };
    let _ = send(&payload);
}

fn send(payload: &HookEvent) -> Result<()> {
    let mut stream = UnixStream::connect(proto::socket_path()?)?;
    stream.set_write_timeout(Some(SEND_WAIT))?;
    proto::send(
        &mut stream,
        &ToServer::Notify(serde_json::to_vec(payload)?).encode(),
    )?;
    Ok(())
}

fn read_stdin_json() -> Value {
    if unsafe { libc::isatty(libc::STDIN_FILENO) } == 1 {
        return Value::Null;
    }
    let stdin = io::stdin();
    let deadline = Instant::now() + STDIN_WAIT;
    let mut data = Vec::new();
    let mut chunk = [0u8; 8192];
    while data.len() < STDIN_MAX {
        let left = deadline.saturating_duration_since(Instant::now());
        let mut fds = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
        let ms = u16::try_from(left.as_millis()).unwrap_or(u16::MAX);
        if ms == 0 || !matches!(poll(&mut fds, ms), Ok(n) if n > 0) {
            break;
        }
        match stdin.lock().read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => data.extend_from_slice(&chunk[..n]),
        }
    }
    serde_json::from_slice(&data).unwrap_or(Value::Null)
}

pub struct Target {
    pub agent: Agent,
    pub path: PathBuf,
    events: &'static [(&'static str, Option<&'static str>)],
}

pub fn targets() -> Vec<Target> {
    let home = config::home();
    let claude_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"));
    let codex_dir = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"));
    vec![
        Target {
            agent: Agent::Claude,
            path: claude_dir.join("settings.json"),
            events: CLAUDE_EVENTS,
        },
        Target {
            agent: Agent::Codex,
            path: codex_dir.join("hooks.json"),
            events: CODEX_EVENTS,
        },
    ]
}

fn hook_command(agent: Agent, event: &str) -> String {
    format!(
        "[ -z \"$TERMOIL_PANE\" ] || termoil notify {} {event} 2>/dev/null || true",
        agent.name()
    )
}

fn is_ours(hook: &Value) -> bool {
    hook.get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| c.contains(MARK))
}

pub fn remove(doc: &mut Value) -> usize {
    let Some(hooks) = doc.get_mut("hooks").and_then(Value::as_object_mut) else {
        return 0;
    };
    let mut removed = 0;
    for groups in hooks.values_mut() {
        let Some(groups) = groups.as_array_mut() else {
            continue;
        };
        for group in groups.iter_mut() {
            if let Some(list) = group.get_mut("hooks").and_then(Value::as_array_mut) {
                let before = list.len();
                list.retain(|hook| !is_ours(hook));
                removed += before - list.len();
            }
        }
        groups.retain(|group| {
            group
                .get("hooks")
                .and_then(Value::as_array)
                .is_none_or(|list| !list.is_empty())
        });
    }
    hooks.retain(|_, groups| groups.as_array().is_none_or(|g| !g.is_empty()));
    if hooks.is_empty() {
        if let Some(doc) = doc.as_object_mut() {
            doc.remove("hooks");
        }
    }
    removed
}

fn install(doc: &mut Value, target: &Target) -> Result<()> {
    remove(doc);
    let Some(root) = doc.as_object_mut() else {
        bail!("the file is not a JSON object");
    };
    let hooks = root
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(hooks) = hooks.as_object_mut() else {
        bail!("\"hooks\" is not a JSON object");
    };
    for (event, matcher) in target.events {
        let groups = hooks
            .entry(event.to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        let Some(groups) = groups.as_array_mut() else {
            bail!("\"hooks.{event}\" is not a JSON array");
        };
        let mut group = Map::new();
        if let Some(matcher) = matcher {
            group.insert("matcher".to_string(), json!(matcher));
        }
        group.insert(
            "hooks".to_string(),
            json!([{"type": "command", "command": hook_command(target.agent, event), "timeout": 5}]),
        );
        groups.push(Value::Object(group));
    }
    Ok(())
}

pub fn installed(target: &Target) -> Result<bool> {
    let Some(doc) = read_json(&target.path)? else {
        return Ok(false);
    };
    Ok(target.events.iter().all(|(event, _)| {
        doc.get("hooks")
            .and_then(|h| h.get(event))
            .and_then(Value::as_array)
            .is_some_and(|groups| {
                groups.iter().any(|group| {
                    group
                        .get("hooks")
                        .and_then(Value::as_array)
                        .is_some_and(|list| list.iter().any(is_ours))
                })
            })
    }))
}

fn read_json(path: &Path) -> Result<Option<Value>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(Some(Value::Object(Map::new())));
    }
    let doc: Value = serde_json::from_str(&text).with_context(|| {
        format!(
            "{} is not valid JSON. termoil did not change it.",
            path.display()
        )
    })?;
    if !doc.is_object() {
        bail!(
            "{} is not a JSON object. termoil did not change it.",
            path.display()
        );
    }
    Ok(Some(doc))
}

fn write_json(path: &Path, doc: &Value) -> Result<()> {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = real.parent().context("settings file has no directory")?;
    let mode = fs::metadata(&real).map(|m| m.permissions().mode()).ok();
    if let Some(mode) = mode {
        let backup = real.with_file_name(format!(
            "{}.termoil-{}.bak",
            real.file_name().unwrap_or_default().to_string_lossy(),
            now_ms()
        ));
        fs::copy(&real, &backup).with_context(|| format!("back up {}", real.display()))?;
        fs::set_permissions(&backup, fs::Permissions::from_mode(mode))?;
    }
    let tmp = dir.join(format!(".termoil-{}.tmp", std::process::id()));
    let mut text = serde_json::to_string_pretty(doc)?;
    text.push('\n');
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode.unwrap_or(0o600))
        .open(&tmp)
        .with_context(|| format!("write {}", tmp.display()))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .with_context(|| format!("write {}", tmp.display()))?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode.unwrap_or(0o600)))?;
    fs::rename(&tmp, &real).with_context(|| format!("replace {}", real.display()))?;
    Ok(())
}

fn confirm(question: &str) -> bool {
    print!("{question} [y/N] ");
    let _ = io::stdout().flush();
    let mut answer = String::new();
    io::stdin().read_line(&mut answer).is_ok() && matches!(answer.trim(), "y" | "Y" | "yes" | "Yes")
}

fn changed(target: &Target, uninstall: bool) -> std::result::Result<Option<Value>, String> {
    let exists = target.path.parent().is_some_and(Path::is_dir);
    if !exists && !uninstall {
        return Err(format!(
            "{} is not installed ({} not found). Skipped.",
            target.agent.name(),
            target.path.parent().unwrap_or(&target.path).display()
        ));
    }
    let mut doc = match read_json(&target.path).map_err(|err| format!("{err:#}"))? {
        Some(doc) => doc,
        None if uninstall => return Ok(None),
        None => Value::Object(Map::new()),
    };
    let before = doc.clone();
    if uninstall {
        remove(&mut doc);
    } else if let Err(err) = install(&mut doc, target) {
        return Err(format!(
            "{}: {err}. termoil did not change it.",
            target.path.display()
        ));
    }
    Ok((doc != before).then_some(doc))
}

pub fn setup(uninstall: bool, yes: bool) -> Result<String> {
    let mut changes = Vec::new();
    let mut notes = Vec::new();
    for target in targets() {
        match changed(&target, uninstall) {
            Ok(Some(_)) => changes.push(target),
            Ok(None) => {}
            Err(note) => notes.push(note),
        }
    }
    if changes.is_empty() {
        notes.push(if uninstall {
            "No termoil hooks are installed.".to_string()
        } else {
            "The termoil hooks are already installed.".to_string()
        });
        return Ok(notes.join("\n"));
    }
    println!(
        "{}",
        if uninstall {
            "termoil setup --uninstall removes the termoil hooks from:"
        } else {
            "termoil setup adds hooks that tell termoil when an agent needs you:"
        }
    );
    for target in &changes {
        let events: Vec<&str> = target.events.iter().map(|(e, _)| *e).collect();
        println!("  {}: {}", target.path.display(), events.join(", "));
    }
    if !uninstall {
        println!(
            "The hooks do nothing outside termoil. termoil keeps a backup of each file next to it."
        );
    }
    if !yes && !confirm("Apply?") {
        return Ok("Nothing changed.".to_string());
    }
    for target in &changes {
        match changed(target, uninstall) {
            Ok(Some(doc)) => write_json(&target.path, &doc)?,
            Ok(None) => continue,
            Err(note) => {
                notes.push(note);
                continue;
            }
        }
        notes.push(format!("Updated {}.", target.path.display()));
        if target.agent == Agent::Codex && !uninstall {
            notes.push("In Codex, run /hooks once and trust the termoil hooks. Codex skips hooks that you did not trust.".to_string());
        }
    }
    Ok(notes.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(agent: Agent) -> Target {
        Target {
            agent,
            path: PathBuf::new(),
            events: match agent {
                Agent::Claude => CLAUDE_EVENTS,
                Agent::Codex => CODEX_EVENTS,
            },
        }
    }

    #[test]
    fn install_keeps_other_hooks_and_is_idempotent() {
        let mut doc = json!({
            "model": "x",
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "afplay a.aiff"}]}]}
        });
        let original = doc.clone();
        install(&mut doc, &target(Agent::Claude)).unwrap();
        let once = doc.clone();
        install(&mut doc, &target(Agent::Claude)).unwrap();
        assert_eq!(doc, once);
        let stop = doc["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert_eq!(stop[0]["hooks"][0]["command"], "afplay a.aiff");
        assert_eq!(
            doc["hooks"]["PreToolUse"][0]["matcher"],
            "AskUserQuestion|ExitPlanMode"
        );
        assert_eq!(doc.as_object().unwrap().keys().next().unwrap(), "model");
        assert_eq!(remove(&mut doc), CLAUDE_EVENTS.len());
        assert_eq!(doc, original);
    }

    #[test]
    fn remove_drops_empty_groups_and_the_hooks_key() {
        let mut doc = json!({});
        install(&mut doc, &target(Agent::Codex)).unwrap();
        assert_eq!(doc["hooks"].as_object().unwrap().len(), CODEX_EVENTS.len());
        remove(&mut doc);
        assert_eq!(doc, json!({}));
    }

    #[test]
    fn install_refuses_unexpected_shapes() {
        let mut doc = json!({"hooks": []});
        assert!(install(&mut doc, &target(Agent::Claude)).is_err());
        let mut doc = json!({"hooks": {"Stop": {}}});
        assert!(install(&mut doc, &target(Agent::Claude)).is_err());
    }

    #[test]
    fn hook_command_does_nothing_outside_termoil() {
        let command = hook_command(Agent::Codex, "Stop");
        assert_eq!(
            command,
            "[ -z \"$TERMOIL_PANE\" ] || termoil notify codex Stop 2>/dev/null || true"
        );
        let out = std::process::Command::new("sh")
            .args(["-c", &command])
            .env_remove("TERMOIL_PANE")
            .output()
            .unwrap();
        assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
    }
}
