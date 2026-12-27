use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

pub struct Metrics {
    out: Option<BufWriter<File>>,
    pending_echo: Option<(usize, u64, Instant)>,
    last_flush: Instant,
}

impl Metrics {
    pub fn from_env() -> io::Result<Self> {
        let out = match std::env::var_os("TERMOIL_METRICS") {
            Some(path) => Some(BufWriter::new(File::create(path)?)),
            None => None,
        };
        Ok(Self {
            out,
            pending_echo: None,
            last_flush: Instant::now(),
        })
    }

    pub fn key_sent(&mut self, pane: usize, generation: u64) {
        if self.out.is_some() && self.pending_echo.is_none() {
            self.pending_echo = Some((pane, generation, Instant::now()));
        }
    }

    pub fn attention(&mut self, pane: usize) {
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        self.line(format_args!("attention {pane} {unix_ms}"));
    }

    pub fn frame(&mut self, elapsed: Duration) {
        self.line(format_args!("frame_us {}", elapsed.as_micros()));
    }

    pub fn poll_echo(&mut self, generation_of: impl Fn(usize) -> Option<u64>) {
        if self.out.is_none() {
            return;
        }
        if let Some((pane, generation, sent)) = self.pending_echo {
            match generation_of(pane) {
                Some(current) if current != generation => {
                    self.pending_echo = None;
                    self.line(format_args!(
                        "echo_us {pane} {}",
                        sent.elapsed().as_micros()
                    ));
                }
                Some(_) => {}
                None => self.pending_echo = None,
            }
        }
        if self.last_flush.elapsed() >= FLUSH_INTERVAL {
            self.last_flush = Instant::now();
            if let Some(out) = self.out.as_mut() {
                let _ = out.flush();
            }
        }
    }

    fn line(&mut self, args: std::fmt::Arguments) {
        if let Some(out) = self.out.as_mut() {
            let _ = writeln!(out, "{args}");
        }
    }
}
