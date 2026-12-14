//! The command palette (Ctrl+K): pages, sidebar entries and actions ranked as
//! the user types. Built as it opens and dropped once it has faded out.

use std::rc::Rc;

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use super::{App, s};
use crate::{
    Api as ApiGlobal, AppWindow, CommandPalette, Icons, PaletteItem,
    api::{
        Rating,
        lyrics::matching::{fold_into, folded_plain},
    },
    i18n::{tr, trn},
};

/// What a pick does, named in its recents too, so never renamed.
mod act {
    pub const GO: &str = "go";
    pub const MORE: &str = "more";
    pub const OPEN: &str = "open";
    pub const SETTINGS: &str = "settings";
    pub const PLAY: &str = "play";
    pub const NEXT: &str = "next";
    pub const PREVIOUS: &str = "previous";
    pub const SHUFFLE: &str = "shuffle";
    pub const REPEAT: &str = "repeat";
    pub const LIKE: &str = "like";
    pub const LYRICS: &str = "lyrics";
    pub const QUEUE: &str = "queue";
    pub const CAST: &str = "cast";
    pub const MINI: &str = "mini";
    pub const FULL: &str = "full";
    pub const SLEEP: &str = "sleep";
    pub const STATS: &str = "stats";
    pub const UPDATES: &str = "updates";
    pub const QUIT: &str = "quit";
}

/// The most results shown at once.
const SHOWN: usize = 50;
/// How many picks are remembered to rank first.
const RECENT: usize = 8;
/// Shorter queries would match nearly anything with a typo allowed.
const FUZZY_FROM: usize = 3;

struct Entry {
    item: PaletteItem,
    folded: String,
    starts: Vec<usize>,
    /// Higher for a more recent pick, 0 for none.
    recent: u8,
}

pub(super) struct Palette {
    entries: Vec<Entry>,
    /// The folded query, kept so typing reuses its buffer.
    query: String,
    /// Tier, recency and entry index of each match, best first.
    ranked: Vec<(u8, u8, u32)>,
    model: Rc<VecModel<PaletteItem>>,
}

impl Palette {
    fn new(items: Vec<PaletteItem>, recent: &[String]) -> Self {
        let entries = items
            .into_iter()
            .map(|item| {
                let recent = recent
                    .iter()
                    .take(RECENT)
                    .position(|key| is_key(key, &item.action, &item.id))
                    .map_or(0, |at| (RECENT - at) as u8);
                let folded = folded_plain(&item.title);
                let starts = word_starts(&folded).collect();
                Entry {
                    folded,
                    starts,
                    item,
                    recent,
                }
            })
            .collect();
        Self {
            entries,
            query: String::new(),
            ranked: Vec::new(),
            model: Rc::default(),
        }
    }

    fn rank(&mut self, text: &str) {
        fold_into(text.trim(), &mut self.query);
        let fuzzy = self.query.chars().nth(FUZZY_FROM - 1).is_some();
        self.ranked.clear();
        for (index, entry) in self.entries.iter().enumerate() {
            let tier = if self.query.is_empty() {
                1
            } else {
                tier_with_starts(&entry.folded, &entry.starts, &self.query, fuzzy)
            };
            if tier > 0 {
                self.ranked.push((tier, entry.recent, index as u32));
            }
        }
        let best =
            |a: &(u8, u8, u32), b: &(u8, u8, u32)| (b.0, b.1).cmp(&(a.0, a.1)).then(a.2.cmp(&b.2));
        if self.ranked.len() > SHOWN {
            self.ranked.select_nth_unstable_by(SHOWN, best);
            self.ranked.truncate(SHOWN);
        }
        self.ranked.sort_unstable_by(best);
    }

    fn results(&self) -> Vec<PaletteItem> {
        (self.ranked.iter())
            .map(|&(_, _, index)| self.entries[index as usize].item.clone())
            .collect()
    }
}

