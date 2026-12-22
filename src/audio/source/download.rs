//! The download thread: fetches the stream range by range, retrying, riding
//! out a lost connection, and asking for a fresh URL once googlevideo refuses one.

use std::{
    fs::File,
    io::{self, BufWriter, Read, Seek, Write},
    path::Path,
    sync::{
        Arc, PoisonError,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use reqwest::StatusCode;

use crate::platform::fs::SeekReadWrite;

use super::{
    CHUNK, Download, DownloadState, FILE_CHUNK, INITIAL_RANGE_LEN, KEEP_AHEAD, Keep, LiveTransfer,
    Refresh, SECOND_RANGE_LEN, Source, TransferGuard, blocks::State, next_transfer_owner,
    range_end,
};
use crate::streams::{
    query_ranged_url,
    sabr::{ACTIVE_TTL, SabrError},
    send_query_ranged, strip_raw_query_param,
};

const READ_BUF: usize = 64 * 1024;
// Bytes streamed from a cold range before opening the pipelined next range.
const AHEAD_AFTER: u64 = 64 * 1024;
const FILE_WRITE_BUF: usize = 256 * 1024;
#[cfg(windows)]
const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
#[cfg(windows)]
const FILE_SHARE_READ: u32 = 0x0000_0001;
#[cfg(windows)]
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
#[cfg(windows)]
const FILE_SHARE_DELETE: u32 = 0x0000_0004;
const MAX_RETRIES: u32 = 4;
/// How long a connection that stops answering is retried, so one that
/// comes back within it plays on.
const RIDE_OUT: Duration = Duration::from_secs(60);
const RETRY_DELAY: Duration = Duration::from_millis(500);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);
/// Fresh URLs asked for in a row without a whole range arriving: each plain
/// client plus the token path.
const MAX_REFRESHES: u32 = crate::streams::CLIENT_COUNT as u32 + 1;
// slice duration for cancel-aware sleeps on file-backed downloads
const CANCEL_POLL: Duration = Duration::from_millis(50);
// quick retries for transient drops on file downloads before pausing offline
const FILE_CONNECTION_RETRIES: u32 = 2;

// typed failures returned by file-backed downloads so callers can classify them
#[derive(Debug)]
pub enum FetchFileError {
    Io(io::Error),
    Cancelled,
    Offline(String),
    Refused(String),
    NoAudio(String),
    Damaged(String),
    Other(String),
}

impl std::fmt::Display for FetchFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "couldn't save it: {e}"),
            Self::Cancelled => f.write_str("download cancelled"),
            Self::Offline(msg)
            | Self::Refused(msg)
            | Self::NoAudio(msg)
            | Self::Damaged(msg)
            | Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for FetchFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

enum Sink<'a> {
    Memory(&'a Download),
    File {
        file: BufWriter<&'a mut File>,
        at: u64,
        total: u64,
        done: bool,
        write_err: Option<io::Error>,
        cancel: Arc<crate::streams::sabr::Cancel>,
    },
}

impl<'a> Sink<'a> {
    fn next_job(
        &mut self,
        keep: &mut Option<Keep>,
        mut sabr: Option<&crate::streams::sabr::SabrSession>,
        ahead: &mut Option<AheadRange>,
    ) -> Option<(u64, u64, bool, u64)> {
        match self {
            Sink::Memory(dl) => {
                let mut state = dl.lock();
                loop {
                    if state.cancelled {
                        return None;
                    }
                    if state.total > 0 && state.run_end(0) >= state.total {
                        state.done = true;
                        drop(state);
                        dl.changed.notify_all();
                        if let Some(keep) = keep.take() {
                            dl.write_out(keep);
                        }
                        return None;
                    }
                    let evicted = state.take_evicted();
                    if !evicted.is_empty() {
                        drop(state);
                        drop(evicted);
                        state = dl.lock();
                        continue;
                    }
                    if state.next_spillable().is_some() {
                        drop(state);
                        dl.spill_completed();
                        state = dl.lock();
                        continue;
                    }
                    let next = state.next_range();
                    if let Some(offset) = next
                        && !state.should_wait(offset)
                    {
                        return Some((
                            offset,
                            state.total,
                            state.pacing.paced,
                            state.allowed_end(),
                        ));
                    }
                    if state.abandoned && state.readers == 0 {
                        // Frees the window, and fails any late reader at once.
                        drop(state);
                        dl.cancel();
                        return None;
                    }
                    if ahead.is_some() {
                        // A pipelined range would hold its connection through a pause or long wait.
                        drop(state);
                        *ahead = None;
                        state = dl.lock();
                        continue;
                    }
                    let idle = |s: &mut DownloadState| {
                        !s.cancelled
                            && !(s.abandoned && s.readers == 0)
                            && s.next_spillable().is_none()
                            && s.next_range() == next
                            && next.is_none_or(|offset| s.should_wait(offset))
                    };
                    let Some(session) = sabr else {
                        state = dl
                            .changed
                            .wait_while(state, idle)
                            .unwrap_or_else(PoisonError::into_inner);
                        continue;
                    };
                    if state.pacing.paused {
                        // Drop a parked SABR stream straight away on pause so TCP/H2 stops buffering.
                        drop(state);
                        session.drop_parked();
                        sabr = None;
                        state = dl.lock();
                        continue;
                    }
                    // A parked SABR response is useless past its TTL, so a long wait or pause lets it go.
                    let idle_playing = |s: &mut DownloadState| !s.pacing.paused && idle(s);
                    let (guard, waited) = dl
                        .changed
                        .wait_timeout_while(state, ACTIVE_TTL, idle_playing)
                        .unwrap_or_else(PoisonError::into_inner);
                    state = guard;
                    if waited.timed_out() || state.pacing.paused {
                        drop(state);
                        session.drop_parked();
                        sabr = None;
                        state = dl.lock();
                    }
                }
            }
            Sink::File {
                at,
                total,
                done,
                cancel,
                ..
            } => {
                if *done || (*total > 0 && *at >= *total) || cancel.is_cancelled() {
                    None
                } else {
                    Some((*at, *total, false, u64::MAX))
                }
            }
        }
    }

    fn set_total(&mut self, len: u64) {
        match self {
            Sink::Memory(dl) => dl.lock().total = len,
            Sink::File { total, .. } => *total = len,
        }
    }

    fn finish_unsized(&mut self, at: u64) {
        match self {
            Sink::Memory(dl) => {
                let mut state = dl.lock();
                if state.total == 0 {
                    state.total = at;
                }
            }
            Sink::File { total, done, .. } => {
                if *total == 0 {
                    *total = at;
                    *done = true;
                }
            }
        }
    }

    fn put_http(&mut self, at: u64, slice: &[u8], offset: u64, end: u64, total: u64) -> bool {
        match self {
            Sink::Memory(dl) => {
                let mut state = dl.lock();
                if state.cancelled || !state.kept(at / CHUNK) {
                    return true;
                }
                state.put(at, slice);
                let next_at = at + slice.len() as u64;
                let abandon = should_abandon_range(&state, offset, end, next_at, total);
                drop(state);
                dl.changed.notify_all();
                abandon
            }
            Sink::File {
                file,
                at: cur,
                write_err,
                cancel,
                ..
            } => {
                debug_assert_eq!(at, *cur);
                if cancel.is_cancelled() {
                    return true;
                }
                if let Err(e) = file.write_all(slice) {
                    *write_err = Some(e);
                    return true;
                }
                *cur += slice.len() as u64;
                false
            }
        }
    }

    // Trims an unpaused cold-start range to 256 KiB if playback paused before 256 KiB arrived.
    fn should_trim_initial(&self, at: u64, end: u64, incoming: usize, paced: bool) -> bool {
        let Sink::Memory(dl) = self else {
            return false;
        };
        if !paced
            || at >= INITIAL_RANGE_LEN
            || end <= INITIAL_RANGE_LEN
            || (incoming as u64) < INITIAL_RANGE_LEN - at
        {
            return false;
        }
        dl.lock().should_wait(INITIAL_RANGE_LEN)
    }

    fn next_pipelined(&self, offset: u64, end: u64, total: u64) -> Option<(u64, u64)> {
        if total == 0 || end >= total {
            return None;
        }
        match self {
            Sink::Memory(dl) => {
                let state = dl.lock();
                if state.cancelled || state.pacing.paused {
                    return None;
                }
                let next_start = state.next_range_after(offset, end)?;
                if next_start >= total || state.should_wait(next_start) {
                    return None;
                }
                let next_end =
                    range_end(next_start, total, state.pacing.paced, state.allowed_end());
                (next_end > next_start).then_some((next_start, next_end))
            }
            Sink::File { cancel, .. } => {
                if cancel.is_cancelled() {
                    return None;
                }
                let next_end = file_range_end(end, total);
                (next_end > end).then_some((end, next_end))
            }
        }
    }

    fn available_prefix(&self) -> u64 {
        match self {
            Sink::Memory(dl) => dl.lock().run_end(0),
            Sink::File { at, .. } => *at,
        }
    }

    fn sabr_end(&self, offset: u64) -> u64 {
        match self {
            Sink::Memory(dl) => {
                let state = dl.lock();
                let allowed = state.allowed_end();
                let floor = range_end(offset, state.total, state.pacing.paced, allowed);
                let gap = gap_end(&state.inner, offset);
                if state.total > 0 {
                    gap.min(allowed.max(floor))
                } else {
                    gap
                }
            }
            Sink::File { total, .. } => {
                if *total > 0 {
                    *total
                } else {
                    u64::MAX
                }
            }
        }
    }

