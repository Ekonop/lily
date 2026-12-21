//! Better Lyrics' Cloudflare check, which passes only a real browser: run in a
//! WebView2 a pixel in size on the main window, about once a day. It passes by
//! itself or fails; one wanting a click isn't shown.

use std::{rc::Rc, time::Duration};

use serde::Deserialize;
use slint::{Timer, TimerMode};
#[cfg(windows)]
use slint::ComponentHandle;
#[cfg(windows)]
use url::Url;
#[cfg(windows)]
use wry::{NewWindowResponse, PermissionResponse, Rect, WebView, dpi::{LogicalPosition, LogicalSize}};
use wry::http::Request;

use crate::{AppWindow, api::lyrics::hub, google_sign_in};

/// Time for the widget to retry an error of its own once or twice.
const LIMIT: Duration = Duration::from_secs(20);
/// Far longer than any token Cloudflare gives.
const MAX_TOKEN: usize = 8192;
/// A token with room for the rest of its message.
const MAX_MESSAGE: usize = 2 * MAX_TOKEN;
/// The page posts its answer to its parent, which for a page alone is itself.
const LISTENER: &str = "addEventListener('message', e => {
  if (e.source === window && typeof e.data?.type === 'string' && e.data.type.startsWith('turnstile-'))
    window.ipc.postMessage(JSON.stringify(e.data));
});";

/// Dropping it ends the check and sweeps Turnstile cookies/storage while keeping HTTP cache.
pub struct Check {
    #[cfg(windows)]
    webview: Option<WebView>,
    /// Off Windows the page is a window of its own on a thread of its own,
    /// and this is what tells that thread the check is over.
    #[cfg(not(windows))]
    stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// The page's answer arrives on its own thread, so the UI thread collects
    /// it here.
    #[cfg(not(windows))]
    collect: Option<Timer>,
    limit: Timer,
    /// The only strong reference, so an answer still queued is dropped with it.
    _done: Rc<dyn Fn(Option<String>)>,
}

impl Drop for Check {
    fn drop(&mut self) {
        // Stop the timeout before releasing WebView2 so COM teardown can't fire it.
        self.limit.stop();
        #[cfg(windows)]
        drop(self.webview.take());
        #[cfg(not(windows))]
        {
            if let Some(stop) = self.stop.take() {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some(collect) = self.collect.take() {
                collect.stop();
            }
        }
        google_sign_in::clear_lyrics_pass_site_data_async();
    }
}

#[derive(Deserialize)]
struct Message<'a> {
    r#type: &'a str,
    token: Option<String>,
}

impl Check {
    /// `done` gets the token, or `None` once the check fails or runs out of
    /// time, after the event that brought it, so it may drop the check.
    pub fn start(ui: &AppWindow, done: impl Fn(Option<String>) + 'static) -> Result<Self, String> {
        let done: Rc<dyn Fn(Option<String>)> = Rc::new(done);
        let weak = Rc::downgrade(&done);
        let answer = move |token| {
            let weak = weak.clone();
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(done) = weak.upgrade() {
                    done(token);
                }
            });
        };
        let timed_out = answer.clone();
        let limit = Timer::default();
        limit.start(TimerMode::SingleShot, LIMIT, move || timed_out(None));
        // Windows: the page is a pixel-sized child of the main window. One
        // reload of the page, if the check is still running, is enough: the
        // widget inside retries its own errors.
        #[cfg(windows)]
        {
        // wry reads the context only while building on Windows, so it isn't kept.
        let webview = google_sign_in::lyrics_pass_view(
            &mut google_sign_in::lyrics_pass_context(),
            hub::CHALLENGE_URL,
        )
        .with_transparent(true)
        .with_focused(false)
        .with_bounds(Rect {
            position: LogicalPosition::new(0, 0).into(),
            size: LogicalSize::new(1, 1).into(),
        })
        .with_initialization_script(LISTENER)
        .with_ipc_handler(move |request: Request<String>| {
            if let Some(token) = answer_in(&request) {
                answer(token);
            }
        })
        .with_navigation_handler(|url| {
            Url::parse(&url).is_ok_and(|url| is_hub(Some(url.scheme()), url.host_str()))
        })
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .with_permission_handler(|_| PermissionResponse::Deny)
        .build_as_child(&ui.window().window_handle())
        .map_err(|e| e.to_string())?;
        return Ok(Self {
            webview: Some(webview),
            limit,
            _done: done,
        });
        }

        #[cfg(not(windows))]
        {
        let _ = ui;
        let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
        let stop = linux::open(hub::CHALLENGE_URL, move |request| {
            if let Some(token) = answer_in(request) {
                let _ = tx.send(token);
            }
        })?;
        // The page answers on its own thread; the UI thread takes it from here.
        let collect = Timer::default();
        let answered = answer.clone();
        collect.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            while let Ok(token) = rx.try_recv() {
                answered(token.clone());
            }
        });
        Ok(Self {
            stop: Some(stop),
            collect: Some(collect),
            limit,
            _done: done,
        })
        }
    }
}

