use crate::agent::Agent;
use crate::config::{self, Preset};
use crossterm::event::{KeyCode, KeyModifiers};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const SETUP: &str = ".termoil/setup";
const SETUP_MAX: u64 = 64 * 1024;
const DIR_MAX: usize = 1024;
const BRANCH_MAX: usize = 200;
const PROMPT_MAX: usize = 4000;
const NAME_MAX: usize = 40;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Shell,
    Agent(Agent),
    Command(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub name: String,
    pub kind: Kind,
}

pub fn choices(presets: &[Preset]) -> Vec<Choice> {
    let mut list = vec![
        Choice {
            name: "shell".to_string(),
            kind: Kind::Shell,
        },
        Choice {
            name: "claude".to_string(),
            kind: Kind::Agent(Agent::Claude),
        },
        Choice {
            name: "codex".to_string(),
            kind: Kind::Agent(Agent::Codex),
        },
    ];
    list.extend(presets.iter().map(|p| Choice {
        name: p.name.clone(),
        kind: Kind::Command(p.command.clone()),
    }));
    list
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worktree {
    pub repo: PathBuf,
    pub path: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Agent,
    Dir,
    Branch,
    Prompt,
    Name,
}

const FIELDS: [Field; 5] = [
    Field::Agent,
    Field::Dir,
    Field::Branch,
    Field::Prompt,
    Field::Name,
];

pub struct Dialog {
    pub choices: Vec<Choice>,
    pub choice: usize,
    pub dir: String,
    pub branch: String,
    pub prompt: String,
    pub name: String,
    pub field: Field,
    pub error: Option<String>,
    pub repo: Option<PathBuf>,
    base: PathBuf,
}

pub struct Request {
    pub choice: usize,
    pub kind: Kind,
    pub dir: PathBuf,
    pub worktree: Option<(PathBuf, String)>,
    pub prompt: String,
    pub name: Option<String>,
}

pub enum Outcome {
    Open,
    Cancel,
    Submit(Request),
}

pub fn tilde(path: &Path) -> String {
    let home = config::home();
    match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

fn expand(text: &str, base: &Path) -> PathBuf {
    let text = text.trim();
    let path = match text {
        "" => return base.to_path_buf(),
        "~" => config::home(),
        _ => match text.strip_prefix("~/") {
            Some(rest) => config::home().join(rest),
            None => PathBuf::from(text),
        },
    };
    base.join(path)
}

impl Dialog {
    pub fn new(choices: Vec<Choice>, choice: usize, base: &Path) -> Self {
        let choice = choice.min(choices.len() - 1);
        Self {
            choices,
            choice,
            dir: tilde(base),
            branch: String::new(),
            prompt: String::new(),
            name: String::new(),
            field: Field::Agent,
            error: None,
            repo: main_root(base),
            base: base.to_path_buf(),
        }
    }

    pub fn kind(&self) -> &Kind {
        &self.choices[self.choice].kind
    }

    pub fn worktree_preview(&self) -> Option<PathBuf> {
        let branch = self.branch.trim();
        (!branch.is_empty())
            .then(|| self.repo.as_deref().map(|repo| worktree_path(repo, branch)))
            .flatten()
    }

    fn text(&mut self) -> Option<(&mut String, usize)> {
        match self.field {
            Field::Agent => None,
            Field::Dir => Some((&mut self.dir, DIR_MAX)),
            Field::Branch => Some((&mut self.branch, BRANCH_MAX)),
            Field::Prompt => Some((&mut self.prompt, PROMPT_MAX)),
            Field::Name => Some((&mut self.name, NAME_MAX)),
        }
    }

    fn move_field(&mut self, forward: bool) {
        if self.field == Field::Dir {
            self.repo = main_root(&expand(&self.dir, &self.base));
        }
        let at = FIELDS.iter().position(|f| *f == self.field).unwrap_or(0);
        let len = FIELDS.len();
        self.field = FIELDS[if forward {
            (at + 1) % len
        } else {
            (at + len - 1) % len
        }];
    }

    pub fn paste(&mut self, text: &str) {
        let text = text.replace(['\r', '\n'], " ");
        if let Some((field, max)) = self.text() {
            let room = max.saturating_sub(field.chars().count());
            field.extend(text.chars().filter(|c| !c.is_control()).take(room));
        }
        self.error = None;
    }

    pub fn key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> Outcome {
        let ctrl = modifiers.contains(KeyModifiers::CONTROL);
        match code {
            KeyCode::Esc => return Outcome::Cancel,
            KeyCode::Char('c') if ctrl => return Outcome::Cancel,
            KeyCode::Enter => {
                if self.field == Field::Dir {
                    self.repo = main_root(&expand(&self.dir, &self.base));
                }
                return match self.request() {
                    Ok(request) => Outcome::Submit(request),
                    Err(err) => {
                        self.error = Some(err);
                        Outcome::Open
                    }
                };
            }
            KeyCode::Tab | KeyCode::Down => self.move_field(true),
            KeyCode::BackTab | KeyCode::Up => self.move_field(false),
            KeyCode::Left if self.field == Field::Agent => {
                self.choice = (self.choice + self.choices.len() - 1) % self.choices.len();
            }
            KeyCode::Right if self.field == Field::Agent => {
                self.choice = (self.choice + 1) % self.choices.len();
            }
            KeyCode::Char(' ') if self.field == Field::Agent => {
                self.choice = (self.choice + 1) % self.choices.len();
            }
            KeyCode::Char('u') if ctrl => {
                if let Some((field, _)) = self.text() {
                    field.clear();
                }
            }
            KeyCode::Backspace => {
                if let Some((field, _)) = self.text() {
                    field.pop();
                }
            }
            KeyCode::Char(c)
                if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if let Some((field, max)) = self.text() {
                    if field.chars().count() < max {
                        field.push(c);
                    }
                }
            }
            _ => {}
        }
        self.error = None;
        Outcome::Open
    }

    fn request(&self) -> Result<Request, String> {
        let dir = expand(&self.dir, &self.base);
        if !dir.is_dir() {
            return Err(format!("{} is not a directory", tilde(&dir)));
        }
        let branch = self.branch.trim();
        let worktree = if branch.is_empty() {
            None
        } else {
            let Some(repo) = main_root(&dir) else {
                return Err(format!("{} is not in a git repository", tilde(&dir)));
            };
            if !valid_branch(&dir, branch) {
                return Err(format!("{branch:?} is not a valid branch name"));
            }
            Some((repo, branch.to_string()))
        };
        let name = self.name.trim();
        Ok(Request {
            choice: self.choice,
            kind: self.kind().clone(),
            dir,
            name: if name.is_empty() {
                worktree.as_ref().map(|(_, branch)| branch.clone())
            } else {
                Some(name.to_string())
            },
            worktree,
            prompt: self.prompt.trim().to_string(),
        })
    }
}

pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

pub fn command(kind: &Kind, prompt: &str, session: Option<&str>) -> Option<String> {
    let base = match kind {
        Kind::Shell => return (!prompt.is_empty()).then(|| prompt.to_string()),
        Kind::Agent(Agent::Claude) => match session {
            Some(session) => format!("claude --session-id {session}"),
            None => "claude".to_string(),
        },
        Kind::Agent(Agent::Codex) => "codex".to_string(),
        Kind::Command(command) => command.clone(),
    };
    Some(if prompt.is_empty() {
        base
    } else {
        format!("{base} {}", quote(prompt))
    })
}

pub fn new_session_id() -> Option<String> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .ok()?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Some(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

fn git(dir: &Path, args: &[&std::ffi::OsStr]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("git: {err}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("git failed")
        .trim()
        .to_string())
}

fn os(text: &str) -> &std::ffi::OsStr {
    std::ffi::OsStr::new(text)
}

pub fn main_root(dir: &Path) -> Option<PathBuf> {
    let common = git(
        dir,
        &[
            os("rev-parse"),
            os("--path-format=absolute"),
            os("--git-common-dir"),
        ],
    )
    .ok()?;
    let common = PathBuf::from(common);
    (common.file_name()? == ".git").then(|| common.parent().map(Path::to_path_buf))?
}

fn valid_branch(dir: &Path, branch: &str) -> bool {
    !branch.starts_with('-')
        && !branch.contains("@{")
        && git(dir, &[os("check-ref-format"), os("--branch"), os(branch)]).is_ok()
}

pub fn worktree_path(repo: &Path, branch: &str) -> PathBuf {
    let name = repo
        .file_name()
        .map_or_else(|| "repo".into(), |n| n.to_string_lossy());
    repo.with_file_name(format!("{name}-{}", branch.replace('/', "-")))
}

pub fn create_worktree(dir: &Path, repo: &Path, branch: &str) -> Result<Worktree, String> {
    let path = worktree_path(repo, branch);
    let worktree = Worktree {
        repo: repo.to_path_buf(),
        path: path.clone(),
    };
    if path.is_dir() {
        return Ok(worktree);
    }
    let known = git(
        dir,
        &[
            os("for-each-ref"),
            os("--format=%(refname)"),
            os(&format!("refs/heads/{branch}")),
            os(&format!("refs/remotes/*/{branch}")),
        ],
    )
    .is_ok_and(|refs| !refs.is_empty());
    let args: Vec<&std::ffi::OsStr> = if known {
        vec![os("worktree"), os("add"), path.as_os_str(), os(branch)]
    } else {
        vec![
            os("worktree"),
            os("add"),
            os("-b"),
            os(branch),
            path.as_os_str(),
        ]
    };
    git(dir, &args)?;
    Ok(worktree)
}

pub fn worktree_clean(worktree: &Worktree) -> bool {
    git(&worktree.path, &[os("status"), os("--porcelain")]).is_ok_and(|out| out.is_empty())
}

pub fn remove_worktree(worktree: &Worktree) -> Result<(), String> {
    git(
        &worktree.repo,
        &[os("worktree"), os("remove"), worktree.path.as_os_str()],
    )
    .map(|_| ())
}

pub fn setup_script(worktree: &Path) -> Option<Result<String, String>> {
    let path = worktree.join(SETUP);
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(if meta.permissions().mode() & 0o111 == 0 {
        Err(format!(
            "{SETUP} is not executable. termoil did not run it."
        ))
    } else if meta.len() > SETUP_MAX {
        Err(format!(
            "{SETUP} is larger than 64 KB. termoil did not run it."
        ))
    } else {
        std::fs::read(&path)
            .map_err(|err| format!("read {SETUP}: {err}"))
            .and_then(|bytes| {
                String::from_utf8(bytes).map_err(|_| format!("{SETUP} is not UTF-8 text"))
            })
    })
}

fn trust_path() -> PathBuf {
    config::state_dir().join("trusted-setup.json")
}

fn trust_store() -> serde_json::Map<String, serde_json::Value> {
    std::fs::read(trust_path())
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

pub fn trusted(repo: &Path, script: &str) -> bool {
    trust_store()
        .get(&repo.to_string_lossy().into_owned())
        .and_then(serde_json::Value::as_str)
        == Some(script)
}

pub fn trust(repo: &Path, script: &str) -> anyhow::Result<()> {
    crate::session::ensure_state_dir()?;
    let mut store = trust_store();
    store.insert(repo.to_string_lossy().into_owned(), script.into());
    let target = trust_path();
    let tmp = target.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&store)?)?;
    std::fs::rename(&tmp, &target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_for_each_kind() {
        assert_eq!(command(&Kind::Shell, "", None), None);
        assert_eq!(
            command(&Kind::Shell, "tail -f log", None).as_deref(),
            Some("tail -f log")
        );
        assert_eq!(
            command(&Kind::Agent(Agent::Claude), "fix it's bug", Some("abc")).as_deref(),
            Some("claude --session-id abc 'fix it'\\''s bug'")
        );
        assert_eq!(
            command(&Kind::Agent(Agent::Codex), "", None).as_deref(),
            Some("codex")
        );
        assert_eq!(
            command(&Kind::Command("aider --yes".into()), "go", None).as_deref(),
            Some("aider --yes 'go'")
        );
    }

    #[test]
    fn session_ids_are_uuid_v4() {
        let id = new_session_id().unwrap();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert!(crate::agent::valid_session(&id));
        assert_ne!(id, new_session_id().unwrap());
    }

    #[test]
    fn worktree_paths_sit_next_to_the_repo() {
        assert_eq!(
            worktree_path(Path::new("/w/api"), "feat/login"),
            PathBuf::from("/w/api-feat-login")
        );
    }

    #[test]
    fn paths_expand_home_and_relative() {
        let base = Path::new("/w/api");
        assert_eq!(expand("", base), PathBuf::from("/w/api"));
        assert_eq!(expand("sub", base), PathBuf::from("/w/api/sub"));
        assert_eq!(expand("/tmp", base), PathBuf::from("/tmp"));
        assert_eq!(expand("~/x", base), config::home().join("x"));
    }
}
