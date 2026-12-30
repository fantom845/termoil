use nix::pty::{openpty, Winsize};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const CTRL_SPACE: &[u8] = b"\x00";
const KITTY_CTRL_SPACE: &[u8] = b"\x1b[32;5u";
const VERSION: &str = env!("CARGO_PKG_VERSION");

struct Limits {
    frame_p95_ms: f64,
    frame_p99_ms: f64,
    echo_p95_ms: f64,
    detect_ms: u128,
}

fn limits() -> Limits {
    let factor = if std::env::var("STRESS_PROFILE").as_deref() == Ok("ci") {
        3.0
    } else {
        1.0
    };
    Limits {
        frame_p95_ms: 33.0 * factor,
        frame_p99_ms: 100.0 * factor,
        echo_p95_ms: 50.0 * factor,
        detect_ms: 1000,
    }
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn sleep_ms(ms: u64) {
    thread::sleep(Duration::from_millis(ms));
}

struct Recorder {
    parser: vt100::Parser,
    raw: Vec<u8>,
}

struct Harness {
    child: Child,
    master: File,
    dir: PathBuf,
    server: u32,
    panes: usize,
    selected: usize,
    recorder: Option<Arc<Mutex<Recorder>>>,
}

impl Harness {
    fn start(name: &str, rows: u16, cols: u16) -> Self {
        Self::launch(name, rows, cols, false)
    }

    fn recording(name: &str, rows: u16, cols: u16) -> Self {
        Self::launch(name, rows, cols, true)
    }

    fn launch(name: &str, rows: u16, cols: u16, record: bool) -> Self {
        let dir =
            std::env::temp_dir().join(format!("termoil-stress-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create stress dir");
        fs::write(dir.join(".inputrc"), "set enable-bracketed-paste off\n").expect("write inputrc");
        write_tool(
            &dir,
            "osascript",
            "printf '%s\\n' \"$*\" >> \"$HOME/osascript.log\"\n",
        );
        Self::open(dir.clone(), rows, cols, record, None, &dir, None)
    }

    fn another_client(&self, rows: u16, cols: u16) -> Self {
        Self::open(
            self.dir.clone(),
            rows,
            cols,
            true,
            Some(self.server),
            &self.dir,
            None,
        )
    }

    fn open(
        dir: PathBuf,
        rows: u16,
        cols: u16,
        record: bool,
        server: Option<u32>,
        cwd: &Path,
        answer: Option<&[u8]>,
    ) -> Self {
        let size = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pty = openpty(&size, None).expect("openpty");
        let rc = unsafe { libc::fcntl(pty.master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(rc, 0, "set close-on-exec on the harness master");
        let slave = pty.slave;

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_termoil"));
        cmd.current_dir(cwd)
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    dir.join("bin").display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("HOME", &dir)
            .env("SHELL", "/bin/bash")
            .env("PS1", "$ ")
            .env("TERM", "xterm-256color")
            .env("LANG", "en_US.UTF-8")
            .env("BASH_SILENCE_DEPRECATION_WARNING", "1")
            .env("RUST_BACKTRACE", "1")
            .env("TERMOIL_METRICS", dir.join("metrics.txt"))
            .env("TERMOIL_SOCKET", socket_path(&dir))
            .stdin(Stdio::from(slave.try_clone().expect("dup slave")))
            .stdout(Stdio::from(slave.try_clone().expect("dup slave")))
            .stderr(Stdio::from(slave));
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn termoil");
        drop(cmd);

        let master = File::from(pty.master);
        let mut reader = master.try_clone().expect("clone master");
        let mut output_log = File::create(dir.join("output.log")).expect("create output log");
        let recorder = record.then(|| {
            Arc::new(Mutex::new(Recorder {
                parser: vt100::Parser::new(rows, cols, 5000),
                raw: Vec::new(),
            }))
        });
        let sink = recorder.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                let tail = &buf[n.saturating_sub(4096)..n];
                let _ = output_log.write_all(tail);
                if let Some(sink) = &sink {
                    let mut rec = sink.lock().expect("recorder lock");
                    rec.parser.process(&buf[..n]);
                    rec.raw.extend_from_slice(&buf[..n]);
                }
            }
        });

        sleep_ms(500);
        let mut master = master;
        if let Some(answer) = answer {
            master.write_all(answer).expect("answer termoil");
        }
        let server = server.unwrap_or_else(|| wait_for_server(child.id()));
        Self {
            child,
            master,
            dir,
            server,
            panes: 0,
            selected: 0,
            recorder,
        }
    }

    fn recorder(&self) -> &Arc<Mutex<Recorder>> {
        self.recorder.as_ref().expect("harness is not recording")
    }

    fn raw_len(&self) -> usize {
        self.recorder().lock().expect("recorder lock").raw.len()
    }

    fn raw_since(&self, offset: usize) -> String {
        let rec = self.recorder().lock().expect("recorder lock");
        String::from_utf8_lossy(&rec.raw[offset..]).into_owned()
    }

    fn wait_screen(&self, what: &str, within_ms: u64, check: impl Fn(&vt100::Screen) -> bool) {
        let deadline = Instant::now() + Duration::from_millis(within_ms);
        loop {
            {
                let rec = self.recorder().lock().expect("recorder lock");
                if check(rec.parser.screen()) {
                    return;
                }
                if Instant::now() > deadline {
                    panic!("{what}: screen was\n{}", rec.parser.screen().contents());
                }
            }
            sleep_ms(50);
        }
    }

    fn screen<T>(&self, read: impl Fn(&vt100::Screen) -> T) -> T {
        read(
            self.recorder()
                .lock()
                .expect("recorder lock")
                .parser
                .screen(),
        )
    }

    fn attach(&mut self, pane: usize) {
        assert!(
            pane >= 1 && pane <= self.panes,
            "pane {pane} of {}",
            self.panes
        );
        let target = pane - 1;
        let tabs = (target + self.panes - self.selected) % self.panes;
        self.send(&b"\t".repeat(tabs));
        self.send(b"\r");
        self.selected = target;
    }

    fn server(&self) -> u32 {
        self.server
    }

    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).expect("write to termoil");
        self.master.flush().expect("flush termoil input");
    }

    fn spawn_panes(&mut self, count: usize) {
        for _ in 0..count {
            self.send(b"n\r");
            sleep_ms(300);
        }
        self.panes += count;
        self.selected = self.panes - 1;
    }

    fn run_in_pane(&mut self, pane: usize, command: &str) {
        self.attach(pane);
        sleep_ms(150);
        self.send(command.as_bytes());
        self.send(b"\r");
        sleep_ms(150);
        self.send(CTRL_SPACE);
        sleep_ms(150);
    }

    fn write_script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.dir.join(name);
        fs::write(&path, body).expect("write script");
        path
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        let size = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size) };
        assert_eq!(rc, 0, "resize outer pty");
        if let Some(rec) = &self.recorder {
            rec.lock()
                .expect("recorder lock")
                .parser
                .set_size(rows, cols);
        }
    }

    fn assert_alive(&mut self, context: &str) {
        if let Some(status) = self.child.try_wait().expect("try_wait") {
            panic!("termoil exited during {context}: {status}");
        }
    }

    fn wait_exit(&mut self, context: &str) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                return status;
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                panic!("termoil did not exit within 10 s after {context}");
            }
            sleep_ms(50);
        }
    }

    fn leave(mut self) -> String {
        let before = self.raw_len();
        self.send(b"q");
        let status = self.wait_exit("q");
        assert!(status.success(), "termoil exit status after q: {status}");
        sleep_ms(300);
        self.raw_since(before)
    }

    fn quit(mut self) -> Metrics {
        self.send(b"QQ");
        let status = self.wait_exit("QQ");
        assert!(status.success(), "termoil exit status: {status}");
        wait_gone(self.server, "server after QQ");
        let metrics = Metrics::read(&self.dir.join("metrics.txt"));
        let _ = fs::remove_dir_all(&self.dir);
        metrics
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if !thread::panicking() {
            return;
        }
        let _ = Command::new(BIN)
            .arg("kill")
            .env("TERMOIL_SOCKET", socket_path(&self.dir))
            .output();
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(self.server) && Instant::now() < deadline {
            sleep_ms(50);
        }
        if alive(self.server) {
            unsafe { libc::kill(self.server as libc::pid_t, libc::SIGKILL) };
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_tool(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).expect("create bin dir");
    let path = bin.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write tool");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod tool");
    path
}

fn socket_path(dir: &Path) -> PathBuf {
    dir.join("sock").join("termoil.sock")
}

fn alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

fn wait_gone(pid: u32, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while alive(pid) {
        assert!(Instant::now() < deadline, "{what} (pid {pid}) still runs");
        sleep_ms(50);
    }
}

fn wait_for_server(client: u32) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(info) = children_of(client)
            .into_iter()
            .find(|c| c.command.contains(" server"))
        {
            return info.pid;
        }
        assert!(
            Instant::now() < deadline,
            "client {client} started no server"
        );
        sleep_ms(50);
    }
}

struct Metrics {
    frames_us: Vec<u64>,
    echoes_us: Vec<(usize, u64)>,
    attention: Vec<(usize, u128)>,
}

