use crate::agent::Agent;
use crate::{client, config, hooks};
use std::path::Path;
use std::process::Command;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn on_path(name: &str) -> Option<std::path::PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

fn output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn ctrl_space_taken_by_macos() -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    let plist = config::home().join("Library/Preferences/com.apple.symbolichotkeys.plist");
    let plist = plist.to_string_lossy();
    let read = |key: &str| {
        output(
            "/usr/libexec/PlistBuddy",
            &[
                "-c",
                &format!("Print :AppleSymbolicHotKeys:60:{key}"),
                &plist,
            ],
        )
    };
    read("enabled").as_deref() == Some("true")
        && read("value:parameters:0").as_deref() == Some("32")
        && read("value:parameters:2").as_deref() == Some("262144")
}

pub fn run(socket: anyhow::Result<std::path::PathBuf>) -> String {
    let mut lines: Vec<String> = Vec::new();
    let check = |lines: &mut Vec<String>, ok: bool, text: String| {
        lines.push(format!("{} {text}", if ok { "ok  " } else { "warn" }));
    };

    match on_path("termoil") {
        Some(path) => {
            let version = output(&path.to_string_lossy(), &["--version"]).unwrap_or_default();
            check(
                &mut lines,
                version.ends_with(VERSION),
                format!("termoil on PATH: {} ({version})", path.display()),
            );
        }
        None => check(
            &mut lines,
            false,
            "termoil is not on PATH. The hooks call termoil by name.".to_string(),
        ),
    }

    let config = match config::Config::load() {
        Ok(config) => {
            check(
                &mut lines,
                true,
                format!("config: {}", config::path().display()),
            );
            config
        }
        Err(err) => {
            check(&mut lines, false, format!("{err:#}"));
            config::Config::default()
        }
    };

    for target in hooks::targets() {
        let name = target.agent.name();
        if !target.path.parent().is_some_and(Path::is_dir) {
            check(&mut lines, true, format!("{name}: not installed"));
            continue;
        }
        match hooks::installed(&target) {
            Ok(true) => {
                check(
                    &mut lines,
                    true,
                    format!("{name} hooks: {}", target.path.display()),
                );
                if target.agent == Agent::Codex {
                    lines.push(
                        "     Codex runs the hooks only after you trust them with /hooks."
                            .to_string(),
                    );
                }
            }
            Ok(false) => check(
                &mut lines,
                false,
                format!("{name} hooks are missing. Run termoil setup."),
            ),
            Err(err) => check(&mut lines, false, format!("{err:#}")),
        }
    }

    match socket.map(|socket| client::status_json(&socket)) {
        Err(err) => check(&mut lines, false, format!("socket: {err:#}")),
        Ok(Ok(Some(status))) => {
            let version = status["version"].as_str().unwrap_or("?").to_string();
            check(
                &mut lines,
                version == VERSION,
                if version == VERSION {
                    format!("server: running, version {version}")
                } else {
                    format!("server: running version {version}, this is {VERSION}. When your agents are idle, run termoil kill, then termoil.")
                },
            );
        }
        Ok(Ok(None)) => check(&mut lines, true, "server: not running".to_string()),
        Ok(Err(err)) => check(&mut lines, false, format!("server: {err:#}")),
    }

    if cfg!(target_os = "macos") {
        check(
            &mut lines,
            Path::new("/usr/bin/osascript").exists(),
            format!(
                "notifications: {:?}, through osascript when no termoil window is open",
                config.notify
            ),
        );
    } else {
        check(
            &mut lines,
            true,
            format!(
                "notifications: {:?}, through the terminal only on this system",
                config.notify
            ),
        );
    }

    if config.detach == config::DetachKey::default() && ctrl_space_taken_by_macos() {
        check(&mut lines, false, "macOS uses Ctrl+Space to switch input sources, so it never reaches termoil. Set detach_key = \"ctrl-]\" in the config, or turn off that shortcut in System Settings > Keyboard > Keyboard Shortcuts > Input Sources.".to_string());
    } else {
        check(
            &mut lines,
            true,
            format!("detach key: {}", config.detach.label()),
        );
    }
    lines.join("\n")
}
