use anyhow::{bail, Context, Result};
use std::ffi::OsString;
use std::fs::DirBuilder;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

pub const SOCKET_ENV: &str = "TERMOIL_SOCKET";
pub const PROTOCOL: u16 = 1;
pub const MAX_FRAME: usize = 4 << 20;
const HEADER: usize = 5;

#[derive(Debug, PartialEq)]
pub enum ToServer {
    Hello {
        protocol: u16,
        rows: u16,
        cols: u16,
        cwd: PathBuf,
    },
    Input(Vec<u8>),
    Resize {
        rows: u16,
        cols: u16,
    },
    Kill,
    Notify(Vec<u8>),
    Status,
}

#[derive(Debug, PartialEq)]
pub enum ToClient {
    Output(Vec<u8>),
    Exit(String),
}

fn frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + payload.len());
    out.push(tag);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn size_payload(rows: u16, cols: u16) -> [u8; 4] {
    let [r0, r1] = rows.to_be_bytes();
    let [c0, c1] = cols.to_be_bytes();
    [r0, r1, c0, c1]
}

fn read_size(payload: &[u8]) -> Option<(u16, u16)> {
    let [r0, r1, c0, c1] = payload.get(..4)?.try_into().ok()?;
    Some((u16::from_be_bytes([r0, r1]), u16::from_be_bytes([c0, c1])))
}

impl ToServer {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            ToServer::Hello {
                protocol,
                rows,
                cols,
                cwd,
            } => {
                let mut payload = protocol.to_be_bytes().to_vec();
                payload.extend_from_slice(&size_payload(*rows, *cols));
                payload.extend_from_slice(cwd.as_os_str().as_bytes());
                frame(1, &payload)
            }
            ToServer::Input(bytes) => frame(2, bytes),
            ToServer::Resize { rows, cols } => frame(3, &size_payload(*rows, *cols)),
            ToServer::Kill => frame(4, &[]),
            ToServer::Notify(payload) => frame(5, payload),
            ToServer::Status => frame(6, &[]),
        }
    }

    fn decode(tag: u8, payload: Vec<u8>) -> io::Result<Self> {
        let bad = || io::Error::new(io::ErrorKind::InvalidData, "bad client frame");
        match tag {
            1 => {
                let protocol = payload.get(..2).ok_or_else(bad)?;
                let protocol = u16::from_be_bytes([protocol[0], protocol[1]]);
                let (rows, cols) = read_size(&payload[2..]).ok_or_else(bad)?;
                let cwd = PathBuf::from(OsString::from_vec(payload[6..].to_vec()));
                Ok(ToServer::Hello {
                    protocol,
                    rows,
                    cols,
                    cwd,
                })
            }
            2 => Ok(ToServer::Input(payload)),
            3 => {
                let (rows, cols) = read_size(&payload).ok_or_else(bad)?;
                Ok(ToServer::Resize { rows, cols })
            }
            4 => Ok(ToServer::Kill),
            5 => Ok(ToServer::Notify(payload)),
            6 => Ok(ToServer::Status),
            _ => Err(bad()),
        }
    }
}

impl ToClient {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            ToClient::Output(bytes) => frame(1, bytes),
            ToClient::Exit(reason) => frame(2, reason.as_bytes()),
        }
    }

    fn decode(tag: u8, payload: Vec<u8>) -> io::Result<Self> {
        match tag {
            1 => Ok(ToClient::Output(payload)),
            2 => Ok(ToClient::Exit(
                String::from_utf8_lossy(&payload).into_owned(),
            )),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad server frame",
            )),
        }
    }
}

#[derive(Default)]
pub struct FrameReader {
    buf: Vec<u8>,
}