impl Metrics {
    fn read(path: &Path) -> Self {
        let text = fs::read_to_string(path).expect("read metrics");
        let mut metrics = Metrics {
            frames_us: Vec::new(),
            echoes_us: Vec::new(),
            attention: Vec::new(),
        };
        for line in text.lines() {
            let parts: Vec<&str> = line.split(' ').collect();
            match parts.as_slice() {
                ["frame_us", v] => metrics.frames_us.push(v.parse().expect("frame_us")),
                ["echo_us", pane, v] => metrics
                    .echoes_us
                    .push((pane.parse().expect("pane"), v.parse().expect("echo_us"))),
                ["attention", pane, ms] => metrics
                    .attention
                    .push((pane.parse().expect("pane"), ms.parse().expect("ms"))),
                _ => panic!("unknown metrics line: {line}"),
            }
        }
        metrics
    }
}

fn percentile_ms(values: &[u64], pct: f64) -> f64 {
    assert!(!values.is_empty(), "no samples");
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let idx = ((sorted.len() as f64 - 1.0) * pct / 100.0).round() as usize;
    sorted[idx] as f64 / 1000.0
}

struct ProcInfo {
    pid: u32,
    zombie: bool,
    command: String,
}

fn processes() -> Vec<(u32, ProcInfo)> {
    let out = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,stat=,command="])
        .output()
        .expect("run ps");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let ppid = fields.next()?.parse().ok()?;
            let stat = fields.next()?;
            let command = fields.collect::<Vec<_>>().join(" ");
            Some((
                ppid,
                ProcInfo {
                    pid,
                    zombie: stat.starts_with('Z'),
                    command,
                },
            ))
        })
        .collect()
}

fn children_of(pid: u32) -> Vec<ProcInfo> {
    processes()
        .into_iter()
        .filter(|(ppid, _)| *ppid == pid)
        .map(|(_, info)| info)
        .collect()
}

fn processes_matching(text: &str) -> Vec<u32> {
    processes()
        .into_iter()
        .filter(|(_, info)| info.command.contains(text) && !info.command.contains("ps -A"))
        .map(|(_, info)| info.pid)
        .collect()
}

fn lingering(patterns: &[&str], within: Duration) -> Vec<u32> {
    let deadline = Instant::now() + within;
    loop {
        let found: Vec<u32> = patterns
            .iter()
            .flat_map(|p| processes_matching(p))
            .collect();
        if found.is_empty() || Instant::now() > deadline {
            return found;
        }
        sleep_ms(200);
    }
}

fn open_fd_count(pid: u32) -> usize {
    let proc_dir = format!("/proc/{pid}/fd");
    if let Ok(entries) = fs::read_dir(&proc_dir) {
        return entries.count();
    }
    let out = Command::new("lsof")
        .args(["-nP", "-a", "-p", &pid.to_string(), "-d", "0-65535"])
        .output()
        .expect("run lsof");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .count()
        .saturating_sub(1)
}

fn rss_kb(pid: u32) -> u64 {
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .expect("run ps rss");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(0)
}

#[test]
#[ignore]
fn s1_throughput() {
    let secs = env_u64("STRESS_SECS", 20);
    let limits = limits();
    let mut h = Harness::start("s1", 50, 200);
    h.spawn_panes(9);

    let marker = "termoil-s1-flood";
    let flood_plain = h.write_script(
        "flood_plain.sh",
        &format!("exec -a {marker} yes '{marker} 0123456789 abcdefghijklmnopqrstuvwxyz'\n"),
    );
    let flood_color = h.write_script(
        "flood_color.sh",
        "i=0\nwhile :; do i=$((i+1)); printf '\\033[3%dm%08d colored line with some text\\033[0m\\n' $((i % 8)) $i; done\n",
    );
    let flood_panes = env_u64("STRESS_FLOOD_PANES", 8) as usize;
    for pane in 1..=flood_panes.min(8) {
        let script = if pane % 2 == 0 {
            &flood_color
        } else {
            &flood_plain
        };
        h.run_in_pane(pane, &format!("bash {}", script.display()));
    }

    let started = Instant::now();
    let grid_until = started + Duration::from_secs(secs / 2);
    while Instant::now() < grid_until {
        h.assert_alive("grid flood");
        sleep_ms(500);
    }
    let rss_mid = rss_kb(h.server());

    h.attach(9);
    sleep_ms(200);
    let type_until = started + Duration::from_secs(secs);
    while Instant::now() < type_until {
        h.send(b"a");
        sleep_ms(100);
    }
    h.send(CTRL_SPACE);
    sleep_ms(200);
    h.assert_alive("typing under load");
    let rss_end = rss_kb(h.server());

    let pid = h.server();
    let dir_name = h.dir.display().to_string();
    let metrics = h.quit();
    let leftovers = lingering(&[marker, &dir_name], Duration::from_secs(5));

    let frame_p95 = percentile_ms(&metrics.frames_us, 95.0);
    let frame_p99 = percentile_ms(&metrics.frames_us, 99.0);
    let typed_pane = 8;
    let echoes: Vec<u64> = metrics
        .echoes_us
        .iter()
        .filter(|(pane, _)| *pane == typed_pane)
        .map(|(_, us)| *us)
        .collect();
    let echo_p95 = percentile_ms(&echoes, 95.0);
    println!(
        "S1 pid={pid} secs={secs} frames={} frame_p50={:.1}ms frame_p95={frame_p95:.1}ms frame_p99={frame_p99:.1}ms echoes={} echo_p50={:.1}ms echo_p95={echo_p95:.1}ms rss_mid={rss_mid}KB rss_end={rss_end}KB",
        metrics.frames_us.len(),
        percentile_ms(&metrics.frames_us, 50.0),
        echoes.len(),
        percentile_ms(&echoes, 50.0),
    );

    assert!(
        leftovers.is_empty(),
        "flood processes left after quit: {leftovers:?}"
    );
    assert!(
        frame_p95 <= limits.frame_p95_ms,
        "frame p95 {frame_p95:.1} ms"
    );
    assert!(
        frame_p99 <= limits.frame_p99_ms,
        "frame p99 {frame_p99:.1} ms"
    );
    assert!(echo_p95 <= limits.echo_p95_ms, "echo p95 {echo_p95:.1} ms");
    assert!(rss_end <= 256 * 1024, "rss {rss_end} KB");
}

#[test]
#[ignore]
fn s3_churn() {
    let cycles = env_u64("STRESS_CYCLES", 100);
    let mut h = Harness::start("s3", 40, 160);
    h.spawn_panes(9);
    sleep_ms(1000);

    let pid = h.server();
    let baseline_fds = open_fd_count(pid);
    let baseline_children = children_of(pid).len();
    assert_eq!(baseline_children, 9, "expected 9 shells at start");

    let sizes: [(u16, u16); 6] = [(40, 160), (3, 10), (10, 40), (60, 220), (6, 20), (24, 80)];
    let arrows: [&[u8]; 4] = [b"\x1b[C", b"\x1b[B", b"\x1b[D", b"\x1b[A"];
    for cycle in 0..cycles as usize {
        h.send(arrows[cycle % arrows.len()]);
        sleep_ms(20);
        h.send(b"xx");
        sleep_ms(30);
        h.send(b"n\r");
        sleep_ms(60);
        h.send(b"rr");
        sleep_ms(60);
        if cycle % 5 == 0 {
            let (rows, cols) = sizes[(cycle / 5) % sizes.len()];
            h.resize(rows, cols);
            sleep_ms(30);
        }
        if cycle % 25 == 0 {
            h.assert_alive(&format!("cycle {cycle}"));
        }
    }
    h.resize(40, 160);
    sleep_ms(1500);
    h.assert_alive("churn end");

    let children = children_of(pid);
    let zombies = children.iter().filter(|c| c.zombie).count();
    let live = children.len() - zombies;
    let fds = open_fd_count(pid);
    println!(
        "S3 cycles={cycles} live_children={live} zombies={zombies} fds_start={baseline_fds} fds_end={fds}"
    );
    h.quit();

    assert_eq!(zombies, 0, "zombie children after churn");
    assert_eq!(live, 9, "live shells after churn");
    assert!(
        fds <= baseline_fds + 3,
        "fd leak: {baseline_fds} at start, {fds} at end"
    );
}

struct DetectCase {
    script: &'static str,
    flagged: bool,
    extra_ms: u128,
}

const STAMP: &str = "STAMP";

