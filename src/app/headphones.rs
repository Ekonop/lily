//! AutoEq's correction for the output device playing, kept per device, so a
//! change of device changes the correction.

use std::rc::Rc;

use slint::{ModelRc, SharedString, VecModel};

use super::{App, s};
use crate::{
    autoeq,
    i18n::tr,
    settings::{Headphones, OutputDevice, Settings},
};

impl App {
    /// The device a correction is for: the one opened, else the one chosen;
    /// idle and following Windows' default, the latest default, as Play opens it.
    fn eq_device(&self) -> Option<String> {
        let state = self.state.borrow();
        let chosen = state.settings.output_device.as_ref().map(|d| d.id.as_str());
        let playing = self.playing_on.borrow();
        let default = self.default_output.borrow();
        active_output_id(
            chosen,
            playing.as_deref(),
            default.as_deref(),
            self.player.is_paused(),
        )
        .map(str::to_owned)
    }

    /// The user's bands with the device's correction.
    pub(super) fn apply_equaliser(&self) {
        let device = self.eq_device();
        let gains = self.state.borrow().settings.equaliser(device.as_deref());
        self.player.set_equaliser(gains);
    }

    pub(super) fn output_changed(&self) {
        self.apply_equaliser();
        self.show_headphones();
        self.refresh_stats();
    }

    /// The name of what plays: the Cast receiver while casting, never the local speakers then.
    pub(super) fn output_device_name(&self) -> Option<String> {
        if self.is_casting() {
            return self.cast_device_name();
        }
        let device = self.eq_device()?;
        let state = self.state.borrow();
        let devices = self.output_devices.borrow();
        device_name(&device, &devices, state.settings.output_device.as_ref())
    }

    /// The active AutoEq profile's name, or Off.
    pub(super) fn headphones_summary(&self) -> String {
        let device = self.eq_device();
        let state = self.state.borrow();
        headphones_summary_for(&state.settings, device.as_deref())
    }

    /// The device's name and its correction, for the equaliser's dialogs.
    pub(super) fn show_headphones(&self) {
        let ui = self.ui();
        let device = self.eq_device();
        let state = self.state.borrow();
        let name = device.as_deref().map(|id| {
            let devices = self.output_devices.borrow();
            device_name(id, &devices, state.settings.output_device.as_ref())
                .unwrap_or_else(|| tr!("This device").to_owned())
        });
        let fix = state.settings.headphones(device.as_deref());
        ui.set_hp_device(name.unwrap_or_default().into());
        ui.set_hp_model(fix.map(|h| s(&h.name)).unwrap_or_default());
        ui.set_hp_on(fix.is_some_and(|h| h.on));
    }

    /// AutoEq's models matching `query`, replacing any search still running.
    pub(super) fn search_headphones(self: &Rc<Self>, query: SharedString) {
        let ui = self.ui();
        // Clear cached search results once the dialog closes and unmounts.
        if !ui.get_hp_open() {
            if let Some(old) = self.headphones_search.take() {
                old.abort();
            }
            ui.set_hp_results(ModelRc::default());
            let mut found = self.headphones_found.borrow_mut();
            found.clear();
            found.shrink_to_fit();
            return;
        }
        let search = self.spawn(autoeq::search(query.to_string()), move |app, found| {
            let ui = app.ui();
            if !ui.get_hp_open() {
                return;
            }
            let (models, note) = match found {
                Ok(models) if models.is_empty() && !query.trim().is_empty() => {
                    (models, tr!("No headphones match “{}”.", query.trim()))
                }
                Ok(models) => (models, String::new()),
                Err(e) => (Vec::new(), tr!("Couldn't load AutoEq's list: {}", e)),
            };
            ui.set_hp_note(note.into());
            let names: Vec<SharedString> = models.iter().map(|m| s(&m.name)).collect();
            ui.set_hp_results(ModelRc::new(VecModel::from(names)));
            *app.headphones_found.borrow_mut() = models;
        });
        if let Some(old) = self.headphones_search.replace(Some(search)) {
            old.abort();
        }
    }

    /// Fetches the model's correction for the device playing as it is picked,
    /// should the sound move meanwhile.
    pub(super) fn pick_headphones(self: &Rc<Self>, index: usize) {
        let Some(model) = self.headphones_found.borrow().get(index).cloned() else {
            return;
        };
        let Some(device) = self.eq_device() else {
            return;
        };
        self.ui().set_hp_note(s(tr!("Loading the correction…")));
        let pick = self.headphones_pick.get() + 1;
        self.headphones_pick.set(pick);
        let fetch = async move { autoeq::gains(&model).await.map(|gains| (model.name, gains)) };
        self.spawn(fetch, move |app, got| {
            // A later pick, or Remove, took its place.
            if app.headphones_pick.get() != pick {
                return;
            }
            match got {
                Ok((name, gains)) => {
                    app.ui().set_hp_note(SharedString::new());
                    app.update_settings(|s| {
                        s.save_headphones(Headphones {
                            device,
                            name,
                            gains,
                            on: true,
                        });
                    });
                    app.output_changed();
                }
                Err(e) => app
                    .ui()
                    .set_hp_note(tr!("Couldn't load the correction: {}", e).into()),
            }
        });
    }

