use std::{
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    panic::PanicHookInfo,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, OnceLock, PoisonError, TryLockError},
    time::Duration,
};

use log::{LevelFilter, Log, Metadata, Record};
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::HMODULE,
    System::{
        Diagnostics::Debug::{
            EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS, LPTOP_LEVEL_EXCEPTION_FILTER,
            SetUnhandledExceptionFilter,
        },
        LibraryLoader::{
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            GetModuleFileNameW, GetModuleHandleExW,
        },
    },
};

const DEFAULT_LEVEL: LevelFilter = if cfg!(debug_assertions) {
    LevelFilter::Debug
} else {
    LevelFilter::Warn
};

/// The Tokio runtime's threads. A panic there fails only its request, as the
/// task's `JoinHandle` reports it; anywhere else it ends the app.
pub const REQUEST_THREAD: &str = "lily-request";

/// Past this the log starts afresh, keeping the one before as `lily.old.log`.
const MAX_FILE_BYTES: u64 = 1 << 20;

struct Sink {
    file: File,
    written: u64,
    path: PathBuf,
}

/// The release build's log file, once the data folder is settled.
static FILE: Mutex<Option<Sink>> = Mutex::new(None);

/// Writes this crate's records to stderr, and in release builds to the log
/// file; dependency logs are dropped.
struct Logger;

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= log::max_level()
            && metadata.target().starts_with(env!("CARGO_CRATE_NAME"))
    }

    fn log(&self, record: &Record) {
        if self.enabled(record.metadata()) {
            let line = format!("[{} {}] {}", record.level(), record.target(), record.args());
            eprintln!("{line}");
            to_file(&line);
        }
    }

    fn flush(&self) {}
}

/// `YTM_LOG=info` (or `debug`) raises the level, for measuring release builds.
pub fn init() {
    static LOGGER: Logger = Logger;
    log::set_logger(&LOGGER).expect("logger is initialised once");
    let level = std::env::var("YTM_LOG")
        .ok()
        .and_then(|l| l.parse().ok())
        .unwrap_or(DEFAULT_LEVEL);
    log::set_max_level(level);
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        on_panic(info);
        default(info);
        if std::thread::current().name() != Some(REQUEST_THREAD) {
            // As `panic = "abort"` did: the UI's and the audio threads' state
            // isn't left half-changed, nor a read waiting on a dead download.
            std::process::abort();
        }
    }));
}

fn on_panic(info: &PanicHookInfo) {
    let thread = std::thread::current();
    let message = info.payload_as_str().unwrap_or("no message");
    let at = info
        .location()
        .map(|l| format!("{}:{}", l.file(), l.line()))
        .unwrap_or_default();
    let line = format!(
        "[PANIC] thread '{}' at {at}: {message}",
        thread.name().unwrap_or("unnamed")
    );
    let line = stamp(&line);
    with_sink_tried(|sink| write(sink, &line));
}

