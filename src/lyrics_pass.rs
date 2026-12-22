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

/// Monochrome's challenge page runs Turnstile and hands its token to its
/// embedder through `window.parent.postMessage`, so a shim parent forwards
/// the finished token. The page is meant for the Monochrome desktop app's
/// webview; run alone it has no parent, so without the shim nothing arrives.
const MONOCHROME_LISTENER: &str = "(() => {
  const shim = { postMessage: (data) => {
    try {
      if (data && data.type === 'monochrome-challenge' && data.state === 'done'
          && typeof data.token === 'string' && data.token.length <= 8192)
        window.ipc.postMessage(JSON.stringify({ type: 'turnstile-token', token: data.token }));
    } catch (e) {}
  } };
  try { Object.defineProperty(window, 'parent', { configurable: true, get: () => shim }); } catch (e) {
    try { window.parent = shim; } catch (_) {}
  }
})();";

/// A site's Cloudflare check: its page, the host its answers come from, the
/// script that hands the token over, and whether Linux shows the page so
/// Cloudflare's box can be clicked.
#[derive(Clone, Copy)]
pub(crate) struct Site {
    pub url: &'static str,
    pub host: &'static str,
    pub listener: &'static str,
    pub visible: bool,
    /// How long the page has to hand its token over.
    pub limit: Duration,
}

/// Better Lyrics' hub: hidden, as its widget passes or fails by itself.
pub(crate) const LYRICS: Site = Site {
    url: hub::CHALLENGE_URL,
    host: hub::HOST,
    listener: LISTENER,
    visible: false,
    limit: LIMIT,
};

/// Monochrome's lossless service: shown on Linux, as its widget may want a tap.
pub(crate) const MONOCHROME: Site = Site {
    url: crate::streams::monochrome::CHECK_URL,
    host: crate::streams::monochrome::CHECK_HOST,
    listener: MONOCHROME_LISTENER,
    visible: true,
    limit: crate::streams::monochrome::RENEWAL_LIMIT,
};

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
        Self::start_site(ui, LYRICS, done)
    }

    /// Runs `site`'s Cloudflare check; `done` gets the token, or `None`.
    pub(crate) fn start_site(
        ui: &AppWindow,
        site: Site,
        done: impl Fn(Option<String>) + 'static,
    ) -> Result<Self, String> {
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
        limit.start(TimerMode::SingleShot, site.limit, move || timed_out(None));
        // Windows: the page is a pixel-sized child of the main window. One
        // reload of the page, if the check is still running, is enough: the
        // widget inside retries its own errors.
        #[cfg(windows)]
        {
        // wry reads the context only while building on Windows, so it isn't kept.
        let webview = google_sign_in::lyrics_pass_view(
            &mut google_sign_in::lyrics_pass_context(),
            site.url,
        )
        .with_transparent(true)
        .with_focused(false)
        .with_bounds(Rect {
            position: LogicalPosition::new(0, 0).into(),
            size: LogicalSize::new(1, 1).into(),
        })
        .with_initialization_script(site.listener)
        .with_ipc_handler(move |request: Request<String>| {
            if let Some(token) = answer_for(&request, site.host) {
                answer(token);
            }
        })
        .with_navigation_handler(move |url| allowed_navigation(&url, site.host))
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
        let closed_tx = tx.clone();
        let stop = linux::open(
            site,
            move |request| {
                if let Some(token) = answer_for(request, site.host) {
                    let _ = tx.send(token);
                }
            },
            move || {
                let _ = closed_tx.send(None);
            },
        )?;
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

/// Linux: the Turnstile page in a hidden GTK window, on the app's GTK thread.
#[cfg(not(windows))]
mod linux {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use gtk::prelude::*;
    use wry::{NewWindowResponse, PermissionResponse, WebViewBuilder, WebViewBuilderExtUnix, http::Request};

    use crate::platform::gtk_host::{self, Tick};

    /// Starts the page and returns the flag that stops it.
    pub(super) fn open(
        site: super::Site,
        on_message: impl Fn(&Request<String>) + Send + 'static,
        on_closed: impl FnOnce() + Send + 'static,
    ) -> Result<Arc<AtomicBool>, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let (ready, opened) = std::sync::mpsc::channel::<Result<(), String>>();
        gtk_host::spawn("Turnstile", move |ticks| {
            start(site, on_message, on_closed, stopping, ready, ticks);
        })?;
        match opened.recv() {
            Ok(Ok(())) => Ok(stop),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("the Turnstile page closed at once".into()),
        }
    }

    fn start(
        site: super::Site,
        on_message: impl Fn(&Request<String>) + 'static,
        on_closed: impl FnOnce() + 'static,
        stop: Arc<AtomicBool>,
        ready: std::sync::mpsc::Sender<Result<(), String>>,
        ticks: &mut Vec<Tick>,
    ) {
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        window.set_title("Lily");
        if site.visible {
            window.set_default_size(480, 640);
        } else {
            window.set_default_size(1, 1);
            window.set_decorated(false);
            window.set_skip_taskbar_hint(true);
            window.set_skip_pager_hint(true);
        }
        let holder = gtk::Box::new(gtk::Orientation::Vertical, 0);
        window.add(&holder);
        let view = match WebViewBuilder::new()
            .with_url(site.url)
            .with_incognito(true)
            .with_visible(site.visible)
            .with_focused(false)
            .with_transparent(!site.visible)
            .with_initialization_script(site.listener)
            .with_ipc_handler(move |request: Request<String>| on_message(&request))
            .with_navigation_handler(move |url| super::allowed_navigation(&url, site.host))
            .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
            .with_permission_handler(|_| PermissionResponse::Deny)
            .build_gtk(&holder)
        {
            Ok(view) => view,
            Err(e) => {
                let _ = ready.send(Err(e.to_string()));
                log::debug!("the Turnstile page stopped: {e}");
                return;
            }
        };
        // Closing the check's own window ends the check at once.
        let on_close = std::cell::RefCell::new(Some(on_closed));
        let closing = stop.clone();
        window.connect_delete_event(move |_, _| {
            closing.store(true, Ordering::Relaxed);
            if let Some(closed) = on_close.borrow_mut().take() {
                closed();
            }
            gtk::glib::Propagation::Stop
        });
        if site.visible {
            window.show_all();
            window.present();
        }
        let _ = ready.send(Ok(()));
        let mut view = Some(view);
        let mut window = Some(window);
        ticks.push(Box::new(move || {
            // The window and page live as long as this step does.
            if stop.load(Ordering::Relaxed) {
                drop(view.take());
                drop(window.take());
                return false;
            }
            while gtk::events_pending() {
                gtk::main_iteration_do(false);
            }
            std::thread::sleep(Duration::from_millis(10));
            true
        }));
    }
}

/// The site's page only; Cloudflare's frames inside it aren't top-level, so
/// navigation never sees them.
fn is_site(scheme: Option<&str>, host: Option<&str>, allowed: &str) -> bool {
    scheme == Some("https") && host == Some(allowed)
}

/// Hosts a check's page may load: the site's own, and Cloudflare's widget,
/// which renders in a frame of the page. (wry's GTK navigation handler sees
/// every frame, not only the top one.)
fn allowed_navigation(url: &str, site: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    if url.scheme() == "about" {
        return true;
    }
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host == site || host == CLOUDFLARE_WIDGET)
}