impl FrameReader {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    fn next_raw(&mut self) -> io::Result<Option<(u8, Vec<u8>)>> {
        if self.buf.len() < HEADER {
            return Ok(None);
        }
        let len = u32::from_be_bytes([self.buf[1], self.buf[2], self.buf[3], self.buf[4]]) as usize;
        if len > MAX_FRAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "frame too large",
            ));
        }
        if self.buf.len() < HEADER + len {
            return Ok(None);
        }
        let tag = self.buf[0];
        let payload = self.buf[HEADER..HEADER + len].to_vec();
        self.buf.drain(..HEADER + len);
        Ok(Some((tag, payload)))
    }

    pub fn next_to_server(&mut self) -> io::Result<Option<ToServer>> {
        self.next_raw()?
            .map(|(tag, payload)| ToServer::decode(tag, payload))
            .transpose()
    }

    pub fn next_to_client(&mut self) -> io::Result<Option<ToClient>> {
        self.next_raw()?
            .map(|(tag, payload)| ToClient::decode(tag, payload))
            .transpose()
    }
}

pub fn send(writer: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    writer.write_all(bytes)?;
    writer.flush()
}

pub fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

pub fn socket_path() -> Result<PathBuf> {
    let path = match std::env::var_os(SOCKET_ENV) {
        Some(path) => PathBuf::from(path),
        None => Path::new("/tmp")
            .join(format!("termoil-{}", current_uid()))
            .join("default.sock"),
    };
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    ensure_private_dir(dir)?;
    Ok(path)
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err).with_context(|| format!("create {}", dir.display())),
    }
    let meta =
        std::fs::symlink_metadata(dir).with_context(|| format!("inspect {}", dir.display()))?;
    if !meta.file_type().is_dir() || meta.uid() != current_uid() || meta.mode() & 0o077 != 0 {
        bail!(
            "{} must be a directory that only you can open (owned by you, mode 700). termoil will not put its socket there.",
            dir.display()
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut uid = 0;
    let mut gid = 0;
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(target_os = "linux")]
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid)
}

#[cfg(test)]
mod tests {
    use super::{FrameReader, ToClient, ToServer};
    use std::path::PathBuf;

    #[test]
    fn client_frames_round_trip_byte_by_byte() {
        let messages = [
            ToServer::Hello {
                protocol: 1,
                rows: 50,
                cols: 211,
                cwd: PathBuf::from("/work/répo"),
            },
            ToServer::Input(b"\x1b[A".to_vec()),
            ToServer::Resize { rows: 24, cols: 80 },
            ToServer::Kill,
            ToServer::Notify(br#"{"pane":1}"#.to_vec()),
            ToServer::Status,
        ];
        let bytes: Vec<u8> = messages.iter().flat_map(ToServer::encode).collect();
        let mut reader = FrameReader::default();
        let mut decoded = Vec::new();
        for byte in bytes {
            reader.push(&[byte]);
            while let Some(message) = reader.next_to_server().unwrap() {
                decoded.push(message);
            }
        }
        assert_eq!(decoded, messages);
    }

    #[test]
    fn server_frames_round_trip() {
        let mut reader = FrameReader::default();
        reader.push(&ToClient::Output(b"frame".to_vec()).encode());
        reader.push(&ToClient::Exit("bye".to_string()).encode());
        assert_eq!(
            reader.next_to_client().unwrap(),
            Some(ToClient::Output(b"frame".to_vec()))
        );
        assert_eq!(
            reader.next_to_client().unwrap(),
            Some(ToClient::Exit("bye".to_string()))
        );
        assert_eq!(reader.next_to_client().unwrap(), None);
    }

    #[test]
    fn oversized_or_unknown_frames_are_rejected() {
        let mut reader = FrameReader::default();
        reader.push(&[2, 0xff, 0xff, 0xff, 0xff]);
        assert!(reader.next_to_server().is_err());
        let mut reader = FrameReader::default();
        reader.push(&[9, 0, 0, 0, 0]);
        assert!(reader.next_to_server().is_err());
        let mut reader = FrameReader::default();
        reader.push(&[1, 0, 0, 0, 3, 0, 1, 0]);
        assert!(reader.next_to_server().is_err());
    }
}