    fn put_sabr(&mut self, at: u64, slice: &[u8], end: u64, total: u64) -> Option<bool> {
        match self {
            Sink::Memory(dl) => {
                let mut state = dl.lock();
                if state.cancelled || !state.kept(at / CHUNK) {
                    return None;
                }
                state.put(at, slice);
                // Jump immediately if the reader sought away or left (an eager range can run to the end);
                // finish boundary segments so SABR saves continuation.
                let next_at = at + slice.len() as u64;
                let keep_going = if next_at < end && total > 0 {
                    !(state.abandoned && state.readers == 0)
                        && state.next_range().is_some_and(|wanted| {
                            (next_at..next_at.saturating_add(CHUNK).min(end)).contains(&wanted)
                        })
                } else {
                    true
                };
                drop(state);
                dl.changed.notify_all();
                Some(keep_going)
            }
            Sink::File {
                file,
                at: cur,
                write_err,
                cancel,
                ..
            } => {
                debug_assert_eq!(at, *cur);
                if cancel.is_cancelled() {
                    return None;
                }
                if let Err(e) = file.write_all(slice) {
                    *write_err = Some(e);
                    return None;
                }
                *cur += slice.len() as u64;
                Some(true)
            }
        }
    }

    fn arrived_after(&self, offset: u64) -> Option<bool> {
        match self {
            Sink::Memory(dl) => {
                let state = dl.lock();
                if state.cancelled {
                    return None;
                }
                Some(state.run_end(offset) > offset)
            }
            Sink::File { at, cancel, .. } => (!cancel.is_cancelled()).then_some(*at > offset),
        }
    }

    fn wait(&self, delay: Duration) {
        match self {
            Sink::Memory(dl) => {
                dl.wait(delay);
            }
            Sink::File { cancel, .. } => {
                wait_or_cancel(cancel, delay);
            }
        }
    }

    fn is_cancelled(&self) -> bool {
        match self {
            Sink::Memory(dl) => dl.lock().cancelled,
            Sink::File { cancel, .. } => cancel.is_cancelled(),
        }
    }

    fn mark_dropped(&self) {
        if let Sink::Memory(dl) = self {
            dl.lock().dropped = true;
        }
    }

    fn cancel_token(&self) -> Arc<crate::streams::sabr::Cancel> {
        match self {
            Sink::Memory(dl) => Arc::clone(&dl.cancel),
            Sink::File { cancel, .. } => Arc::clone(cancel),
        }
    }

    fn memory_download(&self) -> Option<&'a Download> {
        match self {
            Sink::Memory(dl) => Some(*dl),
            Sink::File { .. } => None,
        }
    }

    fn has_write_err(&self) -> bool {
        matches!(
            self,
            Sink::File {
                write_err: Some(_),
                ..
            }
        )
    }

    fn take_write_err(&mut self) -> Option<io::Error> {
        match self {
            Sink::Memory(_) => None,
            Sink::File { write_err, .. } => write_err.take(),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Sink::Memory(_) => Ok(()),
            Sink::File { file, .. } => file.flush(),
        }
    }
}

type AheadResult =
    Result<(crate::http::SyncResponse, bool), Box<dyn std::error::Error + Send + Sync>>;

// In-flight pipelined HTTP range cancelled automatically on drop (seek, pause, error, or refresh).
// Its response shares the cancel, so it must outlive reading that response.
struct AheadRange {
    start: u64,
    end: u64,
    used_redirect: bool,
    cancel: Arc<crate::streams::sabr::Cancel>,
    rx: mpsc::Receiver<AheadResult>,
}