/// How well folded `text` matches `query` using precomputed word-start offsets:
/// 4 prefix, 3 word start or initials, 2 substring, 1 a word start but for one typo, 0 no match.
fn tier_with_starts(text: &str, starts: &[usize], query: &str, fuzzy: bool) -> u8 {
    if text.starts_with(query) {
        4
    } else if starts.iter().any(|&at| text[at..].starts_with(query))
        || initials(text, starts, query)
    {
        3
    } else if text.contains(query) {
        2
    } else if fuzzy && starts.iter().any(|&at| one_off(&text[at..], query)) {
        1
    } else {
        0
    }
}

/// How well folded `text` matches `query`: 4 prefix, 3 word start or initials,
/// 2 substring, 1 a word start but for one typo, 0 no match.
#[cfg(test)]
fn tier(text: &str, query: &str) -> u8 {
    if text.starts_with(query) {
        return 4;
    }
    let starts: Vec<usize> = word_starts(text).collect();
    tier_with_starts(
        text,
        &starts,
        query,
        query.chars().nth(FUZZY_FROM - 1).is_some(),
    )
}

/// Byte offsets where a run of letters or digits starts.
fn word_starts(text: &str) -> impl Iterator<Item = usize> + '_ {
    let mut after_word = false;
    text.char_indices().filter_map(move |(at, c)| {
        let word = c.is_alphanumeric();
        let start = word && !after_word;
        after_word = word;
        start.then_some(at)
    })
}

/// Whether `query` spells the first letters of the words in order, as "cfu"
/// does "Check for updates".
fn initials(text: &str, starts: &[usize], query: &str) -> bool {
    let mut firsts = starts.iter().map(|&at| text[at..].chars().next());
    query.chars().all(|c| firsts.next() == Some(Some(c)))
}

/// Whether `text` starts with `query` but for one wrong, missing, extra or
/// swapped letter.
fn one_off(text: &str, query: &str) -> bool {
    let (mut t, mut q) = (text.chars(), query.chars());
    loop {
        let (t_here, q_here) = (t.as_str(), q.as_str());
        let Some(qc) = q.next() else {
            return true;
        };
        let Some(tc) = t.next() else {
            // Only the query's last letter can be the extra one.
            return q.as_str().is_empty();
        };
        if qc == tc {
            continue;
        }
        let (t_next, q_next) = (t.as_str(), q.as_str());
        let (mut t_swap, mut q_swap) = (t.clone(), q.clone());
        return t_next.starts_with(q_next)
            || t_here.starts_with(q_next)
            || t_next.starts_with(q_here)
            || (t_swap.next() == Some(qc)
                && q_swap.next() == Some(tc)
                && t_swap.as_str().starts_with(q_swap.as_str()));
    }
}

/// Whether a remembered pick, saved as "action:id", is this one.
fn is_key(key: &str, action: &str, id: &str) -> bool {
    key.split_once(':') == Some((action, id))
}

/// Puts a pick first among the recent ones, keeping a few; whether they changed.
fn remember(recent: &mut Vec<String>, action: &str, id: &str) -> bool {
    if recent.first().is_some_and(|key| is_key(key, action, id)) {
        return false;
    }
    recent.retain(|key| !is_key(key, action, id));
    recent.insert(0, format!("{action}:{id}"));
    recent.truncate(RECENT);
    true
}

// builds Cast picker and active disconnect entries for the command palette
fn cast_items(
    cast_icon: SharedString,
    connected_icon: SharedString,
    casting_to: Option<&str>,
) -> Vec<PaletteItem> {
    let mut items = Vec::with_capacity(1 + usize::from(casting_to.is_some()));
    items.push(PaletteItem {
        title: s(tr!("Cast")),
        detail: SharedString::new(),
        icon: cast_icon,
        action: s(act::CAST),
        kind: SharedString::new(),
        id: SharedString::new(),
        art: -1,
    });
    if let Some(name) = casting_to {
        items.push(PaletteItem {
            title: s(tr!("Stop casting to {}", name)),
            detail: SharedString::new(),
            icon: connected_icon,
            action: s(act::CAST),
            kind: SharedString::new(),
            id: s("stop"),
            art: -1,
        });
    }
    items
}

