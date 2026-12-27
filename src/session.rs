use crate::agent::Agent;
use crate::config;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    #[serde(default)]
    pub name: Option<String>,
    pub cwd: PathBuf,
    #[serde(default)]
    pub agent: Option<Agent>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<crate::launch::Worktree>,
}

pub fn path(socket: &Path) -> PathBuf {
    let stem = socket
        .file_stem()
        .map_or_else(|| "default".into(), |s| s.to_string_lossy());
    config::state_dir().join(format!("{stem}.session.json"))
}

pub fn load(socket: &Path) -> Vec<Saved> {
    fs::read(path(socket))
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

pub fn ensure_state_dir() -> Result<PathBuf> {
    let dir = config::state_dir();
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("create {}", dir.display()))?;
    Ok(dir)
}

pub fn save(socket: &Path, panes: &[Saved]) -> Result<()> {
    ensure_state_dir()?;
    let target = path(socket);
    let tmp = target.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(panes)?)
        .with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, &target).with_context(|| format!("replace {}", target.display()))?;
    Ok(())
}

pub fn clear(socket: &Path) {
    let _ = fs::remove_file(path(socket));
}

pub fn summary(saved: &[Saved]) -> String {
    let agents = saved.iter().filter(|s| s.agent.is_some()).count();
    let panes = match saved.len() {
        1 => "1 pane".to_string(),
        n => format!("{n} panes"),
    };
    match agents {
        0 => panes,
        1 => format!("{panes}, 1 agent"),
        n => format!("{panes}, {n} agents"),
    }
}