impl Drop for AheadRange {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn into_send_error(err: Box<dyn std::error::Error>) -> Box<dyn std::error::Error + Send + Sync> {
    match err.downcast::<reqwest::Error>() {
        Ok(req) => req,
        Err(other) => other.to_string().into(),
    }
}

fn open_http_range(
    active_url: &str,
    headers: &[(String, String)],
    offset: u64,
    end: u64,
    total: u64,
    cancel: &Arc<crate::streams::sabr::Cancel>,
) -> Result<(crate::http::SyncResponse, bool), Box<dyn std::error::Error>> {
    let mut range_param = None;
    let mut ranged_url = None;
    if total > 0 {
        let last = end - 1;
        if let Some(url) = query_ranged_url(active_url, offset, last) {
            range_param = Some(format!("{offset}-{last}"));
            ranged_url = Some(url);
        }
    }
    let query_ranged = ranged_url.is_some();
    let response = if let (Some(url), Some(range)) = (ranged_url, range_param) {
        send_query_ranged(&url, headers, &range, Some(cancel))?
    } else {
        let mut request = crate::http::blocking_client()
            .get(active_url)
            .header(reqwest::header::ACCEPT_ENCODING, "identity");
        for (name, value) in headers {
            request = request.header(name, value);
        }
        if total > 0 {
            let last = end - 1;
            request = request.header(reqwest::header::RANGE, format!("bytes={offset}-{last}"));
        }
        crate::http::send_sync_cancel(request, Arc::clone(cancel))
            .and_then(crate::http::SyncResponse::error_for_status)
            .map_err(reqwest::Error::without_url)?
    };
    Ok((response, query_ranged))
}

fn spawn_ahead(
    source: &Source,
    redirected_url: Option<&str>,
    start: u64,
    end: u64,
    total: u64,
) -> Option<AheadRange> {
    let rt = crate::http::runtime()?;
    let active_url = redirected_url.unwrap_or(&source.url).to_owned();
    let headers = source.headers.clone();
    let used_redirect = redirected_url.is_some();
    let cancel = Arc::new(crate::streams::sabr::Cancel::default());
    let worker_cancel = Arc::clone(&cancel);
    let (tx, rx) = mpsc::sync_channel(1);
    rt.spawn_blocking(move || {
        let res = open_http_range(&active_url, &headers, start, end, total, &worker_cancel)
            .map_err(into_send_error);
        let _ = tx.send(res);
    });
    Some(AheadRange {
        start,
        end,
        used_redirect,
        cancel,
        rx,
    })
}

// streams a whole download sequentially into file without buffering blocks in RAM;
// resumes automatically from the file's current cursor when callers reopen a `.part` file
pub(super) fn fetch_to(
    mut source: Source,
    refresh: Refresh,
    file: &mut File,
    cancel: Arc<crate::streams::sabr::Cancel>,
    transfer: Option<TransferGuard>,
    redirected_url: Option<String>,
) -> Result<(), FetchFileError> {
    if cancel.is_cancelled() {
        return Err(FetchFileError::Cancelled);
    }
    check_host(&source.url).map_err(FetchFileError::Other)?;
    let existing = file.stream_position().map_err(FetchFileError::Io)?;
    let mut writer = BufWriter::with_capacity(FILE_WRITE_BUF, file);
    let head = std::mem::take(&mut source.head);
    let mut at = existing;
    if !head.is_empty() && source.size > 0 && head.len() as u64 <= source.size {
        let head_len = head.len() as u64;
        if existing < head_len {
            writer
                .write_all(&head[existing as usize..])
                .map_err(FetchFileError::Io)?;
            at = head_len;
        }
    }
    let total = source.size;
    let mut sink = Sink::File {
        file: writer,
        at,
        total,
        done: false,
        write_err: None,
        cancel,
    };
    let shared = transfer.as_ref().map(|g| g.transfer().as_ref());
    let fetched = drive_download(
        &mut sink,
        source,
        refresh,
        None,
        None,
        shared,
        redirected_url,
    );
    drop(transfer);
    // stopped short means cancelled, so the caller drops the partial file
    if sink.is_cancelled() {
        return Err(FetchFileError::Cancelled);
    }
    match fetched {
        Ok(()) => sink.flush().map_err(FetchFileError::Io),
        Err(e) => {
            // Flush whatever landed so a transient drop preserves partial bytes for resume.
            let _ = sink.flush();
            Err(e)
        }
    }
}

fn drive_download(
    sink: &mut Sink<'_>,
    mut source: Source,
    mut refresh: Refresh,
    mut keep: Option<Keep>,
    publisher: Option<&Arc<Download>>,
    shared: Option<&LiveTransfer>,
    initial_redirect: Option<String>,
) -> Result<(), FetchFileError> {
    check_host(&source.url).map_err(FetchFileError::Other)?;
    let owner = next_transfer_owner();
    let (mut retries, mut drops, mut refreshes) = (0, 0, 0);
    let mut failing_since = None;
    let mut redirected_url =
        initial_redirect.or_else(|| shared.and_then(LiveTransfer::redirected_url));
    let mut ahead: Option<AheadRange> = None;
    let mut cold = sink.available_prefix() == 0;
    let mut last_published = sink.available_prefix();
    let mut wait_until: Option<Instant> = None;
    if let (Some(dl), Some(shared)) = (publisher, shared)
        && last_published > 0
    {
        shared.publish_download(dl, last_published);
    }
    let mut buf = vec![0; READ_BUF];
    loop {
        let Some((offset, total, paced, allowed)) =
            sink.next_job(&mut keep, source.sabr.as_deref(), &mut ahead)
        else {
            return Ok(());
        };
        if ahead.as_ref().is_some_and(|a| a.start != offset) {
            ahead = None;
        }
        if let Some(shared) = shared
            && source.sabr.is_none()
            && total > 0
        {
            let planned_end = if sink.memory_download().is_none() {
                file_range_end(offset, total)
            } else {
                range_end(offset, total, paced, allowed)
            };
            if offset < SECOND_RANGE_LEN {
                let deadline = *wait_until.get_or_insert_with(|| {
                    let wait = if sink.memory_download().is_none() {
                        Duration::from_secs(1)
                    } else {
                        Duration::from_millis(200)
                    };
                    Instant::now() + wait
                });
                // Only a sink that publishes may claim the opening, or a follower waits for nothing.
                let claim = publisher.is_some();
                if shared.wait_for_start(owner, offset, deadline, claim, &sink.cancel_token()) {
                    continue;
                }
            }
            if ahead.is_none() {
                let want = usize::try_from(planned_end.saturating_sub(offset))
                    .unwrap_or(usize::MAX)
                    .min(buf.len());
                let n = shared.read_prefix(offset, &mut buf[..want]);
                if n > 0 {
                    shared.end_opening(owner);
                    let mut take = n;
                    if sink.should_trim_initial(offset, planned_end, n, paced) {
                        take = (INITIAL_RANGE_LEN - offset) as usize;
                    }
                    if take > 0 {
                        let _ = sink.put_http(offset, &buf[..take], offset, planned_end, total);
                        if let Some(e) = sink.take_write_err() {
                            return Err(FetchFileError::Io(e));
                        }
                        if let Some(dl) = publisher {
                            let avail = sink.available_prefix();
                            if avail > last_published {
                                shared.publish_download(dl, avail);
                                last_published = avail;
                            }
                        }
                        cold = false;
                        retries = 0;
                        drops = 0;
                        refreshes = 0;
                        failing_since = None;
                        continue;
                    }
                }
            }
        }
        let used_redirect = redirected_url.is_some();
        let res = fetch_into(
            sink,
            &source,
            &mut redirected_url,
            &mut ahead,
            &mut cold,
            publisher,
            shared,
            &mut last_published,
            offset,
            total,
            paced,
            allowed,
            &mut buf,
        );
        if let Some(shared) = shared {
            shared.end_opening(owner);
        }
        let error = match res {
            Ok(()) => {
                if let Some(e) = sink.take_write_err() {
                    return Err(FetchFileError::Io(e));
                }
                retries = 0;
                drops = 0;
                refreshes = 0;
                failing_since = None;
                continue;
            }
            Err(e) => {
                ahead = None;
                if let Some(e) = sink.take_write_err() {
                    return Err(FetchFileError::Io(e));
                }
                if sink.is_cancelled() {
                    return Ok(());
                }
                if used_redirect {
                    redirected_url = None;
                    log::debug!("redirected stream host failed, retrying original URL: {e}");
                    continue;
                }
                e
            }
        };
        let Some(arrived) = sink.arrived_after(offset) else {
            return Ok(());
        };
        if arrived {
            retries = 0;
            drops = 0;
            failing_since = None;
        }
        let refused = is_refused(&*error);
        if refused && refreshes < MAX_REFRESHES {
            refreshes += 1;
            match refreshed(&mut refresh, &source, refreshes > 1) {
                Ok(new) => {
                    source = new;
                    redirected_url = None;
                    ahead = None;
                    continue;
                }
                // A refresh lost to the network pauses rather than failing as refused.
                Err(e) if crate::platform::network::offline() => {
                    return Err(FetchFileError::Offline(e));
                }
                Err(e) => log::warn!("no fresh URL for a refused download: {e}"),
            }
        } else if is_connection(&*error) {
            let file_sink = sink.memory_download().is_none();
            let file_offline = file_sink && crate::platform::network::offline();
            let failing = *failing_since.get_or_insert_with(Instant::now);
            if !file_offline
                && !arrived
                && source.sabr.is_none()
                && let Some(url) = second_host(&source.url)
                && check_host(&url).is_ok()
            {
                log::warn!("stream host unreachable, trying its second one: {error}");
                source.url = url;
                redirected_url = None;
                ahead = None;
                continue;
            }
            let delay = if file_sink {
                file_connection_delay(drops, file_offline)
            } else {
                retry_delay(drops, failing.elapsed())
            };
            if let Some(delay) = delay {
                drops += 1;
                log::debug!("download lost its connection, retrying ({drops}): {error}");
                sink.wait(delay);
                continue;
            }
            sink.mark_dropped();
        } else if source.sabr.is_none() && is_retryable(&*error) && retries < MAX_RETRIES {
            retries += 1;
            log::debug!("download chunk failed, retrying ({retries}): {error}");
            sink.wait(RETRY_DELAY * retries);
            continue;
        }
        log::warn!("download failed: {error}");
        return Err(classify_error(&*error));
    }
}

#[allow(clippy::too_many_arguments)]
fn fetch_into(
    sink: &mut Sink<'_>,
    source: &Source,
    redirected_url: &mut Option<String>,
    ahead: &mut Option<AheadRange>,
    cold: &mut bool,
    publisher: Option<&Arc<Download>>,
    shared: Option<&LiveTransfer>,
    last_published: &mut u64,
    offset: u64,
    total: u64,
    paced: bool,
    allowed: u64,
    buf: &mut [u8],
) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(sabr) = &source.sabr {
        *ahead = None;
        return fetch_sabr_into(sink, sabr, offset, total, buf);
    }
    let cancel = sink.cancel_token();
    let mut end = if total > 0 {
        if sink.memory_download().is_none() {
            file_range_end(offset, total)
        } else {
            range_end(offset, total, paced, allowed)
        }
    } else {
        u64::MAX
    };
    // An unmatched pipelined range is dropped here, so it holds no connection beside the fresh one.
    let pending = ahead.take().filter(|job| {
        job.start == offset && job.end == end && job.used_redirect == redirected_url.is_some()
    });
    // `_job` lives until the body is read, as dropping it cancels its response.
    let ((mut response, query_ranged), _job) = match pending {
        Some(job) => {
            let opened = loop {
                if sink.is_cancelled() {
                    return Ok(());
                }
                match job.rx.recv_timeout(CANCEL_POLL) {
                    Ok(res) => break res.map_err(|e| e as Box<dyn std::error::Error>)?,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Box::new(NoBytes)),
                }
            };
            (opened, Some(job))
        }
        None => {
            let active_url = redirected_url.as_deref().unwrap_or(&source.url);
            (
                open_http_range(active_url, &source.headers, offset, end, total, &cancel)?,
                None,
            )
        }
    };
    let final_url = response.url().clone();
    let has_range_param = query_param(final_url.as_str(), "range").is_some();
    let content_range = (response.status() == StatusCode::PARTIAL_CONTENT)
        .then(|| {
            response
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
        })
        .flatten();
    if !range_response_ok(
        response.status(),
        offset,
        end,
        query_ranged,
        has_range_param,
        response.content_length(),
        content_range,
    ) {
        return Err(Box::new(WholeFile));
    }
    if total == 0 {
        sink.set_total(response.content_length().unwrap_or(0));
    }
    let mut next_redirect = if query_ranged {
        cached_redirect_base(&source.url, &final_url)
    } else {
        None
    };

    let can_pipeline = total > 0 && end < total && end < allowed;
    let mut defer_ahead = can_pipeline && (*cold || (paced && offset < INITIAL_RANGE_LEN));
    if can_pipeline && !defer_ahead {
        let base = next_redirect.as_deref().or(redirected_url.as_deref());
        if let Some((ns, ne)) = sink.next_pipelined(offset, end, total) {
            *ahead = spawn_ahead(source, base, ns, ne, total);
        }
    }

    let mut at = offset;
    loop {
        if at == end {
            break;
        }
        // Never past the range, as the next block may be held already.
        let room = usize::try_from(end - at).unwrap_or(usize::MAX);
        let mut n = response.read(buf)?.min(room);
        if n == 0 {
            break;
        }
        if sink.should_trim_initial(at, end, n, paced) {
            end = INITIAL_RANGE_LEN;
            n = usize::try_from(end.saturating_sub(at)).unwrap_or(0).min(n);
            *ahead = None;
            if n == 0 {
                break;
            }
        }
        *cold = false;
        if let Some(base) = next_redirect.take() {
            if let Some(shared) = shared {
                shared.record_redirect(base.clone());
            }
            *redirected_url = Some(base);
        }
        let abandon = sink.put_http(at, &buf[..n], offset, end, total);
        at += n as u64;
        if let (Some(dl), Some(shared)) = (publisher, shared) {
            let avail = sink.available_prefix();
            if avail > *last_published {
                shared.publish_download(dl, avail);
                *last_published = avail;
            }
        }
        if abandon {
            *ahead = None;
            return Ok(());
        }
        if defer_ahead && at - offset >= AHEAD_AFTER {
            defer_ahead = false;
            if let Some((ns, ne)) = sink.next_pipelined(offset, end, total) {
                *ahead = spawn_ahead(source, redirected_url.as_deref(), ns, ne, total);
            }
        }
    }
    if sink.has_write_err() {
        *ahead = None;
        return Ok(());
    }
    // an empty answer would be asked again forever
    if at == offset {
        *ahead = None;
        return Err(Box::new(NoBytes));
    }
    if let Some(base) = next_redirect.take() {
        if let Some(shared) = shared {
            shared.record_redirect(base.clone());
        }
        *redirected_url = Some(base);
    }
    sink.finish_unsized(at);
    Ok(())
}

fn fetch_sabr_into(
    sink: &mut Sink<'_>,
    sabr: &crate::streams::sabr::SabrSession,
    offset: u64,
    total: u64,
    buf: &mut [u8],
) -> Result<(), Box<dyn std::error::Error>> {
    let end = sink.sabr_end(offset);
    let cancel = sink.cancel_token();
    let dl_wait = sink.memory_download();
    let mut wrote = 0u64;
    let mut stopped_early = false;
    sabr.fetch_range(
        offset,
        end,
        &cancel,
        buf,
        |at, slice| match sink.put_sabr(at, slice, end, total) {
            Some(keep_going) => {
                wrote += slice.len() as u64;
                if !keep_going {
                    stopped_early = true;
                }
                keep_going
            }
            None => {
                stopped_early = true;
                false
            }
        },
        |delay| match dl_wait {
            Some(dl) => dl.wait(delay),
            None => wait_or_cancel(&cancel, delay),
        },
    )?;
    if !sink.has_write_err() && wrote == 0 && !stopped_early && !sink.is_cancelled() {
        return Err(Box::new(NoBytes));
    }
    Ok(())
}

impl Download {
    /// With `keep`, the stream is handed to it once whole.
    pub(super) fn run_shared(
        self: &Arc<Self>,
        source: Source,
        refresh: Refresh,
        keep: Option<Keep>,
        transfer: Option<TransferGuard>,
        redirected_url: Option<String>,
    ) {
        let shared = transfer.as_ref().map(|g| g.transfer().as_ref());
        let publisher = shared.is_some().then_some(self);
        if let Err(e) = drive_download(
            &mut Sink::Memory(self),
            source,
            refresh,
            keep,
            publisher,
            shared,
            redirected_url,
        ) {
            self.fail(e.to_string());
        }
        drop(transfer);
    }

