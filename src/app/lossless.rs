//! Lossless from Monochrome: the Settings switch, and the Cloudflare check
//! that buys its session (one check at a time, run by the UI thread).

use std::rc::Rc;

use super::{App, window};
use crate::{lyrics_pass, streams::monochrome};

/// Monochrome's Cloudflare check going on, one at a time.
pub(in crate::app) enum LosslessCheck {
    /// Held for its page, which dropping closes.
    Running { _check: lyrics_pass::Check },
    /// Its page being made.
    Starting,
    /// Its page closing, or its session being exchanged.
    Verifying { recheck: bool },
}

impl App {
    /// Turns Lossless on or off: on asks Monochrome for a session at once, off
    /// drops the session and everything the check left.
    pub(in crate::app) fn set_lossless(self: &Rc<Self>, on: bool) {
        self.update_settings(|s| s.lossless = on);
        monochrome::set_enabled(on);
        if on {
            self.check_lossless_pass();
        }
    }

    /// Runs Cloudflare's check for Monochrome's session when it's due, in a
    /// window of its own so a box Cloudflare wants can be clicked.
    pub(in crate::app) fn check_lossless_pass(self: &Rc<Self>) {
        let ui = self.ui();
        if let Some(pass) = self.lossless_pass.borrow_mut().as_mut() {
            if let LosslessCheck::Verifying { recheck } = pass {
                *recheck = true;
            }
            return;
        }
        let shown = window::is_shown(&ui);
        let wanted = monochrome::wants_check();
        log::debug!("lossless: check asked (shown {shown}, wanted {wanted})");
        if !shown || !wanted {
            monochrome::check_skipped();
            return;
        }
        monochrome::begin_renewal();
        *self.lossless_pass.borrow_mut() = Some(LosslessCheck::Starting);
        let weak = Rc::downgrade(self);
        let done = move |token| {
            if let Some(app) = weak.upgrade() {
                app.lossless_pass_checked(token);
            }
        };
        let started = lyrics_pass::Check::start_site(&ui, lyrics_pass::MONOCHROME, done);
        let (pass, skipped) = match started {
            Ok(check) if window::is_shown(&ui) => (Some(LosslessCheck::Running { _check: check }), false),
            // The window hid meanwhile, so the check is dropped and wakes nothing.
            Ok(_) => (None, true),
            Err(e) => {
                log::warn!("could not run the lossless check: {e}");
                monochrome::check_failed();
                (None, false)
            }
        };
        *self.lossless_pass.borrow_mut() = pass;
        if skipped {
            monochrome::check_skipped();
        }
    }

    fn take_running_lossless_check(&self) -> Option<lyrics_pass::Check> {
        let mut slot = self.lossless_pass.borrow_mut();
        match slot.take() {
            Some(LosslessCheck::Running { _check }) => Some(_check),
            other => {
                *slot = other;
                None
            }
        }
    }

    fn lossless_pass_checked(self: &Rc<Self>, token: Option<String>) {
        // The first answer ends the check; any after it are dropped.
        let Some(check) = self.take_running_lossless_check() else {
            return;
        };
        *self.lossless_pass.borrow_mut() = Some(LosslessCheck::Verifying { recheck: false });
        drop(check);
        let Some(token) = token else {
            log::info!("the lossless check didn't pass");
            monochrome::check_failed();
            let recheck = matches!(
                self.lossless_pass.borrow_mut().take(),
                Some(LosslessCheck::Verifying { recheck: true })
            );
            if recheck {
                self.check_lossless_pass();
            }
            return;
        };
        self.spawn(monochrome::verify(token), |app, verified| {
            let recheck = matches!(
                app.lossless_pass.borrow_mut().take(),
                Some(LosslessCheck::Verifying { recheck: true })
            );
            if verified != Some(true) {
                log::info!("Monochrome gave no session for the check's token");
            }
            if recheck {
                app.check_lossless_pass();
            }
        });
    }
}