const DETECT_CASES: [DetectCase; 14] = [
    DetectCase {
        script: "sleep 2\nSTAMP\nprintf '%s' 'Do you want to proceed? '\nread answer\n",
        flagged: true,
        extra_ms: 0,
    },
    DetectCase {
        script: "sleep 2\nSTAMP\nprintf '%s' 'Overwrite existing file? [Y/n] '\nread answer\n",
        flagged: true,
        extra_ms: 0,
    },
    DetectCase {
        script: "sleep 2\nSTAMP\nprintf '%s' 'Allow? '\nread answer\n",
        flagged: true,
        extra_ms: 0,
    },
    DetectCase {
        script: "sleep 2\nSTAMP\nprintf '%s' ' Esc to cancel'\nread answer\n",
        flagged: true,
        extra_ms: 0,
    },
    DetectCase {
        script: "sleep 2\nSTAMP\nprintf '\\a'\nsleep 600\n",
        flagged: true,
        extra_ms: 0,
    },
    DetectCase {
        script: "sleep 2\nSTAMP\nprintf '\\033]9;Build finished\\033\\\\'\nsleep 600\n",
        flagged: true,
        extra_ms: 0,
    },
    DetectCase {
        script: "sleep 2\nSTAMP\nprintf '\\033]777;notify;Claude;Needs approval\\a'\nsleep 600\n",
        flagged: true,
        extra_ms: 0,
    },
    DetectCase {
        script: "sleep 2\nfor i in $(seq 1 30); do echo \"working $i\"; sleep 0.1; done\nSTAMP\nread answer\n",
        flagged: true,
        extra_ms: 1500,
    },
    DetectCase {
        script: "sleep 2\nprintf 'Do you want to proceed? [y/n] y\\n'\nsleep 0.2\n",
        flagged: false,
        extra_ms: 0,
    },
    DetectCase {
        script: "sleep 2\nfor i in $(seq 1 2000); do echo \"Compiling crate $i of 2000\"; done\nsleep 600\n",
        flagged: false,
        extra_ms: 0,
    },
    DetectCase {
        script: "sleep 2\nprintf '\\033]0;agent title\\a'\nsleep 600\n",
        flagged: false,
        extra_ms: 0,
    },
    DetectCase {
        script: "sleep 2\nprintf '\\033]9;4;1;50\\033\\\\'\nsleep 600\n",
        flagged: false,
        extra_ms: 0,
    },
    DetectCase {
        script: "sleep 2\nfor i in 1 2 3 4 5; do echo \"step $i\"; sleep 0.1; done\nread answer\n",
        flagged: false,
        extra_ms: 0,
    },
    DetectCase {
        script: "sleep 2\nwhile :; do echo 'Are you sure? Do you want to see more? [y/n]'; sleep 0.1; done\n",
        flagged: false,
        extra_ms: 0,
    },
];

#[test]
#[ignore]
fn s4_detection() {
    let limits = limits();
    let mut h = Harness::start("s4", 50, 200);
    h.spawn_panes(DETECT_CASES.len());

    let stamp = "perl -MTime::HiRes=time -e 'printf(\"%d\\n\", time()*1000)'";
    for (i, case) in DETECT_CASES.iter().enumerate() {
        let body = case
            .script
            .replace(STAMP, &format!("{stamp} > {}/printed{i}", h.dir.display()));
        let script = h.write_script(&format!("case{i}.sh"), &body);
        h.run_in_pane(i + 1, &format!("bash {}", script.display()));
    }

    sleep_ms(8000);
    h.assert_alive("detection");
    let dir = h.dir.clone();
    let printed: Vec<Option<u128>> = (0..DETECT_CASES.len())
        .map(|i| {
            fs::read_to_string(dir.join(format!("printed{i}")))
                .ok()
                .map(|t| t.trim().parse().expect("timestamp"))
        })
        .collect();
    let metrics = h.quit();

    for (i, case) in DETECT_CASES.iter().enumerate() {
        let flagged_ms = metrics
            .attention
            .iter()
            .find(|(pane, _)| *pane == i)
            .map(|(_, ms)| *ms);
        if !case.flagged {
            assert!(
                flagged_ms.is_none(),
                "false alert on pane {}: {:?}",
                i + 1,
                case.script
            );
            continue;
        }
        let printed_ms = printed[i].unwrap_or_else(|| panic!("pane {} did not stamp", i + 1));
        let flagged_ms =
            flagged_ms.unwrap_or_else(|| panic!("pane {} not flagged: {:?}", i + 1, case.script));
        let latency = flagged_ms.saturating_sub(printed_ms);
        println!("S4 pane={} flagged_after={latency}ms", i + 1);
        assert!(
            flagged_ms + 50 >= printed_ms,
            "pane {} flagged before its signal",
            i + 1
        );
        assert!(
            latency <= limits.detect_ms + case.extra_ms,
            "pane {} detect {latency} ms",
            i + 1
        );
    }
}

fn grid_visible(screen: &vt100::Screen) -> bool {
    let header = screen.contents_between(0, 0, 0, screen.size().1);
    header.contains("termoil") && header.contains(VERSION)
}

#[test]
#[ignore]
fn s5_attach_fidelity() {
    let (rows, cols) = (40, 120);
    let mut h = Harness::recording("s5a", rows, cols);
    h.spawn_panes(2);
    h.wait_screen("grid", 3000, grid_visible);

    h.send(b"\x1b[200~xxqq\x1b[201~");
    h.wait_screen("paste ignored in grid", 3000, |s| {
        s.contents().contains("Paste ignored")
    });
    h.assert_alive("paste in grid");
    assert!(
        h.screen(|s| s.contents().contains(" 2 panes ")),
        "paste changed the panes"
    );

    h.run_in_pane(1, "seq 1 300");
    h.wait_screen("grid after seq", 3000, grid_visible);
    sleep_ms(300);

    let before = h.raw_len();
    h.attach(1);
    h.wait_screen("attached pane 1", 3000, |s| {
        !grid_visible(s) && s.contents().contains("300") && !s.bracketed_paste()
    });
    let replay = h.raw_since(before);
    assert!(replay.contains("150"), "replay lacks scrollback line 150");
    h.send(b"stty size\r");
    h.wait_screen("full-size pane", 3000, |s| {
        s.contents().contains(&format!("{rows} {cols}"))
    });

    h.send(b"cat -v\r");
    sleep_ms(300);
    h.send(b"\x1b[200~pasted text\x1b[201~\r");
    h.wait_screen("bracketed paste passthrough", 3000, |s| {
        s.contents().contains("^[[200~pasted text^[[201~")
    });
    h.send(b"\x03");
    sleep_ms(200);

    h.send(CTRL_SPACE);
    h.wait_screen("detach", 3000, grid_visible);

    h.attach(2);
    h.wait_screen("attached pane 2", 3000, |s| !grid_visible(s));
    h.send(b"printf '\\033[?2004h\\033[?1h'; echo modes-on; sleep 600\r");
    h.wait_screen("modes on", 3000, |s| {
        s.bracketed_paste() && s.application_cursor() && s.contents().contains("modes-on")
    });

    h.send(CTRL_SPACE);
    h.wait_screen("detach resets modes", 3000, grid_visible);
    let app_cursor = h.screen(|s| s.application_cursor());
    assert!(!app_cursor, "application cursor left on after detach");

    h.attach(2);
    h.wait_screen("replay restores modes", 3000, |s| {
        !grid_visible(s) && s.bracketed_paste() && s.application_cursor()
    });

    h.send(KITTY_CTRL_SPACE);
    h.wait_screen("kitty Ctrl+Space detaches", 3000, grid_visible);
    h.assert_alive("attach fidelity");
    h.quit();
}

#[test]
#[ignore]
fn s5_attached_background() {
    let mut h = Harness::recording("s5b", 40, 120);
    h.spawn_panes(3);
    let drained = h.dir.join("drained");
    h.run_in_pane(
        2,
        &format!(
            "yes \"$(printf %0100d 0)\" | head -c 20000000; touch {}",
            drained.display()
        ),
    );
    h.run_in_pane(
        3,
        "sleep 3; printf '\\033]9;agent three needs you\\033\\\\'; sleep 600",
    );

    let before = h.raw_len();
    let started = Instant::now();
    h.attach(1);
    h.wait_screen("attached pane 1", 3000, |s| !grid_visible(s));
    let deadline = started + Duration::from_secs(30);
    while !drained.exists() {
        assert!(
            Instant::now() < deadline,
            "pane 2 did not drain while attached"
        );
        sleep_ms(100);
    }
    let drain_secs = started.elapsed().as_secs_f64();
    assert!(
        drain_secs < 20.0,
        "20 MB took {drain_secs:.1} s while attached"
    );
    let notify_deadline = Instant::now() + Duration::from_secs(5);
    while !h.raw_since(before).contains("agent three needs you") {
        assert!(
            Instant::now() < notify_deadline,
            "no notification for pane 3 while attached"
        );
        sleep_ms(100);
    }
    let raw = h.raw_since(before);
    assert!(raw.contains("termoil: pane 3"), "notification names pane 3");
    assert!(raw.contains('\x07'), "attached notification rings the bell");

    h.send(b"exit\r");
    h.wait_screen("auto-detach on exit", 5000, |s| {
        grid_visible(s) && s.contents().contains("EXITED 0")
    });
    println!("S5 drained_20MB_while_attached={drain_secs:.1}s");
    h.assert_alive("attached background");
    h.quit();
}

#[test]
#[ignore]
fn s5_focus_events() {
    let mut h = Harness::recording("s5c", 30, 100);
    h.spawn_panes(1);
    let focus = h.dir.join("focus");
    h.attach(1);
    h.wait_screen("attached", 3000, |s| !grid_visible(s));
    h.send(
        format!(
            "printf '\\033[?1004h'; stty raw -echo; dd bs=1 count=6 of={} 2>/dev/null; stty sane\r",
            focus.display()
        )
        .as_bytes(),
    );
    sleep_ms(1000);
    h.send(CTRL_SPACE);
    h.wait_screen("detached", 3000, grid_visible);
    sleep_ms(300);
    h.attach(1);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let got = fs::read(&focus).unwrap_or_default();
        if got.len() >= 6 {
            assert_eq!(got, b"\x1b[O\x1b[I", "focus out then in");
            break;
        }
        assert!(Instant::now() < deadline, "focus events missing: {got:?}");
        sleep_ms(100);
    }
    h.send(CTRL_SPACE);
    h.assert_alive("focus events");
    h.quit();
}

