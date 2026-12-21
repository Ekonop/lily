//! BotGuard PO tokens, minted in a hidden webview so signed-out `WEB_REMIX`
//! streams play past their first megabyte when plain clients stop.
//!
//! The caches, the challenge protocol and the JavaScript steps are the same on
//! every desktop; only the host that runs the page differs: a hidden offscreen
//! WebView2 on Windows, and a hidden GTK window with a WebKitGTK page
//! elsewhere.

use std::{
    collections::HashMap,
    fmt::{self, Write as _},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{OnceCell, oneshot, watch};
use url::Url;
use wry::http::Request;

use std::{
    cell::RefCell,
    rc::Rc,
};

#[cfg(windows)]
use std::{
    borrow::Cow,
    cell::Cell,
    ffi::c_void,
    num::NonZeroIsize,
    ptr::{null, null_mut},
    sync::Once,
};

#[cfg(windows)]
use raw_window_handle::{HasWindowHandle, Win32WindowHandle, WindowHandle};
#[cfg(windows)]
use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, PWSTR};
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{CloseHandle, E_NOINTERFACE, E_POINTER, HANDLE, HWND, S_OK, WAIT_FAILED},
    System::{
        Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
        LibraryLoader::GetModuleHandleW,
        Threading::{CreateEventW, INFINITE, SetEvent},
    },
    UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, MWMO_INPUTAVAILABLE,
        MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT, RegisterClassW,
        TranslateMessage, WM_QUIT, WNDCLASSW, WS_OVERLAPPED,
    },
};
#[cfg(windows)]
use wry::{
    NewWindowResponse, PageLoadEvent, PermissionResponse, Rect, WebContext, WebViewBuilder,
    WebViewBuilderExtWindows, WebViewExtWindows,
    dpi::{LogicalPosition, LogicalSize},
    http::{Method, Response},
};

#[cfg(windows)]
use crate::platform::wide;
use crate::{http::FetchError, lru::LruCache};

const CHALLENGE_URL: &str = "https://www.youtube.com/embed/jNQXAC9IVRw";
const CONSENT_COOKIE: &str = "SOCS=CAISAiAD";
/// Public web keys carried on every YouTube page.
const REQUEST_KEY: &str = "O43z0dpjhgX20SCx4KAo";
const API_KEY: &str = "AIzaSyDyT5W0Jh49F30Pqqtyfdf7pDLFKLJoAnw";
const GENERATE_URL: &str = "https://www.youtube.com/api/jnn/v1/GenerateIT";
const INTERPRETER_LIMIT: usize = 1 << 20;

const ORIGIN: &str = "https://www.youtube.com/";
#[cfg(windows)]
const BLANK_HTML: &[u8] = b"<!DOCTYPE html><html><head></head><body></body></html>";
/// Allows in-memory blob/data VM primitives while keeping network requests blocked.
#[cfg(windows)]
const CSP: &str = "default-src 'none'; script-src 'unsafe-eval' 'unsafe-inline' blob: data:; \
    style-src 'unsafe-inline' blob: data:; img-src data: blob:; media-src data: blob:; \
    font-src data: blob:; worker-src blob: data:; child-src blob: data:; frame-src blob: data:; \
    connect-src 'none'; form-action 'none'";
#[cfg(windows)]
const BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection \
    --disable-background-timer-throttling --disable-renderer-backgrounding \
    --disable-backgrounding-occluded-windows --no-proxy-server \
    --host-resolver-rules=\"MAP * ~NOTFOUND\"";
const MAX_IPC_MSG: usize = 256 * 1024;
const PRELUDE: &str = "const within = (p, ms) => Promise.race([p, new Promise((_, fail) => \
    setTimeout(() => fail(new Error('timed out')), ms))]);";

const MARGIN: Duration = Duration::from_secs(10 * 60);
const MIN_LIFETIME: Duration = Duration::from_secs(60);
// Outlasts a typical song so the next track's mint reuses the webview; `evict`
// can close it sooner.
const IDLE: Duration = Duration::from_secs(8 * 60);
// Caps a server-given lifetime so adding it to an `Instant` can't overflow.
const MAX_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const COOL_OFF: Duration = Duration::from_secs(60);
const MAX_COOL_OFF: Duration = Duration::from_secs(15 * 60);
const TRIAL: Duration = Duration::from_secs(10 * 60);
const BUILD_LIMIT: Duration = Duration::from_secs(30);
const MINT_LIMIT: Duration = Duration::from_secs(10);
const KEPT: usize = 256;
const MAX_CACHED_INTERPRETERS: usize = 4;

/// A minted video-bound PO token together with the WebView2 UA that minted it.
#[derive(Debug, Clone)]
pub(crate) struct MintedToken {
    pub value: String,
    pub user_agent: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BotGuardError {
    Page,
    Vm,
    Refused,
    TimedOut,
    Network { message: String, offline: bool },
}

impl fmt::Display for BotGuardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Page => f.write_str("BotGuard page could not be read"),
            Self::Vm => f.write_str("BotGuard VM gave no token"),
            Self::Refused => f.write_str("BotGuard attestation refused"),
            Self::TimedOut => f.write_str("BotGuard timed out"),
            Self::Network { message, .. } => f.write_str(message),
        }
    }
}

impl From<FetchError> for BotGuardError {
    fn from(error: FetchError) -> Self {
        Self::Network {
            message: error.message,
            offline: error.offline,
        }
    }
}

impl BotGuardError {
    pub fn is_offline(&self) -> bool {
        matches!(self, Self::Network { offline: true, .. })
    }
}

/// The inline BotGuard challenge from a YouTube embed page.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Challenge {
    config: String,
    interpreter: Url,
    program: String,
    global_name: String,
}

impl Challenge {
    fn parse(html: &str) -> Option<Self> {
        let config = object_after("ytcfg.set(", html)?;
        let after = html.split_once("ytAtN({'R': '")?.1;
        let raw = single_quoted_literal(after)?;
        let json_text = unescape(raw)?;
        let attestation: serde_json::Value = serde_json::from_str(&json_text).ok()?;
        let challenge = &attestation["bgChallenge"];
        let address =
            challenge["interpreterUrl"]["privateDoNotAccessOrElseTrustedResourceUrlWrappedValue"]
                .as_str()?;
        let interpreter = Url::parse(&format!("https:{address}")).ok()?;
        if !crate::http::is_botguard_script(&interpreter) {
            return None;
        }
        let program = challenge["program"].as_str()?;
        let global_name = challenge["globalName"].as_str()?;
        if program.is_empty() || !is_identifier(global_name) {
            return None;
        }
        Some(Self {
            config: config.to_owned(),
            interpreter,
            program: program.to_owned(),
            global_name: global_name.to_owned(),
        })
    }
}

fn object_after<'a>(marker: &str, html: &'a str) -> Option<&'a str> {
    let rest = html.split_once(marker)?.1;
    if !rest.starts_with('{') {
        return None;
    }
    let end = rest.find("});")?;
    Some(&rest[..=end])
}

fn is_identifier(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_alphabetic() || matches!(bytes[0], b'_' | b'$'))
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'))
}

fn single_quoted_literal(text: &str) -> Option<&str> {
    let mut chars = text.char_indices();
    while let Some((i, ch)) = chars.next() {
        if ch == '\\' {
            chars.next()?;
        } else if ch == '\'' {
            return Some(&text[..i]);
        }
    }
    None
}