/// Cloudflare's Turnstile widget, the one host a check's frames may load.
const CLOUDFLARE_WIDGET: &str = "challenges.cloudflare.com";

/// `Some(None)` for a failure, `None` for a message that answers nothing.
fn answer_for(request: &Request<String>, host: &str) -> Option<Option<String>> {
    let uri = request.uri();
    if !is_site(uri.scheme_str(), uri.host(), host) || request.body().len() > MAX_MESSAGE {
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
        answer_for(
            &Request::builder().uri(uri).body(body.to_owned()).unwrap(),
            hub::HOST,
        )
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
    fn loads_only_the_site_and_cloudflares_widget() {
        assert!(allowed_navigation(
            "https://monochrome.st/challenge",
            "monochrome.st"
        ));
        assert!(allowed_navigation(
            "https://challenges.cloudflare.com/turnstile/v0/api.js",
            "monochrome.st"
        ));
        assert!(!allowed_navigation("https://evil.com/", "monochrome.st"));
        assert!(!allowed_navigation(
            "http://monochrome.st/challenge",
            "monochrome.st"
        ));
    }

    #[test]
    fn keeps_to_the_site() {
        assert!(is_site(Some("https"), Some(hub::HOST), hub::HOST));
        assert!(!is_site(Some("http"), Some(hub::HOST), hub::HOST));
        assert!(!is_site(
            Some("https"),
            Some("challenges.cloudflare.com"),
            hub::HOST
        ));
        assert!(!is_site(Some("https"), None, hub::HOST));
        assert!(is_site(
            Some("https"),
            Some(crate::streams::monochrome::CHECK_HOST),
            crate::streams::monochrome::CHECK_HOST
        ));
    }
}