/// Linux: the Turnstile page in a hidden GTK window, on a thread of its own.
#[cfg(not(windows))]
mod linux {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::Duration,
    };

    use gtk::prelude::*;
    use wry::{NewWindowResponse, PermissionResponse, WebViewBuilder, WebViewBuilderExtUnix, http::Request};

    use super::{LISTENER, is_hub};

    /// Starts the page and returns the flag that stops it.
    pub(super) fn open(
        url: &'static str,
        on_message: impl Fn(&Request<String>) + Send + 'static,
    ) -> Result<Arc<AtomicBool>, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let (ready, opened) = std::sync::mpsc::channel::<Result<(), String>>();
        thread::Builder::new()
            .name("lily-lyrics-pass".into())
            .spawn(move || {
                let outcome = run(url, on_message, stopping, ready);
                if let Err(e) = outcome {
                    log::debug!("the Turnstile page stopped: {e}");
                }
            })
            .map_err(|e| e.to_string())?;
        match opened.recv() {
            Ok(Ok(())) => Ok(stop),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("the Turnstile page closed at once".into()),
        }
    }

    fn run(
        url: &'static str,
        on_message: impl Fn(&Request<String>) + 'static,
        stop: Arc<AtomicBool>,
        ready: std::sync::mpsc::Sender<Result<(), String>>,
    ) -> Result<(), String> {
        let started = || -> Result<(gtk::Window, wry::WebView), String> {
            gtk::init().map_err(|e| e.to_string())?;
            let window = gtk::Window::new(gtk::WindowType::Toplevel);
            window.set_title("Lily");
            window.set_default_size(1, 1);
            window.set_decorated(false);
            window.set_skip_taskbar_hint(true);
            window.set_skip_pager_hint(true);
            let holder = gtk::Box::new(gtk::Orientation::Vertical, 0);
            window.add(&holder);
            let view = WebViewBuilder::new()
                .with_url(url)
                .with_incognito(true)
                .with_visible(false)
                .with_focused(false)
                .with_transparent(true)
                .with_initialization_script(LISTENER)
                .with_ipc_handler(move |request: Request<String>| on_message(&request))
                .with_navigation_handler(|url| {
                    url::Url::parse(&url).is_ok_and(|url| is_hub(Some(url.scheme()), url.host_str()))
                })
                .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
                .with_permission_handler(|_| PermissionResponse::Deny)
                .build_gtk(&holder)
                .map_err(|e| e.to_string())?;
            Ok((window, view))
        };
        let (window, view) = match started() {
            Ok(pair) => {
                let _ = ready.send(Ok(()));
                pair
            }
            Err(e) => {
                let _ = ready.send(Err(e.clone()));
                return Err(e);
            }
        };
        while !stop.load(Ordering::Relaxed) {
            while gtk::events_pending() {
                gtk::main_iteration_do(false);
            }
            thread::sleep(Duration::from_millis(10));
        }
        drop(view);
        drop(window);
        Ok(())
    }
}

/// The hub's page only; Cloudflare's frames inside it aren't top-level, so
/// navigation never sees them.
fn is_hub(scheme: Option<&str>, host: Option<&str>) -> bool {
    scheme == Some("https") && host == Some(hub::HOST)
}

/// `Some(None)` for a failure, `None` for a message that answers nothing.
fn answer_in(request: &Request<String>) -> Option<Option<String>> {
    let uri = request.uri();
    if !is_hub(uri.scheme_str(), uri.host()) || request.body().len() > MAX_MESSAGE {
        return None;
    }
    let message: Message = serde_json::from_str(request.body()).ok()?;
    // The widget renews an expired token and retries an error itself; the
    // time limit ends one that keeps failing.
    match message.r#type {
        "turnstile-token" => Some(
            message
                .token
                .filter(|t| !t.is_empty() && t.len() <= MAX_TOKEN),
        ),
        "turnstile-timeout" => Some(None),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(uri: &str, body: &str) -> Option<Option<String>> {
        answer_in(&Request::builder().uri(uri).body(body.to_owned()).unwrap())
    }

    const PAGE: &str = hub::CHALLENGE_URL;

    #[test]
    fn takes_only_the_hubs_answers() {
        let token = r#"{"type":"turnstile-token","token":"abc"}"#;
        assert_eq!(answer(PAGE, token), Some(Some("abc".to_owned())));
        assert_eq!(answer("http://lyrics.api.dacubeking.com/", token), None);
        assert_eq!(
            answer("https://lyrics.api.dacubeking.com.evil.com/", token),
            None
        );
        assert_eq!(answer("https://evil.com/", token), None);
    }

    #[test]
    fn reads_the_answer() {
        assert_eq!(answer(PAGE, r#"{"type":"turnstile-timeout"}"#), Some(None));
        assert_eq!(
            answer(PAGE, r#"{"type":"turnstile-token","token":""}"#),
            Some(None)
        );
        assert_eq!(answer(PAGE, r#"{"type":"turnstile-token"}"#), Some(None));
        let long = "a".repeat(MAX_TOKEN + 1);
        let body = format!(r#"{{"type":"turnstile-token","token":"{long}"}}"#);
        assert_eq!(answer(PAGE, &body), Some(None));
        assert_eq!(answer(PAGE, r#"{"type":"turnstile-error"}"#), None);
        assert_eq!(answer(PAGE, "not json"), None);
        let huge = format!(
            r#"{{"type":"turnstile-timeout","x":"{}"}}"#,
            "a".repeat(MAX_MESSAGE)
        );
        assert_eq!(answer(PAGE, &huge), None);
    }

    #[test]
    fn keeps_to_the_hub() {
        assert!(is_hub(Some("https"), Some(hub::HOST)));
        assert!(!is_hub(Some("http"), Some(hub::HOST)));
        assert!(!is_hub(Some("https"), Some("challenges.cloudflare.com")));
        assert!(!is_hub(Some("https"), None));
    }
}