/// Unescapes a JS single-quoted string while leaving `\u` for `serde_json`,
/// copying unescaped spans in bulk.
fn unescape(literal: &str) -> Option<String> {
    let bytes = literal.as_bytes();
    let mut out = String::with_capacity(literal.len());
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        if start < i {
            out.push_str(&literal[start..i]);
        }
        i += 1;
        let esc = *bytes.get(i)?;
        match esc {
            b'x' => {
                let hi = crate::http::hex_val(*bytes.get(i + 1)?)?;
                let lo = crate::http::hex_val(*bytes.get(i + 2)?)?;
                out.push(char::from((hi << 4) | lo));
                i += 3;
            }
            b'u' => {
                out.push_str("\\u");
                i += 1;
            }
            b'n' => {
                out.push('\n');
                i += 1;
            }
            b't' => {
                out.push('\t');
                i += 1;
            }
            b'r' => {
                out.push('\r');
                i += 1;
            }
            _ => {
                let ch = literal[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        start = i;
    }
    if start < literal.len() {
        out.push_str(&literal[start..]);
    }
    Some(out)
}

struct Interpreter {
    url: Url,
    script: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterpreterSource {
    Disk,
    Network,
}

fn interpreter_cache_dir() -> PathBuf {
    crate::settings::data_dir().join("potokens")
}

fn interpreter_cache_path(dir: &Path, url: &Url) -> PathBuf {
    dir.join(format!("{:x}.js", Sha256::digest(url.as_str().as_bytes())))
}

fn read_cached_interpreter(dir: &Path, url: &Url) -> Option<String> {
    let path = interpreter_cache_path(dir, url);
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .ok()?
        .take(INTERPRETER_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() || bytes.len() > INTERPRETER_LIMIT {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    let Ok(script) = String::from_utf8(bytes) else {
        let _ = std::fs::remove_file(&path);
        return None;
    };
    crate::settings::touch(&path);
    Some(script)
}

fn write_cached_interpreter(dir: &Path, url: &Url, script: &str) {
    if script.is_empty() || script.len() > INTERPRETER_LIMIT {
        return;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let path = interpreter_cache_path(dir, url);
    if crate::settings::write_atomic(&path, script.as_bytes()).is_ok() {
        prune_cached_interpreters(dir);
    }
}

fn remove_cached_interpreter(dir: &Path, url: &Url) {
    let _ = std::fs::remove_file(interpreter_cache_path(dir, url));
}

fn prune_cached_interpreters(dir: &Path) {
    crate::settings::prune_count(dir, MAX_CACHED_INTERPRETERS, |path| {
        path.extension().is_some_and(|e| e == "js")
    });
}

const UA_CACHE_LIMIT: usize = 512;
const TOKEN_CACHE_LIMIT: u64 = 128 * 1024;
const TOKEN_MIN_REMAINING_SECS: u64 = 60;

fn ua_cache_path(dir: &Path) -> PathBuf {
    dir.join("ua.txt")
}

fn token_cache_path(dir: &Path) -> PathBuf {
    dir.join("tokens.json")
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Serialize, Deserialize)]
struct SavedToken {
    video_id: String,
    value: String,
    expires_unix: u64,
}

#[derive(Serialize, Deserialize)]
struct SavedTokens {
    user_agent: String,
    entries: Vec<SavedToken>,
}

/// Restores non-expired minted PO tokens from disk so restarts skip cold BotGuard
/// embed HTML + GenerateIT fetches for recently played or queued tracks.
fn read_cached_tokens(
    dir: &Path,
    now: Instant,
    now_unix: u64,
) -> Vec<(String, MintedToken, Instant)> {
    let Some(saved) =
        crate::settings::read_json_within::<SavedTokens>(&token_cache_path(dir), TOKEN_CACHE_LIMIT)
    else {
        return Vec::new();
    };
    let ua = saved.user_agent.trim();
    if ua.is_empty() || ua.len() > UA_CACHE_LIMIT || !ua.bytes().all(|b| (0x20..=0x7e).contains(&b))
    {
        return Vec::new();
    }
    // Only reuse tokens matching the persisted WebView2 UA so requests stay consistent.
    if let Some(known) = read_cached_ua(dir)
        && known.as_ref() != ua
    {
        return Vec::new();
    }
    let user_agent: Arc<str> = Arc::from(ua);
    let max_secs = MAX_LIFETIME.as_secs();
    let mut out = Vec::with_capacity(saved.entries.len().min(KEPT));
    for entry in saved.entries.into_iter().take(KEPT) {
        let remaining = entry.expires_unix.saturating_sub(now_unix);
        if entry.video_id.is_empty()
            || entry.value.is_empty()
            || remaining < TOKEN_MIN_REMAINING_SECS
            || remaining > max_secs
        {
            continue;
        }
        out.push((
            entry.video_id,
            MintedToken {
                value: entry.value,
                user_agent: Arc::clone(&user_agent),
            },
            now + Duration::from_secs(remaining),
        ));
    }
    out
}

fn write_cached_tokens(dir: &Path, user_agent: &str, entries: Vec<SavedToken>) -> bool {
    if user_agent.is_empty() || user_agent.len() > UA_CACHE_LIMIT {
        return false;
    }
    if entries.is_empty() {
        remove_cached_tokens(dir);
        return true;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let saved = SavedTokens {
        user_agent: user_agent.to_owned(),
        entries,
    };
    crate::settings::save_json(&token_cache_path(dir), &saved, "PO tokens")
}

fn remove_cached_tokens(dir: &Path) {
    let _ = std::fs::remove_file(token_cache_path(dir));
}

/// Serialises off-thread token saves and discards so an older save finishing
/// late can never resurrect tokens after `discard`.
struct TokenDisk {
    written: Mutex<u64>,
}

impl TokenDisk {
    fn new() -> Self {
        Self {
            written: Mutex::new(0),
        }
    }

    fn save(&self, ticket: u64, dir: &Path, user_agent: &str, entries: Vec<SavedToken>) -> bool {
        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        if ticket <= *written {
            return false;
        }
        if write_cached_tokens(dir, user_agent, entries) {
            *written = ticket;
            true
        } else {
            false
        }
    }

    fn discard(&self, ticket: u64, dir: &Path) {
        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        if ticket <= *written {
            return;
        }
        remove_cached_tokens(dir);
        // Always advance past a discard so an older save never writes refused tokens.
        *written = ticket;
    }
}

fn read_cached_ua(dir: &Path) -> Option<Arc<str>> {
    let mut bytes = Vec::new();
    std::fs::File::open(ua_cache_path(dir))
        .ok()?
        .take(UA_CACHE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() || bytes.len() > UA_CACHE_LIMIT {
        return None;
    }
    let text = std::str::from_utf8(&bytes).ok()?.trim();
    let valid = !text.is_empty() && text.bytes().all(|b| (0x20..=0x7e).contains(&b));
    valid.then(|| Arc::from(text))
}

fn write_cached_ua(dir: &Path, ua: &str) {
    if ua.is_empty() || ua.len() > UA_CACHE_LIMIT {
        return;
    }
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let _ = crate::settings::write_atomic(&ua_cache_path(dir), ua.as_bytes());
}

/// Cached Chromium UA reported by the hidden WebView2 (persisted to `potokens/ua.txt`).
static WEBVIEW_UA: Mutex<Option<Arc<str>>> = Mutex::new(None);

enum Cmd {
    Eval {
        id: u64,
        script: String,
        reply: oneshot::Sender<Result<String, String>>,
    },
    Close,
}

#[derive(Deserialize)]
struct IpcMessage {
    id: u64,
    ok: Option<String>,
    err: Option<String>,
}

/// Serialises WebView2 teardown/start so `webview-botguard` is never opened twice.
static RUNTIME_START: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static LAST_EXIT: Mutex<Option<oneshot::Receiver<()>>> = Mutex::new(None);
const TEARDOWN_WAIT: Duration = Duration::from_secs(5);

/// Hidden offscreen WebView2 running on a dedicated STA thread.
struct BotGuardRuntime {
    cmd_tx: mpsc::Sender<Cmd>,
    wake: Arc<WakeEvent>,
    next_id: AtomicU64,
    terminated: Arc<AtomicBool>,
    user_agent: Arc<str>,
}

impl Drop for BotGuardRuntime {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(Cmd::Close);
        self.wake.signal();
    }
}

impl BotGuardRuntime {
    async fn start() -> Result<Self, BotGuardError> {
        let _serial = RUNTIME_START
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;
        let previous = LAST_EXIT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(previous) = previous {
            let _ = tokio::time::timeout(TEARDOWN_WAIT, previous).await;
        }

        let wake = Arc::new(WakeEvent::new().ok_or(BotGuardError::Vm)?);
        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<String, String>>();
        let (exit_tx, exit_rx) = oneshot::channel::<()>();
        let terminated = Arc::new(AtomicBool::new(false));
        let wake_bg = Arc::clone(&wake);
        let term_bg = Arc::clone(&terminated);

        std::thread::Builder::new()
            .name("botguard-webview".into())
            .spawn(move || {
                run_webview_thread(cmd_rx, ready_tx, wake_bg, term_bg, exit_tx);
            })
            .map_err(|_| BotGuardError::Vm)?;
        *LAST_EXIT.lock().unwrap_or_else(PoisonError::into_inner) = Some(exit_rx);

        let guard = RuntimeGuard {
            cmd_tx: cmd_tx.clone(),
            wake: Arc::clone(&wake),
            armed: true,
        };
        let user_agent = ready_rx
            .await
            .map_err(|_| BotGuardError::Vm)?
            .map_err(|e| {
                log::debug!("BotGuard WebView2 failed to start: {e}");
                BotGuardError::Vm
            })?;
        let user_agent: Arc<str> = Arc::from(user_agent);
        let (user_agent, persist_ua) = {
            let mut slot = WEBVIEW_UA.lock().unwrap_or_else(PoisonError::into_inner);
            match slot.as_ref() {
                Some(known) if known.as_ref() == user_agent.as_ref() => (Arc::clone(known), false),
                _ => {
                    *slot = Some(Arc::clone(&user_agent));
                    (user_agent, true)
                }
            }
        };
        if persist_ua {
            let dir = interpreter_cache_dir();
            let ua = Arc::clone(&user_agent);
            tokio::task::spawn_blocking(move || write_cached_ua(&dir, &ua));
        }
        let mut guard = guard;
        guard.armed = false;
        Ok(Self {
            cmd_tx,
            wake,
            next_id: AtomicU64::new(1),
            terminated,
            user_agent,
        })
    }

    fn has_terminated(&self) -> bool {
        self.terminated.load(Ordering::Acquire)
    }

    async fn eval_raw(&self, id: u64, script: String) -> Result<String, BotGuardError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(Cmd::Eval {
                id,
                script,
                reply: reply_tx,
            })
            .map_err(|_| BotGuardError::Vm)?;
        self.wake.signal();
        match reply_rx.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(e)) => {
                log::debug!("BotGuard JS step failed: {e}");
                Err(BotGuardError::Vm)
            }
            Err(_) => Err(BotGuardError::Vm),
        }
    }

    async fn eval(&self, body: &str) -> Result<String, BotGuardError> {
        if self.has_terminated() {
            return Err(BotGuardError::Vm);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut script = String::with_capacity(body.len() + PRELUDE.len() + 320);
        push_eval_prefix(&mut script);
        script.push_str(body);
        push_eval_suffix(&mut script, id);
        self.eval_raw(id, script).await
    }

    async fn snapshot(
        &self,
        challenge: &Challenge,
        interpreter: &str,
    ) -> Result<String, BotGuardError> {
        if self.has_terminated() {
            return Err(BotGuardError::Vm);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cap = PRELUDE.len()
            + challenge.config.len()
            + interpreter.len()
            + (interpreter.len() / 8)
            + challenge.program.len()
            + challenge.global_name.len()
            + 1024;
        let mut script = String::with_capacity(cap);
        push_eval_prefix(&mut script);
        // Escape the literals straight into the buffer, skipping a copy of the large interpreter.
        let mut bytes = script.into_bytes();
        for (prefix, value) in [
            ("const config = ", challenge.config.as_str()),
            ("; const interpreter = ", interpreter),
            ("; const program = ", challenge.program.as_str()),
            ("; const globalName = ", challenge.global_name.as_str()),
        ] {
            bytes.extend_from_slice(prefix.as_bytes());
            serde_json::to_writer(&mut bytes, value).map_err(|_| BotGuardError::Vm)?;
        }
        let mut script = String::from_utf8(bytes).map_err(|_| BotGuardError::Vm)?;
        script.push_str(
            "; window.yt = { config_: JSON.parse(config) }; \
             new Function(interpreter)(); \
             const vm = window[globalName]; \
             if (typeof vm?.a !== 'function') throw new Error('no VM'); \
             const snapshot = await within(new Promise(started => vm.a(program, started, true, \
             undefined, () => {}, [[], []], undefined, false, \
             [() => {}, () => {}, () => {}, () => {}, () => {}])), 10000); \
             const signals = []; \
             const response = await within(new Promise(done => \
             snapshot(done, [undefined, undefined, signals, undefined])), 10000); \
             if (typeof response !== 'string' || !response) throw new Error('no response'); \
             window.lilyBotGuard = { signals }; \
             return response;",
        );
        push_eval_suffix(&mut script, id);
        let response = self.eval_raw(id, script).await?;
        (!response.is_empty())
            .then_some(response)
            .ok_or(BotGuardError::Vm)
    }

    async fn start_minter(&self, integrity_token: &str) -> Result<(), BotGuardError> {
        let token = serde_json::to_string(integrity_token).map_err(|_| BotGuardError::Vm)?;
        let body = format!(
            "const token = {token}; \
             const raw = atob(token); \
             const bytes = new Uint8Array(raw.length); \
             for (let i = 0; i < raw.length; i++) bytes[i] = raw.charCodeAt(i); \
             const factory = window.lilyBotGuard?.signals[0]; \
             if (typeof factory !== 'function') throw new Error('no minter'); \
             const mint = await within(factory(bytes), 10000); \
             if (typeof mint !== 'function') throw new Error('no minter'); \
             window.lilyBotGuard.mint = mint; \
             return 'ok';"
        );
        let _ = self.eval(&body).await?;
        Ok(())
    }

    async fn mint(&self, identifier: &str) -> Result<String, BotGuardError> {
        let id = serde_json::to_string(identifier).map_err(|_| BotGuardError::Vm)?;
        let body = format!(
            "const identifier = {id}; \
             const mint = window.lilyBotGuard?.mint; \
             if (typeof mint !== 'function') throw new Error('no minter'); \
             const bytes = await within(mint(new TextEncoder().encode(identifier)), 5000); \
             if (!(bytes instanceof Uint8Array) || bytes.length === 0) throw new Error('no token'); \
             let bin = ''; \
             for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]); \
             return btoa(bin).replace(/\\+/g, '-').replace(/\\//g, '_');"
        );
        let token = self.eval(&body).await?;
        (!token.is_empty())
            .then_some(token)
            .ok_or(BotGuardError::Vm)
    }
}

fn push_eval_prefix(out: &mut String) {
    out.push_str("(async () => { try { ");
    out.push_str(PRELUDE);
    out.push_str(" const __v = await (async () => { ");
}

fn push_eval_suffix(out: &mut String, id: u64) {
    let _ = write!(
        out,
        " }})(); \
         if (typeof __v !== 'string') throw new Error('expected string result'); \
         window.ipc.postMessage(JSON.stringify({{ id: {id}, ok: __v }})); }} \
         catch (e) {{ window.ipc.postMessage(JSON.stringify({{ id: {id}, \
         err: String(e && e.message ? e.message : e) }})); }} }})();"
    );
}

/// Tears down the WebView2 thread if `start()` is dropped or times out.
#[allow(dead_code)] // the Windows host's resource filter and the test below read it
fn is_local_uri(uri: &str) -> bool {
    uri.get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("blob:"))
        || uri
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
        || uri
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("about:"))
}

struct RuntimeGuard {
    cmd_tx: mpsc::Sender<Cmd>,
    wake: Arc<WakeEvent>,
    armed: bool,
}

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.cmd_tx.send(Cmd::Close);
            self.wake.signal();
        }
    }
}