fn read_count(path: &Path) -> u64 {
    for _ in 0..50 {
        if let Some(n) = fs::read_to_string(path)
            .ok()
            .and_then(|t| t.trim().parse().ok())
        {
            return n;
        }
        sleep_ms(10);
    }
    panic!("no count in {}", path.display());
}

#[test]
#[ignore]
fn s6_persistence() {
    use std::os::unix::fs::PermissionsExt;

    let (rows, cols) = (40, 120);
    let bin = env!("CARGO_BIN_EXE_termoil");
    let mut h = Harness::recording("s6", rows, cols);
    h.spawn_panes(2);
    h.wait_screen("grid", 3000, grid_visible);
    let count = h.dir.join("count");
    h.run_in_pane(
        1,
        &format!(
            "i=0; while :; do i=$((i+1)); echo $i > {}; sleep 0.05; done",
            count.display()
        ),
    );
    h.run_in_pane(2, "sleep 2; printf '\\033]9;done while away\\033\\\\'");
    h.send(b",keeper\r");
    h.wait_screen("renamed", 3000, |s| s.contents().contains("keeper"));

    let server = h.server();
    let dir = h.dir.clone();
    let message = h.leave();
    assert!(
        message.contains("termoil keeps 2 panes running"),
        "leave message: {message:?}"
    );
    assert!(alive(server), "server stopped when the UI left");
    let before = read_count(&count);
    sleep_ms(1000);
    let after = read_count(&count);
    assert!(
        after > before,
        "pane 1 stopped with no UI open: {before} -> {after}"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !fs::read_to_string(dir.join("metrics.txt"))
        .unwrap_or_default()
        .lines()
        .any(|l| l.starts_with("attention 1 "))
    {
        assert!(
            Instant::now() < deadline,
            "pane 2 was not flagged with no UI open"
        );
        sleep_ms(100);
    }

    let mut h = Harness::open(dir.clone(), rows, cols, true, Some(server), &dir, None);
    (h.panes, h.selected) = (2, 1);
    h.wait_screen("grid after reconnect", 3000, |s| {
        grid_visible(s) && s.contents().contains("keeper") && s.contents().contains(" 2 panes ")
    });
    h.run_in_pane(2, "echo persisted-$((6*7))");
    h.child.kill().expect("kill client");
    let _ = h.child.wait();
    sleep_ms(500);
    assert!(alive(server), "server stopped when its client was killed");

    let work = dir.join("work");
    fs::create_dir_all(&work).expect("create work dir");
    let mut h = Harness::open(dir.clone(), rows, cols, true, Some(server), &work, None);
    (h.panes, h.selected) = (2, 1);
    h.wait_screen("grid after client crash", 3000, grid_visible);
    h.spawn_panes(1);
    let pane_pwd = dir.join("pane3-pwd");
    h.run_in_pane(3, &format!("pwd -P > {}", pane_pwd.display()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while fs::read_to_string(&pane_pwd).unwrap_or_default().is_empty() {
        assert!(Instant::now() < deadline, "pane 3 wrote no pwd");
        sleep_ms(100);
    }
    assert_eq!(
        fs::read_to_string(&pane_pwd).expect("pane 3 pwd").trim(),
        fs::canonicalize(&work)
            .expect("canonical work")
            .to_string_lossy(),
        "a new pane must start where termoil was opened"
    );
    h.attach(2);
    h.wait_screen("pane 2 kept its output", 3000, |s| {
        !grid_visible(s) && s.contents().contains("persisted-42")
    });
    h.send(format!("{bin}; echo nested-exit-$?\r").as_bytes());
    h.wait_screen("nested termoil refused", 3000, |s| {
        s.contents().contains("termoil already runs this pane")
            && s.contents().contains("nested-exit-1")
    });
    h.send(CTRL_SPACE);
    h.wait_screen("detach", 3000, grid_visible);

    let mut second = h.another_client(rows, cols);
    (second.panes, second.selected) = (3, 1);
    second.wait_screen("second terminal shows the grid", 3000, grid_visible);
    let status = h.wait_exit("takeover");
    assert!(status.success(), "first client exit status: {status}");
    sleep_ms(300);
    assert!(
        h.raw_since(0)
            .contains("termoil was opened in another terminal."),
        "first client got no takeover message"
    );

    let out = Command::new(bin)
        .arg("kill")
        .env("TERMOIL_SOCKET", socket_path(&dir))
        .output()
        .expect("run termoil kill");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && text.contains("Stopped termoil and 3 running panes."),
        "termoil kill printed {text:?}"
    );
    let status = second.wait_exit("termoil kill");
    assert!(status.success(), "second client exit status: {status}");
    sleep_ms(300);
    assert!(
        second
            .raw_since(0)
            .contains("termoil was stopped by termoil kill."),
        "second client got no kill message"
    );
    wait_gone(server, "server after termoil kill");
    let last = read_count(&count);
    sleep_ms(500);
    assert_eq!(read_count(&count), last, "pane 1 runs after termoil kill");
    assert!(!socket_path(&dir).exists(), "socket left behind");

    let out = Command::new(bin)
        .arg("kill")
        .env("TERMOIL_SOCKET", socket_path(&dir))
        .output()
        .expect("run termoil kill again");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("termoil is not running."),
        "second kill"
    );

    let open_dir = dir.join("open");
    fs::create_dir_all(&open_dir).expect("create open dir");
    fs::set_permissions(&open_dir, fs::Permissions::from_mode(0o755)).expect("chmod");
    let out = Command::new(bin)
        .arg("kill")
        .env("TERMOIL_SOCKET", open_dir.join("s.sock"))
        .output()
        .expect("run termoil kill with an open dir");
    assert!(
        !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("mode 700"),
        "socket in a shared directory was accepted"
    );
    println!("S6 persistence ok: leave, flag with no UI, client kill, new pane in client cwd, takeover, nested guard, termoil kill");
    let _ = fs::remove_dir_all(&dir);
}

fn pty_masters(pid: u32) -> usize {
    if let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) {
        return entries
            .filter_map(|e| fs::read_link(e.ok()?.path()).ok())
            .filter(|target| target.to_string_lossy().contains("ptmx"))
            .count();
    }
    let out = Command::new("lsof")
        .args(["-nP", "-a", "-p", &pid.to_string(), "-d", "0-65535"])
        .output()
        .expect("run lsof");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.contains("ptmx"))
        .count()
}

fn assert_no_masters(server: u32, count: usize, context: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let shells = loop {
        let shells: Vec<u32> = children_of(server)
            .into_iter()
            .filter(|c| !c.zombie && c.command.contains("bash"))
            .map(|c| c.pid)
            .collect();
        if shells.len() == count {
            break shells;
        }
        assert!(
            Instant::now() < deadline,
            "{context}: server has {} pane shells, expected {count}",
            shells.len()
        );
        sleep_ms(100);
    };
    for pid in shells {
        assert_eq!(
            pty_masters(pid),
            0,
            "{context}: pane shell {pid} holds a PTY master"
        );
    }
}

fn wait_text(path: &Path, within_ms: u64, done: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + Duration::from_millis(within_ms);
    loop {
        let text = fs::read_to_string(path).unwrap_or_default();
        if done(&text) {
            return text;
        }
        assert!(
            Instant::now() < deadline,
            "{}: got {} bytes",
            path.display(),
            text.len()
        );
        sleep_ms(100);
    }
}

fn alerts_at_boundaries(raw: &[u8]) -> usize {
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Ground,
        Escape,
        Csi,
        Osc,
    }
    let marker = b"\x1b]9;termoil: pane";
    let mut state = State::Ground;
    let mut utf8_left = 0u8;
    let mut seen = 0;
    for (i, &byte) in raw.iter().enumerate() {
        if raw[i..].starts_with(marker) {
            assert!(
                state == State::Ground && utf8_left == 0,
                "alert at byte {i} splits a sequence after {:?}",
                String::from_utf8_lossy(&raw[i.saturating_sub(40)..i])
            );
            seen += 1;
        }
        state = match (state, byte) {
            (_, 0x1b) => State::Escape,
            (State::Ground, _) => {
                utf8_left = match byte {
                    0x80..=0xbf => utf8_left.saturating_sub(1),
                    0xc0..=0xdf => 1,
                    0xe0..=0xef => 2,
                    0xf0..=0xf7 => 3,
                    _ => 0,
                };
                State::Ground
            }
            (State::Escape, b'[') => State::Csi,
            (State::Escape, b']') => State::Osc,
            (State::Escape, _) => State::Ground,
            (State::Csi, 0x40..=0x7e) => State::Ground,
            (State::Csi, _) => State::Csi,
            (State::Osc, 0x07) => State::Ground,
            (State::Osc, _) => State::Osc,
        };
    }
    seen
}

