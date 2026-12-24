use nix::pty::{openpty, Winsize};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const CTRL_SPACE: &[u8] = b"\x00";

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

struct Harness {
    child: Child,
    master: File,
    dir: PathBuf,
}

impl Harness {
    fn start(name: &str, rows: u16, cols: u16) -> Self {
        let dir =
            std::env::temp_dir().join(format!("termoil-stress-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create stress dir");

        let size = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pty = openpty(&size, None).expect("openpty");
        let slave = pty.slave;

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_termoil"));
        cmd.env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &dir)
            .env("SHELL", "/bin/bash")
            .env("PS1", "$ ")
            .env("TERM", "xterm-256color")
            .env("LANG", "en_US.UTF-8")
            .env("BASH_SILENCE_DEPRECATION_WARNING", "1")
            .env("RUST_BACKTRACE", "1")
            .env("TERMOIL_METRICS", dir.join("metrics.txt"))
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
        thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                let tail = &buf[n.saturating_sub(4096)..n];
                let _ = output_log.write_all(tail);
            }
        });

        sleep_ms(500);
        Self { child, master, dir }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn send(&mut self, bytes: &[u8]) {
        self.master.write_all(bytes).expect("write to termoil");
        self.master.flush().expect("flush termoil input");
    }

    fn spawn_panes(&mut self, count: usize) {
        for _ in 0..count {
            self.send(b"n");
            sleep_ms(300);
        }
    }

    fn run_in_pane(&mut self, pane: usize, command: &str) {
        self.send(pane.to_string().as_bytes());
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
    }

    fn assert_alive(&mut self, context: &str) {
        if let Some(status) = self.child.try_wait().expect("try_wait") {
            panic!("termoil exited during {context}: {status}");
        }
    }

    fn quit(mut self) -> Metrics {
        self.send(b"q");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                assert!(status.success(), "termoil exit status: {status}");
                break;
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                panic!("termoil did not quit within 10 s");
            }
            sleep_ms(50);
        }
        let metrics = Metrics::read(&self.dir.join("metrics.txt"));
        let _ = fs::remove_dir_all(&self.dir);
        metrics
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
    let rss_mid = rss_kb(h.pid());

    h.send(b"9");
    sleep_ms(200);
    let type_until = started + Duration::from_secs(secs);
    while Instant::now() < type_until {
        h.send(b"a");
        sleep_ms(100);
    }
    h.send(CTRL_SPACE);
    sleep_ms(200);
    h.assert_alive("typing under load");
    let rss_end = rss_kb(h.pid());

    let pid = h.pid();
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

    let pid = h.pid();
    let baseline_fds = open_fd_count(pid);
    let baseline_children = children_of(pid).len();
    assert_eq!(baseline_children, 9, "expected 9 shells at start");

    let sizes: [(u16, u16); 6] = [(40, 160), (3, 10), (10, 40), (60, 220), (6, 20), (24, 80)];
    let arrows: [&[u8]; 4] = [b"\x1b[C", b"\x1b[B", b"\x1b[D", b"\x1b[A"];
    for cycle in 0..cycles as usize {
        h.send(arrows[cycle % arrows.len()]);
        sleep_ms(20);
        h.send(b"x");
        sleep_ms(30);
        h.send(b"n");
        sleep_ms(60);
        h.send(b"r");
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

#[test]
#[ignore]
fn s4_detection() {
    let limits = limits();
    let mut h = Harness::start("s4", 50, 200);
    h.spawn_panes(6);

    let stamp = "perl -MTime::HiRes=time -e 'printf(\"%d\\n\", time()*1000)'";
    let prompts = [
        "Do you want to proceed? ",
        "Overwrite existing file? [Y/n] ",
        "Allow? ",
        " Esc to cancel",
    ];
    for (i, prompt) in prompts.iter().enumerate() {
        let script = h.write_script(
            &format!("agent{i}.sh"),
            &format!(
                "sleep 2\n{stamp} > {dir}/printed{i}\nprintf '%s' '{prompt}'\nread answer\n",
                dir = h.dir.display()
            ),
        );
        h.run_in_pane(i + 1, &format!("bash {}", script.display()));
    }
    let decoy_answered = h.write_script(
        "decoy_answered.sh",
        "sleep 2\nprintf 'Do you want to proceed? [y/n] y\\n'\nsleep 0.2\n",
    );
    h.run_in_pane(5, &format!("bash {}", decoy_answered.display()));
    let decoy_output = h.write_script(
        "decoy_output.sh",
        "sleep 2\nfor i in $(seq 1 2000); do echo \"Compiling crate $i of 2000\"; done\nsleep 30\n",
    );
    h.run_in_pane(6, &format!("bash {}", decoy_output.display()));

    sleep_ms(6000);
    h.assert_alive("detection");
    let dir = h.dir.clone();
    let printed: Vec<u128> = (0..prompts.len())
        .map(|i| {
            fs::read_to_string(dir.join(format!("printed{i}")))
                .expect("printed timestamp")
                .trim()
                .parse()
                .expect("timestamp")
        })
        .collect();
    let metrics = h.quit();

    for (i, printed_ms) in printed.iter().enumerate() {
        let flagged = metrics
            .attention
            .iter()
            .find(|(pane, _)| *pane == i)
            .map(|(_, ms)| *ms);
        let flagged_ms = flagged.unwrap_or_else(|| panic!("pane {} prompt not flagged", i + 1));
        let latency = flagged_ms.saturating_sub(*printed_ms);
        println!("S4 pane={} flagged_after={latency}ms", i + 1);
        assert!(
            flagged_ms + 50 >= *printed_ms,
            "pane {} flagged before its prompt appeared",
            i + 1
        );
        assert!(
            latency <= limits.detect_ms,
            "pane {} detect {latency} ms",
            i + 1
        );
    }
    let false_alerts: Vec<usize> = metrics
        .attention
        .iter()
        .filter(|(pane, _)| *pane >= prompts.len())
        .map(|(pane, _)| pane + 1)
        .collect();
    assert!(
        false_alerts.is_empty(),
        "false alerts on panes {false_alerts:?}"
    );
}
