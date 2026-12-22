//! One GTK thread for every WebKitGTK page the app opens.
//!
//! GTK is initialised once per process and only on the thread that first calls
//! `gtk::init` (a second thread panics with "Attempted to initialize GTK from
//! two different threads"), and a WebKitGTK page can only be made, drawn and
//! read from that thread. Lily opens several: the sign-in window, the hidden
//! BotGuard page that mints PO tokens, and the hidden page that passes the
//! lyrics hub's Cloudflare check.
//!
//! So they do not each own a thread with a GTK loop. Each hands its setup to
//! this one thread, which owns GTK and the loop, and gets a [`Tick`] callback
//! that it runs as part of that loop for as long as it returns true.

use std::{
    sync::{
        OnceLock,
        mpsc::{self, Sender},
    },
    thread,
    time::Duration,
};

/// A step that runs on the GTK thread each turn of its loop. Returning false
/// means the page is finished and is dropped.
pub type Tick = Box<dyn FnMut() -> bool>;

/// Page setup, run on the GTK thread once GTK is ready. The list it is given
/// is the GTK thread's own list of running steps.
type Job = Box<dyn FnOnce(&mut Vec<Tick>) + Send>;

static QUEUE: OnceLock<Option<Sender<Job>>> = OnceLock::new();

/// Runs `setup` on the GTK thread, starting that thread on first use.
///
/// `setup` must only schedule work: build the window and page, then push a
/// [`Tick`] that drives them. Nothing GTK may be touched before it runs.
pub fn spawn(
    name: &'static str,
    setup: impl FnOnce(&mut Vec<Tick>) + Send + 'static,
) -> Result<(), String> {
    let queue = queue().ok_or_else(|| "GTK didn't start".to_owned())?;
    queue
        .send(Box::new(move |ticks| {
            let catching = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                setup(ticks);
            }));
            if catching.is_err() {
                log::warn!("the {name} page panicked while starting");
            }
        }))
        .map_err(|_| "the GTK thread stopped".to_owned())
}

fn queue() -> Option<&'static Sender<Job>> {
    QUEUE
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<Job>();
            thread::Builder::new()
                .name("lily-gtk".into())
                .spawn(move || {
                    if let Err(e) = gtk::init() {
                        log::warn!("GTK could not start: {e}");
                        return;
                    }
                    let mut ticks: Vec<Tick> = Vec::new();
                    loop {
                        while let Ok(job) = rx.try_recv() {
                            job(&mut ticks);
                        }
                        // A step that panics ends alone, so one page cannot take
                        // the others (or the sign-in window) down with it.
                        let mut index = 0;
                        while index < ticks.len() {
                            let alive = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                || (ticks[index])(),
                            ))
                            .unwrap_or(false);
                            if alive {
                                index += 1;
                            } else {
                                drop(ticks.remove(index));
                            }
                        }
                        while gtk::events_pending() {
                            gtk::main_iteration_do(false);
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                })
                .ok()?;
            Some(tx)
        })
        .as_ref()
}
