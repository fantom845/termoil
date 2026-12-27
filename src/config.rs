use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Notify {
    #[default]
    Auto,
    Terminal,
    System,
    Both,
    Off,
}

impl Notify {
    pub fn terminal(self) -> bool {
        matches!(self, Notify::Auto | Notify::Terminal | Notify::Both)
    }

    pub fn system(self, client_connected: bool) -> bool {
        match self {
            Notify::Auto => !client_connected,
            Notify::System | Notify::Both => true,
            Notify::Terminal | Notify::Off => false,
        }
    }
}

const DETACH_KEYS: &str = "use ctrl-space, ctrl-] or ctrl-\\, or ctrl- with a letter other than c, d, h, i, j, m, q, s and z, which programs need";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetachKey {
    pub key: char,
}

impl Default for DetachKey {
    fn default() -> Self {
        Self { key: ' ' }
    }
}

impl DetachKey {
    pub fn parse(text: &str) -> Result<Self> {
        let key = match text.trim().to_ascii_lowercase().strip_prefix("ctrl-") {
            Some("space") => ' ',
            Some(rest) => {
                let mut chars = rest.chars();
                match (chars.next(), chars.next()) {
                    (Some(c @ ('a'..='z' | ']' | '\\')), None) if !"cdhijmqsz".contains(c) => c,
                    _ => bail!("detach_key {text:?}: {DETACH_KEYS}"),
                }
            }
            None => bail!("detach_key {text:?}: {DETACH_KEYS}"),
        };
        Ok(Self { key })
    }

    pub fn byte(self) -> u8 {
        self.key as u8 & 0x1f
    }

    pub fn codepoint(self) -> u32 {
        self.key as u32
    }

    pub fn label(self) -> String {
        match self.key {
            ' ' => "Ctrl+Space".to_string(),
            c => format!("Ctrl+{}", c.to_ascii_uppercase()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    pub name: String,
    pub command: String,
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct File {
    notify: Notify,
    sound: bool,
    detach_key: Option<String>,
    scrollback: Option<usize>,
    preset: Vec<Preset>,
}

pub const SCROLLBACK: usize = 5000;
const SCROLLBACK_MAX: usize = 50_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub notify: Notify,
    pub sound: bool,
    pub detach: DetachKey,
    pub scrollback: usize,
    pub presets: Vec<Preset>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            notify: Notify::default(),
            sound: false,
            detach: DetachKey::default(),
            scrollback: SCROLLBACK,
            presets: Vec::new(),
        }
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(fallback))
        .join("termoil")
}

pub fn state_dir() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state")
}

pub fn path() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("config.toml")
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
        };
        Self::parse(&text).with_context(|| format!("{} is not valid", path.display()))
    }

    fn parse(text: &str) -> Result<Self> {
        let file: File = toml::from_str(text)?;
        let scrollback = file.scrollback.unwrap_or(SCROLLBACK);
        if scrollback > SCROLLBACK_MAX {
            bail!("scrollback {scrollback}: use at most {SCROLLBACK_MAX} lines");
        }
        for preset in &file.preset {
            if preset.name.trim().is_empty() || preset.command.trim().is_empty() {
                bail!("each [[preset]] needs a name and a command");
            }
        }
        Ok(Self {
            scrollback,
            presets: file.preset,
            notify: file.notify,
            sound: file.sound,
            detach: file
                .detach_key
                .as_deref()
                .map(DetachKey::parse)
                .transpose()?
                .unwrap_or_default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_values() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
        let config =
            Config::parse("notify = \"system\"\nsound = true\ndetach_key = \"ctrl-]\"\n").unwrap();
        assert_eq!(config.notify, Notify::System);
        assert!(config.sound);
        assert_eq!(config.detach.byte(), 0x1d);
        assert_eq!(config.detach.codepoint(), 93);
        assert_eq!(config.detach.label(), "Ctrl+]");
        assert_eq!(DetachKey::default().byte(), 0);
        assert_eq!(DetachKey::parse("Ctrl-B").unwrap().label(), "Ctrl+B");
        assert_eq!(config.scrollback, SCROLLBACK);
        let config = Config::parse(
            "scrollback = 200\n[[preset]]\nname = \"review\"\ncommand = \"claude --model opus\"\n",
        )
        .unwrap();
        assert_eq!(config.scrollback, 200);
        assert_eq!(config.presets[0].command, "claude --model opus");
    }

    #[test]
    fn bad_values_are_errors() {
        assert!(Config::parse("notify = \"loud\"").is_err());
        assert!(Config::parse("colour = 1").is_err());
        assert!(Config::parse("detach_key = \"alt-x\"").is_err());
        assert!(Config::parse("detach_key = \"ctrl-1\"").is_err());
        assert!(Config::parse("detach_key = \"ctrl-m\"").is_err());
        assert!(Config::parse("detach_key = \"ctrl-j\"").is_err());
        assert!(Config::parse("scrollback = 65536").is_err());
        assert!(Config::parse("[[preset]]\nname = \"x\"\ncommand = \"\"").is_err());
    }

    #[test]
    fn notify_routes() {
        assert!(
            Notify::Auto.terminal() && !Notify::Auto.system(true) && Notify::Auto.system(false)
        );
        assert!(!Notify::Terminal.system(false));
        assert!(Notify::Both.system(true) && Notify::Both.terminal());
        assert!(!Notify::Off.terminal() && !Notify::Off.system(false));
    }
}
