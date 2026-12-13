use std::{
    rc::Rc,
    sync::atomic::{AtomicU8, Ordering},
};

use slint::{ComponentHandle, ModelRc, StyledText, VecModel};

use super::{App, s};
use crate::{NoteSection, SettingsExtras, WhatsNew, i18n::tr, release_notes, update};

pub(super) fn up_to_date_status(checking: bool) -> String {
    if checking {
        tr!("Lily {}. Checks GitHub for new versions.", update::CURRENT)
    } else {
        tr!("Lily {}. Automatic checks are off.", update::CURRENT)
    }
}

fn available_status(version: &str) -> slint::SharedString {
    tr!(
        "Lily {} is available. Installing restarts the app.",
        version
    )
    .into()
}

impl App {
    pub(super) fn check_for_update(self: &Rc<Self>) {
        self.check_for_update_with(false, false);
    }

    /// Bypasses the 24-hour cache and metered skip for user-triggered checks.
    pub(super) fn check_for_update_now(self: &Rc<Self>) {
        self.check_for_update_with(true, false);
    }

    /// Asked for outright, so it says what it found even when that's nothing.
    pub(super) fn check_for_update_asked(self: &Rc<Self>) {
        if self.update.borrow().is_some() {
            self.ui().set_update_prompt(true);
        } else {
            self.check_for_update_with(true, true);
        }
    }

    fn check_for_update_with(self: &Rc<Self>, force: bool, tell: bool) {
        if !force && !self.state.borrow().settings.check_updates {
            return;
        }
        // The network may have turned metered since a download started.
        if self.skips_prefetch() {
            self.stop_quiet_download();
        }
        let check = async move {
            if force {
                update::check_with(true).await
            } else {
                update::check().await
            }
        };
        self.spawn(check, move |app, result| match result {
            Ok(Some(found)) => {
                let known = app
                    .update
                    .borrow()
                    .as_ref()
                    .map(|u| u.version == found.version);
                // The same one retries a download a metered network put off.
                if known == Some(true) || app.ui().get_update_busy() {
                    return app.download_update_quietly();
                }
                log::info!("Lily {} is available", found.version);
                if known.is_some() {
                    // A newer one replaces it; the check swept its staged file.
                    if let Some(download) = app.update_download.take() {
                        download.abort();
                    }
                    update::cancel_pending();
                    app.update_staged.take();
                }
                let ui = app.ui();
                ui.set_update_version(s(&found.version));
                ui.set_update_status(available_status(&found.version));
                ui.global::<SettingsExtras>()
                    .set_update_notes(!release_notes::sections(&found.notes).is_empty());
                ui.set_update_prompt(true);
                *app.update.borrow_mut() = Some(found);
                app.download_update_quietly();
            }
            Ok(None) if tell => app.toast(tr!("Lily is up to date.")),
            Ok(None) => {}
            Err(e) => {
                log::debug!("{e}");
                if tell {
                    app.toast(tr!("Couldn't check for updates."));
                }
            }
        });
    }

    /// Fetches a found installer in the background to install on quit, but
    /// not on a metered connection or in Battery Saver.
    pub(super) fn download_update_quietly(self: &Rc<Self>) {
        let wanted = self.state.borrow().settings.auto_download_updates
            && (self.update.borrow().as_ref()).is_some_and(update::Update::stages_quietly)
            && self.update_staged.borrow().is_none()
            && self.update_download.borrow().is_none()
            && !self.skips_prefetch();
        if wanted {
            self.download_update();
        }
    }

    /// Stops a background download, unless "Install now" is waiting on it.
    pub(super) fn stop_quiet_download(&self) {
        if !self.ui().get_update_busy()
            && let Some(download) = self.update_download.take()
        {
            download.abort();
        }
    }

    pub(super) fn set_auto_download_updates(self: &Rc<Self>, on: bool) {
        self.update_settings(|s| s.auto_download_updates = on);
        if on {
            self.download_update_quietly();
        } else if !self.ui().get_update_busy() {
            // Off means nothing installs on quit; "Install now" still reuses the file.
            self.stop_quiet_download();
            update::cancel_pending();
            if self.update_staged.take().is_some()
                && let Some(found) = self.update.borrow().as_ref()
            {
                self.ui()
                    .set_update_status(available_status(&found.version));
            }
        }
    }

