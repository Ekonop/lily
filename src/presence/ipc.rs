//! Discord's IPC pipe. A synchronous read would wait forever on a reply that
//! never comes, so replies are polled for and a silent Discord counts as lost.

use std::{
    io::{self, Read, Write},
    time::{Duration, Instant},
};

use serde::{Serialize, Serializer};
use serde_json::Value;

#[cfg(windows)]
use std::{
    fs::{File, OpenOptions},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
};

#[cfg(windows)]
use windows_sys::Win32::{
    Storage::FileSystem::SECURITY_IDENTIFICATION, System::Pipes::PeekNamedPipe,
};

/// Discord answers within milliseconds when it is answering at all.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
#[allow(dead_code)] // Windows polls a pipe; a Unix socket waits by itself.
const POLL_BACKOFF_MS: [u64; 5] = [1, 2, 5, 15, 40];
/// Discord's own replies are a few kilobytes at most.
const MAX_FRAME: usize = 64 * 1024;
const HEADER_LEN: usize = 8;
const PIPES: u32 = 10;

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
pub(super) const OP_CLOSE: u32 = 2;
const OP_PING: u32 = 3;
const OP_PONG: u32 = 4;

// Wire payload for a Discord RPC activity.
#[derive(Serialize)]
pub(super) struct Activity<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) state: Option<&'a str>,
    pub(super) details: &'a str,
    pub(super) details_url: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) timestamps: Option<Timestamps>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) assets: Option<Assets<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) buttons: Option<[Button<'a>; 1]>,
    #[serde(rename = "type")]
    pub(super) activity_type: ActivityType,
    pub(super) status_display_type: StatusDisplayType,
}

#[derive(Serialize)]
pub(super) struct Timestamps {
    pub(super) start: i64,
    pub(super) end: i64,
}

#[derive(Serialize)]
pub(super) struct Assets<'a> {
    pub(super) large_image: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) large_text: Option<&'a str>,
}

#[derive(Serialize)]
pub(super) struct Button<'a> {
    pub(super) label: &'a str,
    pub(super) url: &'a str,
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub(super) enum ActivityType {
    Listening = 2,
}

impl Serialize for ActivityType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(*self as u8)
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub(super) enum StatusDisplayType {
    Name = 0,
    State = 1,
    Details = 2,
}

impl Serialize for StatusDisplayType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(*self as u8)
    }
}

#[derive(Serialize)]
struct Handshake<'a> {
    v: u32,
    client_id: &'a str,
}

#[derive(Serialize)]
struct Command<'a, A> {
    cmd: &'a str,
    args: A,
    nonce: &'a str,
}

#[derive(Serialize)]
struct SetActivity<'a> {
    pid: u32,
    activity: Option<&'a Activity<'a>>,
}

/// Discord's socket for one of its ten slots: in the session's runtime
/// directory, else the temporary folder it falls back to.
#[cfg(not(windows))]
fn discord_socket(slot: u32) -> std::path::PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join(format!("discord-ipc-{slot}"))
}

pub(super) struct Ipc {
    #[cfg(windows)]
    pipe: File,
    /// Discord listens on a Unix socket in the session's runtime directory.
    #[cfg(not(windows))]
    pipe: std::os::unix::net::UnixStream,
    nonce: u64,
}