/// Tried rather than waited on, as a panic or crash while this thread writes
/// holds the lock already; another thread's write takes well under this.
fn with_sink_tried(then: impl FnOnce(MutexGuard<Option<Sink>>)) {
    for _ in 0..100 {
        match FILE.try_lock() {
            Ok(sink) => return then(sink),
            Err(TryLockError::Poisoned(e)) => return then(e.into_inner()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

/// Whatever filter was there before ours, handed the crash after it's logged.
#[cfg(windows)]
static PREVIOUS_FILTER: OnceLock<LPTOP_LEVEL_EXCEPTION_FILTER> = OnceLock::new();

/// Crashes that skip the panic hook are caught on Windows, whose filter runs
/// on the faulting thread with the process still alive. Linux signals run
/// where only async-signal-safe calls are allowed, so a Rust panic message
/// is what the log holds there; a segfault's address goes to the kernel log.
#[cfg(not(windows))]
fn catch_crashes() {}

/// Logs native crashes (access violations and the like) that skip the panic hook.
#[cfg(windows)]
fn catch_crashes() {
    // SAFETY: `on_crash` has the signature Windows calls and lives for the whole run.
    let previous = unsafe { SetUnhandledExceptionFilter(Some(on_crash)) };
    let _ = PREVIOUS_FILTER.set(previous);
}

/// A line built on the stack, as the heap may be what broke.
#[cfg(windows)]
struct StackLine {
    buf: [u8; 512],
    len: usize,
}

#[cfg(windows)]
impl std::fmt::Write for StackLine {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        // Cut short rather than failed, so the start still gets logged.
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

/// Appends the exception code and the faulting module and offset to the log
/// without touching the heap, then lets Windows carry on as it would.
#[cfg(windows)]
unsafe extern "system" fn on_crash(info: *const EXCEPTION_POINTERS) -> i32 {
    // SAFETY: Windows hands the filter valid pointers for the length of the call.
    let record = unsafe { &*(*info).ExceptionRecord };
    let at = record.ExceptionAddress;
    let mut module: HMODULE = std::ptr::null_mut();
    let mut path = [0u16; 260];
    // SAFETY: `at` is only looked up, never read; `module` and `path` outlive
    // the calls, and the length passed is `path`'s own.
    let len = unsafe {
        let flags =
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
        if GetModuleHandleExW(flags, at.cast(), &mut module) != 0 {
            GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) as usize
        } else {
            0
        }
    };
    let name = path[..len.min(path.len())]
        .rsplit(|&c| c == u16::from(b'\\'))
        .next()
        .unwrap_or_default();
    let mut line = StackLine {
        buf: [0; 512],
        len: 0,
    };
    let _ = write_time(&mut line);
    let _ = write!(
        line,
        "[CRASH] exception {:#010x} in ",
        record.ExceptionCode as u32
    );
    if name.is_empty() {
        let _ = line.write_str("an unknown module");
    }
    for c in char::decode_utf16(name.iter().copied()) {
        let _ = line.write_char(c.unwrap_or('?'));
    }
    let _ = write!(
        line,
        "+{:#x}\r\n",
        (at as usize).wrapping_sub(module as usize)
    );
    with_sink_tried(|mut sink| {
        if let Some(sink) = sink.as_mut() {
            sink.append(&line.buf[..line.len]);
        }
    });
    match PREVIOUS_FILTER.get().copied().flatten() {
        // SAFETY: it was the process's filter before ours, so takes the same pointers.
        Some(previous) => unsafe { previous(info) },
        None => EXCEPTION_CONTINUE_SEARCH,
    }
}

/// Starts the release build's log file in the data folder; called once this
/// copy holds the single-instance lock, so a second launch never rotates it.
pub fn open_file() {
    let Some(path) = file_path() else {
        return;
    };
    match open(&path, MAX_FILE_BYTES) {
        Ok(sink) => {
            *FILE.lock().unwrap_or_else(PoisonError::into_inner) = Some(sink);
            to_file(concat!("Lily ", env!("CARGO_PKG_VERSION"), " started"));
            catch_crashes();
        }
        Err(e) => log::warn!("could not open the log file: {e}"),
    }
}

/// The release build's log file; debug builds keep none.
pub fn file_path() -> Option<PathBuf> {
    (!cfg!(debug_assertions)).then(|| crate::settings::data_dir().join("lily.log"))
}

/// Opens `path` to append to, first moving it aside once `limit` long.
fn open(path: &Path, limit: u64) -> io::Result<Sink> {
    let mut options = OpenOptions::new();
    options.create(true);
    let full = fs::metadata(path).is_ok_and(|m| m.len() >= limit);
    if full && fs::rename(path, path.with_extension("old.log")).is_err() {
        options.write(true).truncate(true);
    } else {
        options.append(true);
    }
    let file = options.open(path)?;
    let written = file.metadata()?.len();
    Ok(Sink {
        file,
        written,
        path: path.to_owned(),
    })
}

fn to_file(line: &str) {
    // Debug builds have no file, so nothing to format for it.
    if cfg!(debug_assertions) {
        return;
    }
    let line = stamp(line);
    // Never unwrapped: a poisoned lock would panic every later record.
    write(FILE.lock().unwrap_or_else(PoisonError::into_inner), &line);
}

/// The local time a line starts with; it allocates nothing, for the crash path.
fn write_time(out: &mut impl std::fmt::Write) -> std::fmt::Result {
    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    write!(
        out,
        "{}-{:02}-{:02} {:02}:{:02}:{:02} ",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

/// The line as the file holds it, made before taking the lock.
fn stamp(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + 24);
    let _ = write_time(&mut out);
    out.push_str(&redact(line));
    out.push_str("\r\n");
    out
}

impl Sink {
    /// Unbuffered, so a line written just before an abort is kept.
    fn append(&mut self, bytes: &[u8]) {
        if self.file.write_all(bytes).is_ok() {
            self.written += bytes.len() as u64;
        }
    }
}

fn write(mut sink: MutexGuard<Option<Sink>>, line: &str) {
    let Some(open_sink) = sink.as_mut() else {
        return;
    };
    open_sink.append(line.as_bytes());
    if open_sink.written >= MAX_FILE_BYTES {
        let path = open_sink.path.clone();
        // Closed before it is moved aside.
        *sink = None;
        *sink = open(&path, MAX_FILE_BYTES).ok();
    }
}

/// Cuts every URL down to its host, as paths and queries carry stream
/// signatures and IDs, and a proxy's address its password.
pub fn redact(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at + 3);
        out.push_str(before);
        // Only where a URL can't go on, so a bracket in its query leaks nothing.
        let end = after
            .find(|c: char| c.is_whitespace() || c == '"')
            .unwrap_or(after.len());
        let url = &after[..end];
        let authority = &url[..url.find(['/', '?', '#']).unwrap_or(url.len())];
        let host = authority.rsplit('@').next().unwrap_or_default();
        out.push_str(host);
        if host.len() < url.len() {
            out.push_str("/…");
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_keeps_only_hosts() {
        assert_eq!(
            redact(
                "error sending request for url (https://rr1.googlevideo.com/videoplayback?sig=x&ip=1)"
            ),
            "error sending request for url (https://rr1.googlevideo.com/…"
        );
        assert_eq!(
            redact("proxy socks5://user:secret@10.0.0.1:1080 refused"),
            "proxy socks5://10.0.0.1:1080/… refused"
        );
        assert_eq!(
            redact("\"https://host/a?q=(x)&sig=secret\" failed"),
            "\"https://host/…\" failed"
        );
        assert_eq!(
            redact("https://music.youtube.com"),
            "https://music.youtube.com"
        );
        assert_eq!(redact("no links here"), "no links here");
    }

    #[cfg(windows)]
    #[test]
    fn a_crash_line_is_cut_short_not_lost() {
        let mut line = StackLine {
            buf: [0; 512],
            len: 0,
        };
        let _ = write!(line, "[CRASH] exception {:#010x} in ", 0xC000_0005_u32);
        assert_eq!(&line.buf[..line.len], b"[CRASH] exception 0xc0000005 in ");
        for _ in 0..100 {
            let _ = line.write_str("lily.exe");
        }
        assert_eq!(line.len, 512, "full, without overrunning");
    }

    #[test]
    fn a_full_log_is_moved_aside() {
        let dir = std::env::temp_dir().join(format!("lily-log-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lily.log");
        fs::write(&path, "0123456789").unwrap();

        let sink = open(&path, 100).unwrap();
        assert_eq!(sink.written, 10, "under the limit it is appended to");
        drop(sink);

        let sink = open(&path, 10).unwrap();
        assert_eq!(sink.written, 0);
        drop(sink);
        assert_eq!(
            fs::read_to_string(dir.join("lily.old.log")).unwrap(),
            "0123456789"
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