impl App {
    pub(super) fn show_palette(self: &Rc<Self>) {
        let ui = self.ui();
        let items = self.palette_items(&ui);
        let mut palette = Palette::new(items, &self.state.borrow().settings.palette_recent);
        palette.rank("");
        palette.model.set_vec(palette.results());
        let global = ui.global::<CommandPalette>();
        global.set_results(ModelRc::from(Rc::clone(&palette.model)));
        global.set_query(SharedString::new());
        global.set_current(0);
        *self.palette.borrow_mut() = Some(palette);
        global.set_open(true);
    }

    pub(super) fn palette_edited(&self, text: &str) {
        if let Some(palette) = self.palette.borrow_mut().as_mut() {
            palette.rank(text);
            palette.model.set_vec(palette.results());
        }
        self.ui().global::<CommandPalette>().set_current(0);
    }

    /// Runs a pick as its key or button would, remembering it to rank first.
    pub(super) fn palette_used(self: &Rc<Self>, item: &PaletteItem) {
        let (action, id) = (item.action.as_str(), item.id.as_str());
        let save_recent = remember(
            &mut self.state.borrow_mut().settings.palette_recent,
            action,
            id,
        );
        if save_recent {
            self.save_settings_async();
        }
        let ui = self.ui();
        // Pages load under the full player, so leave it first.
        if matches!(action, act::GO | act::MORE | act::OPEN) {
            ui.set_full_player(false);
        }
        match action {
            act::GO => self.go(id),
            act::MORE => self.open_section_more(id),
            act::OPEN => self.open_kind(&item.kind, id),
            act::SETTINGS => {
                ui.set_settings_tab(id.parse().unwrap_or(0));
                ui.set_settings_open(true);
            }
            act::PLAY => self.toggle_play(),
            act::NEXT => self.skip(),
            act::PREVIOUS => self.previous(),
            act::SHUFFLE => self.toggle_shuffle(),
            act::REPEAT => self.cycle_repeat(),
            act::LIKE => {
                if let Some(playing) = self.playing_id() {
                    self.rate(playing, Rating::Like, self.playing_rating());
                }
            }
            act::LYRICS => ui.invoke_open_panel(1),
            act::QUEUE => ui.invoke_open_panel(0),
            act::CAST => {
                if id == "stop" {
                    self.stop_casting();
                } else {
                    self.open_cast_picker();
                }
            }
            act::MINI => self.toggle_mini_player(),
            act::FULL => ui.set_full_player(!ui.get_full_player()),
            act::SLEEP => {
                if id == "custom" {
                    ui.set_sleep_timer_open(true);
                } else {
                    self.set_sleep(id.parse().unwrap_or(0));
                }
            }
            act::STATS => self.open_stats(),
            act::UPDATES => self.check_for_update_asked(),
            act::QUIT => self.quit(),
            _ => {}
        }
    }

    pub(super) fn palette_closed(&self) {
        self.palette.take();
        (self.ui().global::<CommandPalette>()).set_results(ModelRc::default());
    }

