//! Two-step resumable song upload to YouTube Music (`upload.youtube.com`).

use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};

use bytes::{Bytes, BytesMut};
use http_body::{Body as HttpBody, Frame, SizeHint};
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, ORIGIN, REFERER, USER_AGENT};
use url::Url;

use super::{
    Api, Result, err,
    innertube::{Login, REMIX},
};
use crate::{http, i18n::tr, streams::premium::WEB_USER_AGENT};

/// File extensions YouTube Music accepts for uploaded tracks.
pub const UPLOAD_TYPES: &[&str] = &["mp3", "m4a", "wma", "flac", "ogg"];
/// Maximum file size YouTube Music accepts (300 MiB).
pub const UPLOAD_LIMIT: u64 = 300 << 20;

const UPLOAD_START_URL: &str = "https://upload.youtube.com/upload/usermusic/http";
const MUSIC_REFERER: &str = "https://music.youtube.com/";
const CHUNK_SIZE: usize = 64 << 10;

/// Checks the extension alone, so a picked file can be turned away before touching disk.
pub(crate) fn check_upload_type(path: &Path) -> Result<()> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if !UPLOAD_TYPES.iter().any(|t| ext.eq_ignore_ascii_case(t)) {
        return Err(tr!("YouTube Music takes MP3, M4A, WMA, FLAC and OGG files.").to_owned());
    }
    Ok(())
}

/// Checks extension and file size before any bytes go over the wire.
fn check_upload(path: &Path, size: u64) -> Result<u64> {
    check_upload_type(path)?;
    check_upload_size(size)
}

pub(crate) fn check_upload_size(size: u64) -> Result<u64> {
    if size == 0 {
        return Err(tr!("The file is empty.").to_owned());
    }
    if size >= UPLOAD_LIMIT {
        return Err(tr!("YouTube Music takes files under 300 MB.").to_owned());
    }
    Ok(size)
}

/// Encodes `filename=<name>` as `application/x-www-form-urlencoded`.
fn upload_form(filename: &str) -> String {
    format!("filename={}", http::percent_encode(filename))
}

// Attaches the YouTube Music client, auth, and resumable headers to an upload step.
fn upload_request(
    client: &reqwest::Client,
    url: Url,
    login: &Login,
    visitor: Option<&str>,
) -> reqwest::RequestBuilder {
    let mut req = login
        .sign(client.post(url), REMIX.origin)
        .header(USER_AGENT, WEB_USER_AGENT)
        .header(ORIGIN, REMIX.origin)
        .header("X-Origin", REMIX.origin)
        .header(REFERER, MUSIC_REFERER)
        .header("X-YouTube-Client-Name", REMIX.id)
        .header("X-YouTube-Client-Version", REMIX.version())
        .header("X-Goog-Upload-Protocol", "resumable");
    if let Some(visitor) = visitor {
        req = req.header("X-Goog-Visitor-Id", visitor);
    }
    req
}

/// Upload targets carry the account's cookies and auth headers, so only HTTPS `youtube.com` is allowed.
fn validate_upload_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| "YouTube didn't take the file.".to_owned())?;
    if !http::within(&url, &["youtube.com"]) {
        return Err("blocked upload URL outside youtube.com".into());
    }
    Ok(url)
}

fn cancelled_error() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "upload cancelled")
}

// Signals the blocking file pump to stop immediately on early HTTP completion or drop.
struct StopGuard {
    flag: Arc<AtomicBool>,
    tx: Option<tokio::sync::watch::Sender<bool>>,
}

impl StopGuard {
    fn trigger(&mut self) {
        self.flag.store(true, Ordering::Release);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(true);
        }
    }
}

impl Drop for StopGuard {
    fn drop(&mut self) {
        self.trigger();
    }
}