type PendingReplies = Rc<RefCell<HashMap<u64, oneshot::Sender<Result<String, String>>>>>;

fn drain_cmds(
    cmd_rx: &mpsc::Receiver<Cmd>,
    webview: &wry::WebView,
    pending: &PendingReplies,
) -> bool {
    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd {
            Cmd::Eval { id, script, reply } => {
                pending.borrow_mut().insert(id, reply);
                if let Err(e) = webview.evaluate_script(&script)
                    && let Some(tx) = pending.borrow_mut().remove(&id)
                {
                    let _ = tx.send(Err(e.to_string()));
                }
            }
            Cmd::Close => return true,
        }
    }
    false
}

struct Minter {
    runtime: BotGuardRuntime,
    built: Instant,
    expires: Instant,
}

type BuildResult = Result<Arc<Minter>, BotGuardError>;

struct InFlightBuild {
    rx: watch::Receiver<Option<BuildResult>>,
    abort: tokio::task::AbortHandle,
    seq: u64,
}

type MintResult = Result<MintedToken, BotGuardError>;

struct State {
    tokens: LruCache<String, (MintedToken, Instant)>,
    minter: Option<Arc<Minter>>,
    building: Option<InFlightBuild>,
    /// Concurrent `mint_token` callers for the same `video_id` share one WebView2 call;
    /// the flag marks a cold-start leader, the only kind a cold-start caller may join.
    minting: HashMap<String, (u64, bool, watch::Receiver<Option<MintResult>>)>,
    mint_seq: u64,
    failed: Option<(Instant, BotGuardError)>,
    failures: u32,
    closing: Option<tokio::task::JoinHandle<()>>,
    /// Bumped on every idle reschedule or close so stale timers do nothing.
    idle_seq: u64,
    /// Bumped by `discard`, so an in-flight mint keeps nothing.
    generation: u64,
    // Bumped by `evict` and `discard` so cancelled in-flight builds never repopulate the cache.
    evict_seq: u64,
    /// Orders off-thread saves and discards for `tokens.json`.
    disk_seq: u64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            tokens: LruCache::new(KEPT),
            minter: None,
            building: None,
            minting: HashMap::new(),
            mint_seq: 0,
            failed: None,
            failures: 0,
            closing: None,
            idle_seq: 0,
            generation: 0,
            evict_seq: 0,
            disk_seq: 0,
        }
    }
}

impl State {
    fn cool_off(&self) -> Duration {
        cool_off_for(self.failures)
    }

    fn fail(&mut self, error: BotGuardError, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        self.failed = Some((now, error));
    }

    fn close(&mut self) {
        self.idle_seq = self.idle_seq.wrapping_add(1);
        if let Some(handle) = self.closing.take() {
            handle.abort();
        }
        self.minter = None;
    }

    // Closes any live minter and cancels any in-flight build so it can't repopulate later.
    fn evict(&mut self) {
        self.evict_seq = self.evict_seq.wrapping_add(1);
        if let Some(build) = self.building.take() {
            build.abort.abort();
        }
        self.close();
    }

    fn close_if_idle(&mut self, seq: u64) -> bool {
        if self.idle_seq == seq {
            self.close();
            true
        } else {
            false
        }
    }

    fn available(&self, video_id: Option<&str>, now: Instant) -> Result<(), BotGuardError> {
        if let Some(id) = video_id
            && self.tokens.peek(id).is_some_and(|(_, exp)| *exp > now)
        {
            return Ok(());
        }
        if let Some((at, err)) = &self.failed
            && now.saturating_duration_since(*at) < self.cool_off()
        {
            return Err(err.clone());
        }
        Ok(())
    }

    fn ready_for(&self, video_id: &str, now: Instant) -> bool {
        self.tokens
            .peek(video_id)
            .is_some_and(|(_, exp)| *exp > now)
            || self
                .minter
                .as_ref()
                .is_some_and(|m| m.expires > now && !m.runtime.has_terminated())
    }

    fn discard(&mut self, now: Instant) {
        self.generation += 1;
        self.tokens.clear();
        self.minting.clear();
        if let Some(minter) = &self.minter
            && now.saturating_duration_since(minter.built) < TRIAL
        {
            self.fail(BotGuardError::Refused, now);
        }
        self.evict();
    }

    fn cache_token(&mut self, video_id: &str, token: MintedToken, expires: Instant, now: Instant) {
        if self.tokens.len() >= KEPT {
            self.tokens.retain(|_, (_, exp)| *exp > now);
        }
        self.tokens.set(video_id.to_owned(), (token, expires));
    }
}

fn cool_off_for(failures: u32) -> Duration {
    let shift = 2 * failures.saturating_sub(1).min(4);
    (COOL_OFF * (1u32 << shift)).min(MAX_COOL_OFF)
}

struct IntegrityAnswer(String, u64);

impl<'de> Deserialize<'de> for IntegrityAnswer {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = IntegrityAnswer;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a [token, seconds, ...] JSON array")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let token: String = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                let seconds: u64 = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(1, &self))?;
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(IntegrityAnswer(token, seconds))
            }
        }
        deserializer.deserialize_seq(V)
    }
}

fn parse_integrity(body: &str) -> Result<(String, Duration), BotGuardError> {
    let IntegrityAnswer(token, seconds) =
        serde_json::from_str(body).map_err(|_| BotGuardError::Refused)?;
    if token.is_empty() || seconds == 0 {
        return Err(BotGuardError::Refused);
    }
    let mut bytes = token.into_bytes();
    for b in &mut bytes {
        match *b {
            b'-' => *b = b'+',
            b'_' => *b = b'/',
            b'.' => *b = b'=',
            _ => {}
        }
    }
    let standard = String::from_utf8(bytes).map_err(|_| BotGuardError::Refused)?;
    Ok((standard, Duration::from_secs(seconds)))
}

async fn fetch_challenge(
    user_agent: &str,
) -> Result<(Challenge, Interpreter, InterpreterSource), BotGuardError> {
    let req = crate::http::client()
        .get(CHALLENGE_URL)
        .header(reqwest::header::USER_AGENT, user_agent)
        .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.7")
        .header(reqwest::header::COOKIE, CONSENT_COOKIE);
    let html = crate::http::text(req, "BotGuard challenge failed").await?;
    let challenge = Challenge::parse(&html).ok_or(BotGuardError::Page)?;
    let dir = interpreter_cache_dir();
    let url = challenge.interpreter.clone();
    let disk = tokio::task::spawn_blocking(move || read_cached_interpreter(&dir, &url))
        .await
        .ok()
        .flatten();
    if let Some(script) = disk {
        let interpreter = Interpreter {
            url: challenge.interpreter.clone(),
            script,
        };
        return Ok((challenge, interpreter, InterpreterSource::Disk));
    }
    let script =
        crate::http::botguard_script(&challenge.interpreter, user_agent, INTERPRETER_LIMIT).await?;
    let interpreter = Interpreter {
        url: challenge.interpreter.clone(),
        script,
    };
    Ok((challenge, interpreter, InterpreterSource::Network))
}

/// Validates an interpreter via `run_snapshot` before persisting to disk, evicting broken disk copies.
/// The disk write is detached so it stays off the playback path.
async fn validated_snapshot<Fut>(
    dir: PathBuf,
    interpreter: &Interpreter,
    source: InterpreterSource,
    run_snapshot: Fut,
) -> Result<String, BotGuardError>
where
    Fut: std::future::Future<Output = Result<String, BotGuardError>>,
{
    match run_snapshot.await {
        Ok(attestation) => {
            if source == InterpreterSource::Network {
                let url = interpreter.url.clone();
                let script = interpreter.script.clone();
                tokio::task::spawn_blocking(move || {
                    write_cached_interpreter(&dir, &url, &script);
                });
            }
            Ok(attestation)
        }
        Err(err) => {
            if source == InterpreterSource::Disk {
                let url = interpreter.url.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    remove_cached_interpreter(&dir, &url);
                })
                .await;
            }
            Err(err)
        }
    }
}

async fn fetch_integrity_token(
    attestation: &str,
    user_agent: &str,
) -> Result<(String, Duration), BotGuardError> {
    let body = serde_json::json!([REQUEST_KEY, attestation]).to_string();
    let req = crate::http::client()
        .post(GENERATE_URL)
        .header(reqwest::header::CONTENT_TYPE, "application/json+protobuf")
        .header("X-Goog-Api-Key", API_KEY)
        .header("X-User-Agent", "grpc-web-javascript/0.1")
        .header(reqwest::header::USER_AGENT, user_agent)
        .body(body);
    let text = crate::http::text(req, "GenerateIT failed").await?;
    parse_integrity(&text)
}