    /// Removes the device's correction, dropping any still loading.
    pub(super) fn remove_headphones(&self) {
        self.headphones_pick.set(self.headphones_pick.get() + 1);
        let device = self.eq_device();
        self.update_settings(|s| s.headphones.retain(|h| Some(&h.device) != device.as_ref()));
        self.ui().set_hp_note(SharedString::new());
        self.output_changed();
    }

    pub(super) fn set_headphones_on(&self, on: bool) {
        let device = self.eq_device();
        self.update_settings(|s| {
            if let Some(fix) =
                (s.headphones.iter_mut()).find(|h| Some(&h.device) == device.as_ref())
            {
                fix.on = on;
            }
        });
        self.output_changed();
    }
}

/// Idle and following Windows' default, the latest default rather than the last opened.
fn active_output_id<'a>(
    chosen: Option<&'a str>,
    playing: Option<&'a str>,
    default: Option<&'a str>,
    paused: bool,
) -> Option<&'a str> {
    let idle = playing.is_none() || paused;
    match chosen {
        None if idle => default.or(playing),
        chosen => playing.or(chosen),
    }
}

/// A device's name from the live list, else as saved when it was chosen.
fn device_name(
    id: &str,
    listed: &[(String, String)],
    chosen: Option<&OutputDevice>,
) -> Option<String> {
    let from_listed = listed
        .iter()
        .find(|(listed_id, _)| listed_id == id)
        .map(|(_, name)| name.as_str())
        .filter(|name| !name.trim().is_empty());
    let from_chosen = chosen
        .filter(|d| d.id == id)
        .map(|d| d.name.as_str())
        .filter(|name| !name.trim().is_empty());
    from_listed.or(from_chosen).map(str::to_owned)
}

/// The device's AutoEq profile name while it is on, else Off.
fn headphones_summary_for(settings: &Settings, device: Option<&str>) -> String {
    settings
        .headphones(device)
        .filter(|fix| fix.on)
        .map_or_else(|| tr!("Off").to_owned(), |fix| fix.name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_output_device_name_from_listed_or_chosen() {
        let listed = vec![
            ("usb-dac".into(), "USB DAC".into()),
            ("blank".into(), "   ".into()),
        ];
        let chosen = OutputDevice {
            id: "usb-dac".into(),
            name: "Old DAC Name".into(),
        };
        assert_eq!(
            device_name("usb-dac", &listed, Some(&chosen)).as_deref(),
            Some("USB DAC")
        );

        let unplugged = OutputDevice {
            id: "bt-1".into(),
            name: "Sony WH-1000XM5".into(),
        };
        assert_eq!(
            device_name("bt-1", &listed, Some(&unplugged)).as_deref(),
            Some("Sony WH-1000XM5")
        );
        assert_eq!(device_name("other", &listed, Some(&unplugged)), None);

        let blank_fallback = OutputDevice {
            id: "blank".into(),
            name: "Saved Name".into(),
        };
        assert_eq!(
            device_name("blank", &listed, Some(&blank_fallback)).as_deref(),
            Some("Saved Name")
        );
        assert_eq!(device_name("blank", &listed, None), None);
    }

    #[test]
    fn summarises_headphones_correction() {
        let mut settings = Settings::default();
        assert_eq!(headphones_summary_for(&settings, None), "Off");
        assert_eq!(headphones_summary_for(&settings, Some("dac-1")), "Off");

        settings.save_headphones(Headphones {
            device: "dac-1".into(),
            name: "Sennheiser HD 650".into(),
            gains: [0.0; crate::audio::eq::BANDS.len()],
            on: false,
        });
        assert_eq!(headphones_summary_for(&settings, Some("dac-1")), "Off");

        settings.save_headphones(Headphones {
            device: "dac-1".into(),
            name: "Sennheiser HD 650".into(),
            gains: [0.0; crate::audio::eq::BANDS.len()],
            on: true,
        });
        assert_eq!(
            headphones_summary_for(&settings, Some("dac-1")),
            "Sennheiser HD 650"
        );
        assert_eq!(headphones_summary_for(&settings, Some("dac-2")), "Off");
        assert_eq!(headphones_summary_for(&settings, None), "Off");
    }

    #[test]
    fn picks_active_output_id_for_playing_paused_and_chosen_states() {
        // following Windows default uses the open device while playing and switches to the latest default when paused
        assert_eq!(
            active_output_id(None, Some("speakers"), Some("headphones"), false),
            Some("speakers")
        );
        assert_eq!(
            active_output_id(None, Some("speakers"), Some("headphones"), true),
            Some("headphones")
        );
        // idle on system default falls back to the last playing device if no default is listed yet
        assert_eq!(
            active_output_id(None, Some("speakers"), None, true),
            Some("speakers")
        );
        assert_eq!(
            active_output_id(None, None, Some("headphones"), false),
            Some("headphones")
        );
        assert_eq!(active_output_id(None, None, None, true), None);
        // an explicit chosen device is used before playback opens, while the real open device wins during playback
        assert_eq!(
            active_output_id(Some("usb-dac"), None, Some("speakers"), false),
            Some("usb-dac")
        );
        assert_eq!(
            active_output_id(Some("usb-dac"), Some("fallback"), Some("speakers"), true),
            Some("fallback")
        );
    }
}