// Reads `size` bytes directly into a reused BytesMut slab and emits frozen 64 KiB chunks.
fn pump_chunks(
    mut reader: impl Read,
    size: u64,
    cancel: &AtomicBool,
    stop: &AtomicBool,
    mut send: impl FnMut(io::Result<Bytes>) -> bool,
) {
    let slab = size.min((CHUNK_SIZE * 4) as u64) as usize;
    let mut buf = BytesMut::with_capacity(slab);
    let mut sent = 0u64;
    while sent < size {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if cancel.load(Ordering::Relaxed) {
            let _ = send(Err(cancelled_error()));
            break;
        }
        let want = (size - sent).min(CHUNK_SIZE as u64) as usize;
        if buf.len() < want {
            buf.resize(want, 0);
        }
        match reader.read(&mut buf[..want]) {
            Ok(0) => {
                let _ = send(Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "file shrank during upload",
                )));
                break;
            }
            Ok(n) => {
                sent += n as u64;
                let chunk = buf.split_to(n).freeze();
                if !send(Ok(chunk)) {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                let _ = send(Err(e));
                break;
            }
        }
    }
}

// Streams file chunks into hyper, reporting progress as frames actually leave for the wire.
struct UploadBody<F> {
    rx: tokio::sync::mpsc::Receiver<io::Result<Bytes>>,
    total: u64,
    sent: u64,
    remaining: u64,
    last_pct: u8,
    cancel: Arc<AtomicBool>,
    on_progress: Mutex<Box<F>>,
}

impl<F: FnMut(u8)> UploadBody<F> {
    fn new(
        rx: tokio::sync::mpsc::Receiver<io::Result<Bytes>>,
        total: u64,
        cancel: Arc<AtomicBool>,
        on_progress: F,
    ) -> Self {
        Self {
            rx,
            total,
            sent: 0,
            remaining: total,
            last_pct: 0,
            cancel,
            on_progress: Mutex::new(Box::new(on_progress)),
        }
    }

    fn report_progress(&mut self, bytes: usize) {
        if bytes == 0 || self.total == 0 {
            return;
        }
        self.sent = self.sent.saturating_add(bytes as u64);
        let pct = ((self.sent.saturating_mul(100)) / self.total).min(100) as u8;
        if pct != self.last_pct {
            self.last_pct = pct;
            let cb = self
                .on_progress
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner);
            cb(pct);
        }
    }
}