async fn build_minter() -> Result<Minter, BotGuardError> {
    let started = Instant::now();
    let dir = interpreter_cache_dir();
    let cached_ua = WEBVIEW_UA
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let known_ua = match cached_ua {
        Some(ua) => Some(ua),
        None => {
            let ua_dir = dir.clone();
            let disk = tokio::task::spawn_blocking(move || read_cached_ua(&ua_dir))
                .await
                .ok()
                .flatten();
            if let Some(ua) = &disk {
                let mut slot = WEBVIEW_UA.lock().unwrap_or_else(PoisonError::into_inner);
                if slot.is_none() {
                    *slot = Some(Arc::clone(ua));
                }
            }
            disk
        }
    };
    let (runtime, fetched) = if let Some(known_ua) = known_ua {
        let (rt, page) = tokio::join!(BotGuardRuntime::start(), fetch_challenge(&known_ua));
        let runtime = rt?;
        let fetched = if runtime.user_agent.as_ref() == known_ua.as_ref() {
            page?
        } else {
            fetch_challenge(&runtime.user_agent).await?
        };
        (runtime, fetched)
    } else {
        let runtime = BotGuardRuntime::start().await?;
        let fetched = fetch_challenge(&runtime.user_agent).await?;
        (runtime, fetched)
    };
    let (challenge, mut interpreter, source) = fetched;
    let attestation = match validated_snapshot(
        dir.clone(),
        &interpreter,
        source,
        runtime.snapshot(&challenge, &interpreter.script),
    )
    .await
    {
        Ok(attestation) => attestation,
        Err(_) if source == InterpreterSource::Disk && !runtime.has_terminated() => {
            // Evicted a broken disk copy; retry once with a fresh download.
            let script = crate::http::botguard_script(
                &challenge.interpreter,
                &runtime.user_agent,
                INTERPRETER_LIMIT,
            )
            .await?;
            interpreter = Interpreter {
                url: challenge.interpreter.clone(),
                script,
            };
            validated_snapshot(
                dir,
                &interpreter,
                InterpreterSource::Network,
                runtime.snapshot(&challenge, &interpreter.script),
            )
            .await?
        }
        Err(err) => return Err(err),
    };
    let (integrity, lifetime) = fetch_integrity_token(&attestation, &runtime.user_agent).await?;
    runtime.start_minter(&integrity).await?;
    let usable = lifetime
        .min(MAX_LIFETIME)
        .saturating_sub(MARGIN)
        .max(MIN_LIFETIME);
    log::info!(
        "BotGuard ready in {} ms, minting for {} s",
        started.elapsed().as_millis(),
        lifetime.as_secs()
    );
    Ok(Minter {
        runtime,
        built: started,
        expires: started + usable,
    })
}

static SHARED: OnceLock<PoTokens> = OnceLock::new();

struct PoTokens {
    state: Mutex<State>,
    loaded: OnceCell<()>,
    disk: TokenDisk,
}

impl PoTokens {
    fn shared() -> &'static Self {
        SHARED.get_or_init(|| Self {
            state: Mutex::new(State::default()),
            loaded: OnceCell::new(),
            disk: TokenDisk::new(),
        })
    }

    /// Loads persisted tokens once off-thread so startup never blocks the UI.
    async fn ensure_loaded(&'static self) {
        self.loaded
            .get_or_init(|| async {
                let dir = interpreter_cache_dir();
                let entries = tokio::task::spawn_blocking(move || {
                    read_cached_tokens(&dir, Instant::now(), unix_now())
                })
                .await
                .unwrap_or_default();
                let mut state = self.lock();
                if state.generation == 0 {
                    let now = Instant::now();
                    for (video_id, token, expires) in entries {
                        if state.tokens.peek(&video_id).is_none() {
                            state.cache_token(&video_id, token, expires, now);
                        }
                    }
                }
            })
            .await;
    }

    fn snapshot_tokens(
        state: &State,
        now: Instant,
        now_unix: u64,
    ) -> Option<(String, Vec<SavedToken>)> {
        let mut user_agent: Option<&str> = None;
        let mut entries = Vec::new();
        for (video_id, (token, expires)) in state.tokens.iter() {
            let remaining = expires.saturating_duration_since(now).as_secs();
            if remaining < TOKEN_MIN_REMAINING_SECS {
                continue;
            }
            let ua = *user_agent.get_or_insert(token.user_agent.as_ref());
            if token.user_agent.as_ref() != ua {
                continue;
            }
            entries.push(SavedToken {
                video_id: video_id.clone(),
                value: token.value.clone(),
                expires_unix: now_unix.saturating_add(remaining),
            });
        }
        Some((user_agent?.to_owned(), entries))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn schedule_idle(&'static self, state: &mut State) {
        if let Some(handle) = state.closing.take() {
            handle.abort();
        }
        state.idle_seq = state.idle_seq.wrapping_add(1);
        let seq = state.idle_seq;
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        state.closing = Some(rt.spawn(async move {
            tokio::time::sleep(IDLE).await;
            self.lock().close_if_idle(seq);
        }));
    }

    fn existing_minter(&self) -> Option<Arc<Minter>> {
        let state = self.lock();
        let now = Instant::now();
        state
            .minter
            .as_ref()
            .filter(|m| m.expires > now && !m.runtime.has_terminated())
            .cloned()
    }

    async fn live_minter(&'static self) -> Result<Arc<Minter>, BotGuardError> {
        let mut rx = {
            let mut state = self.lock();
            let now = Instant::now();
            if let Some(minter) = &state.minter
                && minter.expires > now
                && !minter.runtime.has_terminated()
            {
                return Ok(Arc::clone(minter));
            }
            state.close();
            state.available(None, now)?;
            // A finished build still listed here panicked before clearing itself.
            if state
                .building
                .as_ref()
                .is_some_and(|b| b.abort.is_finished())
            {
                state.building = None;
            }
            if let Some(build) = &state.building {
                build.rx.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                let seq = state.evict_seq;
                let handle = tokio::spawn(async move {
                    let built = match tokio::time::timeout(BUILD_LIMIT, build_minter()).await {
                        Ok(Ok(minter)) => Ok(Arc::new(minter)),
                        Ok(Err(e)) => Err(e),
                        Err(_) => Err(BotGuardError::TimedOut),
                    };
                    let mut stale_minter = None;
                    let outcome = {
                        let mut state = self.lock();
                        if state.evict_seq != seq {
                            stale_minter = built.ok();
                            Err(BotGuardError::Vm)
                        } else {
                            if state.building.as_ref().is_some_and(|b| b.seq == seq) {
                                state.building = None;
                            }
                            match built {
                                Ok(minter) => {
                                    state.minter = Some(Arc::clone(&minter));
                                    state.failed = None;
                                    self.schedule_idle(&mut state);
                                    Ok(minter)
                                }
                                Err(e) => {
                                    state.fail(e.clone(), Instant::now());
                                    Err(e)
                                }
                            }
                        }
                    };
                    drop(stale_minter);
                    let _ = tx.send(Some(outcome));
                });
                state.building = Some(InFlightBuild {
                    rx: rx.clone(),
                    abort: handle.abort_handle(),
                    seq,
                });
                rx
            }
        };

        let waited = tokio::time::timeout(BUILD_LIMIT, async {
            loop {
                if let Some(res) = rx.borrow().clone() {
                    return res;
                }
                if rx.changed().await.is_err() {
                    return Err(BotGuardError::Vm);
                }
            }
        })
        .await;
        match waited {
            Ok(res) => res,
            Err(_) => Err(BotGuardError::TimedOut),
        }
    }

    async fn mint_token(
        &'static self,
        video_id: &str,
        cold_start: bool,
    ) -> Result<MintedToken, BotGuardError> {
        struct MintGuard {
            po: &'static PoTokens,
            video_id: String,
            seq: u64,
            armed: bool,
        }
        impl Drop for MintGuard {
            fn drop(&mut self) {
                if self.armed {
                    let mut state = self.po.lock();
                    if state
                        .minting
                        .get(&self.video_id)
                        .is_some_and(|(s, ..)| *s == self.seq)
                    {
                        state.minting.remove(&self.video_id);
                    }
                }
            }
        }

        loop {
            enum Action {
                Cached(MintedToken),
                NoWarmMinter,
                Wait(watch::Receiver<Option<MintResult>>),
                Lead(u64, watch::Sender<Option<MintResult>>),
            }
            let action = {
                let mut state = self.lock();
                let now = Instant::now();
                let cached = match state.tokens.get(video_id) {
                    Some((token, exp)) if *exp > now => Some(token.clone()),
                    Some(_) => {
                        state.tokens.remove(video_id);
                        None
                    }
                    None => None,
                };
                if let Some(token) = cached {
                    Action::Cached(token)
                } else if let Some((_, _, rx)) = state
                    .minting
                    .get(video_id)
                    .filter(|(_, leader_cold, _)| can_join_mint(*leader_cold, cold_start))
                {
                    Action::Wait(rx.clone())
                } else if !cold_start
                    && !state
                        .minter
                        .as_ref()
                        .is_some_and(|m| m.expires > now && !m.runtime.has_terminated())
                {
                    Action::NoWarmMinter
                } else {
                    state.mint_seq = state.mint_seq.wrapping_add(1);
                    let seq = state.mint_seq;
                    let (tx, rx) = watch::channel(None);
                    state
                        .minting
                        .insert(video_id.to_owned(), (seq, cold_start, rx));
                    Action::Lead(seq, tx)
                }
            };
            match action {
                Action::Cached(token) => return Ok(token),
                Action::NoWarmMinter => return Err(BotGuardError::Vm),
                Action::Wait(mut rx) => loop {
                    if let Some(res) = rx.borrow().clone() {
                        return res;
                    }
                    if rx.changed().await.is_err() {
                        break;
                    }
                },
                Action::Lead(seq, tx) => {
                    let mut guard = MintGuard {
                        po: self,
                        video_id: video_id.to_owned(),
                        seq,
                        armed: true,
                    };
                    let res = self.mint_token_uncached(video_id, cold_start).await;
                    {
                        let mut state = self.lock();
                        if state.minting.get(video_id).is_some_and(|(s, ..)| *s == seq) {
                            state.minting.remove(video_id);
                        }
                    }
                    guard.armed = false;
                    let _ = tx.send(Some(res.clone()));
                    return res;
                }
            }
        }
    }

    async fn mint_token_uncached(
        &'static self,
        video_id: &str,
        cold_start: bool,
    ) -> Result<MintedToken, BotGuardError> {
        for retrying in [false, true] {
            let minter = if cold_start {
                self.live_minter().await?
            } else {
                self.existing_minter().ok_or(BotGuardError::Vm)?
            };
            let generation = self.lock().generation;
            let minted = tokio::time::timeout(MINT_LIMIT, minter.runtime.mint(video_id)).await;
            match minted {
                Ok(Ok(value)) => {
                    let mut state = self.lock();
                    if state.generation != generation {
                        return Err(BotGuardError::Refused);
                    }
                    let now = Instant::now();
                    if now.saturating_duration_since(minter.built) > TRIAL {
                        state.failures = 0;
                    }
                    let token = MintedToken {
                        value,
                        user_agent: Arc::clone(&minter.runtime.user_agent),
                    };
                    state.cache_token(video_id, token.clone(), minter.expires, now);
                    let to_save =
                        Self::snapshot_tokens(&state, now, unix_now()).map(|(ua, entries)| {
                            state.disk_seq += 1;
                            (state.disk_seq, ua, entries)
                        });
                    self.schedule_idle(&mut state);
                    drop(state);
                    if let Some((ticket, ua, entries)) = to_save {
                        let dir = interpreter_cache_dir();
                        tokio::task::spawn_blocking(move || {
                            self.disk.save(ticket, &dir, &ua, entries);
                        });
                    }
                    return Ok(token);
                }
                Ok(Err(err)) => {
                    let terminated = minter.runtime.has_terminated();
                    let retry = {
                        let mut state = self.lock();
                        let current = state
                            .minter
                            .as_ref()
                            .is_some_and(|m| Arc::ptr_eq(m, &minter));
                        if current {
                            state.close();
                        }
                        if cold_start && !retrying && terminated {
                            true
                        } else {
                            // Don't poison global cool-off if a speculative hover hit an exited WebView2.
                            if should_record_mint_failure(current, cold_start, terminated) {
                                state.fail(err.clone(), Instant::now());
                            }
                            false
                        }
                    };
                    if !retry {
                        return Err(err);
                    }
                }
                Err(_) => {
                    let mut state = self.lock();
                    let current = state
                        .minter
                        .as_ref()
                        .is_some_and(|m| Arc::ptr_eq(m, &minter));
                    if current {
                        state.close();
                        state.fail(BotGuardError::TimedOut, Instant::now());
                    }
                    return Err(BotGuardError::TimedOut);
                }
            }
        }
        Err(BotGuardError::Vm)
    }
}