#[test]
#[ignore]
fn s7_pane_environment() {
    let bin = env!("CARGO_BIN_EXE_termoil");
    let mut h = Harness::recording("s7", 40, 120);
    h.spawn_panes(3);
    h.wait_screen("grid", 3000, grid_visible);
    let server = h.server();
    assert_no_masters(server, 3, "3 panes");
    h.send(b"xx");
    h.panes -= 1;
    assert_no_masters(server, 2, "after close");
    h.spawn_panes(1);
    h.send(b"rr");
    sleep_ms(500);
    assert_no_masters(server, 3, "after restart");

    let pipe = h.dir.join("pipe");
    h.run_in_pane(
        1,
        &format!(
            "(yes | head -1 >/dev/null; echo ${{PIPESTATUS[0]}}) > {}",
            pipe.display()
        ),
    );
    let status = wait_text(&pipe, 5000, |t| t.ends_with('\n'));
    assert_eq!(status.trim(), "141", "yes did not die of SIGPIPE");

    let paste_out = h.dir.join("paste.out");
    h.attach(1);
    h.wait_screen("attached pane 1", 3000, |s| !grid_visible(s));
    h.send(format!("sleep 6; cat > {}\r", paste_out.display()).as_bytes());
    sleep_ms(300);
    let body: String = (0..3000)
        .map(|i| format!("{i:05} {}\n", "x".repeat(93)))
        .collect();
    let expected = format!("{body}after-paste\n");
    let started = Instant::now();
    h.send(body.as_bytes());
    h.send(b"after-paste\n\x04");
    h.send(CTRL_SPACE);
    h.wait_screen("grid during a paste into a busy pane", 2000, grid_visible);
    let grid_ms = started.elapsed().as_millis();
    assert!(grid_ms < 2000, "grid took {grid_ms} ms during a paste");
    wait_text(&paste_out, 15000, |t| t.len() >= expected.len());
    let got = fs::read_to_string(&paste_out).expect("read paste output");
    assert!(
        got == expected,
        "paste output differs: {} bytes, expected {}",
        got.len(),
        expected.len()
    );

    let kill_out = h.dir.join("kill.txt");
    h.run_in_pane(
        2,
        &format!(
            "{bin} kill > {out} 2>&1; echo exit=$? >> {out}",
            out = kill_out.display()
        ),
    );
    let text = wait_text(&kill_out, 5000, |t| t.contains("exit="));
    assert!(
        text.contains("does not run inside a termoil pane") && text.contains("exit=1"),
        "termoil kill inside a pane printed {text:?}"
    );
    assert!(
        alive(server),
        "termoil kill inside a pane stopped the server"
    );

    h.run_in_pane(3, "sleep 3; printf '\\033]9;s7-alert\\033\\\\'; sleep 600");
    let before = h.raw_len();
    h.attach(1);
    h.wait_screen("attached pane 1 for the flood", 3000, |s| !grid_visible(s));
    h.send(
        b"end=$((SECONDS+6)); i=0; while [ $SECONDS -lt $end ]; do i=$((i+1)); printf '\\303\\251\\342\\202\\254\\360\\237\\230\\200 line %d \\033]0;t%d\\007\\n' $i $i; done; echo flood-done\r",
    );
    h.wait_screen("flood ends", 15000, |s| s.contents().contains("flood-done"));
    sleep_ms(300);
    let raw = h.recorder().lock().expect("recorder lock").raw[before..].to_vec();
    let alerts = alerts_at_boundaries(&raw);
    assert!(alerts >= 1, "no alert for pane 3 during the flood");
    assert!(
        !String::from_utf8_lossy(&raw).contains('\u{FFFD}'),
        "attached output has broken UTF-8"
    );
    h.send(CTRL_SPACE);
    h.wait_screen("detach after flood", 3000, grid_visible);
    println!(
        "S7 pane environment ok: no PTY master leak, SIGPIPE default, grid in {grid_ms} ms during a {} KB paste, kill guard, {alerts} alert(s) at boundaries",
        body.len() / 1000
    );
    h.assert_alive("pane environment");
    h.quit();
}

const BIN: &str = env!("CARGO_BIN_EXE_termoil");

fn status(dir: &Path) -> serde_json::Value {
    let out = Command::new(BIN)
        .args(["status", "--json"])
        .env("HOME", dir)
        .env("TERMOIL_SOCKET", socket_path(dir))
        .output()
        .expect("run termoil status");
    serde_json::from_slice(&out.stdout).expect("status json")
}

fn pane_field(status: &serde_json::Value, pane: usize, key: &str) -> serde_json::Value {
    status["panes"][pane - 1][key].clone()
}

fn wait_status(
    dir: &Path,
    what: &str,
    within_ms: u64,
    check: impl Fn(&serde_json::Value) -> bool,
) -> u128 {
    let started = Instant::now();
    let deadline = started + Duration::from_millis(within_ms);
    loop {
        let status = status(dir);
        if check(&status) {
            return started.elapsed().as_millis();
        }
        assert!(Instant::now() < deadline, "{what}: status was {status}");
        sleep_ms(20);
    }
}

fn hook(dir: &Path, pane: u64, agent: &str, event: &str, input: &str) -> u128 {
    let started = Instant::now();
    let mut child = Command::new(BIN)
        .args(["notify", agent, event])
        .env("TERMOIL_PANE", pane.to_string())
        .env("TERMOIL_SOCKET", socket_path(dir))
        .stdin(Stdio::piped())
        .spawn()
        .expect("run termoil notify");
    child
        .stdin
        .take()
        .expect("notify stdin")
        .write_all(input.as_bytes())
        .expect("write hook input");
    let status = child.wait().expect("wait notify");
    assert!(status.success(), "notify exit status {status}");
    started.elapsed().as_millis()
}

fn send_frame(dir: &Path, tag: u8, payload: &[u8]) {
    let mut stream =
        std::os::unix::net::UnixStream::connect(socket_path(dir)).expect("connect socket");
    let mut frame = vec![tag];
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    stream.write_all(&frame).expect("write frame");
}