impl Ipc {
    /// Opens the first of Discord's pipes and completes the handshake.
    pub(super) fn connect(client_id: &str) -> io::Result<Self> {
        #[cfg(windows)]
        let pipe = (0..PIPES)
            .find_map(|i| {
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    // A squatter's pipe must not be able to impersonate the user.
                    .security_qos_flags(SECURITY_IDENTIFICATION)
                    .open(format!(r"\\?\pipe\discord-ipc-{i}"))
                    .ok()
            })
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Discord is not running"))?;
        // Discord's sockets live in the session's runtime directory, which
        // only this user can reach, so their permissions are the check that a
        // Windows pipe's impersonation guard is.
        #[cfg(not(windows))]
        let pipe = (0..PIPES)
            .find_map(|i| std::os::unix::net::UnixStream::connect(discord_socket(i)).ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Discord is not running"))?;
        let mut ipc = Self { pipe, nonce: 0 };
        ipc.send(OP_HANDSHAKE, &Handshake { v: 1, client_id })?;
        // Discord answers a handshake with its READY event, or closes.
        match ipc.reply(|_, _| true)? {
            (OP_CLOSE, body) => Err(io::Error::other(format!("handshake refused: {body}"))),
            _ => Ok(ipc),
        }
    }

    /// Shows `activity`, or clears it for `None`, and returns Discord's
    /// reply.
    pub(super) fn set_activity(
        &mut self,
        activity: Option<&Activity<'_>>,
    ) -> io::Result<(u32, Value)> {
        self.nonce += 1;
        let nonce = self.nonce.to_string();
        let args = SetActivity {
            pid: std::process::id(),
            activity,
        };
        self.send(
            OP_FRAME,
            &Command {
                cmd: "SET_ACTIVITY",
                args,
                nonce: &nonce,
            },
        )?;
        // Matched by nonce, so a stray event cannot put replies out of step.
        self.reply(|_, body| body["nonce"] == nonce.as_str())
    }

    /// Checks Discord is still answering.
    pub(super) fn ping(&mut self) -> io::Result<(u32, Value)> {
        self.send(OP_PING, &())?;
        self.reply(|op, _| op == OP_PONG)
    }

    /// Writes one frame, serialising `payload` straight into it.
    fn send(&mut self, opcode: u32, payload: &impl Serialize) -> io::Result<()> {
        let mut frame = vec![0; HEADER_LEN];
        serde_json::to_writer(&mut frame, payload)?;
        let len = u32::try_from(frame.len() - HEADER_LEN)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "oversized frame"))?;
        frame[..4].copy_from_slice(&opcode.to_le_bytes());
        frame[4..HEADER_LEN].copy_from_slice(&len.to_le_bytes());
        self.pipe.write_all(&frame)
    }

    /// Reads frames until one `is_reply`, or Discord closes the connection,
    /// giving up after `REPLY_TIMEOUT`.
    fn reply(&mut self, is_reply: impl Fn(u32, &Value) -> bool) -> io::Result<(u32, Value)> {
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            let mut header = [0; HEADER_LEN];
            self.read_by(&mut header, deadline)?;
            let [o0, o1, o2, o3, l0, l1, l2, l3] = header;
            let op = u32::from_le_bytes([o0, o1, o2, o3]);
            let len = u32::from_le_bytes([l0, l1, l2, l3]) as usize;
            if len > MAX_FRAME {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "oversized frame",
                ));
            }
            let mut body = vec![0; len];
            self.read_by(&mut body, deadline)?;
            let body: Value = serde_json::from_slice(&body)?;
            if op == OP_CLOSE || is_reply(op, &body) {
                return Ok((op, body));
            }
        }
    }

    /// Fills `buf` once that much has arrived, never blocking past `deadline`.
    #[cfg(not(windows))]
    fn read_by(&mut self, buf: &mut [u8], deadline: Instant) -> io::Result<()> {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::TimedOut, "Discord stopped answering")
            })?;
        // A socket waits by itself, so no polling is needed here.
        self.pipe.set_read_timeout(Some(remaining))?;
        self.pipe.read_exact(buf)
    }

    #[cfg(windows)]
    fn read_by(&mut self, buf: &mut [u8], deadline: Instant) -> io::Result<()> {
        let mut step = 0usize;
        while self.available()? < buf.len() {
            let Some(remaining) = deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Discord stopped answering",
                ));
            };
            let wait = Duration::from_millis(POLL_BACKOFF_MS[step]).min(remaining);
            step = (step + 1).min(POLL_BACKOFF_MS.len() - 1);
            thread::sleep(wait);
        }
        self.pipe.read_exact(buf)
    }

    /// Bytes waiting in the pipe. Fails once Discord has closed its end.
    #[cfg(windows)]
    fn available(&self) -> io::Result<usize> {
        let mut available = 0;
        // SAFETY: the handle is the open pipe `self.pipe` owns, and the call
        // only writes the count to `available`, which outlives it; with no
        // buffer passed, nothing is read from the pipe.
        let ok = unsafe {
            PeekNamedPipe(
                self.pipe.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(available as usize)
    }
}