fn should_record_mint_failure(current: bool, cold_start: bool, terminated: bool) -> bool {
    current && (cold_start || !terminated)
}

// A warm leader gives up on a dead minter, so a cold caller only joins a cold leader.
fn can_join_mint(leader_cold: bool, cold_start: bool) -> bool {
    leader_cold || !cold_start
}

pub(crate) async fn token(video_id: &str) -> Result<MintedToken, BotGuardError> {
    let po = PoTokens::shared();
    po.ensure_loaded().await;
    po.mint_token(video_id, true).await
}

// Mints using only an already-cached token or live minter, never cold-starting WebView2.
pub(crate) async fn warm_token(video_id: &str) -> Result<MintedToken, BotGuardError> {
    let po = PoTokens::shared();
    po.ensure_loaded().await;
    po.mint_token(video_id, false).await
}

// True when a cached token or live minter is ready so hover will not cold-start WebView2.
pub(crate) async fn ready_for(video_id: &str) -> bool {
    let po = PoTokens::shared();
    po.ensure_loaded().await;
    po.lock().ready_for(video_id, Instant::now())
}

/// Synchronously reads a non-expired cached PO token without waking Tokio or WebView2.
pub(crate) fn cached_token(video_id: &str) -> Option<String> {
    let po = SHARED.get()?;
    let state = po.lock();
    let now = Instant::now();
    state
        .tokens
        .peek(video_id)
        .filter(|(_, exp)| *exp > now)
        .map(|(tok, _)| tok.value.clone())
}

// Closes the WebView2 minter and aborts any in-flight build while keeping cached tokens.
pub(crate) fn evict() {
    if let Some(po) = SHARED.get() {
        po.lock().evict();
    }
}

pub(crate) async fn available(video_id: Option<&str>) -> Result<(), BotGuardError> {
    let po = PoTokens::shared();
    po.ensure_loaded().await;
    po.lock().available(video_id, Instant::now())
}

pub(crate) fn discard() {
    let po = PoTokens::shared();
    let ticket = {
        let mut state = po.lock();
        state.discard(Instant::now());
        state.disk_seq += 1;
        state.disk_seq
    };
    let dir = interpreter_cache_dir();
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn_blocking(move || po.disk.discard(ticket, &dir));
    } else {
        po.disk.discard(ticket, &dir);
    }
    log::info!("PO tokens refused; minting afresh");
}