    /// Spills any completed blocks behind `pos` to the delete-on-close temp file off-lock.
    pub(super) fn spill_completed(&self) {
        loop {
            let (b, data, spill_file) = {
                let mut state = self.lock();
                let Some(b) = state.next_spillable() else {
                    return;
                };
                if state.spill.is_none() {
                    drop(state);
                    let file = match create_spill_file() {
                        Ok(file) => Arc::new(file),
                        Err(e) => {
                            log::debug!("could not create stream spill file: {e}");
                            self.lock().can_spill = false;
                            return;
                        }
                    };
                    let mut state = self.lock();
                    if state.cancelled || state.done || !state.can_spill {
                        drop(state);
                        drop(file);
                        return;
                    }
                    state.spill.get_or_insert(file);
                    continue;
                }
                let spill_file = Arc::clone(state.spill.as_ref().unwrap());
                let Some(data) = state.blocks.remove(&b) else {
                    continue;
                };
                state.spilling = Some(b);
                (b, data, spill_file)
            };
            let wrote = write_all_at(&spill_file, &data, b * CHUNK);
            let mut state = self.lock();
            state.spilling = None;
            match wrote {
                Ok(()) if !state.cancelled => {
                    state.mark_spilled(b);
                    drop(state);
                    drop(data);
                    drop(spill_file);
                    self.changed.notify_all();
                }
                Ok(()) => {
                    drop(state);
                    drop(data);
                    drop(spill_file);
                    self.changed.notify_all();
                    return;
                }
                Err(e) => {
                    log::debug!("stream spill write failed, staying in RAM: {e}");
                    state.can_spill = false;
                    let leftover = if !state.cancelled {
                        state.blocks.insert(b, data);
                        None
                    } else {
                        Some(data)
                    };
                    drop(state);
                    drop(leftover);
                    drop(spill_file);
                    self.changed.notify_all();
                    return;
                }
            }
        }
    }

    // Writes the finished stream to cache, then hands reads over to the cached file and drops RAM blocks.
    fn write_out(&self, keep: Keep) {
        let path = keep.path;
        let mut wrote = false;
        let mut write = |file: &mut File| {
            // Only spilled data needs a scratch buffer, allocated off-lock.
            let mut scratch = Vec::new();
            let total_blocks = {
                let state = self.lock();
                if state.cancelled {
                    return Err(io::Error::other("download cancelled"));
                }
                state.total.div_ceil(CHUNK)
            };
            for b in 0..total_blocks {
                let state = self.lock();
                if state.cancelled {
                    return Err(io::Error::other("download cancelled"));
                }
                let len = state.block_size(b);
                if state.is_spilled(b) {
                    let spill = state
                        .spill
                        .clone()
                        .ok_or_else(|| io::Error::other("spill file missing"))?;
                    drop(state);
                    scratch.resize(len.min(FILE_WRITE_BUF), 0);
                    let mut at = 0;
                    while at < len {
                        let n = (len - at).min(scratch.len());
                        read_exact_at(&spill, &mut scratch[..n], b * CHUNK + at as u64)?;
                        file.write_all(&scratch[..n])?;
                        at += n;
                    }
                } else {
                    let block = state
                        .blocks
                        .get(&b)
                        .filter(|bytes| bytes.len() == len)
                        .cloned()
                        .ok_or_else(|| io::Error::other("incomplete audio block"))?;
                    drop(state);
                    file.write_all(&block)?;
                }
            }
            wrote = true;
            Ok(())
        };
        match (keep.kept)(&mut write) {
            Ok(()) if wrote => self.handoff_file(&path),
            Ok(()) => {}
            Err(e) => log::debug!("could not keep a song played: {e}"),
        }
    }

    // swap readers onto the cached file and drop RAM blocks and temp spill file outside the lock
    fn handoff_file(&self, path: &Path) {
        let Ok(file) = File::open(path) else {
            return;
        };
        let Ok(meta) = file.metadata() else {
            return;
        };
        let mut state = self.lock();
        if state.cancelled || state.total == 0 || meta.len() != state.total {
            return;
        }
        let _ = self.file.set(file);
        let blocks = std::mem::take(&mut state.blocks);
        let spilled = std::mem::take(&mut state.spilled);
        let spill = state.spill.take();
        drop(state);
        drop(blocks);
        drop(spilled);
        drop(spill);
    }

    /// Sleeps for `delay`, or until cancelled; returns `false` if cancelled.
    fn wait(&self, delay: Duration) -> bool {
        let state = self.lock();
        let (state, _) = self
            .changed
            .wait_timeout_while(state, delay, |s| !s.cancelled)
            .unwrap_or_else(PoisonError::into_inner);
        !state.cancelled
    }

    /// Ends the download with `error`, which a blocked read then returns.
    fn fail(&self, error: String) {
        self.lock().error = Some(error);
        self.changed.notify_all();
    }

    #[cfg(test)]
    fn fetch_sabr(
        &self,
        sabr: &crate::streams::sabr::SabrSession,
        offset: u64,
        total: u64,
        buf: &mut [u8],
    ) -> Result<(), Box<dyn std::error::Error>> {
        fetch_sabr_into(&mut Sink::Memory(self), sabr, offset, total, buf)
    }
}

/// Breaks an in-flight range early once a seek leaves `offset..end` unwanted.
fn should_abandon_range(
    state: &DownloadState,
    offset: u64,
    end: u64,
    next_at: u64,
    total: u64,
) -> bool {
    total > 0
        && next_at < end
        && state
            .next_range()
            .is_none_or(|wanted| !(offset..end).contains(&wanted))
}

/// Where the contiguous gap from `offset` ends: next held block, window end, or file end.
fn gap_end(state: &State, offset: u64) -> u64 {
    let limit = if state.window {
        let from = state.pos / CHUNK;
        from.saturating_add(KEEP_AHEAD as u64)
            .saturating_mul(CHUNK)
            .min(state.total)
    } else {
        state.total
    };
    let after = (offset / CHUNK).saturating_add(1);
    let next_block = state.blocks.range(after..).next().map(|(&b, _)| b);
    let next_spilled = state.spilled.range(after..).next().copied();
    let next_spilling = state.spilling.filter(|&b| b >= after);
    let next_held = [next_block, next_spilled, next_spilling]
        .into_iter()
        .flatten()
        .min()
        .map_or(limit, |b| b.saturating_mul(CHUNK).min(limit));
    next_held.max(after.saturating_mul(CHUNK).min(limit))
}

fn create_spill_file() -> io::Result<File> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..8 {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("lily-spill-{pid}-{id}.tmp"));
        match crate::platform::fs::scratch_file(&path) {
            Ok(file) => return Ok(file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not create unique spill file",
    ))
}

fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole spill block",
            ));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "failed to read whole spill block",
            ));
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

/// Returns a `googlevideo.com` redirected base URL (without `&range=`) if `final_url` moved off `original`.
fn cached_redirect_base(original: &str, final_url: &reqwest::Url) -> Option<String> {
    if !crate::http::within(final_url, &["googlevideo.com"]) {
        return None;
    }
    let stripped = strip_raw_query_param(final_url.as_str(), "range");
    (stripped != strip_raw_query_param(original, "range")).then_some(stripped)
}

// Rejects a proxy returning a different byte slice even when Content-Length happens to match.
fn content_range_matches(header: &str, start: u64, content_length: Option<u64>) -> bool {
    let mut fields = header.split_ascii_whitespace();
    let (Some(unit), Some(spec), None) = (fields.next(), fields.next(), fields.next()) else {
        return false;
    };
    if !unit.eq_ignore_ascii_case("bytes") {
        return false;
    }
    let Some((range_part, total_part)) = spec.split_once('/') else {
        return false;
    };
    let Some((first_s, last_s)) = range_part.split_once('-') else {
        return false;
    };
    let (Ok(first), Ok(last)) = (first_s.parse::<u64>(), last_s.parse::<u64>()) else {
        return false;
    };
    if first != start || last < start {
        return false;
    }
    if let Some(len) = content_length
        && last.checked_sub(start).and_then(|d| d.checked_add(1)) != Some(len)
    {
        return false;
    }
    total_part == "*" || total_part.parse::<u64>().is_ok_and(|total| total > last)
}

/// Accepts HTTP 206 with matching Content-Range, or HTTP 200 only at byte 0 or for a bounded
/// query-ranged response whose final URL still carries `range=`.
fn range_response_ok(
    status: StatusCode,
    offset: u64,
    end: u64,
    query_ranged: bool,
    has_range_param: bool,
    content_length: Option<u64>,
    content_range: Option<&str>,
) -> bool {
    if status == StatusCode::PARTIAL_CONTENT {
        return content_range
            .is_none_or(|header| content_range_matches(header, offset, content_length));
    }
    if status != StatusCode::OK {
        return false;
    }
    if query_ranged {
        if offset > 0 && (!has_range_param || content_length.is_none()) {
            return false;
        }
        return content_length.is_none_or(|n| n <= end.saturating_sub(offset));
    }
    offset == 0
}

/// The wait before retrying after `retries` failures in a row, doubling, or
/// `None` once they have gone on for `RIDE_OUT`.
fn retry_delay(retries: u32, failing: Duration) -> Option<Duration> {
    (failing < RIDE_OUT).then(|| (RETRY_DELAY * 2u32.saturating_pow(retries)).min(MAX_RETRY_DELAY))
}

// sleeps up to delay in short slices so file downloads abort promptly on cancel
fn wait_or_cancel(cancel: &crate::streams::sabr::Cancel, delay: Duration) -> bool {
    let deadline = Instant::now() + delay;
    while !cancel.is_cancelled() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return !cancel.is_cancelled();
        }
        thread::sleep(left.min(CANCEL_POLL));
    }
    false
}