    /// Everything the palette offers right now, in the order shown before typing.
    fn palette_items(&self, ui: &AppWindow) -> Vec<PaletteItem> {
        let icons = ui.global::<Icons>();
        let api = ui.global::<ApiGlobal>();
        let (signed_in, hides_podcasts) = {
            let state = self.state.borrow();
            (state.signed_in, state.settings.hides_podcasts)
        };
        let has_track = ui.get_has_track();
        let mut items = Vec::with_capacity(43 + self.library.row_count());
        let mut add = |title: &str, detail: &str, icon: SharedString, action: &str, id: &str| {
            items.push(PaletteItem {
                title: s(title),
                detail: s(detail),
                icon,
                action: s(action),
                kind: SharedString::new(),
                id: s(id),
                art: -1,
            });
        };

        add(tr!("Home"), "", icons.get_home(), act::GO, "home");
        add(tr!("Explore"), "", icons.get_explore(), act::GO, "explore");
        add(tr!("Library"), "", icons.get_library(), act::GO, "library");
        // Signed out, these only ask to sign in.
        if signed_in {
            let library = tr!("Library");
            add(
                tr!("Playlists"),
                library,
                icons.get_library(),
                act::MORE,
                "library-playlists",
            );
            add(
                tr!("Albums"),
                library,
                icons.get_album(),
                act::MORE,
                "library-albums",
            );
            add(
                tr!("Artists"),
                library,
                icons.get_account(),
                act::MORE,
                "library-artists",
            );
            add(
                tr!("Songs"),
                library,
                icons.get_note(),
                act::MORE,
                "library-songs",
            );
            if !hides_podcasts {
                add(
                    tr!("Podcasts"),
                    library,
                    icons.get_podcast(),
                    act::MORE,
                    "library-podcasts",
                );
            }
        }
        add(tr!("History"), "", icons.get_history(), act::GO, "history");
        add(
            tr!("Downloads"),
            "",
            icons.get_download(),
            act::GO,
            "downloads",
        );
        add(tr!("Local files"), "", icons.get_folder(), act::GO, "local");
        let settings = tr!("Settings");
        add(settings, "", icons.get_tune(), act::SETTINGS, "0");
        // In Settings' tab order, as the id is the tab.
        for (section, tab) in [
            tr!("Playback"),
            tr!("Sound"),
            tr!("Library"),
            tr!("Appearance"),
            tr!("Account"),
        ]
        .into_iter()
        .zip(["0", "1", "2", "3", "4"])
        {
            add(section, settings, icons.get_tune(), act::SETTINGS, tab);
        }

        if has_track {
            add(tr!("Play or pause"), "", icons.get_play(), act::PLAY, "");
            add(tr!("Next"), "", icons.get_next(), act::NEXT, "");
            add(tr!("Previous"), "", icons.get_previous(), act::PREVIOUS, "");
        }
        add(tr!("Shuffle"), "", icons.get_shuffle(), act::SHUFFLE, "");
        add(tr!("Repeat"), "", icons.get_repeat(), act::REPEAT, "");
        // As the player bar offers it.
        if has_track && signed_in && !api.get_playing_local() {
            let (title, icon) = if self.playing_rating() == Rating::Like {
                (tr!("Remove from liked songs"), icons.get_thumb_up_filled())
            } else {
                (tr!("Like"), icons.get_thumb_up())
            };
            add(title, "", icon, act::LIKE, "");
        }
        // Episodes with chapters show those in the lyrics' place.
        if !ui.get_np_podcast() && self.chapters_model.row_count() == 0 {
            add(tr!("Lyrics"), "", icons.get_lyrics(), act::LYRICS, "");
        }
        add(tr!("Queue"), "", icons.get_queue(), act::QUEUE, "");
        add(
            tr!("Mini player"),
            "",
            icons.get_mini_player(),
            act::MINI,
            "",
        );
        if has_track {
            add(
                tr!("Full player"),
                "",
                icons.get_fullscreen(),
                act::FULL,
                "",
            );
            let sleep = tr!("Sleep timer");
            for (minutes, id) in [(15, "15"), (30, "30"), (60, "60")] {
                let after = trn!("{n} minute", "{n} minutes", minutes);
                add(sleep, &after, icons.get_bedtime(), act::SLEEP, id);
            }
            // opens the custom duration dialog from the palette too
            add(
                sleep,
                tr!("Custom\u{2026}"),
                icons.get_bedtime(),
                act::SLEEP,
                "custom",
            );
            add(
                sleep,
                tr!("End of song"),
                icons.get_bedtime(),
                act::SLEEP,
                "-1",
            );
            if ui.get_sleep_minutes() != 0 {
                add(
                    tr!("Turn off sleep timer"),
                    "",
                    icons.get_close(),
                    act::SLEEP,
                    "0",
                );
            }
            // keep stats reachable here when a narrow window hides the player bar's codec badge
            add(tr!("Stats for nerds"), "", icons.get_info(), act::STATS, "");
        }
        add(
            tr!("Check for updates"),
            "",
            icons.get_info(),
            act::UPDATES,
            "",
        );
        add(tr!("Quit"), "", icons.get_close(), act::QUIT, "");
        items.extend(cast_items(
            icons.get_cast(),
            icons.get_cast_connected(),
            self.cast_device_name().as_deref(),
        ));

        let open = s(act::OPEN);
        for (row, card) in self.library.iter().enumerate() {
            items.push(PaletteItem {
                title: card.title,
                detail: card.subtitle,
                icon: SharedString::new(),
                action: open.clone(),
                kind: card.kind,
                id: card.id,
                art: row as i32,
            });
        }
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn palette(titles: &[&str], recent: &[&str]) -> Palette {
        let items = (titles.iter().enumerate())
            .map(|(i, title)| PaletteItem {
                title: s(title),
                action: s(act::GO),
                id: s(i.to_string()),
                ..Default::default()
            })
            .collect();
        let recent: Vec<String> = recent.iter().map(|key| key.to_string()).collect();
        Palette::new(items, &recent)
    }

    fn ranked(palette: &mut Palette, query: &str) -> Vec<String> {
        palette.rank(query);
        (palette.results().iter())
            .map(|item| item.title.to_string())
            .collect()
    }

    #[test]
    fn tiers_rank_prefix_then_word_or_initials_then_inside_then_typo() {
        assert_eq!(tier("history", "his"), 4);
        assert_eq!(tier("check for updates", "upd"), 3);
        assert_eq!(tier("check for updates", "cfu"), 3);
        assert_eq!(tier("downloads", "load"), 2);
        assert_eq!(tier("shuffle", "shufle"), 1, "a missing letter");
        assert_eq!(tier("shuffle", "shuffel"), 1, "swapped letters");
        assert_eq!(tier("shuffle", "shaffle"), 1, "a wrong letter");
        assert_eq!(tier("shuffle", "shuuffle"), 1, "an extra letter");
        assert_eq!(tier("mini player", "plyer"), 1, "a typo in a later word");
        assert_eq!(tier("shuffle", "sxyfle"), 0, "two typos");
        assert_eq!(tier("shuffle", "sx"), 0, "too short to forgive a typo");
        assert_eq!(tier("history", "queue"), 0);
    }

    #[test]
    fn matching_ignores_case_and_accents() {
        let mut palette = palette(&["Beyoncé Mix", "Café del Mar"], &[]);
        assert_eq!(ranked(&mut palette, "BEYONCE"), ["Beyoncé Mix"]);
        assert_eq!(ranked(&mut palette, "  cafe "), ["Café del Mar"]);
    }

    #[test]
    fn results_go_best_first_then_recent_then_in_order() {
        let mut palette = palette(
            &[
                "Downloads",
                "Play or pause",
                "Playlists",
                "Replay",
                "Plyaback",
            ],
            &["go:2", "missing:9"],
        );
        assert_eq!(
            ranked(&mut palette, "play"),
            ["Playlists", "Play or pause", "Replay", "Plyaback"],
            "a recent pick leads its tier but never beats a better match"
        );
        assert_eq!(
            ranked(&mut palette, ""),
            [
                "Playlists",
                "Downloads",
                "Play or pause",
                "Replay",
                "Plyaback"
            ],
            "with nothing typed, recent picks come first"
        );
        assert!(ranked(&mut palette, "zzz").is_empty());
    }

    #[test]
    fn results_are_capped() {
        let titles: Vec<String> = (0..SHOWN + 10).map(|i| format!("Mix {i}")).collect();
        let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
        let mut palette = palette(&titles, &[]);
        let shown = ranked(&mut palette, "mix");
        assert_eq!(shown.len(), SHOWN);
        assert_eq!(shown[0], "Mix 0", "the cap keeps the first in order");
        assert_eq!(shown[SHOWN - 1], format!("Mix {}", SHOWN - 1));
    }

    #[test]
    fn recent_picks_stay_few_and_once_each() {
        let mut recent = Vec::new();
        for id in 0..RECENT + 2 {
            assert!(remember(&mut recent, act::GO, &id.to_string()));
        }
        assert_eq!(recent.len(), RECENT);
        assert_eq!(recent[0], format!("go:{}", RECENT + 1));
        assert!(!remember(&mut recent, act::GO, &(RECENT + 1).to_string()));
        assert!(remember(&mut recent, "open", "PL:x"));
        assert!(remember(&mut recent, act::GO, "5"));
        assert_eq!(recent[..2], ["go:5", "open:PL:x"]);
        assert_eq!(recent.iter().filter(|key| *key == "go:5").count(), 1);
        assert!(is_key(&recent[1], "open", "PL:x"));
    }

    #[test]
    fn stats_entry_ranks_and_remembers_recency() {
        assert_eq!(act::STATS, "stats");
        let make_items = || {
            vec![
                PaletteItem {
                    title: s("Settings"),
                    action: s(act::SETTINGS),
                    id: s("0"),
                    ..Default::default()
                },
                PaletteItem {
                    title: s("Sleep timer"),
                    action: s(act::SLEEP),
                    id: s("15"),
                    ..Default::default()
                },
                PaletteItem {
                    title: s("Stats for nerds"),
                    action: s(act::STATS),
                    id: SharedString::new(),
                    ..Default::default()
                },
            ]
        };

        let mut palette = Palette::new(make_items(), &[]);
        assert_eq!(
            ranked(&mut palette, ""),
            ["Settings", "Sleep timer", "Stats for nerds"]
        );
        assert_eq!(ranked(&mut palette, "stats"), ["Stats for nerds"]);
        assert_eq!(ranked(&mut palette, "sfn"), ["Stats for nerds"]);
        assert_eq!(ranked(&mut palette, "nerds"), ["Stats for nerds"]);
        assert_eq!(ranked(&mut palette, "nrds"), ["Stats for nerds"]);

        let mut recent = Vec::new();
        assert!(remember(&mut recent, act::STATS, ""));
        assert!(!remember(&mut recent, act::STATS, ""));
        assert_eq!(recent, ["stats:"]);
        assert!(is_key(&recent[0], act::STATS, ""));
        assert!(!is_key(&recent[0], act::STATS, "extra"));

        let mut palette = Palette::new(make_items(), &recent);
        assert_eq!(
            ranked(&mut palette, ""),
            ["Stats for nerds", "Settings", "Sleep timer"]
        );
        assert_eq!(
            ranked(&mut palette, "s"),
            ["Stats for nerds", "Settings", "Sleep timer"]
        );
    }

    #[test]
    fn cast_actions_rank_when_idle_and_casting() {
        assert_eq!(act::CAST, "cast");
        let base = || {
            vec![
                PaletteItem {
                    title: s("Podcasts"),
                    action: s(act::MORE),
                    id: s("library-podcasts"),
                    ..Default::default()
                },
                PaletteItem {
                    title: s("Settings"),
                    action: s(act::SETTINGS),
                    id: s("0"),
                    ..Default::default()
                },
            ]
        };

        let idle_cast = cast_items(s("cast-icon"), s("cast-connected-icon"), None);
        assert_eq!(idle_cast.len(), 1);
        assert_eq!(idle_cast[0].title.as_str(), "Cast");
        assert_eq!(idle_cast[0].icon.as_str(), "cast-icon");
        assert_eq!(idle_cast[0].action.as_str(), act::CAST);
        assert_eq!(idle_cast[0].id.as_str(), "");
        assert_eq!(idle_cast[0].art, -1);

        let mut idle_items = base();
        idle_items.extend(idle_cast);
        let mut idle = Palette::new(idle_items, &[]);
        assert_eq!(ranked(&mut idle, "cast"), ["Cast", "Podcasts"]);
        assert!(ranked(&mut idle, "stop").is_empty());

        let active_cast = cast_items(
            s("cast-icon"),
            s("cast-connected-icon"),
            Some("Living Room"),
        );
        assert_eq!(active_cast.len(), 2);
        assert_eq!(active_cast[0].title.as_str(), "Cast");
        assert_eq!(active_cast[0].icon.as_str(), "cast-icon");
        assert_eq!(active_cast[0].id.as_str(), "");
        assert_eq!(active_cast[1].title.as_str(), "Stop casting to Living Room");
        assert_eq!(active_cast[1].icon.as_str(), "cast-connected-icon");
        assert_eq!(active_cast[1].action.as_str(), act::CAST);
        assert_eq!(active_cast[1].id.as_str(), "stop");
        assert_eq!(active_cast[1].art, -1);

        let mut casting_items = base();
        casting_items.extend(active_cast);
        let mut casting = Palette::new(casting_items.clone(), &[]);
        assert_eq!(
            ranked(&mut casting, "cast"),
            ["Cast", "Stop casting to Living Room", "Podcasts"]
        );
        assert_eq!(
            ranked(&mut casting, "stop"),
            ["Stop casting to Living Room"]
        );
        assert_eq!(
            ranked(&mut casting, "living"),
            ["Stop casting to Living Room"]
        );
        assert_eq!(
            ranked(&mut casting, "sctl"),
            ["Stop casting to Living Room"]
        );

        let mut recent = Vec::new();
        assert!(remember(&mut recent, act::CAST, "stop"));
        assert_eq!(recent, ["cast:stop"]);
        assert!(is_key(&recent[0], act::CAST, "stop"));
        assert!(!is_key(&recent[0], act::CAST, ""));

        let mut casting_recent = Palette::new(casting_items, &recent);
        assert_eq!(
            ranked(&mut casting_recent, ""),
            [
                "Stop casting to Living Room",
                "Podcasts",
                "Settings",
                "Cast"
            ]
        );
        assert_eq!(
            ranked(&mut casting_recent, "cast"),
            ["Cast", "Stop casting to Living Room", "Podcasts"]
        );

        assert!(remember(&mut recent, act::CAST, ""));
        assert_eq!(recent, ["cast:", "cast:stop"]);
    }

    #[test]
    fn custom_sleep_entry_ranks_and_remembers_recency() {
        let make_items = || {
            vec![
                PaletteItem {
                    title: s("Sleep timer"),
                    detail: s("15 minutes"),
                    action: s(act::SLEEP),
                    id: s("15"),
                    ..Default::default()
                },
                PaletteItem {
                    title: s("Sleep timer"),
                    detail: s("Custom\u{2026}"),
                    action: s(act::SLEEP),
                    id: s("custom"),
                    ..Default::default()
                },
                PaletteItem {
                    title: s("Sleep timer"),
                    detail: s("End of song"),
                    action: s(act::SLEEP),
                    id: s("-1"),
                    ..Default::default()
                },
            ]
        };

        let mut recent = Vec::new();
        assert!(remember(&mut recent, act::SLEEP, "custom"));
        assert!(!remember(&mut recent, act::SLEEP, "custom"));
        assert_eq!(recent, ["sleep:custom"]);
        assert!(is_key(&recent[0], act::SLEEP, "custom"));
        assert!(!is_key(&recent[0], act::SLEEP, "15"));

        let mut palette = Palette::new(make_items(), &recent);
        palette.rank("sleep");
        let details: Vec<String> = palette
            .results()
            .into_iter()
            .map(|item| item.detail.to_string())
            .collect();
        assert_eq!(details, ["Custom\u{2026}", "15 minutes", "End of song"]);
    }
}