    /// Closes the app as its close button does; the update takes over on exit.
    pub(super) fn install_update(self: &Rc<Self>) {
        let Some(found) = self.update.borrow().clone() else {
            return;
        };
        let ui = self.ui();
        ui.set_update_busy(true);
        ui.set_update_status(tr!("Downloading version {}…", found.version).into());
        // One already running installs at its end, as the app is busy now. A
        // staged file is checked again in there and only fetched if it changed.
        if self.update_download.borrow().is_none() {
            ui.set_update_progress(0.0);
            self.download_update();
        }
    }

    fn download_update(self: &Rc<Self>) {
        let Some(found) = self.update.borrow().clone() else {
            return;
        };
        let weak = self.ui.clone();
        let shown = AtomicU8::new(0);
        let progress = move |fraction: f32| {
            let percent = (fraction * 100.0) as u8;
            if shown.swap(percent, Ordering::Relaxed) != percent {
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    ui.set_update_progress(f32::from(percent) / 100.0);
                    if ui.get_update_busy() {
                        ui.set_update_status(tr!("Downloading… {}%", percent).into());
                    }
                });
            }
        };
        // Only the result comes back, so a panic ends the wait as a failure.
        let asked = found.clone();
        let download = async move { update::download(&asked, progress).await };
        let handle = self.spawn(download, move |app, result| {
            // Finished just as a newer release replaced it, so the handle is the newer one's.
            if (app.update.borrow().as_ref()).is_none_or(|u| u.version != found.version) {
                return;
            }
            app.update_download.take();
            if app.ui().get_update_busy() {
                app.finish_install(&found, result);
                return;
            }
            match result.and_then(|staged| {
                update::stage(&found, staged.clone(), false)?;
                Ok(staged)
            }) {
                Ok(staged) => {
                    app.ui().set_update_status(
                        tr!(
                            "Lily {} is ready and installs when you quit.",
                            found.version
                        )
                        .into(),
                    );
                    *app.update_staged.borrow_mut() = Some(staged);
                }
                Err(e) => log::info!("the update did not download: {e}"),
            }
        });
        *self.update_download.borrow_mut() = Some(handle);
    }

    fn finish_install(
        self: &Rc<Self>,
        found: &update::Update,
        staged: Result<update::Staged, String>,
    ) {
        let ui = self.ui();
        match staged.and_then(|staged| update::stage(found, staged, true)) {
            Ok(()) => {
                ui.set_update_status(tr!("Restarting to finish the update…").into());
                self.quit();
            }
            Err(e) => {
                ui.set_update_busy(false);
                ui.set_update_status(tr!("The update failed: {}", e).into());
            }
        }
    }

    /// The found update's notes, from the update row.
    pub(super) fn show_update_notes(&self) {
        if let Some(found) = self.update.borrow().as_ref() {
            self.show_notes(&found.version, &found.notes);
        }
    }

    /// Shows this version's notes once, on the first run after an update.
    pub(super) fn show_notes_once_updated(self: &Rc<Self>) {
        if self.state.borrow().settings.last_version == update::CURRENT {
            return;
        }
        self.update_settings(|s| s.last_version = update::CURRENT.to_owned());
        // Only a release cached by a run before this one carries these notes.
        let notes = self.rt.spawn_blocking(update::installed_notes);
        self.spawn(notes, |app, notes| {
            if let Ok(Some(notes)) = notes {
                app.show_notes(update::CURRENT, &notes);
            }
        });
    }

    fn show_notes(&self, version: &str, markdown: &str) {
        let sections: Vec<NoteSection> = release_notes::sections(markdown)
            .into_iter()
            .map(|section| NoteSection {
                heading: section.heading.into(),
                body: StyledText::from_markdown(&section.body)
                    .unwrap_or_else(|_| StyledText::from_plain_text(&section.body)),
            })
            .collect();
        // Notes of only a banner and Install steps leave nothing to show.
        if sections.is_empty() {
            return;
        }
        let ui = self.ui();
        let notes = ui.global::<WhatsNew>();
        notes.set_version(s(version));
        notes.set_sections(ModelRc::new(VecModel::from(sections)));
        notes.set_open(true);
    }

    pub(super) fn close_notes(&self) {
        let ui = self.ui();
        let notes = ui.global::<WhatsNew>();
        notes.set_open(false);
        notes.set_sections(ModelRc::default());
    }
}