// file downloads bail once offline and cap transient retries to two quick attempts
fn file_connection_delay(drops: u32, offline: bool) -> Option<Duration> {
    (!offline && drops < FILE_CONNECTION_RETRIES)
        .then(|| (RETRY_DELAY * 2u32.saturating_pow(drops)).min(MAX_RETRY_DELAY))
}

fn check_host(url: &str) -> Result<(), String> {
    if crate::http::allowed(url) || crate::streams::monochrome::allows_host(url) {
        return Ok(());
    }
    log::warn!("refused a stream from a host YouTube does not use");
    Err("unexpected stream host".into())
}

/// Whether the connection failed, rather than googlevideo answering with
/// an error or bytes that don't fit.
fn is_connection(error: &(dyn std::error::Error + 'static)) -> bool {
    error.is::<io::Error>()
        || error
            .downcast_ref::<SabrError>()
            .is_some_and(SabrError::is_connection)
        || error
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|e| e.status().is_none())
}

/// The server sent a whole file for a range past byte 0; retrying won't help.
#[derive(Debug)]
struct WholeFile;

impl std::fmt::Display for WholeFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the answer does not follow the bytes held")
    }
}

impl std::error::Error for WholeFile {}

// server sent an empty body or zero media bytes for a range
#[derive(Debug)]
struct NoBytes;

impl std::fmt::Display for NoBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server sent no bytes")
    }
}

impl std::error::Error for NoBytes {}

/// Whether googlevideo refused the URL itself rather than one request.
fn is_refused(error: &(dyn std::error::Error + 'static)) -> bool {
    error
        .downcast_ref::<SabrError>()
        .is_some_and(SabrError::is_refused)
        || error
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::status)
            == Some(StatusCode::FORBIDDEN)
}

/// Whether another try on the same URL could succeed.
fn is_retryable(error: &(dyn std::error::Error + 'static)) -> bool {
    !is_refused(error)
        && !error.is::<WholeFile>()
        && error
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::status)
            != Some(StatusCode::RANGE_NOT_SATISFIABLE)
}