pub(crate) fn prepare() {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn(async {
            let po = PoTokens::shared();
            po.ensure_loaded().await;
            let _ = po.live_minter().await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_challenge_and_rejects_bad_scripts() {
        let id = "aB3_4-5678901234567890";
        let page = format!(
            r#"<script>ytcfg.set({{"EVENT_ID":"abc"}});</script>
               <script>ytAtN({{'R': '\x7b\x22bgChallenge\x22:\x7b\x22interpreterUrl\x22:\x7b\x22privateDoNotAccessOrElseTrustedResourceUrlWrappedValue\x22:\x22//www.google.com/js/th/{id}.js\x22\x7d,\x22program\x22:\x22PROG\x22,\x22globalName\x22:\x22_bg$1\x22\x7d\x7d'}});</script>"#
        );
        let ch = Challenge::parse(&page).unwrap();
        assert_eq!(ch.config, r#"{"EVENT_ID":"abc"}"#);
        assert_eq!(
            ch.interpreter.as_str(),
            format!("https://www.google.com/js/th/{id}.js")
        );
        assert_eq!(ch.program, "PROG");
        assert_eq!(ch.global_name, "_bg$1");

        // Rejects non-google hosts and invalid JS identifiers.
        assert!(Challenge::parse(&page.replace("www.google.com", "evil.example")).is_none());
        assert!(Challenge::parse(&page.replace("_bg$1", "1bad")).is_none());
        assert!(Challenge::parse(&page.replace("PROG", "")).is_none());

        // Escaped single quotes inside ytAtN must not truncate the JSON.
        let with_escaped_quote = page.replace("PROG", r"PR\'OG");
        let ch = Challenge::parse(&with_escaped_quote).unwrap();
        assert_eq!(ch.program, "PR'OG");
        assert_eq!(single_quoted_literal(r"a\\\'b'rest"), Some(r"a\\\'b"));
        assert_eq!(single_quoted_literal(r"a\\'rest"), Some(r"a\\"));
        assert_eq!(single_quoted_literal(r"unterminated\'"), None);
    }

    #[test]
    fn allows_only_in_memory_uris_in_resource_filter() {
        assert!(is_local_uri("blob:https://www.youtube.com/123"));
        assert!(is_local_uri("data:text/javascript;base64,AA=="));
        assert!(is_local_uri("about:blank"));
        assert!(is_local_uri("BLOB:null/1"));
        assert!(!is_local_uri("https://www.youtube.com/api/jnn"));
        assert!(!is_local_uri("http://127.0.0.1:8080/"));
    }

    #[test]
    fn stale_idle_timer_does_not_close_reused_state() {
        let mut state = State::default();
        state.idle_seq = state.idle_seq.wrapping_add(1);
        let stale = state.idle_seq;
        // Rescheduling bumps `idle_seq`, so the earlier timer firing late is ignored.
        state.idle_seq = state.idle_seq.wrapping_add(1);
        let fresh = state.idle_seq;
        assert!(!state.close_if_idle(stale));
        assert_eq!(state.idle_seq, fresh);
        assert!(state.close_if_idle(fresh));
    }

    #[test]
    fn unescapes_js_literals_keeping_unicode_escapes() {
        assert_eq!(
            unescape(r#"\x7b\x22a\x22:\x22\u0041\n\t\r\'\x22\x7d"#).as_deref(),
            Some("{\"a\":\"\\u0041\n\t\r'\"}")
        );
        assert_eq!(unescape(r"\xZZ"), None);
        assert_eq!(unescape(r"abc\"), None);
    }

    #[test]
    fn parses_generate_it_integrity_answer() {
        let (tok, life) = parse_integrity(r#"["ab-cd_ef..", 43200, "extra"]"#).unwrap();
        assert_eq!(tok, "ab+cd/ef==");
        assert_eq!(life, Duration::from_secs(43200));
        assert_eq!(
            parse_integrity(r#"["", 43200]"#),
            Err(BotGuardError::Refused)
        );
        assert_eq!(
            parse_integrity(r#"["abc", 0]"#),
            Err(BotGuardError::Refused)
        );
        assert_eq!(parse_integrity("not json"), Err(BotGuardError::Refused));
    }

    #[test]
    fn backs_off_exponentially_and_caps_cache() {
        assert_eq!(cool_off_for(1), Duration::from_secs(60));
        assert_eq!(cool_off_for(2), Duration::from_secs(240));
        assert_eq!(cool_off_for(3), MAX_COOL_OFF);
        assert_eq!(cool_off_for(10), MAX_COOL_OFF);

        let t = Instant::now();
        let mut state = State::default();
        state.fail(BotGuardError::Vm, t);
        assert_eq!(state.available(None, t), Err(BotGuardError::Vm));
        assert!(state.available(None, t + COOL_OFF).is_ok());

        // Cached token bypasses cool-off until it lapses and counts as ready without a minter.
        let tok = MintedToken {
            value: "tok".into(),
            user_agent: "ua".into(),
        };
        state.cache_token("vid1", tok.clone(), t + Duration::from_secs(300), t);
        assert!(state.available(Some("vid1"), t).is_ok());
        assert!(state.ready_for("vid1", t));
        assert!(!state.ready_for("vid2", t));
        assert_eq!(state.available(Some("vid2"), t), Err(BotGuardError::Vm));

        // Closing the minter keeps already-minted tokens cached.
        state.close();
        assert!(state.ready_for("vid1", t));

        // Cache evicts the oldest entry once full (`vid1` is entry 0).
        for i in 1..KEPT {
            state.cache_token(
                &format!("v{i}"),
                tok.clone(),
                t + Duration::from_secs(300),
                t,
            );
        }
        assert_eq!(state.tokens.len(), KEPT);
        state.cache_token("overflow", tok, t + Duration::from_secs(300), t);
        assert_eq!(state.tokens.len(), KEPT);
        assert!(state.tokens.peek("overflow").is_some());
        assert!(state.tokens.peek("vid1").is_none(), "evicted oldest entry");

        // Discard bumps generation and clears cached tokens.
        state.discard(t);
        assert_eq!(state.generation, 1);
        assert!(state.tokens.is_empty());
    }

    #[test]
    fn token_lru_prunes_expired_before_evicting_and_peek_does_not_promote() {
        let t = Instant::now();
        let mut state = State::default();
        let tok = MintedToken {
            value: "tok".into(),
            user_agent: "ua".into(),
        };
        state.cache_token("v1", tok.clone(), t + Duration::from_secs(300), t);
        state.cache_token("expired", tok.clone(), t + Duration::from_secs(10), t);
        for i in 2..KEPT {
            state.cache_token(
                &format!("v{i}"),
                tok.clone(),
                t + Duration::from_secs(300),
                t,
            );
        }
        assert_eq!(state.tokens.len(), KEPT);

        // `available` peeks without promoting `v1`, and inserting prunes `expired` first.
        let later = t + Duration::from_secs(20);
        assert!(state.available(Some("v1"), later).is_ok());
        state.cache_token(
            "fresh",
            tok.clone(),
            later + Duration::from_secs(300),
            later,
        );
        assert_eq!(state.tokens.len(), KEPT);
        assert!(state.tokens.peek("expired").is_none());
        assert!(state.tokens.peek("v1").is_some());

        // Next insert evicts `v1` because `available` did not promote it.
        state.cache_token("newest", tok, later + Duration::from_secs(300), later);
        assert_eq!(state.tokens.len(), KEPT);
        assert!(state.tokens.peek("v1").is_none());
        assert!(state.tokens.peek("v2").is_some());
        assert!(state.tokens.peek("newest").is_some());
    }

    #[test]
    fn interpreter_disk_cache_reuses_touches_and_caps_at_4_files() {
        let dir = std::env::temp_dir().join(format!("lily-potokens-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let url = |n: usize| Url::parse(&format!("https://www.google.com/js/th/id{n}.js")).unwrap();

        let base = std::time::SystemTime::now() - Duration::from_secs(100);
        for i in 1..=4 {
            let u = url(i);
            write_cached_interpreter(&dir, &u, &format!("// js {i}"));
            let path = interpreter_cache_path(&dir, &u);
            let file = std::fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(base + Duration::from_secs(i as u64 * 10))
                .unwrap();
        }
        // Reading `id1` touches its mtime so `id2` becomes the oldest file.
        assert_eq!(
            read_cached_interpreter(&dir, &url(1)).as_deref(),
            Some("// js 1")
        );
        write_cached_interpreter(&dir, &url(5), "// js 5");

        assert!(interpreter_cache_path(&dir, &url(1)).exists());
        assert!(
            !interpreter_cache_path(&dir, &url(2)).exists(),
            "oldest untouched file evicted"
        );
        assert!(interpreter_cache_path(&dir, &url(3)).exists());
        assert!(interpreter_cache_path(&dir, &url(4)).exists());
        assert!(interpreter_cache_path(&dir, &url(5)).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validated_snapshot_saves_only_on_success_and_evicts_poisoned_disk_copy() {
        let dir = std::env::temp_dir().join(format!("lily-potokens-val-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let interpreter = Interpreter {
            url: Url::parse("https://www.google.com/js/th/test_interp.js").unwrap(),
            script: "// valid".into(),
        };
        let path = interpreter_cache_path(&dir, &interpreter.url);

        // Network failure never writes to disk.
        let err = rt.block_on(validated_snapshot(
            dir.clone(),
            &interpreter,
            InterpreterSource::Network,
            async { Err(BotGuardError::Vm) },
        ));
        assert_eq!(err, Err(BotGuardError::Vm));
        assert!(!path.exists());

        // Network success writes to disk.
        let ok = rt.block_on(validated_snapshot(
            dir.clone(),
            &interpreter,
            InterpreterSource::Network,
            async { Ok("attestation".into()) },
        ));
        assert_eq!(ok.as_deref(), Ok("attestation"));
        // The write is detached, so wait for it to land.
        for _ in 0..500 {
            if path.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "// valid");

        // Disk failure evicts the broken copy.
        let err = rt.block_on(validated_snapshot(
            dir.clone(),
            &interpreter,
            InterpreterSource::Disk,
            async { Err(BotGuardError::Vm) },
        ));
        assert_eq!(err, Err(BotGuardError::Vm));
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn evict_and_discard_abort_in_flight_builds_and_warm_termination_skips_cool_off() {
        assert!(!should_record_mint_failure(true, false, true));
        assert!(should_record_mint_failure(true, false, false));
        assert!(should_record_mint_failure(true, true, true));
        assert!(!should_record_mint_failure(false, true, false));
        assert!(can_join_mint(true, true));
        assert!(can_join_mint(true, false));
        assert!(can_join_mint(false, false));
        assert!(
            !can_join_mint(false, true),
            "a play never inherits a warm leader's failure"
        );

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut state = State::default();
            let (_tx, rx) = watch::channel(None);
            let handle = tokio::spawn(std::future::pending::<()>());
            state.building = Some(InFlightBuild {
                rx,
                abort: handle.abort_handle(),
                seq: state.evict_seq,
            });
            state.evict();
            assert_eq!(state.evict_seq, 1);
            assert!(state.building.is_none());
            assert!(handle.await.unwrap_err().is_cancelled());

            let (_tx, rx) = watch::channel(None);
            let handle2 = tokio::spawn(std::future::pending::<()>());
            state.building = Some(InFlightBuild {
                rx,
                abort: handle2.abort_handle(),
                seq: state.evict_seq,
            });
            state.discard(Instant::now());
            assert_eq!(state.evict_seq, 2);
            assert!(state.building.is_none());
            assert!(handle2.await.unwrap_err().is_cancelled());
        });
    }

    #[test]
    fn ua_disk_cache_round_trips_and_rejects_control_chars() {
        let dir = std::env::temp_dir().join(format!("lily-potokens-ua-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(read_cached_ua(&dir).is_none());
        let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/138.0.0.0";
        write_cached_ua(&dir, ua);
        assert_eq!(read_cached_ua(&dir).as_deref(), Some(ua));
        // Control characters in tampered file are rejected.
        std::fs::write(ua_cache_path(&dir), "bad\r\nheader").unwrap();
        assert!(read_cached_ua(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persisted_tokens_round_trip_filter_expired_and_reject_mismatched_ua() {
        let dir = std::env::temp_dir().join(format!("lily-potokens-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/138.0.0.0";
        write_cached_ua(&dir, ua);

        let now = Instant::now();
        let now_unix = 1_750_000_000u64;
        assert!(write_cached_tokens(
            &dir,
            ua,
            vec![
                SavedToken {
                    video_id: "freshVideo1".into(),
                    value: "tok-fresh".into(),
                    expires_unix: now_unix + 3600,
                },
                SavedToken {
                    video_id: "almostDone1".into(),
                    value: "tok-stale".into(),
                    expires_unix: now_unix + 30,
                },
                SavedToken {
                    video_id: "expiredVid1".into(),
                    value: "tok-old".into(),
                    expires_unix: now_unix - 10,
                },
            ],
        ));

        let loaded = read_cached_tokens(&dir, now, now_unix);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].0, "freshVideo1");
        assert_eq!(loaded[0].1.value, "tok-fresh");
        assert_eq!(loaded[0].1.user_agent.as_ref(), ua);
        assert_eq!(
            loaded[0].2.saturating_duration_since(now),
            Duration::from_secs(3600)
        );

        // Changing WebView2 UA invalidates persisted tokens cleanly.
        write_cached_ua(&dir, "Mozilla/5.0 Chrome/139.0.0.0");
        assert!(read_cached_tokens(&dir, now, now_unix).is_empty());

        // A late save issued before `discard` never resurrects refused tokens.
        write_cached_ua(&dir, ua);
        let disk = TokenDisk::new();
        let sample = |value: &str| {
            vec![SavedToken {
                video_id: "freshVideo1".into(),
                value: value.into(),
                expires_unix: now_unix + 3600,
            }]
        };
        assert!(disk.save(2, &dir, ua, sample("tok-v2")));
        disk.discard(3, &dir);
        assert!(!token_cache_path(&dir).exists());
        assert!(!disk.save(1, &dir, ua, sample("tok-stale-v1")));
        assert!(!token_cache_path(&dir).exists());
        assert!(disk.save(4, &dir, ua, sample("tok-v4")));
        let reloaded = read_cached_tokens(&dir, now, now_unix);
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded[0].1.value, "tok-v4");

        remove_cached_tokens(&dir);
        assert!(!token_cache_path(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Windows: the minter runs a hidden offscreen WebView2 on its own STA thread,
/// asked for a step at a time and answering through the page's IPC channel.
#[cfg(windows)]
mod host {
    use super::*;

struct HostWindow(NonZeroIsize);

impl HasWindowHandle for HostWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, raw_window_handle::HandleError> {
        let handle = Win32WindowHandle::new(self.0);
        // SAFETY: `HostWindow` lives through `build_as_child` on this STA thread.
        Ok(unsafe { WindowHandle::borrow_raw(handle.into()) })
    }
}

/// Auto-reset Win32 Event waking the STA loop without touching an HWND.
struct WakeEvent(HANDLE);

// SAFETY: Win32 Event handles are thread-safe to signal and wait on across threads.
unsafe impl Send for WakeEvent {}
// SAFETY: Win32 Event handles are thread-safe to signal concurrently via `SetEvent`.
unsafe impl Sync for WakeEvent {}

impl WakeEvent {
    fn new() -> Option<Self> {
        // SAFETY: creates an unnamed auto-reset event initially unsignalled.
        let handle = unsafe { CreateEventW(null(), 0, 0, null()) };
        (!handle.is_null()).then_some(Self(handle))
    }

    fn signal(&self) {
        // SAFETY: `self.0` stays open until the last `Arc<WakeEvent>` drops.
        unsafe { SetEvent(self.0) };
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for WakeEvent {
    fn drop(&mut self) {
        // SAFETY: closes the event handle once every thread has dropped its `Arc`.
        unsafe { CloseHandle(self.0) };
    }
}

struct EventHandlerVtbl {
    base: IUnknown_Vtbl,
    invoke: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> HRESULT,
}

#[repr(C)]
struct ComEventHandler<F: Fn(*mut c_void)> {
    vtbl: &'static EventHandlerVtbl,
    refs: AtomicU32,
    iid: GUID,
    callback: F,
}

impl<F: Fn(*mut c_void)> ComEventHandler<F> {
    const VTBL: EventHandlerVtbl = EventHandlerVtbl {
        base: IUnknown_Vtbl {
            QueryInterface: Self::query_interface,
            AddRef: Self::add_ref,
            Release: Self::release,
        },
        invoke: Self::invoke,
    };

    fn into_raw(iid: GUID, callback: F) -> *mut c_void {
        Box::into_raw(Box::new(Self {
            vtbl: &Self::VTBL,
            refs: AtomicU32::new(1),
            iid,
            callback,
        })) as *mut c_void
    }

    unsafe extern "system" fn query_interface(
        this: *mut c_void,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT {
        if ppv.is_null() {
            return HRESULT(E_POINTER);
        }
        // SAFETY: `ppv` is non-null per COM contract.
        unsafe { *ppv = null_mut() };
        if riid.is_null() {
            return HRESULT(E_NOINTERFACE);
        }
        // SAFETY: `this` is a live `ComEventHandler<F>` and `riid` is a valid GUID pointer.
        let (wanted, ours) = unsafe { (*riid, (*(this as *const Self)).iid) };
        if wanted == IUnknown::IID || wanted == ours {
            // SAFETY: adds one reference before returning the interface pointer.
            unsafe {
                Self::add_ref(this);
                *ppv = this;
            }
            return HRESULT(S_OK);
        }
        HRESULT(E_NOINTERFACE)
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: `this` is a live `ComEventHandler<F>` owned by COM reference count.
        unsafe {
            (*(this as *const Self))
                .refs
                .fetch_add(1, Ordering::Relaxed)
                + 1
        }
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: `this` is live; frees the box once the last reference drops.
        unsafe {
            let prev = (*(this as *const Self))
                .refs
                .fetch_sub(1, Ordering::Release);
            if prev == 1 {
                std::sync::atomic::fence(Ordering::Acquire);
                drop(Box::from_raw(this as *mut Self));
            }
            prev - 1
        }
    }

    unsafe extern "system" fn invoke(
        this: *mut c_void,
        _sender: *mut c_void,
        args: *mut c_void,
    ) -> HRESULT {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: `this` is a live `ComEventHandler<F>` during COM callback dispatch.
            unsafe { ((*(this as *const Self)).callback)(args) };
        }));
        HRESULT(S_OK)
    }
}

/// Releases a raw COM pointer on drop.
struct RawCom(*mut c_void);

impl Drop for RawCom {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: every COM interface starts with a pointer to `IUnknown_Vtbl`.
            unsafe {
                let vtbl = *(self.0 as *const *const IUnknown_Vtbl);
                ((*vtbl).Release)(self.0);
            }
        }
    }
}

/// Frees a COM task-allocated UTF-16 string on drop.
struct CoMemStr(PWSTR);

impl Drop for CoMemStr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: frees the string returned by WebView2's `get_Uri`.
            unsafe { CoTaskMemFree(self.0.0 as *const c_void) };
        }
    }
}

#[repr(C)]
struct ProcessFailedArgsVtbl {
    base: IUnknown_Vtbl,
    process_failed_kind: unsafe extern "system" fn(*mut c_void, *mut i32) -> HRESULT,
}

#[repr(C)]
struct WebResourceRequestedArgsVtbl {
    base: IUnknown_Vtbl,
    request: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    response: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
    set_response: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
}

#[repr(C)]
struct WebResourceRequestVtbl {
    base: IUnknown_Vtbl,
    uri: unsafe extern "system" fn(*mut c_void, *mut PWSTR) -> HRESULT,
}

const IID_PROCESS_FAILED_HANDLER: GUID = GUID::from_u128(0x79e0aea4_990b_42d9_aa1d_0fcc2e5bc7f1);
const IID_WEB_RESOURCE_REQUESTED_HANDLER: GUID =
    GUID::from_u128(0xab00b74c_15f1_4646_80e8_e76341d25d71);



fn hook_process_failed(webview: &wry::WebView, terminated: Arc<AtomicBool>, wake: Arc<WakeEvent>) {
    let wv = webview.webview();
    let handler = ComEventHandler::into_raw(IID_PROCESS_FAILED_HANDLER, move |args| {
        // 0 = browser exited, 1 = render exited, 2 = render unresponsive; ignore GPU resets.
        let fatal = if args.is_null() {
            true
        } else {
            let mut kind = -1i32;
            // SAFETY: `args` is a live `ICoreWebView2ProcessFailedEventArgs` from WebView2.
            let hr = unsafe {
                let vtbl = *(args as *const *const ProcessFailedArgsVtbl);
                ((*vtbl).process_failed_kind)(args, &mut kind)
            };
            hr.is_err() || matches!(kind, 0..=2)
        };
        if fatal {
            terminated.store(true, Ordering::Release);
            wake.signal();
        }
    });
    let mut token = 0i64;
    // SAFETY: registers our COM handler on `ICoreWebView2` and releases our local ref.
    unsafe {
        let _ =
            (Interface::vtable(&wv).add_ProcessFailed)(Interface::as_raw(&wv), handler, &mut token);
        let _drop = RawCom(handler);
    }
}

fn hook_block_external(webview: &wry::WebView) {
    let wv = webview.webview();
    let env = webview.environment();
    let star = wide("*");
    let forbidden = wide("Forbidden");
    let empty = wide("");

    // SAFETY: `COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL` is 0; intercepts all subresources.
    unsafe {
        let _ = (Interface::vtable(&wv).AddWebResourceRequestedFilter)(
            Interface::as_raw(&wv),
            PCWSTR(star.as_ptr()),
            std::mem::zeroed(),
        );
    }

    let handler = ComEventHandler::into_raw(IID_WEB_RESOURCE_REQUESTED_HANDLER, move |args| {
        if args.is_null() {
            return;
        }
        // SAFETY: `args` is a live `ICoreWebView2WebResourceRequestedEventArgs` from WebView2.
        unsafe {
            let vtbl = *(args as *const *const WebResourceRequestedArgsVtbl);
            let mut existing = null_mut();
            if ((*vtbl).response)(args, &mut existing).is_ok() && !existing.is_null() {
                let _release = RawCom(existing);
                return;
            }
            let mut req_ptr = null_mut();
            if ((*vtbl).request)(args, &mut req_ptr).is_err() || req_ptr.is_null() {
                return;
            }
            let _req = RawCom(req_ptr);
            let req_vtbl = *(req_ptr as *const *const WebResourceRequestVtbl);
            let mut uri_ptr = PWSTR::null();
            if ((*req_vtbl).uri)(req_ptr, &mut uri_ptr).is_ok() && !uri_ptr.is_null() {
                let _uri_mem = CoMemStr(uri_ptr);
                if uri_ptr.to_string().is_ok_and(|u| is_local_uri(&u)) {
                    return;
                }
            }
            let mut resp_ptr = null_mut();
            if (Interface::vtable(&env).CreateWebResourceResponse)(
                Interface::as_raw(&env),
                null_mut(),
                403,
                PCWSTR(forbidden.as_ptr()),
                PCWSTR(empty.as_ptr()),
                &mut resp_ptr,
            )
            .is_ok()
                && !resp_ptr.is_null()
            {
                let _resp = RawCom(resp_ptr);
                let _ = ((*vtbl).set_response)(args, resp_ptr);
            }
        }
    });
    let mut token = 0i64;
    // SAFETY: registers the external-network blocker and releases our local ref.
    unsafe {
        let _ = (Interface::vtable(&wv).add_WebResourceRequested)(
            Interface::as_raw(&wv),
            handler,
            &mut token,
        );
        let _drop = RawCom(handler);
    }
}

fn run_webview_thread(
    cmd_rx: mpsc::Receiver<Cmd>,
    ready_tx: oneshot::Sender<Result<String, String>>,
    wake: Arc<WakeEvent>,
    terminated: Arc<AtomicBool>,
    exit_tx: oneshot::Sender<()>,
) {
    struct ExitGuard(Option<oneshot::Sender<()>>);
    impl Drop for ExitGuard {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }
    // Dropped last so the next start waits until `webview`, `hwnd`, and COM finish closing.
    let _exit = ExitGuard(Some(exit_tx));

    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            // SAFETY: matches `CoInitializeEx` on this thread.
            unsafe { CoUninitialize() };
        }
    }
    // SAFETY: initialises COM STA for WebView2 on this dedicated thread.
    let hr = unsafe { CoInitializeEx(null_mut(), COINIT_APARTMENTTHREADED as u32) };
    let _com = (hr >= 0).then_some(ComGuard);

    let result = run_webview_inner(cmd_rx, ready_tx, &wake, &terminated);
    if let Err(e) = result {
        log::debug!("BotGuard WebView2 thread ended: {e}");
    }
    terminated.store(true, Ordering::Release);
}

fn run_webview_inner(
    cmd_rx: mpsc::Receiver<Cmd>,
    ready_tx: oneshot::Sender<Result<String, String>>,
    wake: &Arc<WakeEvent>,
    terminated: &Arc<AtomicBool>,
) -> Result<(), String> {
    let class = wide("LilyBotGuardHost");
    // SAFETY: registers a plain hidden host class once for this process.
    let instance = unsafe { GetModuleHandleW(null()) };
    static REGISTERED: Once = Once::new();
    REGISTERED.call_once(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(DefWindowProcW),
            hInstance: instance,
            lpszClassName: class.as_ptr(),
            ..Default::default()
        };
        // SAFETY: `wc` and `class` stay valid through registration.
        unsafe { RegisterClassW(&wc) };
    });
    // SAFETY: creates a hidden 1x1 window on this thread, destroyed before exit.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            null(),
            WS_OVERLAPPED,
            0,
            0,
            1,
            1,
            null_mut(),
            null_mut(),
            instance,
            null_mut(),
        )
    };
    let Some(nonzero) = NonZeroIsize::new(hwnd as isize) else {
        let _ = ready_tx.send(Err("could not create hidden host window".into()));
        return Err("CreateWindowExW failed".into());
    };
    struct WindowGuard(HWND);
    impl Drop for WindowGuard {
        fn drop(&mut self) {
            // SAFETY: destroys the host window created on this thread after WebView drops.
            unsafe { DestroyWindow(self.0) };
        }
    }
    let _window = WindowGuard(hwnd);

    let served = Arc::new(AtomicBool::new(false));
    let nav_done = Arc::new(AtomicBool::new(false));
    let nav_done_check = Arc::clone(&nav_done);
    let nav_done_load = Arc::clone(&nav_done);
    let page_ready = Rc::new(Cell::new(false));
    let page_ready_load = Rc::clone(&page_ready);
    let page_failed = Rc::new(Cell::new(false));
    let page_failed_load = Rc::clone(&page_failed);
    let wake_load = Arc::clone(wake);

    let pending: PendingReplies = Rc::new(RefCell::new(HashMap::new()));
    let pending_ipc = Rc::clone(&pending);
    let ready_tx = Rc::new(RefCell::new(Some(ready_tx)));
    let ready_ipc = Rc::clone(&ready_tx);

    let mut context = WebContext::new(Some(crate::settings::data_dir().join("webview-botguard")));
    let host = HostWindow(nonzero);
    // Uses wry's https://www.* protocol workaround to serve one blank root document on ORIGIN.
    let webview = WebViewBuilder::new_with_web_context(&mut context)
        .with_incognito(true)
        .with_visible(false)
        .with_focused(false)
        .with_bounds(Rect {
            position: LogicalPosition::new(0, 0).into(),
            size: LogicalSize::new(1, 1).into(),
        })
        .with_additional_browser_args(BROWSER_ARGS)
        .with_https_scheme(true)
        .with_custom_protocol("www".into(), move |_id, request| {
            let uri = request.uri();
            let blank_root = request.method() == Method::GET
                && uri.scheme_str() == Some("www")
                && uri.host() == Some("youtube.com")
                && uri.path() == "/"
                && uri.query().is_none()
                && !served.swap(true, Ordering::Relaxed);
            if blank_root {
                Response::builder()
                    .status(200)
                    .header("Content-Type", "text/html; charset=utf-8")
                    .header("Content-Security-Policy", CSP)
                    .body(Cow::Borrowed(BLANK_HTML))
                    .unwrap_or_else(|_| Response::new(Cow::Borrowed(BLANK_HTML)))
            } else {
                Response::builder()
                    .status(403)
                    .body(Cow::Borrowed(&[][..]))
                    .unwrap_or_else(|_| Response::new(Cow::Borrowed(&[][..])))
            }
        })
        .with_navigation_handler(move |url| {
            !nav_done_check.load(Ordering::Relaxed) && url == ORIGIN
        })
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .with_permission_handler(|_| PermissionResponse::Deny)
        .with_download_started_handler(|_, _| false)
        .with_on_page_load_handler(move |event, url| {
            if matches!(event, PageLoadEvent::Finished) {
                if url == ORIGIN {
                    nav_done_load.store(true, Ordering::Relaxed);
                    page_ready_load.set(true);
                } else {
                    page_failed_load.set(true);
                }
                wake_load.signal();
            }
        })
        .with_ipc_handler(move |request: Request<String>| {
            let uri = request.uri();
            if uri.scheme_str() != Some("https")
                || uri.host() != Some("www.youtube.com")
                || request.body().len() > MAX_IPC_MSG
            {
                return;
            }
            let Ok(msg) = serde_json::from_str::<IpcMessage>(request.body()) else {
                return;
            };
            if msg.id == 0 {
                if let Some(tx) = ready_ipc.borrow_mut().take() {
                    let result = match (msg.ok, msg.err) {
                        (Some(ua), _) if !ua.is_empty() => Ok(ua),
                        (_, Some(e)) => Err(e),
                        _ => Err("empty user agent".into()),
                    };
                    let _ = tx.send(result);
                }
                return;
            }
            if let Some(tx) = pending_ipc.borrow_mut().remove(&msg.id) {
                let result = match (msg.ok, msg.err) {
                    (Some(ok), _) => Ok(ok),
                    (_, Some(err)) => Err(err),
                    (None, None) => Err("empty IPC reply".into()),
                };
                let _ = tx.send(result);
            }
        })
        .build_as_child(&host);

    let webview = match webview {
        Ok(webview) => webview,
        Err(e) => {
            if let Some(tx) = ready_tx.borrow_mut().take() {
                let _ = tx.send(Err(e.to_string()));
            }
            return Err(e.to_string());
        }
    };

    // Drain immediately so a Close sent before or during build_as_child never hangs.
    if drain_cmds(&cmd_rx, &webview, &pending) {
        pending.borrow_mut().clear();
        drop(webview);
        return Ok(());
    }

    hook_process_failed(&webview, Arc::clone(terminated), Arc::clone(wake));
    hook_block_external(&webview);
    if let Err(e) = webview.load_url(ORIGIN) {
        if let Some(tx) = ready_tx.borrow_mut().take() {
            let _ = tx.send(Err(e.to_string()));
        }
        drop(webview);
        return Err(e.to_string());
    }

    let mut asked_ua = false;
    let ask_ua = |wv: &wry::WebView, asked: &mut bool| {
        if *asked {
            return;
        }
        if page_failed.get() {
            *asked = true;
            if let Some(tx) = ready_tx.borrow_mut().take() {
                let _ = tx.send(Err("BotGuard host page failed to load".into()));
            }
            return;
        }
        if !page_ready.get() {
            return;
        }
        *asked = true;
        if wv.url().ok().as_deref() != Some(ORIGIN) {
            if let Some(tx) = ready_tx.borrow_mut().take() {
                let _ = tx.send(Err("BotGuard host page landed on an unexpected URL".into()));
            }
            return;
        }
        let script = "window.ipc.postMessage(JSON.stringify(\
            location.href === 'https://www.youtube.com/' \
            ? { id: 0, ok: navigator.userAgent } \
            : { id: 0, err: 'unexpected origin' }));";
        if let Err(e) = wv.evaluate_script(script)
            && let Some(tx) = ready_tx.borrow_mut().take()
        {
            let _ = tx.send(Err(e.to_string()));
        }
    };

    let wake_handle = wake.raw();
    let mut msg = MSG::default();
    'pump: loop {
        // SAFETY: pumps all queued Win32 messages for WebView2 without blocking.
        while unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
            if msg.message == WM_QUIT {
                break 'pump;
            }
            // SAFETY: standard dispatch for `msg` filled by `PeekMessageW`.
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if terminated.load(Ordering::Acquire) {
            break 'pump;
        }
        ask_ua(&webview, &mut asked_ua);
        if drain_cmds(&cmd_rx, &webview, &pending) {
            break 'pump;
        }
        // SAFETY: blocks on either Win32 messages or `wake_handle` until signalled.
        let waited = unsafe {
            MsgWaitForMultipleObjectsEx(1, &wake_handle, INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
        };
        if waited == WAIT_FAILED {
            break 'pump;
        }
    }
    if let Some(tx) = ready_tx.borrow_mut().take() {
        let _ = tx.send(Err("BotGuard WebView2 stopped".into()));
    }
    pending.borrow_mut().clear();
    drop(webview);
    Ok(())
}


}

#[cfg(windows)]
use host::{WakeEvent, run_webview_thread};

/// Linux: the same minter, in a hidden GTK window with a WebKitGTK page.
///
/// WebKitGTK gives a page a GTK container rather than a Win32 host window, and
/// GTK lives on one thread, so the page, its window and GTK's loop run on a
/// thread of their own, as the sign-in page does. The page is the real
/// YouTube origin, which is what the BotGuard script expects to run in.
#[cfg(not(windows))]
mod host {
    use super::*;

    use std::{cell::Cell, rc::Rc, thread, time::Duration};

    use gtk::prelude::*;
    use wry::{
        NewWindowResponse, PageLoadEvent, PermissionResponse, WebViewBuilder, WebViewBuilderExtUnix,
    };

    /// Signalled by sending a command; the loop polls, so there is nothing to wake.
    pub(crate) struct WakeEvent;

    impl WakeEvent {
        pub(crate) fn new() -> Option<Self> {
            Some(Self)
        }

        pub(crate) fn signal(&self) {}
    }

    pub(crate) fn run_webview_thread(
        cmd_rx: mpsc::Receiver<Cmd>,
        ready_tx: oneshot::Sender<Result<String, String>>,
        _wake: Arc<WakeEvent>,
        terminated: Arc<AtomicBool>,
        exit_tx: oneshot::Sender<()>,
    ) {
        struct ExitGuard(Option<oneshot::Sender<()>>);
        impl Drop for ExitGuard {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let _exit = ExitGuard(Some(exit_tx));

        if let Err(e) = run_webview_inner(cmd_rx, ready_tx, &terminated) {
            log::debug!("BotGuard WebKitGTK thread ended: {e}");
        }
        terminated.store(true, Ordering::Release);
    }

    fn run_webview_inner(
        cmd_rx: mpsc::Receiver<Cmd>,
        ready_tx: oneshot::Sender<Result<String, String>>,
        terminated: &Arc<AtomicBool>,
    ) -> Result<(), String> {
        gtk::init().map_err(|e| e.to_string())?;

        let page_ready = Rc::new(Cell::new(false));
        let page_failed = Rc::new(Cell::new(false));
        let page_ready_load = page_ready.clone();
        let page_failed_load = page_failed.clone();

        let pending: PendingReplies = Rc::new(RefCell::new(HashMap::new()));
        let pending_ipc = pending.clone();
        let ready_tx = Rc::new(RefCell::new(Some(ready_tx)));
        let ready_ipc = ready_tx.clone();

        // A hidden window: the page only needs somewhere to live.
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_title("LilyBotGuardHost");
        window.set_default_size(1, 1);
        window.set_decorated(false);
        window.set_skip_taskbar_hint(true);
        window.set_skip_pager_hint(true);
        let holder = gtk::Box::new(gtk::Orientation::Vertical, 0);
        window.add(&holder);

        // The embed page carries the origin the BotGuard script expects without
        // the weight of the home page, and without its consent redirect.
        let webview = WebViewBuilder::new()
            .with_url(CHALLENGE_URL)
            .with_incognito(true)
            .with_visible(false)
            .with_focused(false)
            .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
            .with_permission_handler(|_| PermissionResponse::Deny)
            .with_download_started_handler(|_, _| false)
            .with_navigation_handler(|url| url.starts_with(ORIGIN))
            .with_on_page_load_handler(move |event, url| {
                if matches!(event, PageLoadEvent::Finished) {
                    if url.starts_with(ORIGIN) {
                        page_ready_load.set(true);
                    } else {
                        page_failed_load.set(true);
                    }
                }
            })
            .with_ipc_handler(move |request: Request<String>| {
                if request.body().len() > MAX_IPC_MSG {
                    return;
                }
                let Ok(msg) = serde_json::from_str::<IpcMessage>(request.body()) else {
                    return;
                };
                if msg.id == 0 {
                    if let Some(tx) = ready_ipc.borrow_mut().take() {
                        let result = match (msg.ok, msg.err) {
                            (Some(ua), _) if !ua.is_empty() => Ok(ua),
                            (_, Some(e)) => Err(e),
                            _ => Err("empty user agent".into()),
                        };
                        let _ = tx.send(result);
                    }
                    return;
                }
                if let Some(tx) = pending_ipc.borrow_mut().remove(&msg.id) {
                    let result = match (msg.ok, msg.err) {
                        (Some(ok), _) => Ok(ok),
                        (_, Some(err)) => Err(err),
                        (None, None) => Err("empty IPC reply".into()),
                    };
                    let _ = tx.send(result);
                }
            })
            .build_gtk(&holder);

        let webview = match webview {
            Ok(webview) => webview,
            Err(e) => {
                if let Some(tx) = ready_tx.borrow_mut().take() {
                    let _ = tx.send(Err(e.to_string()));
                }
                return Err(format!("could not open the BotGuard page: {e}"));
            }
        };

        // Drain immediately so a Close sent before or during the build never hangs.
        if drain_cmds(&cmd_rx, &webview, &pending) {
            pending.borrow_mut().clear();
            drop(webview);
            return Ok(());
        }

        let mut asked_ua = false;
        let ask_ua = |wv: &wry::WebView, asked: &mut bool| {
            if *asked {
                return;
            }
            if page_failed.get() {
                *asked = true;
                if let Some(tx) = ready_tx.borrow_mut().take() {
                    let _ = tx.send(Err("BotGuard host page failed to load".into()));
                }
                return;
            }
            if !page_ready.get() {
                return;
            }
            *asked = true;
            let script = "window.ipc.postMessage(JSON.stringify(\
                location.origin === 'https://www.youtube.com' \
                ? { id: 0, ok: navigator.userAgent } \
                : { id: 0, err: 'unexpected origin' }));";
            if let Err(e) = wv.evaluate_script(script)
                && let Some(tx) = ready_tx.borrow_mut().take()
            {
                let _ = tx.send(Err(e.to_string()));
            }
        };

        while !terminated.load(Ordering::Acquire) {
            // The page's own GTK work, then the app's commands.
            while gtk::events_pending() {
                gtk::main_iteration_do(false);
            }
            ask_ua(&webview, &mut asked_ua);
            if drain_cmds(&cmd_rx, &webview, &pending) {
                break;
            }
            // Nothing to do: wait a moment, so the loop does not spin.
            thread::sleep(Duration::from_millis(5));
        }
        if let Some(tx) = ready_tx.borrow_mut().take() {
            let _ = tx.send(Err("BotGuard page stopped".into()));
        }
        pending.borrow_mut().clear();
        drop(webview);
        drop(window);
        Ok(())
    }
}

#[cfg(not(windows))]
use host::{WakeEvent, run_webview_thread};