impl<F: FnMut(u8)> HttpBody for UploadBody<F> {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.cancel.load(Ordering::Relaxed) {
            this.remaining = 0;
            return Poll::Ready(Some(Err(cancelled_error())));
        }
        match this.rx.poll_recv(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(chunk))) => {
                if this.cancel.load(Ordering::Relaxed) {
                    this.remaining = 0;
                    return Poll::Ready(Some(Err(cancelled_error())));
                }
                this.remaining = this.remaining.saturating_sub(chunk.len() as u64);
                this.report_progress(chunk.len());
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
            Poll::Ready(Some(Err(err))) => {
                this.remaining = 0;
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                if this.remaining > 0 {
                    this.remaining = 0;
                    Poll::Ready(Some(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "upload ended early",
                    ))))
                } else {
                    Poll::Ready(None)
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

impl Api {
    // Uploads a local song file to the signed-in account's YouTube Music library.
    pub async fn upload_file<F>(
        &self,
        path: PathBuf,
        cancel: Arc<AtomicBool>,
        on_progress: F,
    ) -> Result<()>
    where
        F: FnMut(u8) + Send + 'static,
    {
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .ok_or(tr!("That file has no usable name."))?
            .to_owned();
        let login = self.tube.login().ok_or(tr!("Sign in to upload songs."))?;
        if login.is_brand_channel() {
            return Err(tr!("Switch to your own channel to upload songs.").to_owned());
        }
        if cancel.load(Ordering::Relaxed) {
            return Err("upload cancelled".into());
        }
        // Signed-in uploads already carry cookies, so reuse any cached visitor without blocking.
        let visitor = self.tube.cached_visitor().0;

        // Open once on a blocking thread so Step 1 and Step 2 agree on file size.
        let (file, size) = tokio::task::spawn_blocking(move || -> Result<(File, u64)> {
            let file = File::open(&path).map_err(err)?;
            let size = check_upload(&path, file.metadata().map_err(err)?.len())?;
            Ok((file, size))
        })
        .await
        .map_err(err)??;
        if cancel.load(Ordering::Relaxed) {
            return Err("upload cancelled".into());
        }

        let client = http::upload_client();
        let mut start_url = Url::parse(UPLOAD_START_URL).map_err(err)?;
        start_url
            .query_pairs_mut()
            .append_pair("authuser", login.auth_user());

        let start_req = upload_request(&client, start_url, &login, visitor.as_deref())
            .header(
                CONTENT_TYPE,
                "application/x-www-form-urlencoded;charset=utf-8",
            )
            .header("X-Goog-Upload-Command", "start")
            .header("X-Goog-Upload-Header-Content-Length", size.to_string())
            .body(upload_form(&filename));

        let start_resp = start_req.send().await.map_err(|e| err(e.without_url()))?;
        let status = start_resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err("Sign in again to upload songs.".into());
        }
        if !status.is_success() {
            return Err(format!("YouTube refused the upload ({status})"));
        }
        let target_raw = start_resp
            .headers()
            .get("x-goog-upload-url")
            .and_then(|v| v.to_str().ok())
            .ok_or("YouTube didn't take the file.")?;
        let target = validate_upload_url(target_raw)?;

        if cancel.load(Ordering::Relaxed) {
            return Err("upload cancelled".into());
        }

        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let stop = Arc::new(AtomicBool::new(false));
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let mut stop_guard = StopGuard {
            flag: Arc::clone(&stop),
            tx: Some(stop_tx),
        };
        let rt = tokio::runtime::Handle::current();
        let pump_cancel = Arc::clone(&cancel);
        let pump_stop = Arc::clone(&stop);
        let pump = tokio::task::spawn_blocking(move || {
            pump_chunks(file.take(size), size, &pump_cancel, &pump_stop, |item| {
                rt.block_on(async {
                    tokio::select! {
                        biased;
                        _ = stop_rx.wait_for(|&stopped| stopped) => false,
                        res = tx.send(item) => res.is_ok(),
                    }
                })
            });
        });

        let upload_req = upload_request(&client, target, &login, visitor.as_deref())
            .header("X-Goog-Upload-Command", "upload, finalize")
            .header("X-Goog-Upload-Offset", "0")
            .header(CONTENT_LENGTH, size.to_string())
            .body(reqwest::Body::wrap(UploadBody::new(
                rx,
                size,
                Arc::clone(&cancel),
                on_progress,
            )));

        // Drop the response and signal stop before awaiting the pump so H2 errors never hang it.
        let status = match upload_req.send().await {
            Ok(resp) => {
                let code = resp.status();
                drop(resp);
                Ok(code)
            }
            Err(e) => Err(e),
        };
        stop_guard.trigger();
        let _ = pump.await;
        let status = status.map_err(|e| {
            if cancel.load(Ordering::Relaxed) {
                "upload cancelled".into()
            } else {
                err(e.without_url())
            }
        })?;
        match status.as_u16() {
            200 | 201 => Ok(()),
            401 | 403 => Err("Sign in again to upload songs.".into()),
            409 => Err("This song is already in your uploads.".into()),
            _ => Err(format!("YouTube didn't finish the upload ({status})")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn validates_upload_extensions_and_size_bounds() {
        for ext in ["mp3", "MP3", "m4a", "wma", "flac", "ogg"] {
            let p = PathBuf::from(format!("song.{ext}"));
            assert_eq!(check_upload(&p, 1024), Ok(1024));
        }
        assert!(check_upload(Path::new("song.wav"), 1024).is_err());
        assert!(check_upload(Path::new("song.exe"), 1024).is_err());
        assert!(check_upload(Path::new("mp3"), 1024).is_err());
        assert!(check_upload(Path::new("song.mp3"), 0).is_err());
        assert!(check_upload(Path::new("song.mp3"), UPLOAD_LIMIT).is_err());
        assert_eq!(
            check_upload(Path::new("song.flac"), UPLOAD_LIMIT - 1),
            Ok(UPLOAD_LIMIT - 1)
        );
    }

    #[test]
    fn encodes_upload_form_safely() {
        assert_eq!(upload_form("song.flac"), "filename=song.flac");
        assert_eq!(
            upload_form("A & B = 100% + C.mp3"),
            "filename=A%20%26%20B%20%3D%20100%25%20%2B%20C.mp3"
        );
        let unicode = upload_form("米津玄師 & Lemon.flac");
        assert!(unicode.is_ascii());
        assert_eq!(
            http::percent_decode(unicode.strip_prefix("filename=").unwrap()),
            "米津玄師 & Lemon.flac"
        );
    }

    #[test]
    fn upload_url_allows_only_https_youtube_com() {
        assert!(
            validate_upload_url("https://upload.youtube.com/upload/usermusic/http?upload_id=1")
                .is_ok()
        );
        assert!(validate_upload_url("https://music.youtube.com/upload").is_ok());
        // Cookies & auth headers are sent here, so CDN hosts and plain HTTP must be rejected.
        assert!(validate_upload_url("http://upload.youtube.com/upload").is_err());
        assert!(validate_upload_url("https://rr1.googlevideo.com/upload").is_err());
        assert!(validate_upload_url("https://lh3.googleusercontent.com/upload").is_err());
        assert!(validate_upload_url("https://youtube.com.evil.example/upload").is_err());
    }

    #[test]
    fn pump_chunks_streams_file_and_stops_on_cancel_or_early_stop() {
        let data = vec![42u8; CHUNK_SIZE * 2 + 17];
        let cancel = AtomicBool::new(false);
        let stop = AtomicBool::new(false);
        let mut out = Vec::new();
        pump_chunks(
            Cursor::new(data.clone()),
            data.len() as u64,
            &cancel,
            &stop,
            |item| {
                out.extend_from_slice(&item.unwrap());
                true
            },
        );
        assert_eq!(out, data);

        // Cancelled pump emits ConnectionAborted (never Interrupted) and exits right away.
        cancel.store(true, Ordering::Relaxed);
        let mut errs = Vec::new();
        pump_chunks(
            Cursor::new(data.clone()),
            data.len() as u64,
            &cancel,
            &stop,
            |item| {
                errs.push(item.unwrap_err().kind());
                true
            },
        );
        assert_eq!(errs, [io::ErrorKind::ConnectionAborted]);

        // Stop flag exits quietly without reading or sending another chunk.
        cancel.store(false, Ordering::Relaxed);
        stop.store(true, Ordering::Release);
        let mut sent = 0usize;
        pump_chunks(Cursor::new(data), CHUNK_SIZE as u64, &cancel, &stop, |_| {
            sent += 1;
            true
        });
        assert_eq!(sent, 0);
    }

    #[test]
    fn upload_request_attaches_youtube_and_scotty_headers() {
        let login: Login =
            serde_json::from_str(r#"{"cookie":"SAPISID=secret","session_index":"2"}"#).unwrap();
        let url = Url::parse(UPLOAD_START_URL).unwrap();
        let req = upload_request(
            &http::upload_client(),
            url.clone(),
            &login,
            Some("CgtTest%3D"),
        )
        .build()
        .unwrap();
        let headers = req.headers();
        assert_eq!(headers[ORIGIN], REMIX.origin);
        assert_eq!(headers["x-origin"], REMIX.origin);
        assert_eq!(headers[REFERER], MUSIC_REFERER);
        assert_eq!(headers["x-youtube-client-name"], REMIX.id);
        assert_eq!(headers["x-youtube-client-version"], REMIX.version());
        assert_eq!(headers["x-goog-visitor-id"], "CgtTest%3D");
        assert_eq!(headers["x-goog-upload-protocol"], "resumable");
        assert_eq!(headers["x-goog-authuser"], "2");
        assert!(!headers.contains_key("x-goog-pageid"));
        assert!(headers.contains_key("authorization"));

        let without_visitor = upload_request(&http::upload_client(), url, &login, None)
            .build()
            .unwrap();
        assert!(!without_visitor.headers().contains_key("x-goog-visitor-id"));
    }

    #[tokio::test]
    async fn refuses_uploads_on_brand_channels() {
        let dir = std::env::temp_dir().join(format!("lily-upload-brand-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));

        let signed_out = Api::in_dir(&dir, None);
        assert_eq!(
            signed_out
                .upload_file(PathBuf::from("song.mp3"), Arc::clone(&cancel), |_| {})
                .await
                .unwrap_err(),
            "Sign in to upload songs."
        );

        crate::platform::secret::write(
            &dir.join("sign-in.bin"),
            r#"{"list":[{"id":1,"cookie":"SAPISID=secret","page":"12345"}],"active":1}"#,
        )
        .unwrap();
        let brand = Api::in_dir(&dir, None);
        assert_eq!(
            brand
                .upload_file(PathBuf::from("song.mp3"), cancel, |_| {})
                .await
                .unwrap_err(),
            "Switch to your own channel to upload songs."
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upload_body_streams_progress_rejects_truncation_and_honours_cancel() {
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        tx.try_send(Ok(Bytes::from_static(b"abcd"))).unwrap();
        tx.try_send(Ok(Bytes::from_static(b"efgh"))).unwrap();
        drop(tx);
        let cancel = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = Arc::clone(&seen);
        let mut body = UploadBody::new(rx, 8, Arc::clone(&cancel), move |pct| {
            seen_cb.lock().unwrap().push(pct);
        });
        assert_eq!(body.size_hint().exact(), Some(8));
        assert!(!body.is_end_stream());

        let frames = http::block_on(async {
            let mut out = Vec::new();
            while let Some(frame) =
                std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
            {
                out.extend_from_slice(&frame.unwrap().into_data().unwrap());
            }
            out
        });
        assert_eq!(frames, b"abcdefgh");
        assert_eq!(*seen.lock().unwrap(), [50, 100]);
        assert_eq!(body.size_hint().exact(), Some(0));
        assert!(body.is_end_stream());

        // Premature channel close while bytes remain must error instead of truncating cleanly.
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        tx.try_send(Ok(Bytes::from_static(b"abc"))).unwrap();
        drop(tx);
        let mut truncated = UploadBody::new(rx, 10, Arc::clone(&cancel), |_| {});
        let err = http::block_on(async {
            let first = std::future::poll_fn(|cx| Pin::new(&mut truncated).poll_frame(cx)).await;
            assert!(first.unwrap().is_ok());
            std::future::poll_fn(|cx| Pin::new(&mut truncated).poll_frame(cx))
                .await
                .unwrap()
                .unwrap_err()
        });
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(truncated.is_end_stream());

        // Setting cancel stops poll_frame immediately even when chunks are buffered.
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(Ok(Bytes::from_static(b"abc"))).unwrap();
        cancel.store(true, Ordering::Relaxed);
        let mut cancelled = UploadBody::new(rx, 3, Arc::clone(&cancel), |_| {});
        let err = http::block_on(std::future::poll_fn(|cx| {
            Pin::new(&mut cancelled).poll_frame(cx)
        }))
        .unwrap()
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        assert!(cancelled.is_end_stream());

        // Propagates pump errors directly.
        cancel.store(false, Ordering::Relaxed);
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "upload cancelled",
        )))
        .unwrap();
        let mut failing = UploadBody::new(rx, 10, cancel, |_| {});
        let err = http::block_on(std::future::poll_fn(|cx| {
            Pin::new(&mut failing).poll_frame(cx)
        }))
        .unwrap()
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionAborted);
        assert!(failing.is_end_stream());
    }
}