// whether the server answered with no usable audio bytes
fn is_no_audio(error: &(dyn std::error::Error + 'static)) -> bool {
    error.is::<NoBytes>()
        || error
            .downcast_ref::<SabrError>()
            .is_some_and(|e| matches!(e, SabrError::Stalled))
}

fn classify_error(error: &(dyn std::error::Error + 'static)) -> FetchFileError {
    if error
        .downcast_ref::<SabrError>()
        .is_some_and(|e| matches!(e, SabrError::Cancelled))
    {
        return FetchFileError::Cancelled;
    }
    let message = error.to_string();
    if is_refused(error) {
        FetchFileError::Refused(message)
    } else if is_connection(error) {
        FetchFileError::Offline(message)
    } else if is_no_audio(error) {
        FetchFileError::NoAudio(message)
    } else if error.is::<WholeFile>()
        || error
            .downcast_ref::<SabrError>()
            .is_some_and(|e| matches!(e, SabrError::Malformed))
    {
        FetchFileError::Damaged(message)
    } else {
        FetchFileError::Other(message)
    }
}

/// A fresh URL for the file `old` serves. It must be the same encode, as
/// the bytes already downloaded have to line up with the rest.
fn refreshed(refresh: &mut Refresh, old: &Source, again: bool) -> Result<Source, String> {
    let new = refresh(again)?;
    check_host(&new.url)?;
    if new.size != old.size || !same_encode(old, &new) {
        return Err("YouTube served a different file".into());
    }
    Ok(new)
}

fn matches_sabr(url: &str, sabr: &crate::streams::sabr::SabrSession) -> bool {
    query_param(url, "itag").and_then(|v| v.parse::<u32>().ok()) == Some(sabr.itag)
        && query_param(url, "lmt").and_then(|v| v.parse::<u64>().ok()) == Some(sabr.last_modified)
}

/// Verifies `(itag, lmt, size)` match across plain-URL and SABR transitions.
fn same_encode(old: &Source, new: &Source) -> bool {
    match (&old.sabr, &new.sabr) {
        (None, None) => same_file(&old.url, &new.url),
        (None, Some(sabr)) => matches_sabr(&old.url, sabr),
        (Some(old_sabr), Some(new_sabr)) => {
            old_sabr.itag == new_sabr.itag && old_sabr.last_modified == new_sabr.last_modified
        }
        (Some(sabr), None) => matches_sabr(&new.url, sabr),
    }
}

/// Whether two googlevideo URLs serve the same file: the same format, of
/// the same length, from the same encode.
pub(super) fn same_file(a: &str, b: &str) -> bool {
    query_param(a, "itag").is_some()
        && ["itag", "clen", "lmt"]
            .iter()
            .all(|name| query_param(a, name) == query_param(b, name))
}

/// The same googlevideo URL on the second server its `mn` names, numbered by
/// `fvip`: `None` without one, or once already there.
fn second_host(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let (host, tail) = rest.split_at(rest.find(['/', '?'])?);
    let mn = query_param(url, "mn")?;
    let (_, names) = mn
        .split_once(',')
        .or_else(|| mn.split_once("%2C"))
        .or_else(|| mn.split_once("%2c"))?;
    let name = names.split([',', '%']).next()?;
    let server = query_param(url, "fvip")?;
    // Checked, as they become the host.
    if !host.ends_with(".googlevideo.com")
        || !name.starts_with("sn-")
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || server.is_empty()
        || !server.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let next = format!("rr{server}---{name}.googlevideo.com");
    (next != host).then(|| format!("https://{next}{tail}"))
}

/// Exclusive end of one range of a download to disk, within one aligned `FILE_CHUNK`.
fn file_range_end(offset: u64, total: u64) -> u64 {
    offset.saturating_add(
        total
            .saturating_sub(offset)
            .min(FILE_CHUNK - offset % FILE_CHUNK),
    )
}

fn query_param<'a>(url: &'a str, name: &str) -> Option<&'a str> {
    let (_, query) = url.split_once('?')?;
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{
        audio::source::{
            KEEP_AHEAD, Pacing,
            tests::{MB, URL, fill},
        },
        streams::next_ranged_redirect,
    };

    #[test]
    fn resumes_only_on_the_same_file() {
        let fresh = "https://rr4.googlevideo.com/videoplayback?itag=251&n=b&lmt=1700000000000000&clen=4171552";
        assert!(same_file(URL, fresh), "another host and order, same file");
        assert!(!same_file(URL, &fresh.replace("itag=251", "itag=250")));
        assert!(!same_file(
            URL,
            &fresh.replace("clen=4171552", "clen=4171553")
        ));
        assert!(
            !same_file(URL, &fresh.replace("lmt=1700000000000000", "lmt=1")),
            "re-encoded"
        );
        assert!(
            !same_file("https://a/251", "https://a/251"),
            "no format to go by"
        );
    }

    fn source(url: &str, size: u64) -> Source {
        Source {
            url: url.into(),
            size,
            headers: Vec::new(),
            head: Vec::new(),
            sabr: None,
        }
    }

    fn refresh_to(url: &'static str, size: u64) -> Refresh {
        Box::new(move |_| Ok(source(url, size)))
    }

    #[test]
    fn takes_a_fresh_url_only_for_the_same_file_and_host() {
        let old = source(URL, 4171552);
        let fresh =
            "https://rr4.googlevideo.com/videoplayback?itag=251&clen=4171552&lmt=1700000000000000";
        assert!(refreshed(&mut refresh_to(fresh, 4171552), &old, false).is_ok());
        assert!(
            refreshed(&mut refresh_to(fresh, 4171553), &old, false).is_err(),
            "another length"
        );
        let elsewhere =
            "https://example.com/videoplayback?itag=251&clen=4171552&lmt=1700000000000000";
        assert_eq!(
            refreshed(&mut refresh_to(elsewhere, 4171552), &old, false).err(),
            Some("unexpected stream host".into())
        );
        let mut failing: Refresh = Box::new(|_| Err("offline".into()));
        assert_eq!(
            refreshed(&mut failing, &old, false).err(),
            Some("offline".into())
        );
    }

    #[test]
    fn tells_refusals_and_lost_connections_from_other_errors() {
        let answer = |status: u16| {
            let response = http::Response::builder().status(status).body("").unwrap();
            reqwest::Response::from(response)
                .error_for_status()
                .map_err(reqwest::Error::without_url)
                .unwrap_err()
        };
        assert!(is_refused(&answer(403)));
        assert!(!is_refused(&answer(404)), "another status is retried");
        assert!(!is_refused(&answer(503)));
        let other: Box<dyn std::error::Error> = "the server sent no bytes".into();
        assert!(!is_refused(&*other), "not an HTTP error");
        assert!(
            !is_connection(&answer(503)),
            "an answer, not a lost connection"
        );
        assert!(!is_connection(&*other));
        assert!(is_connection(&io::Error::from(
            io::ErrorKind::ConnectionReset
        )));
        assert!(!is_retryable(&answer(403)));
        assert!(
            !is_retryable(&answer(416)),
            "416 Range Not Satisfiable never retries"
        );
        assert!(is_retryable(&answer(503)));
        assert!(is_retryable(&*other));
        assert!(!is_retryable(&WholeFile));
        assert!(!is_connection(&WholeFile));
        assert!(!is_refused(&WholeFile));
    }

    #[test]
    fn a_window_stops_once_nothing_reads_it() {
        let download = Arc::new(Download::sized(100 * MB));
        {
            let mut state = download.state.lock().unwrap();
            state.window = true;
            for block in 0..KEEP_AHEAD as u64 {
                fill(&mut state, block);
            }
        }
        let reader = download.reader();
        let (tx, stopped) = std::sync::mpsc::channel();
        let worker = Arc::clone(&download);
        thread::spawn(move || {
            worker.run_shared(
                source(URL, 100 * MB),
                refresh_to(URL, 100 * MB),
                None,
                None,
                None,
            );
            let _ = tx.send(());
        });
        let wait = Duration::from_millis(200);
        assert!(stopped.recv_timeout(wait).is_err(), "waits on the reader");
        drop(reader);
        assert!(stopped.recv_timeout(Duration::from_secs(5)).is_ok());
        assert!(!download.whole(URL), "never done");
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lily-keep-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn files(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir).unwrap().count()
    }

    #[test]
    fn keeps_a_stream_once_all_of_it_has_arrived() {
        let dir = scratch("whole");
        let path = dir.join("a.audio");
        let (tx, kept) = std::sync::mpsc::channel();
        let to = path.clone();
        let keep = Keep {
            path: path.clone(),
            kept: Box::new(move |write| {
                crate::settings::write_atomic_parts(&to, write)?;
                let _ = tx.send(());
                Ok(())
            }),
        };
        // Over two blocks, all in its head, so nothing is asked of the network.
        let head: Vec<u8> = (0..MB + 10).map(|i| i as u8).collect();
        let source = Source {
            head: head.clone(),
            ..source(URL, MB + 10)
        };
        let download = Download::start_shared(
            source,
            refresh_to(URL, MB + 10),
            Some(keep),
            false,
            None,
            None,
        );
        assert!(crate::audio::in_use(&path), "spared as it is written");
        kept.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), head);
        assert_eq!(files(&dir), 1, "renamed into place");
        assert!(download.whole(URL), "and plays from memory");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stream_cut_off_is_never_kept() {
        let keep = Keep {
            path: "a.audio".into(),
            kept: Box::new(|_| panic!("kept a stream cut off")),
        };
        let download = Arc::new(Download::sized(2000));
        download.state.lock().unwrap().put(0, &[7; 1000]);
        download.cancel();
        download.run_shared(
            source(URL, 2000),
            refresh_to(URL, 2000),
            Some(keep),
            None,
            None,
        );
    }

    #[test]
    fn a_cancel_while_writing_out_leaves_no_file() {
        let dir = scratch("cancel");
        let path = dir.join("a.audio");
        let download = Arc::new(Download::sized(1000));
        download.state.lock().unwrap().put(0, &[7; 1000]);
        let (cancels, (tx, failed)) = (Arc::clone(&download), std::sync::mpsc::channel());
        let keep = Keep {
            path: path.clone(),
            kept: Box::new(move |write| {
                cancels.cancel();
                let written = crate::settings::write_atomic_parts(&path, write);
                let _ = tx.send(written.is_err());
                written
            }),
        };
        download.run_shared(
            source(URL, 1000),
            refresh_to(URL, 1000),
            Some(keep),
            None,
            None,
        );
        assert_eq!(failed.try_recv(), Ok(true), "the write stopped");
        assert_eq!(files(&dir), 0, "nor its temporary file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retries_a_dropped_connection_until_it_has_been_gone_a_while() {
        let secs = Duration::from_secs;
        assert_eq!(retry_delay(0, Duration::ZERO), Some(RETRY_DELAY));
        assert_eq!(retry_delay(1, secs(1)), Some(RETRY_DELAY * 2));
        assert_eq!(retry_delay(40, secs(30)), Some(MAX_RETRY_DELAY), "capped");
        assert_eq!(retry_delay(0, RIDE_OUT), None, "given up");
    }

    #[test]
    fn moves_to_the_second_host_youtube_names_once() {
        let url =
            "https://rr1---sn-aa1.googlevideo.com/videoplayback?itag=251&mn=sn-aa1%2Csn-bb2&fvip=4";
        let moved = second_host(url).unwrap();
        assert_eq!(
            moved,
            "https://rr4---sn-bb2.googlevideo.com/videoplayback?itag=251&mn=sn-aa1%2Csn-bb2&fvip=4"
        );
        assert!(crate::http::allowed(&moved));
        assert_eq!(second_host(&moved), None, "already there, so no bounce");
        assert_eq!(
            second_host(&url.replace("%2C", ",")).as_deref(),
            Some(moved.replace("%2C", ",").as_str()),
            "a plain comma"
        );
        for (from, to, why) in [
            ("&mn=sn-aa1%2Csn-bb2", "", "no mn"),
            ("&fvip=4", "", "no fvip"),
            ("%2Csn-bb2", "", "one name"),
            ("fvip=4", "fvip=x", "fvip not a number"),
            ("sn-bb2", "sn-b.evil.com/", "a name that isn't one"),
            ("sn-bb2", "bb2", "not a server name"),
            (
                "rr1---sn-aa1.googlevideo.com",
                "example.com",
                "not googlevideo",
            ),
        ] {
            assert_eq!(second_host(&url.replace(from, to)), None, "{why}");
        }
    }

    #[test]
    fn reads_whole_query_parameters() {
        let url = "https://a/v?xitag=1&itag=251&itag2=3";
        assert_eq!(query_param(url, "itag"), Some("251"));
        assert_eq!(query_param(url, "clen"), None);
        assert_eq!(query_param("https://a/v", "itag"), None);
    }

    #[test]
    fn builds_query_range_for_googlevideo_without_reencoding_signed_params() {
        let url = "https://rr1---sn-abc.googlevideo.com/videoplayback?sparams=a%2Cb&sig=x%2By%3D&range=0-10";
        assert_eq!(
            query_ranged_url(url, 1024, 2047).as_deref(),
            Some(
                "https://rr1---sn-abc.googlevideo.com/videoplayback?sparams=a%2Cb&sig=x%2By%3D&range=1024-2047"
            )
        );
        assert_eq!(
            query_ranged_url("https://googlevideo.com/videoplayback", 0, 99).as_deref(),
            Some("https://googlevideo.com/videoplayback?range=0-99")
        );
        assert_eq!(
            query_ranged_url("https://evilgooglevideo.com/v?a=1", 0, 99),
            None
        );
        assert_eq!(
            query_ranged_url("http://rr1.googlevideo.com/v?a=1", 0, 99),
            None
        );
        assert_eq!(query_ranged_url("https://example.com/v?a=1", 0, 99), None);
        assert_eq!(query_ranged_url(url, 100, 50), None);
    }

    #[test]
    fn preserves_range_across_googlevideo_redirects_and_rejects_off_domain() {
        let cur = "https://rr1.googlevideo.com/videoplayback?sparams=a%2Cb&range=1024-2047";
        assert_eq!(
            next_ranged_redirect(
                cur,
                "https://rr2.googlevideo.com/videoplayback?sparams=a%2Cb",
                "1024-2047"
            )
            .unwrap(),
            "https://rr2.googlevideo.com/videoplayback?sparams=a%2Cb&range=1024-2047"
        );
        assert_eq!(
            next_ranged_redirect(cur, "/videoplayback?id=1&range=0-99", "1024-2047").unwrap(),
            "https://rr1.googlevideo.com/videoplayback?id=1&range=1024-2047"
        );
        assert!(next_ranged_redirect(cur, "https://www.youtube.com/watch", "1024-2047").is_err());
        assert!(
            next_ranged_redirect(cur, "http://rr2.googlevideo.com/videoplayback", "1024-2047")
                .is_err()
        );
    }

    #[test]
    fn accepts_http_200_past_zero_only_for_bounded_query_ranges_and_validates_content_range() {
        assert!(range_response_ok(
            StatusCode::PARTIAL_CONTENT,
            100,
            200,
            false,
            false,
            Some(100),
            Some("bytes 100-199/1000"),
        ));
        assert!(range_response_ok(
            StatusCode::PARTIAL_CONTENT,
            100,
            200,
            false,
            false,
            None,
            Some("bytes 100-199/*"),
        ));
        assert!(
            !range_response_ok(
                StatusCode::PARTIAL_CONTENT,
                100,
                200,
                false,
                false,
                Some(100),
                Some("bytes 0-99/1000"),
            ),
            "mismatched start byte in Content-Range"
        );
        assert!(
            !range_response_ok(
                StatusCode::PARTIAL_CONTENT,
                100,
                200,
                false,
                false,
                Some(50),
                Some("bytes 100-199/1000"),
            ),
            "mismatched Content-Length against Content-Range"
        );
        assert!(
            !range_response_ok(
                StatusCode::PARTIAL_CONTENT,
                100,
                200,
                false,
                false,
                Some(100),
                Some("bytes 100-199/150"),
            ),
            "total smaller than last byte"
        );
        assert!(!range_response_ok(
            StatusCode::OK,
            100,
            200,
            false,
            false,
            Some(100),
            None,
        ));
        assert!(range_response_ok(
            StatusCode::OK,
            0,
            200,
            false,
            false,
            Some(500),
            None,
        ));
        assert!(range_response_ok(
            StatusCode::OK,
            100,
            200,
            true,
            true,
            Some(100),
            None,
        ));
        assert!(
            !range_response_ok(StatusCode::OK, 100, 200, true, false, Some(100), None),
            "redirect dropped range="
        );
        assert!(
            !range_response_ok(StatusCode::OK, 100, 200, true, true, None, None),
            "chunked 200 past byte 0 cannot be trusted"
        );
        assert!(range_response_ok(
            StatusCode::OK,
            0,
            200,
            true,
            true,
            None,
            None,
        ));
        assert!(!range_response_ok(
            StatusCode::OK,
            100,
            200,
            true,
            true,
            Some(101),
            None,
        ));
        assert!(!range_response_ok(
            StatusCode::OK,
            0,
            200,
            true,
            true,
            Some(201),
            None,
        ));
    }

    #[test]
    fn sabr_seek_away_on_windowed_stream_does_not_fail_zero_bytes() {
        let download = Arc::new(Download::sized(100 * MB));
        {
            let mut state = download.lock();
            state.window = true;
            state.pos = 0;
        }
        // Build a minimal UMP response carrying 4 bytes at offset 0.
        let mut hdr = Vec::new();
        crate::proto::push_varint_field(&mut hdr, 1, 1);
        crate::proto::push_varint_field(&mut hdr, 3, 251);
        crate::proto::push_varint_field(&mut hdr, 6, 0);
        crate::proto::push_varint_field(&mut hdr, 8, 1);
        crate::proto::push_varint_field(&mut hdr, 14, 4);
        let mut wire = Vec::new();
        wire.push(20);
        wire.push(hdr.len() as u8);
        wire.extend_from_slice(&hdr);
        wire.push(21);
        wire.push(5);
        wire.push(1);
        wire.extend_from_slice(b"INIT");

        let moved = Arc::clone(&download);
        let sabr = crate::streams::sabr::SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            100 * MB,
            "ua".into(),
            crate::streams::sabr::SabrDetails {
                video_id: "dQw4w9WgXcQ".into(),
                last_modified: 1,
                xtags: None,
                config: vec![1],
                duration_ms: 600_000,
            },
            Box::new(move |_, _, _| {
                // Simulate reader seeking far away before the first media bytes arrive.
                moved.lock().pos = 50 * MB;
                Ok((200, Box::new(io::Cursor::new(wire.clone()))))
            }),
            crate::streams::sabr::TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        );
        let mut buf = vec![0u8; 4096];
        download
            .fetch_sabr(&sabr, 0, 100 * MB, &mut buf)
            .expect("seeking away mid-request must not fail with zero bytes");
    }

    #[test]
    fn sabr_gap_end_runs_to_next_held_block_or_total() {
        let mut state = State {
            total: 5 * MB + 100,
            ..State::default()
        };
        assert_eq!(gap_end(&state, 0), 5 * MB + 100);
        fill(&mut state, 3);
        assert_eq!(gap_end(&state, 0), 3 * MB);
        assert_eq!(gap_end(&state, 4 * MB), 5 * MB + 100);
    }

    #[test]
    fn matches_encode_across_plain_and_sabr_refreshes() {
        let sabr = |itag, last_modified| {
            Arc::new(crate::streams::sabr::SabrSession::new(
                "https://rr1.googlevideo.com/videoplayback".into(),
                itag,
                4171552,
                "ua".into(),
                crate::streams::sabr::SabrDetails {
                    video_id: "dQw4w9WgXcQ".into(),
                    last_modified,
                    xtags: None,
                    config: vec![1],
                    duration_ms: 1000,
                },
                crate::streams::sabr::TokenHooks {
                    token: Box::new(|_, _| None),
                    discard: Box::new(|| {}),
                },
                Box::new(|_| Err(SabrError::Refused)),
            ))
        };
        let plain = source(URL, 4171552);
        let sabr_same = Source {
            sabr: Some(sabr(251, 1_700_000_000_000_000)),
            ..source("https://rr2.googlevideo.com/videoplayback", 4171552)
        };
        let sabr_other_lmt = Source {
            sabr: Some(sabr(251, 999)),
            ..source("https://rr2.googlevideo.com/videoplayback", 4171552)
        };
        assert!(same_encode(&plain, &sabr_same));
        assert!(same_encode(&sabr_same, &plain));
        assert!(same_encode(&sabr_same, &sabr_same));
        assert!(!same_encode(&plain, &sabr_other_lmt));
        assert!(!same_encode(&sabr_same, &sabr_other_lmt));
    }

    #[test]
    fn forward_seek_into_held_tail_aborts_in_flight_prefix_range() {
        let mut state = DownloadState {
            inner: State {
                total: 16 * MB,
                ..State::default()
            },
            pacing: Pacing {
                paced: true,
                paused: false,
                upcoming_cap: None,
                ..Pacing::default()
            },
            can_spill: false,
            spill: None,
        };
        for block in (3..16).filter(|&b| b != 5) {
            fill(&mut state, block);
        }
        state.put(0, &vec![0u8; 64 * 1024]);
        assert!(!should_abandon_range(&state, 0, MB, 64 * 1024, 16 * MB));

        // seeking to an unheld block outside `0..MB` aborts the in-flight prefix range
        state.pos = 5 * MB;
        assert_eq!(state.next_range(), Some(5 * MB));
        assert!(should_abandon_range(&state, 0, MB, 64 * 1024, 16 * MB));

        // once the tail is completely held, a non-windowed seek wraps back and keeps the prefix range
        fill(&mut state, 5);
        state.pos = 3 * MB;
        assert_eq!(state.next_range(), Some(64 * 1024));
        assert!(!should_abandon_range(&state, 0, MB, 64 * 1024, 16 * MB));

        // a windowed stream won't wrap behind `pos`, so seeking past held blocks aborts the prefix range
        state.window = true;
        assert_eq!(state.next_range(), None);
        assert!(should_abandon_range(&state, 0, MB, 64 * 1024, 16 * MB));
    }

    #[test]
    fn hands_off_to_cached_file_and_drops_memory_blocks() {
        let dir = scratch("handoff");
        let path = dir.join("song.audio");
        let to = path.clone();
        let keep = Keep {
            path: path.clone(),
            kept: Box::new(move |write| crate::settings::write_atomic_parts(&to, write)),
        };
        let bytes: Vec<u8> = (0..MB + 17).map(|i| (i % 251) as u8).collect();
        let download = Arc::new(Download::sized(bytes.len() as u64));
        download.lock().put(0, &bytes);
        download.run_shared(
            source(URL, bytes.len() as u64),
            refresh_to(URL, bytes.len() as u64),
            Some(keep),
            None,
            None,
        );
        assert!(download.file.get().is_some(), "switched to file-backed");
        assert_eq!(download.total(), bytes.len() as u64);
        assert!(download.lock().blocks.is_empty(), "RAM blocks freed");
        let mut read_back = Vec::new();
        download.reader().read_to_end(&mut read_back).unwrap();
        assert_eq!(read_back, bytes);
        drop(download);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handoff_file_ignores_missing_or_mismatched_files() {
        let dir = scratch("handoff-invalid");
        let download = Download::sized(100);
        download.handoff_file(&dir.join("missing.audio"));
        assert!(download.file.get().is_none());

        let short = dir.join("short.audio");
        std::fs::write(&short, [1u8; 50]).unwrap();
        download.handoff_file(&short);
        assert!(download.file.get().is_none());

        let full = dir.join("full.audio");
        std::fs::write(&full, [2u8; 100]).unwrap();
        download.cancel();
        download.handoff_file(&full);
        assert!(download.file.get().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_to_streams_head_directly_to_file() {
        let dir = scratch("fetch-to");
        let path = dir.join("out.audio");
        let bytes: Vec<u8> = (0..128 * 1024).map(|i| (i % 199) as u8).collect();
        let fetch = |cancel| {
            let src = Source {
                head: bytes.clone(),
                ..source(URL, bytes.len() as u64)
            };
            crate::settings::write_atomic_parts(&path, |file| {
                fetch_to(
                    src,
                    refresh_to(URL, bytes.len() as u64),
                    file,
                    cancel,
                    None,
                    None,
                )
                .map_err(io::Error::other)
            })
        };
        let cancel = Arc::new(crate::streams::sabr::Cancel::default());
        cancel.cancel();
        assert!(fetch(cancel).is_err());
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "a cancelled one leaves no file"
        );
        fetch(Arc::default()).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Asserts Windows' own behaviour (collation, Win32 error codes, file
    // sharing, drive letters or the bundled Win32 sort keys); off Windows the
    // behaviour under it does not exist to assert.
    #[cfg(windows)]
    #[test]
    fn fetch_to_preserves_cancelled_and_io_write_errors() {
        let dir = scratch("fetch-to-err");
        let path = dir.join("out.audio");
        std::fs::write(&path, []).unwrap();

        let cancel = Arc::new(crate::streams::sabr::Cancel::default());
        cancel.cancel();
        let mut writable = File::create(&path).unwrap();
        let head_src = Source {
            head: vec![1; 64],
            ..source(URL, 64)
        };
        assert!(matches!(
            fetch_to(
                head_src,
                refresh_to(URL, 64),
                &mut writable,
                cancel,
                None,
                None
            ),
            Err(FetchFileError::Cancelled)
        ));
        drop(writable);

        // read-only handle forces an OS write error on the head write path
        let mut readonly = File::open(&path).unwrap();
        let head_src = Source {
            head: vec![2; 64],
            ..source(URL, 64)
        };
        assert!(matches!(
            fetch_to(head_src, refresh_to(URL, 64), &mut readonly, Arc::default(), None, None),
            Err(FetchFileError::Io(ref e)) if e.kind() == io::ErrorKind::PermissionDenied
        ));

        // same read-only handle forces a Sink::File write error during streaming
        let mut hdr = Vec::new();
        crate::proto::push_varint_field(&mut hdr, 1, 1);
        crate::proto::push_varint_field(&mut hdr, 3, 251);
        crate::proto::push_varint_field(&mut hdr, 6, 0);
        crate::proto::push_varint_field(&mut hdr, 8, 1);
        crate::proto::push_varint_field(&mut hdr, 14, 4);
        let mut wire = Vec::new();
        wire.push(20);
        wire.push(hdr.len() as u8);
        wire.extend_from_slice(&hdr);
        wire.push(21);
        wire.push(5);
        wire.push(1);
        wire.extend_from_slice(b"INIT");
        let sabr = Arc::new(crate::streams::sabr::SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            4,
            "ua".into(),
            crate::streams::sabr::SabrDetails {
                video_id: "dQw4w9WgXcQ".into(),
                last_modified: 1,
                xtags: None,
                config: vec![1],
                duration_ms: 1_000,
            },
            Box::new(move |_, _, _| Ok((200, Box::new(io::Cursor::new(wire.clone()))))),
            crate::streams::sabr::TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        ));
        let stream_src = Source {
            sabr: Some(sabr),
            ..source("https://rr1.googlevideo.com/videoplayback", 4)
        };
        assert!(matches!(
            fetch_to(stream_src, refresh_to(URL, 4), &mut readonly, Arc::default(), None, None),
            Err(FetchFileError::Io(ref e)) if e.kind() == io::ErrorKind::PermissionDenied
        ));
        drop(readonly);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifies_stream_errors_into_fetch_file_errors() {
        let answer = |status: u16| {
            let response = http::Response::builder().status(status).body("").unwrap();
            reqwest::Response::from(response)
                .error_for_status()
                .map_err(reqwest::Error::without_url)
                .unwrap_err()
        };
        assert!(matches!(
            classify_error(&answer(403)),
            FetchFileError::Refused(_)
        ));
        assert!(matches!(
            classify_error(&SabrError::Refused),
            FetchFileError::Refused(_)
        ));
        assert!(matches!(
            classify_error(&SabrError::Status(403)),
            FetchFileError::Refused(_)
        ));
        assert!(matches!(
            classify_error(&io::Error::from(io::ErrorKind::ConnectionReset)),
            FetchFileError::Offline(_)
        ));
        assert!(matches!(
            classify_error(&SabrError::Io(io::Error::from(io::ErrorKind::TimedOut))),
            FetchFileError::Offline(_)
        ));
        assert!(matches!(
            classify_error(&NoBytes),
            FetchFileError::NoAudio(_)
        ));
        assert!(matches!(
            classify_error(&SabrError::Stalled),
            FetchFileError::NoAudio(_)
        ));
        assert!(matches!(
            classify_error(&SabrError::Cancelled),
            FetchFileError::Cancelled
        ));
        assert!(matches!(
            classify_error(&WholeFile),
            FetchFileError::Damaged(_)
        ));
        assert!(matches!(
            classify_error(&answer(503)),
            FetchFileError::Other(_)
        ));
        assert!(matches!(
            classify_error(&SabrError::Malformed),
            FetchFileError::Damaged(_)
        ));
        assert!(is_retryable(&NoBytes));
        assert!(!is_refused(&NoBytes));
        assert!(!is_connection(&NoBytes));
        assert_eq!(FetchFileError::Cancelled.to_string(), "download cancelled");
        assert!(
            FetchFileError::Io(io::Error::from(io::ErrorKind::StorageFull))
                .to_string()
                .contains("couldn't save it")
        );
    }

    #[test]
    fn file_wait_wakes_on_cancel_and_caps_connection_retries() {
        let already = crate::streams::sabr::Cancel::default();
        already.cancel();
        assert!(!wait_or_cancel(&already, Duration::from_secs(5)));

        let uncancelled = crate::streams::sabr::Cancel::default();
        assert!(wait_or_cancel(&uncancelled, Duration::from_millis(20)));

        let cancel = Arc::new(crate::streams::sabr::Cancel::default());
        let trigger = Arc::clone(&cancel);
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            trigger.cancel();
        });
        let started = Instant::now();
        assert!(!wait_or_cancel(&cancel, Duration::from_secs(5)));
        assert!(started.elapsed() < Duration::from_secs(1));
        handle.join().unwrap();

        assert_eq!(file_connection_delay(0, true), None);
        assert_eq!(file_connection_delay(0, false), Some(RETRY_DELAY));
        assert_eq!(file_connection_delay(1, false), Some(RETRY_DELAY * 2));
        assert_eq!(file_connection_delay(2, false), None);
    }

    #[test]
    fn fetch_to_sabr_backoff_exits_early_on_cancel() {
        let dir = scratch("fetch-to-sabr-cancel");
        let path = dir.join("out.audio");
        let mut file = File::create(&path).unwrap();
        let cancel = Arc::new(crate::streams::sabr::Cancel::default());
        let trigger = Arc::clone(&cancel);
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sabr = Arc::new(crate::streams::sabr::SabrSession::with_transport(
            "https://rr1.googlevideo.com/videoplayback".into(),
            251,
            4,
            "ua".into(),
            crate::streams::sabr::SabrDetails {
                video_id: "dQw4w9WgXcQ".into(),
                last_modified: 1,
                xtags: None,
                config: vec![1],
                duration_ms: 1_000,
            },
            Box::new(move |_, _, _| {
                if !armed.swap(true, std::sync::atomic::Ordering::AcqRel) {
                    let cancel = Arc::clone(&trigger);
                    thread::spawn(move || {
                        thread::sleep(Duration::from_millis(20));
                        cancel.cancel();
                    });
                }
                Ok((503, Box::new(io::Cursor::new(Vec::new()))))
            }),
            crate::streams::sabr::TokenHooks {
                token: Box::new(|_, _| Some("AQID".into())),
                discard: Box::new(|| {}),
            },
            Box::new(|_| Err(SabrError::Refused)),
        ));
        let stream_src = Source {
            sabr: Some(sabr),
            ..source("https://rr1.googlevideo.com/videoplayback", 4)
        };
        let started = Instant::now();
        let result = fetch_to(
            stream_src,
            refresh_to(URL, 4),
            &mut file,
            cancel,
            None,
            None,
        );
        assert!(matches!(result, Err(FetchFileError::Cancelled)));
        assert!(started.elapsed() < Duration::from_millis(600));
        drop(file);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn caches_googlevideo_redirect_base_without_reencoding_or_allowing_off_domain() {
        let orig = "https://rr1---sn-a.googlevideo.com/videoplayback?sparams=a%2Cb&sig=x%2By%3D";
        let same = reqwest::Url::parse(&format!("{orig}&range=0-65535")).unwrap();
        assert_eq!(cached_redirect_base(orig, &same), None);

        let moved = reqwest::Url::parse(
            "https://rr3---sn-b.googlevideo.com/videoplayback?sparams=a%2Cb&range=0-65535&sig=x%2By%3D",
        )
        .unwrap();
        assert_eq!(
            cached_redirect_base(orig, &moved).as_deref(),
            Some("https://rr3---sn-b.googlevideo.com/videoplayback?sparams=a%2Cb&sig=x%2By%3D")
        );

        let off_domain =
            reqwest::Url::parse("https://example.com/videoplayback?range=0-65535").unwrap();
        assert_eq!(cached_redirect_base(orig, &off_domain), None);

        let plain_http =
            reqwest::Url::parse("http://rr3---sn-b.googlevideo.com/videoplayback?range=0-65535")
                .unwrap();
        assert_eq!(cached_redirect_base(orig, &plain_http), None);
    }

    #[test]
    fn write_out_stitches_spilled_and_ram_blocks_then_hands_off_and_drops_spill() {
        let dir = scratch("spill-handoff");
        let path = dir.join("song.audio");
        let to = path.clone();
        let keep = Keep {
            path: path.clone(),
            kept: Box::new(move |write| crate::settings::write_atomic_parts(&to, write)),
        };
        let bytes: Vec<u8> = (0..2 * MB + 17).map(|i| (i % 251) as u8).collect();
        let download = Arc::new(Download::sized(bytes.len() as u64));
        {
            let mut s = download.lock();
            s.can_spill = true;
            s.put(0, &bytes);
            s.pos = MB;
        }
        download.spill_completed();
        assert!(download.lock().is_spilled(0));
        assert!(!download.lock().blocks.contains_key(&0));
        assert!(download.lock().blocks.contains_key(&1));

        download.run_shared(
            source(URL, bytes.len() as u64),
            refresh_to(URL, bytes.len() as u64),
            Some(keep),
            None,
            None,
        );
        assert!(download.file.get().is_some(), "handed off to cached file");
        assert!(download.lock().blocks.is_empty(), "RAM blocks freed");
        assert!(download.lock().spill.is_none(), "spill temp file dropped");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let mut read_back = Vec::new();
        download.reader().read_to_end(&mut read_back).unwrap();
        assert_eq!(read_back, bytes);
        drop(download);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_range_end_uses_4m_chunks_and_fetch_to_resumes_from_cursor() {
        assert_eq!(file_range_end(0, 10 * MB), 4 * MB);
        assert_eq!(file_range_end(4 * MB, 10 * MB), 8 * MB);
        assert_eq!(file_range_end(8 * MB, 10 * MB), 10 * MB);
        assert_eq!(file_range_end(512 * 1024, 10 * MB), 4 * MB);

        let dir = scratch("resume-cursor");
        let path = dir.join("song.part");
        std::fs::write(&path, b"01234567").unwrap();
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        file.seek(io::SeekFrom::End(0)).unwrap();
        // Head carries bytes 0..12; resuming at cursor 8 writes only the remaining 8..12.
        let src = Source {
            head: b"0123456789ab".to_vec(),
            ..source(URL, 12)
        };
        fetch_to(
            src,
            refresh_to(URL, 12),
            &mut file,
            Arc::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"0123456789ab");
        drop(file);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_to_borrows_live_transfer_prefix_without_network() {
        let dir = scratch("borrow-prefix");
        let path = dir.join("song.audio");
        let mut file = File::create(&path).unwrap();
        let bytes: Vec<u8> = (0..128 * 1024).map(|i| (i % 233) as u8).collect();
        let size = bytes.len() as u64;

        let registry = Arc::new(crate::audio::source::AudioTransfers::new());
        let scope = crate::audio::source::TransferScope {
            account_epoch: 1,
            signed_in: false,
            quality: crate::settings::Quality::High,
        };
        let key = crate::audio::source::TransferKey {
            video_id: "dQw4w9WgXcQ".into(),
            itag: 251,
        };
        let play_guard = registry.join(scope, key.clone(), URL, &[], size).unwrap();
        let dl = Arc::new(Download::sized(size));
        dl.lock().put(0, &bytes);
        play_guard.transfer().publish_download(&dl, size);

        let save_guard = registry.join(scope, key, URL, &[], size).unwrap();
        Download::fetch_to_shared(
            source(URL, size),
            refresh_to(URL, size),
            &mut file,
            Arc::default(),
            Some(save_guard),
            None,
        )
        .unwrap();
        drop(file);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
