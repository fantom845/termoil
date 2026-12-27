use crate::attach;
use crate::proto::{self, FrameReader, ToClient, ToServer};
use crate::session;
use anyhow::{Context, Result};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const SIZE_CHECK_MS: u8 = 100;
const READ_BUF_SIZE: usize = 65536;
const CONNECT_WAIT: Duration = Duration::from_secs(5);
const CONNECT_RETRY: Duration = Duration::from_millis(20);
const LOST: &str = "termoil lost its connection to the server. Run termoil to reconnect.";

fn write_stdout(bytes: &[u8]) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(bytes)?;
    out.flush()
}

pub fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = write_stdout(attach::RESET);
}

pub fn run(socket: &Path) -> Result<String> {
    let mut stream = connect_or_spawn(socket)?;
    let (cols, rows) = crossterm::terminal::size()?;
    proto::send(
        &mut stream,
        &ToServer::Hello {
            protocol: proto::PROTOCOL,
            rows,
            cols,
            cwd: std::env::current_dir().unwrap_or_default(),
        }
        .encode(),
    )?;
    let writer = stream.try_clone()?;
    enable_raw_mode()?;
    std::thread::spawn(move || forward_input(writer, (cols, rows)));
    let result = show_output(&mut stream);
    restore_terminal();
    result
}

pub fn kill(socket: &Path) -> Result<String> {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return Ok("termoil is not running.".to_string());
    };
    proto::send(&mut stream, &ToServer::Kill.encode())?;
    show_output(&mut stream)
}

pub fn status_json(socket: &Path) -> Result<Option<serde_json::Value>> {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return Ok(None);
    };
    proto::send(&mut stream, &ToServer::Status.encode())?;
    let reply = show_output(&mut stream)?;
    if reply == LOST {
        anyhow::bail!("the termoil server did not answer. An older termoil server may be running: when your agents are idle, run termoil kill, then termoil");
    }
    serde_json::from_str(&reply)
        .map(Some)
        .with_context(|| format!("the termoil server answered: {reply}"))
}

pub fn status(socket: &Path, json: bool) -> Result<String> {
    let Some(status) = status_json(socket)? else {
        return Ok(if json {
            serde_json::json!({"running": false, "panes": []}).to_string()
        } else {
            "termoil is not running.".to_string()
        });
    };
    if json {
        return Ok(status.to_string());
    }
    let panes = status["panes"].as_array().cloned().unwrap_or_default();
    if panes.is_empty() {
        return Ok("termoil runs with no panes.".to_string());
    }
    let lines: Vec<String> = panes
        .iter()
        .map(|p| {
            let text = |key: &str| p[key].as_str().unwrap_or("").to_string();
            let state = match p["reason"].as_str() {
                Some(reason) => format!("{} ({reason})", text("state").replace('_', " ")),
                None => text("state").replace('_', " "),
            };
            let since = p["seconds"]
                .as_u64()
                .map(|s| format!("{}m{:02}s", s / 60, s % 60))
                .unwrap_or_default();
            let name = p["name"]
                .as_str()
                .map_or_else(|| text("label"), str::to_string);
            format!(
                "{:>2}  {:<24}  {:<6}  {:<24}  {:>7}  {}",
                p["number"],
                name.chars().take(24).collect::<String>(),
                text("agent"),
                state,
                since,
                text("branch")
            )
        })
        .collect();
    Ok(lines.join("\n"))
}

fn show_output(stream: &mut UnixStream) -> Result<String> {
    let mut frames = FrameReader::default();
    let mut buf = vec![0u8; READ_BUF_SIZE];
    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) => return Ok(LOST.to_string()),
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        };
        frames.push(&buf[..n]);
        while let Some(message) = frames.next_to_client()? {
            match message {
                ToClient::Output(bytes) => write_stdout(&bytes)?,
                ToClient::Exit(reason) => return Ok(reason),
            }
        }
    }
}

fn forward_input(mut stream: UnixStream, mut size: (u16, u16)) {
    let stdin = io::stdin();
    let mut buf = vec![0u8; READ_BUF_SIZE];
    loop {
        let mut fds = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
        let ready = matches!(poll(&mut fds, SIZE_CHECK_MS), Ok(n) if n > 0);
        if ready {
            let n = match nix::unistd::read(libc::STDIN_FILENO, &mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(Errno::EINTR | Errno::EAGAIN) => 0,
                Err(_) => break,
            };
            if n > 0
                && proto::send(&mut stream, &ToServer::Input(buf[..n].to_vec()).encode()).is_err()
            {
                return;
            }
        }
        if let Ok(current) = crossterm::terminal::size() {
            if current != size {
                size = current;
                let resize = ToServer::Resize {
                    rows: current.1,
                    cols: current.0,
                };
                if proto::send(&mut stream, &resize.encode()).is_err() {
                    return;
                }
            }
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

fn ask_restore(socket: &Path) -> bool {
    let saved = session::load(socket);
    if saved.is_empty() || unsafe { libc::isatty(libc::STDIN_FILENO) } != 1 {
        return false;
    }
    print!(
        "termoil stopped with {}. Restore them? [Y/n] ",
        session::summary(&saved)
    );
    let _ = io::stdout().flush();
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    let restore = !matches!(answer.trim(), "n" | "N" | "no" | "No");
    if !restore {
        session::clear(socket);
    }
    restore
}

fn connect_or_spawn(socket: &Path) -> Result<UnixStream> {
    if let Ok(stream) = UnixStream::connect(socket) {
        return Ok(stream);
    }
    let log = spawn_server(socket, ask_restore(socket))?;
    let deadline = Instant::now() + CONNECT_WAIT;
    loop {
        match UnixStream::connect(socket) {
            Ok(stream) => return Ok(stream),
            Err(err) if Instant::now() > deadline => {
                return Err(err).with_context(|| {
                    format!("could not reach the termoil server. See {}", log.display())
                })
            }
            Err(_) => std::thread::sleep(CONNECT_RETRY),
        }
    }
}

fn spawn_server(socket: &Path, restore: bool) -> Result<std::path::PathBuf> {
    let log = socket.with_extension("log");
    let stderr = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .with_context(|| format!("open {}", log.display()))?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("server")
        .args(restore.then_some("--restore"))
        .env(proto::SOCKET_ENV, socket)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr);
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().context("start the termoil server")?;
    Ok(log)
}