#[test]
#[ignore]
fn s8_hooks() {
    let mut h = Harness::recording("s8", 40, 120);
    let dir = h.dir.clone();
    h.spawn_panes(3);
    h.wait_screen("grid", 3000, grid_visible);
    let ids: Vec<u64> = (1..=3)
        .map(|p| {
            pane_field(&status(&dir), p, "id")
                .as_u64()
                .expect("pane id")
        })
        .collect();
    h.run_in_pane(1, "sleep 600");
    h.run_in_pane(2, "sleep 600");

    let before = h.raw_len();
    let mut notify_ms = vec![
        hook(
            &dir,
            ids[0],
            "claude",
            "SessionStart",
            r#"{"session_id":"s1","cwd":"/tmp/s8","source":"startup"}"#,
        ),
        hook(
            &dir,
            ids[0],
            "claude",
            "UserPromptSubmit",
            r#"{"session_id":"s1","prompt":"go"}"#,
        ),
    ];
    let started = Instant::now();
    notify_ms.push(hook(
        &dir,
        ids[0],
        "claude",
        "PermissionRequest",
        r#"{"session_id":"s1","tool_name":"Bash"}"#,
    ));
    wait_status(&dir, "permission flag", 1000, |s| {
        pane_field(s, 1, "state") == "needs_you" && pane_field(s, 1, "attention") == true
    });
    let flag_ms = started.elapsed().as_millis();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !h.raw_since(before).contains("needs permission") {
        assert!(
            Instant::now() < deadline,
            "no terminal alert for the permission request"
        );
        sleep_ms(20);
    }
    let raw = h.raw_since(before);
    assert!(
        raw.contains("termoil: pane 1 ("),
        "alert names pane 1: {raw:?}"
    );
    let s = status(&dir);
    assert_eq!(pane_field(&s, 1, "agent"), "claude");
    assert_eq!(pane_field(&s, 1, "session"), "s1");
    assert_eq!(pane_field(&s, 1, "reason"), "permission");

    h.attach(1);
    h.wait_screen("attached to look", 3000, |s| !grid_visible(s));
    wait_status(&dir, "no flag on the watched pane", 1000, |s| {
        pane_field(s, 1, "attention") == false
    });
    h.send(b"\x1b[O\x1b[I\x1b[<35;10;5M");
    sleep_ms(200);
    h.send(CTRL_SPACE);
    h.wait_screen("back without an answer", 3000, grid_visible);
    wait_status(&dir, "unanswered prompt flagged again", 1000, |s| {
        pane_field(s, 1, "state") == "needs_you" && pane_field(s, 1, "attention") == true
    });

    h.attach(1);
    h.wait_screen("attached to the agent", 3000, |s| !grid_visible(s));
    h.send(b"y");
    sleep_ms(200);
    h.send(CTRL_SPACE);
    h.wait_screen("back to grid", 3000, grid_visible);
    wait_status(&dir, "answer clears the flag", 1000, |s| {
        pane_field(s, 1, "attention") == false && pane_field(s, 1, "state") != "needs_you"
    });

    let before = h.raw_len();
    notify_ms.push(hook(
        &dir,
        ids[0],
        "claude",
        "Stop",
        r#"{"session_id":"s1"}"#,
    ));
    wait_status(&dir, "turn end flag", 1000, |s| {
        pane_field(s, 1, "state") == "done"
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while !h.raw_since(before).contains("finished") {
        assert!(
            Instant::now() < deadline,
            "no terminal alert for the finished turn"
        );
        sleep_ms(20);
    }
    h.attach(1);
    h.wait_screen("seen", 3000, |s| !grid_visible(s));
    h.send(CTRL_SPACE);
    h.wait_screen("back", 3000, grid_visible);
    wait_status(&dir, "seen turn is idle", 1000, |s| {
        pane_field(s, 1, "state") == "idle" && pane_field(s, 1, "attention") == false
    });

    let old = format!(
        r#"{{"pane":{},"agent":"claude","event":"PermissionRequest","at_ms":1,"session":"s1"}}"#,
        ids[0]
    );
    send_frame(&dir, 5, old.as_bytes());
    send_frame(&dir, 5, b"not json");
    hook(
        &dir,
        ids[0],
        "claude",
        "UserPromptSubmit",
        r#"{"session_id":"s1"}"#,
    );
    hook(
        &dir,
        ids[0],
        "claude",
        "SessionStart",
        r#"{"session_id":"nested"}"#,
    );
    hook(
        &dir,
        ids[0],
        "claude",
        "PermissionRequest",
        r#"{"session_id":"nested"}"#,
    );
    sleep_ms(300);
    let s = status(&dir);
    assert_eq!(
        pane_field(&s, 1, "attention"),
        false,
        "old or nested event flagged pane 1: {s}"
    );
    assert_eq!(pane_field(&s, 1, "session"), "s1");

    hook(
        &dir,
        ids[1],
        "claude",
        "SessionStart",
        r#"{"session_id":"crash"}"#,
    );
    hook(
        &dir,
        ids[1],
        "claude",
        "UserPromptSubmit",
        r#"{"session_id":"crash"}"#,
    );
    wait_status(&dir, "pane 2 hooked", 1000, |s| {
        pane_field(s, 2, "agent") == "claude"
    });
    h.attach(2);
    h.wait_screen("attached pane 2", 3000, |s| !grid_visible(s));
    h.send(b"\x03");
    sleep_ms(300);
    h.send(CTRL_SPACE);
    h.wait_screen("back", 3000, grid_visible);
    wait_status(&dir, "agent gone without SessionEnd", 2000, |s| {
        pane_field(s, 2, "agent").is_null()
    });

    let prompt = "sleep 1; printf 'Allow command? [y/n] '; sleep 600";
    hook(
        &dir,
        ids[2],
        "codex",
        "SessionStart",
        r#"{"session_id":"cx"}"#,
    );
    h.run_in_pane(3, &format!("sh -c \"{prompt}\""));
    hook(
        &dir,
        ids[2],
        "codex",
        "UserPromptSubmit",
        r#"{"session_id":"cx"}"#,
    );
    wait_status(&dir, "codex prompt from the screen", 4000, |s| {
        pane_field(s, 3, "agent") == "codex" && pane_field(s, 3, "attention") == true
    });
    h.run_in_pane(2, &format!("sh -c \"{prompt}\""));
    hook(
        &dir,
        ids[1],
        "claude",
        "UserPromptSubmit",
        r#"{"session_id":"c2"}"#,
    );
    sleep_ms(2500);
    let s = status(&dir);
    assert_eq!(pane_field(&s, 2, "agent"), "claude");
    assert_eq!(
        pane_field(&s, 2, "attention"),
        false,
        "claude pane flagged from the screen: {s}"
    );

    let pty = openpty(None, None).expect("openpty");
    let started = Instant::now();
    let out = Command::new(BIN)
        .args(["notify", "claude", "Stop"])
        .env("TERMOIL_PANE", ids[0].to_string())
        .env("TERMOIL_SOCKET", socket_path(&dir))
        .stdin(Stdio::from(pty.slave))
        .output()
        .expect("notify with a terminal");
    let tty_ms = started.elapsed().as_millis();
    assert!(
        out.status.success() && tty_ms < 300,
        "notify with a terminal took {tty_ms} ms"
    );
    let _busy = std::os::unix::net::UnixListener::bind(dir.join("busy.sock")).expect("bind busy");
    for sock in [dir.join("nope.sock"), dir.join("busy.sock")] {
        let started = Instant::now();
        let out = Command::new(BIN)
            .args(["notify", "claude", "Stop"])
            .env("TERMOIL_PANE", "1")
            .env("TERMOIL_SOCKET", &sock)
            .stdin(Stdio::null())
            .output()
            .expect("notify a missing server");
        let ms = started.elapsed().as_millis();
        assert!(
            out.status.success() && ms < 300,
            "{}: {ms} ms",
            sock.display()
        );
    }
    let out = Command::new(BIN)
        .args(["notify", "claude", "Stop"])
        .env_remove("TERMOIL_PANE")
        .env("TERMOIL_SOCKET", dir.join("nope.sock"))
        .output()
        .expect("notify outside termoil");
    assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());

    let server = h.server();
    let _ = h.leave();
    let started = Instant::now();
    hook(
        &dir,
        ids[0],
        "claude",
        "UserPromptSubmit",
        r#"{"session_id":"s1"}"#,
    );
    hook(
        &dir,
        ids[0],
        "claude",
        "PermissionRequest",
        r#"{"session_id":"s1","tool_name":"Edit"}"#,
    );
    wait_status(&dir, "flag with no client", 1000, |s| {
        pane_field(s, 1, "state") == "needs_you"
    });
    let no_client_ms = started.elapsed().as_millis();
    if cfg!(target_os = "macos") {
        let log = dir.join("osascript.log");
        let deadline = Instant::now() + Duration::from_secs(3);
        while !fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("needs permission")
        {
            assert!(
                Instant::now() < deadline,
                "no system notification with no client"
            );
            sleep_ms(50);
        }
    }
    let events =
        fs::read_to_string(dir.join(".local/state/termoil/events.jsonl")).expect("event log");
    assert!(events.contains(r#""kind":"alert""#) && events.contains(r#""cause":"seen""#));
    let stats = Command::new(BIN)
        .arg("stats")
        .env("HOME", &dir)
        .output()
        .expect("stats");
    assert!(String::from_utf8_lossy(&stats.stdout).contains("Median wait for you"));

    let mut h = Harness::open(dir.clone(), 40, 120, true, Some(server), &dir, None);
    (h.panes, h.selected) = (3, 0);
    h.wait_screen("grid after reconnect", 3000, grid_visible);
    let max_notify = notify_ms.iter().max().copied().unwrap_or(0);
    println!(
        "S8 hooks ok: notify <= {max_notify} ms, permission flagged in {flag_ms} ms, {no_client_ms} ms with no client, notify with a tty {tty_ms} ms"
    );
    assert!(max_notify < 200, "notify took {max_notify} ms");
    h.assert_alive("hooks");
    h.quit();
}

#[test]
#[ignore]
fn s8_setup() {
    use std::os::unix::fs::symlink;
    let dir = std::env::temp_dir().join(format!("termoil-stress-s8s-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for sub in [".claude", ".codex", "dotfiles", "sock"] {
        fs::create_dir_all(dir.join(sub)).expect("create dirs");
    }
    let claude = dir.join("dotfiles/claude.json");
    let original = r#"{"model": "x", "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "afplay a.aiff"}]}]}}"#;
    fs::write(&claude, original).expect("write claude settings");
    symlink(&claude, dir.join(".claude/settings.json")).expect("symlink settings");
    let codex = dir.join(".codex/hooks.json");
    fs::write(&codex, "{ not json").expect("write codex hooks");
    let run = |args: &[&str]| {
        let out = Command::new(BIN)
            .args(args)
            .env("HOME", &dir)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .env("TERMOIL_SOCKET", dir.join("sock/t.sock"))
            .stdin(Stdio::null())
            .output()
            .expect("run termoil");
        assert!(
            out.status.success(),
            "termoil {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let json = |path: &Path| -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(path).expect("read json")).expect("parse json")
    };

    let out = run(&["setup", "--yes"]);
    assert!(out.contains("is not valid JSON"), "setup output: {out}");
    assert_eq!(fs::read_to_string(&codex).expect("codex"), "{ not json");
    assert!(fs::symlink_metadata(dir.join(".claude/settings.json"))
        .expect("link")
        .file_type()
        .is_symlink());
    let doc = json(&claude);
    assert_eq!(
        doc["hooks"]["Stop"][0]["hooks"][0]["command"],
        "afplay a.aiff"
    );
    assert_eq!(doc["hooks"].as_object().expect("hooks").len(), 8);
    assert!(fs::read_dir(dir.join("dotfiles"))
        .expect("dotfiles")
        .any(|e| e
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .ends_with(".bak")));
    let once = fs::read_to_string(&claude).expect("claude");
    let out = run(&["setup", "--yes"]);
    assert_eq!(
        fs::read_to_string(&claude).expect("claude"),
        once,
        "second setup changed the file: {out}"
    );

    fs::write(&codex, "{}").expect("fix codex");
    let out = run(&["setup", "--yes"]);
    assert!(out.contains("/hooks"), "setup output: {out}");
    assert_eq!(
        json(&codex)["hooks"]
            .as_object()
            .expect("codex hooks")
            .len(),
        5
    );
    let doctor = run(&["doctor"]);
    assert!(
        doctor.contains("ok   claude hooks")
            && doctor.contains("ok   codex hooks")
            && doctor.contains("warn socket:"),
        "doctor: {doctor}"
    );

    run(&["setup", "--uninstall", "--yes"]);
    assert_eq!(
        json(&claude),
        serde_json::from_str::<serde_json::Value>(original).expect("original")
    );
    assert_eq!(json(&codex), serde_json::json!({}));
    println!(
        "S8 setup ok: symlinked settings, malformed file refused, idempotent, doctor, uninstall"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
#[ignore]
fn s8_restore() {
    let mut h = Harness::recording("s8r", 40, 120);
    let dir = h.dir.clone();
    for (agent, session) in [("claude", "abc-123"), ("codex", "cdx-9")] {
        write_tool(
            &dir,
            agent,
            &format!(
                "echo \"$(pwd -P) $*\" >> \"$HOME/{agent}.args\"\n[ \"$1\" = resume ] || printf '{{\"session_id\":\"{session}\",\"cwd\":\"%s/sub\"}}' \"$PWD\" | {BIN} notify {agent} SessionStart\nexec sleep 600\n"
            ),
        );
    }
    let proj = dir.join("proj");
    let gone = dir.join("gone");
    fs::create_dir_all(&proj).expect("create proj");
    fs::create_dir_all(&gone).expect("create gone");
    h.spawn_panes(3);
    h.wait_screen("grid", 3000, grid_visible);
    h.run_in_pane(1, &format!("cd {} && claude", proj.display()));
    h.run_in_pane(2, &format!("cd {} && codex", gone.display()));
    h.run_in_pane(3, &format!("cd {}", proj.display()));
    h.send(b",plain\r");
    wait_status(&dir, "agents bound", 3000, |s| {
        pane_field(s, 1, "session") == "abc-123" && pane_field(s, 2, "session") == "cdx-9"
    });
    sleep_ms(1500);

    let out = Command::new(BIN)
        .arg("kill")
        .env("TERMOIL_SOCKET", socket_path(&dir))
        .output()
        .expect("termoil kill");
    assert!(out.status.success());
    let _ = h.wait_exit("termoil kill");
    wait_gone(h.server(), "server after kill");
    let saved = fs::read_to_string(dir.join(".local/state/termoil/termoil.session.json"))
        .expect("session file");
    assert!(
        saved.contains("abc-123") && saved.contains("cdx-9") && saved.contains("plain"),
        "{saved}"
    );
    fs::remove_dir_all(&gone).expect("remove gone");
    let session_file = dir.join(".local/state/termoil/termoil.session.json");
    let out = Command::new(BIN)
        .env("HOME", &dir)
        .env("TERMOIL_SOCKET", socket_path(&dir))
        .stdin(Stdio::null())
        .output()
        .expect("termoil without a terminal");
    assert!(!out.status.success(), "termoil ran without a terminal");
    let deadline = Instant::now() + Duration::from_secs(15);
    while std::os::unix::net::UnixStream::connect(socket_path(&dir)).is_ok() {
        assert!(
            Instant::now() < deadline,
            "server started without a terminal still runs"
        );
        sleep_ms(100);
    }
    let kept = fs::read_to_string(&session_file).expect("session file");
    assert!(
        kept.contains("abc-123"),
        "termoil without a terminal lost the session: {kept}"
    );
    fs::write(
        dir.join(".bashrc"),
        "sleep 1\nwhile read -t 1 -r line; do :; done\n",
    )
    .expect("write bashrc");

    let mut h = Harness::open(dir.clone(), 40, 120, true, None, &dir, Some(b"y\r"));
    h.panes = 3;
    h.wait_screen("restored grid", 5000, |s| {
        grid_visible(s) && s.contents().contains(" 3 panes ")
    });
    assert!(
        h.raw_since(0)
            .contains("termoil stopped with 3 panes, 2 agents. Restore them?"),
        "no restore question"
    );
    let canon = |p: &Path| {
        fs::canonicalize(p)
            .expect("canonical")
            .display()
            .to_string()
    };
    let claude_args = wait_text(&dir.join("claude.args"), 5000, |t| t.lines().count() >= 2);
    assert_eq!(
        claude_args.lines().nth(1),
        Some(format!("{} -r abc-123", canon(&proj)).as_str())
    );
    let codex_args = wait_text(&dir.join("codex.args"), 5000, |t| t.lines().count() >= 2);
    assert_eq!(
        codex_args.lines().nth(1),
        Some(format!("{} resume cdx-9", canon(&dir)).as_str())
    );
    wait_status(&dir, "restored claude bound", 5000, |s| {
        pane_field(s, 1, "agent") == "claude"
    });
    assert_eq!(pane_field(&status(&dir), 3, "name"), "plain");
    sleep_ms(2000);
    let resaved = fs::read_to_string(&session_file).expect("session file");
    assert!(
        resaved.contains("cdx-9"),
        "restore dropped a session the agent has not reported yet: {resaved}"
    );
    println!("S8 restore ok: claude -r and codex resume in the start directories after a slow shell startup, missing directory falls back to HOME, names kept, sessions kept until agents report, no-terminal start keeps the session");
    h.assert_alive("restore");
    h.quit();
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.email=s9@example.com",
            "-c",
            "user.name=s9",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn canon(path: &Path) -> String {
    fs::canonicalize(path)
        .expect("canonical path")
        .display()
        .to_string()
}

fn open_dialog(h: &mut Harness) {
    h.send(b"n");
    h.wait_screen("new pane dialog", 3000, |s| {
        s.contents().contains("New pane")
    });
}

fn type_keys(h: &mut Harness, keys: &[&[u8]]) {
    for key in keys {
        h.send(key);
        sleep_ms(60);
    }
}

#[test]
#[ignore]
fn s9_workflow() {
    let mut h = Harness::recording("s9", 40, 160);
    let dir = h.dir.clone();
    let repo = dir.join("repo");
    fs::create_dir_all(repo.join(".termoil")).expect("create repo");
    fs::write(repo.join("README.md"), "s9\n").expect("write readme");
    let setup = repo.join(".termoil/setup");
    fs::write(&setup, "#!/bin/sh\npwd -P >> \"$HOME/setup.log\"\n").expect("write setup");
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&setup, fs::Permissions::from_mode(0o755)).expect("chmod setup");
    }
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    write_tool(
        &dir,
        "claude",
        "echo \"$(pwd -P) $*\" >> \"$HOME/claude.args\"\nexec sleep 600\n",
    );
    let repo_text = repo.display().to_string();
    h.wait_screen("grid", 3000, grid_visible);

    open_dialog(&mut h);
    type_keys(&mut h, &[b"\t\x15/nonexistent/s9\r"]);
    h.wait_screen("missing directory", 3000, |s| {
        s.contents().contains("is not a directory")
    });
    type_keys(&mut h, &[b"\x15", repo_text.as_bytes(), b"\tbad..name\r"]);
    h.wait_screen("bad branch", 3000, |s| {
        s.contents().contains("is not a valid branch name")
    });
    h.send(b"\x1b");
    h.wait_screen("dialog closed", 3000, |s| {
        !s.contents().contains("New pane")
    });

    let wt1 = dir.join("repo-feat-s9-one");
    open_dialog(&mut h);
    type_keys(
        &mut h,
        &[
            b"\x1b[C",
            b"\t\x15",
            repo_text.as_bytes(),
            b"\tfeat/s9-one\tfix it's bug\tauth",
        ],
    );
    h.wait_screen("worktree preview", 3000, |s| {
        s.contents().contains("repo-feat-s9-one")
    });
    h.send(b"\r");
    h.wait_screen("setup question", 10000, |s| {
        s.contents().contains("run .termoil/setup")
    });
    assert!(wt1.is_dir(), "worktree was not created");
    h.send(b"y");
    let args = wait_text(&dir.join("claude.args"), 10000, |t| t.lines().count() >= 1);
    let line = args.lines().next().expect("claude args");
    let prefix = format!("{} --session-id ", canon(&wt1));
    assert!(
        line.starts_with(&prefix) && line.ends_with(" fix it's bug"),
        "{line}"
    );
    let session = line[prefix.len()..].split(' ').next().expect("session");
    assert_eq!(session.len(), 36, "{line}");
    let setup_log = wait_text(&dir.join("setup.log"), 5000, |t| t.lines().count() >= 1);
    assert_eq!(setup_log.lines().next(), Some(canon(&wt1).as_str()));
    wait_status(&dir, "worktree pane", 5000, |s| {
        pane_field(s, 1, "branch") == "feat/s9-one"
    });
    let s = status(&dir);
    assert_eq!(pane_field(&s, 1, "name"), "auth");
    assert_eq!(
        pane_field(&s, 1, "worktree")
            .as_str()
            .map(|p| canon(Path::new(p))),
        Some(canon(&wt1))
    );

    let wt2 = dir.join("repo-feat-s9-two");
    open_dialog(&mut h);
    type_keys(
        &mut h,
        &[b"\t\x15", repo_text.as_bytes(), b"\tfeat/s9-two\r"],
    );
    let args = wait_text(&dir.join("claude.args"), 10000, |t| t.lines().count() >= 2);
    let line = args.lines().nth(1).expect("second claude");
    let prefix = format!("{} --session-id ", canon(&wt2));
    assert!(
        line.starts_with(&prefix) && line.len() == prefix.len() + 36,
        "{line}"
    );
    wait_text(&dir.join("setup.log"), 5000, |t| t.lines().count() >= 2);
    assert!(
        !h.screen(|s| s.contents().contains("run .termoil/setup")),
        "trusted setup asked again"
    );

    fs::write(&setup, "#!/bin/sh\necho changed >> \"$HOME/setup.log\"\n").expect("change setup");
    git(&repo, &["commit", "-qam", "change setup"]);
    let wt3 = dir.join("repo-feat-s9-three");
    open_dialog(&mut h);
    type_keys(
        &mut h,
        &[b"\t\x15", repo_text.as_bytes(), b"\tfeat/s9-three\r"],
    );
    h.wait_screen("changed setup asks again", 10000, |s| {
        s.contents().contains("run .termoil/setup")
    });
    h.send(b"\x1b");
    wait_text(&dir.join("claude.args"), 10000, |t| t.lines().count() >= 3);
    sleep_ms(500);
    assert_eq!(
        fs::read_to_string(dir.join("setup.log"))
            .expect("setup log")
            .lines()
            .count(),
        2,
        "a skipped setup ran"
    );

    h.send(b"\x1b[Z");
    sleep_ms(100);
    h.send(b"xx");
    h.wait_screen("remove question", 5000, |s| {
        s.contents().contains("Remove worktree")
    });
    h.send(b"y");
    let deadline = Instant::now() + Duration::from_secs(10);
    while wt2.exists() {
        assert!(Instant::now() < deadline, "clean worktree was not removed");
        sleep_ms(100);
    }
    assert!(!git(&repo, &["worktree", "list"]).contains("s9-two"));
    assert!(git(&repo, &["branch", "--list", "feat/s9-two"]).contains("feat/s9-two"));

    fs::write(wt3.join("scratch.txt"), "work in progress\n").expect("dirty worktree");
    h.send(b"xx");
    h.wait_screen("dirty worktree kept", 5000, |s| {
        s.contents().contains("it has changes")
    });
    assert!(wt3.join("scratch.txt").exists());

    open_dialog(&mut h);
    type_keys(&mut h, &[b"\x1b[D", b"\t\t\t", b"echo s9-shell-$((6*7))\r"]);
    h.wait_screen("shell preset command", 5000, |s| {
        s.contents().contains("s9-shell-42")
    });

    h.send(b"?");
    h.wait_screen("help", 3000, |s| {
        s.contents().contains("Press any key to close this help")
    });
    h.send(b"z");
    h.wait_screen("help closed", 3000, |s| {
        !s.contents().contains("Press any key to close this help")
    });
    h.send(b"f");
    h.wait_screen("empty filter", 3000, |s| {
        s.contents().contains("No pane is waiting for you")
    });
    let id = pane_field(&status(&dir), 1, "id")
        .as_u64()
        .expect("pane id");
    hook(
        &dir,
        id,
        "claude",
        "SessionStart",
        &format!("{{\"session_id\":\"{session}\",\"source\":\"startup\"}}"),
    );
    hook(
        &dir,
        id,
        "claude",
        "PermissionRequest",
        &format!("{{\"session_id\":\"{session}\",\"tool_name\":\"Bash\"}}"),
    );
    h.wait_screen("filter shows the waiting pane", 3000, |s| {
        let text = s.contents();
        text.contains("NEEDS YOU") && text.contains("auth") && !text.contains("s9-shell-42")
    });
    h.send(b"f");
    h.wait_screen("filter off", 3000, |s| s.contents().contains("s9-shell-42"));

    let out = Command::new(BIN)
        .arg("kill")
        .env("TERMOIL_SOCKET", socket_path(&dir))
        .output()
        .expect("termoil kill");
    assert!(out.status.success());
    let _ = h.wait_exit("termoil kill");
    wait_gone(h.server(), "server after kill");
    let saved = fs::read_to_string(dir.join(".local/state/termoil/termoil.session.json"))
        .expect("session file");
    assert!(saved.contains("repo-feat-s9-one"), "{saved}");
    println!("S9 workflow ok: dialog errors, claude preset on a new worktree with a slash in the branch, setup asked once and trusted, changed setup asked again and skipped, clean worktree removed, dirty worktree kept, shell preset command, help, filter, worktree saved");
}

fn client_frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![tag];
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

#[test]
#[ignore]
fn s9_slow_client() {
    use std::os::unix::ffi::OsStrExt;
    let mut h = Harness::start("s9s", 40, 120);
    let dir = h.dir.clone();
    h.spawn_panes(2);
    let flooded = dir.join("flooded");
    h.run_in_pane(
        1,
        &format!(
            "sleep 2; yes s9flood | head -c 10000000 | cat; touch {}",
            flooded.display()
        ),
    );
    let pid = h.server();
    let mut stream =
        std::os::unix::net::UnixStream::connect(socket_path(&dir)).expect("connect socket");
    let mut hello = 1u16.to_be_bytes().to_vec();
    hello.extend_from_slice(&40u16.to_be_bytes());
    hello.extend_from_slice(&120u16.to_be_bytes());
    hello.extend_from_slice(dir.as_os_str().as_bytes());
    stream
        .write_all(&client_frame(1, &hello))
        .expect("send hello");
    stream
        .write_all(&client_frame(2, b"1"))
        .expect("attach pane 1");
    let _ = h.wait_exit("second client takes over");

    let mut worst = 0;
    let flood_started = Instant::now();
    let deadline = flood_started + Duration::from_secs(60);
    while !flooded.exists() {
        assert!(
            Instant::now() < deadline,
            "10 MB of output did not finish while the client did not read"
        );
        let started = Instant::now();
        let s = status(&dir);
        worst = worst.max(started.elapsed().as_millis());
        assert_eq!(s["panes"].as_array().map(Vec::len), Some(2));
        sleep_ms(200);
    }
    let flood_secs = flood_started.elapsed().as_secs_f64();
    let rss = rss_kb(pid);
    assert!(
        worst < 1000,
        "status took {worst} ms while the client did not read"
    );
    assert!(rss < 300_000, "server RSS {rss} KB with a stalled client");

    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("read timeout");
    let mut pending = Vec::new();
    let mut output = Vec::new();
    let mut buf = vec![0u8; 1 << 16];
    let end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < end {
        if let Ok(n @ 1..) = stream.read(&mut buf) {
            pending.extend_from_slice(&buf[..n]);
        }
        while pending.len() >= 5 {
            let tag = pending[0];
            let len = u32::from_be_bytes([pending[1], pending[2], pending[3], pending[4]]) as usize;
            assert!(tag == 1 || tag == 2, "bad frame tag {tag}");
            assert!(len <= 4 << 20, "frame of {len} bytes");
            if pending.len() < 5 + len {
                break;
            }
            output.extend_from_slice(&pending[5..5 + len]);
            pending.drain(..5 + len);
        }
    }
    let text = String::from_utf8_lossy(&output);
    assert!(text.contains("s9flood"), "no flood output after the stall");
    assert!(
        text.contains("\u{18}\u{1b}[?2026h"),
        "the server did not repaint after dropping output"
    );
    let out = Command::new(BIN)
        .arg("kill")
        .env("TERMOIL_SOCKET", socket_path(&dir))
        .output()
        .expect("termoil kill");
    assert!(out.status.success());
    wait_gone(pid, "server after kill");
    println!("S9 slow client ok: 10 MB flood in {flood_secs:.1} s, status in at most {worst} ms while the client did not read, RSS {rss} KB, valid frames and a repaint after the stall");
}

fn cpu_ms(pid: u32) -> u64 {
    let out = Command::new("ps")
        .args(["-o", "time=", "-p", &pid.to_string()])
        .output()
        .expect("run ps time");
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let mut total = 0.0;
    for part in text.split(':') {
        total = total * 60.0 + part.parse::<f64>().unwrap_or(0.0);
    }
    (total * 1000.0) as u64
}

#[test]
#[ignore]
fn s9_sixteen_panes() {
    let mut h = Harness::recording("s9m", 50, 200);
    h.spawn_panes(16);
    h.wait_screen("16 panes", 10000, |s| {
        grid_visible(s) && s.contents().contains(" 16 panes ")
    });
    let pid = h.server();
    sleep_ms(3000);
    let before = cpu_ms(pid);
    sleep_ms(10_000);
    let idle = (cpu_ms(pid) - before) as f64 / 100.0;
    for pane in 1..=16 {
        h.run_in_pane(
            pane,
            "sleep 1; seq -f 'scrollback line %g with enough text to fill a tile row' 1 6000",
        );
    }
    sleep_ms(8000);
    let rss = rss_kb(pid);
    let idle_limit = if std::env::var("STRESS_PROFILE").as_deref() == Ok("ci") {
        24.0
    } else {
        8.0
    };
    assert!(
        idle < idle_limit,
        "idle server used {idle:.1}% CPU with 16 panes"
    );
    assert!(rss < 300_000, "server RSS {rss} KB with 16 full panes");
    println!("S9 sixteen panes: idle CPU {idle:.1}% with a client and 16 shells, RSS {rss} KB with 5000 lines of scrollback in each");
    h.quit();
}
