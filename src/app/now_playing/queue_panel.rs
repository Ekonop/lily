//! Panel edits change rows in place, so a long queue is never rebuilt for one move.

use std::{collections::BTreeSet, rc::Rc};

use slint::{ComponentHandle, Model};

use crate::Drag;
use crate::api::Track;
use crate::app::{App, State, now_playing::queue_item, undo::Edit};
use crate::i18n::{self, tr, trn};
use crate::queue::Taken;

const REBUILD_PAST: usize = 64;

/// The rows picked with Ctrl- and Shift-click are tracked in `rows` alongside
/// their UI flags, so clearing or reading selection touches only selected rows.
#[derive(Default)]
pub(in crate::app) struct Selection {
    rows: BTreeSet<usize>,
    anchor: Option<usize>,
}

impl Selection {
    fn shift_inserted(&mut self, at: usize) {
        if let Some(anchor) = self.anchor.as_mut()
            && *anchor >= at
        {
            *anchor += 1;
        }
        if self.rows.is_empty() {
            return;
        }
        let tail = self.rows.split_off(&at);
        for row in tail {
            self.rows.insert(row + 1);
        }
    }
}

impl App {
    pub(in crate::app) fn queue_clicked(self: &Rc<Self>, index: usize, control: bool, shift: bool) {
        if !(control || shift) {
            self.clear_selection();
            self.flush_pending_radio();
            if self.state.borrow_mut().queue.jump(index).is_some() {
                self.wake_from_sleep_fade();
                self.state.borrow_mut().current_chosen();
                self.start_current();
            }
            return;
        }
        let anchor = self.selection.borrow().anchor;
        match anchor {
            Some(anchor) if shift => {
                for row in anchor.min(index)..=anchor.max(index) {
                    self.select(row, true);
                }
            }
            _ => {
                let on = !self.selection.borrow().rows.contains(&index);
                self.select(index, on);
                self.selection.borrow_mut().anchor = Some(index);
            }
        }
        self.show_selection();
    }

    fn select(&self, row: usize, on: bool) {
        let Some(mut item) = self.queue_model.row_data(row) else {
            return;
        };
        if item.selected == on {
            return;
        }
        item.selected = on;
        self.queue_model.set_row_data(row, item);
        let mut selection = self.selection.borrow_mut();
        if on {
            selection.rows.insert(row);
        } else {
            selection.rows.remove(&row);
        }
    }

    fn show_selection(&self) {
        self.ui()
            .set_queue_selected(self.selection.borrow().rows.len() as i32);
    }

    pub(in crate::app) fn clear_selection(&self) {
        let rows = {
            let mut selection = self.selection.borrow_mut();
            selection.anchor = None;
            if selection.rows.is_empty() {
                return;
            }
            std::mem::take(&mut selection.rows)
        };
        for row in rows {
            if let Some(mut item) = self.queue_model.row_data(row)
                && item.selected
            {
                item.selected = false;
                self.queue_model.set_row_data(row, item);
            }
        }
        self.show_selection();
    }

    /// The rows were rebuilt or cleared, and carry no flags any more.
    pub(in crate::app) fn forget_selection(&self) {
        let had = {
            let mut selection = self.selection.borrow_mut();
            let had = !selection.rows.is_empty();
            selection.rows.clear();
            selection.anchor = None;
            had
        };
        if had || self.ui().get_queue_selected() != 0 {
            self.show_selection();
        }
    }

    pub(in crate::app) fn selected_rows(&self) -> Vec<usize> {
        self.selection.borrow().rows.iter().copied().collect()
    }

    pub(in crate::app) fn queue_move(self: &Rc<Self>, from: usize, to: usize) {
        let recommended = {
            let mut state = self.state.borrow_mut();
            if !state.queue.move_to(from, to) {
                return;
            }
            // Landing in the queued run makes a pick the user's own.
            state.queue.is_recommended(to)
        };
        self.clear_selection();
        if let Some(mut item) = self.queue_model.row_data(from) {
            item.recommended = recommended;
            self.queue_model.remove(from);
            self.queue_model.insert(to, item);
        }
        self.queue_edited();
    }

    pub(in crate::app) fn queue_remove(self: &Rc<Self>, rows: Vec<usize>) {
        self.queue_remove_with(rows, true);
    }

    /// `undo` offers the songs back; a block found late goes quietly, as many may follow.
    pub(in crate::app) fn queue_remove_with(self: &Rc<Self>, rows: Vec<usize>, undo: bool) {
        let removed = self.state.borrow_mut().queue.remove_many(rows);
        if removed.is_empty() {
            return;
        }
        self.clear_selection();
        // Each removal moves every row after it, so many are rebuilt at once.
        if removed.len() > REBUILD_PAST {
            self.refresh_queue();
        } else {
            for row in removed.indices().rev() {
                self.queue_model.remove(row);
            }
        }
        if undo {
            let message = trn!(
                "Removed {n} song from the queue",
                "Removed {n} songs from the queue",
                removed.len() as u64
            );
            // Held first, so Smart Shuffle waits on the Undo.
            self.offer_undo(message, Edit::Queue(removed));
        }
        self.queue_edited();
    }

    pub(in crate::app) fn queue_play_next(self: &Rc<Self>, mut rows: Vec<usize>) {
        let (current, recommended) = {
            let mut state = self.state.borrow_mut();
            let Some(current) = state.queue.current_index() else {
                return;
            };
            // As the queue sees them: in order, once each, never the current.
            rows.sort_unstable();
            rows.dedup();
            rows.retain(|&row| row != current && row < state.queue.len());
            if !state.queue.play_next_many(rows.iter().copied()) {
                return;
            }
            let current = state.queue.current_index().unwrap_or(current);
            // Queued now, so any of Smart Shuffle's picks are the user's own.
            let recommended: Vec<bool> = (current + 1..current + 1 + rows.len())
                .map(|row| state.queue.is_recommended(row))
                .collect();
            (current, recommended)
        };
        self.clear_selection();
        // Already next, only their flags changed.
        if rows
            .iter()
            .copied()
            .eq(current + 1..current + 1 + rows.len())
        {
            for (row, recommended) in rows.into_iter().zip(recommended) {
                if let Some(mut item) = self.queue_model.row_data(row)
                    && item.recommended != recommended
                {
                    item.recommended = recommended;
                    self.queue_model.set_row_data(row, item);
                }
            }
        } else {
            let items: Vec<_> = rows
                .iter()
                .filter_map(|&row| self.queue_model.row_data(row))
                .collect();
            for &row in rows.iter().rev() {
                self.queue_model.remove(row);
            }
            for (offset, (mut item, recommended)) in items.into_iter().zip(recommended).enumerate()
            {
                item.recommended = recommended;
                self.queue_model.insert(current + 1 + offset, item);
            }
        }
        self.queue_edited();
    }

    pub(in crate::app) fn queue_clear(self: &Rc<Self>) {
        let cleared = {
            let mut state = self.state.borrow_mut();
            // So the rest of a playlist, or a radio, still loading isn't added.
            state.queue_generation += 1;
            state.queue.clear_upcoming()
        };
        self.refresh_queue();
        if let Some(cleared) = cleared {
            self.offer_undo(tr!("Queue cleared").into(), Edit::Queue(cleared));
        }
        self.queue_edited();
    }

    /// Undone: back as it was, unless the queue changed meanwhile.
    pub(in crate::app) fn put_back_queue(self: &Rc<Self>, taken: Taken<Track>) {
        if !self.state.borrow_mut().queue.put_back(taken) {
            self.toast(tr!("The queue has changed, so that can't be undone"));
            // The Smart Shuffle top-ups held back while Undo was on offer.
            return self.prefetch_next();
        }
        self.refresh_queue();
        self.queue_edited();
    }

    /// Whether Undo could still put songs back, which autoplay adding some would stop.
    pub(in crate::app) fn queue_edit_held(&self) -> bool {
        (self.undo.borrow().as_ref()).is_some_and(|edit| matches!(edit, Edit::Queue(_)))
    }

    pub(in crate::app) fn queue_inserted(self: &Rc<Self>, index: usize) {
        let item = {
            let state = self.state.borrow();
            let Some(track) = state.queue.get(index) else {
                return;
            };
            let current = state.queue.current_index() == Some(index);
            queue_item(track, &state.downloads, current, false)
        };
        self.clear_selection();
        self.queue_model.insert(index, item);
        self.queue_edited();
    }

    /// Inserted in place so a selection or drag survives. Each index counts the
    /// rows put in before it, and all follow the current, so its highlight stays.
    pub(in crate::app) fn queue_recommended(self: &Rc<Self>, before: u64, rows: &[usize]) {
        let (current, len) = {
            let state = self.state.borrow();
            (state.queue.current_index(), state.queue.len())
        };
        // A model behind the queue, or a highlight left elsewhere, is rebuilt,
        // as is any row out of range, which would leave the model short.
        if self.queue_shown.get() != Some(before)
            || self.ui().get_queue_current() != current.map_or(-1, |i| i as i32)
            || rows.iter().any(|&i| i >= len)
        {
            self.refresh_queue();
            return;
        }
        let mut selection = self.selection.borrow_mut();
        let ui = self.ui();
        let mut dragged = ui.global::<Drag>().get_from();
        {
            let state = self.state.borrow();
            for &i in rows {
                let Some(track) = state.queue.get(i) else {
                    continue;
                };
                let item = queue_item(track, &state.downloads, false, true);
                self.queue_model.insert(i, item);
                selection.shift_inserted(i);
                if dragged >= i as i32 {
                    dragged += 1;
                }
            }
            self.queue_shown.set(Some(state.queue.revision()));
            ui.set_queue_queued_end(state.queue.queued_end() as i32);
        }
        drop(selection);
        ui.global::<Drag>().set_from(dragged);
    }

    /// After rows changed in place, so the model is at the queue's revision.
    fn queue_edited(self: &Rc<Self>) {
        self.clear_selection();
        let (revision, current, queued_end) = {
            let state = self.state.borrow();
            (
                state.queue.revision(),
                state.queue.current_index(),
                state.queue.queued_end(),
            )
        };
        self.queue_shown.set(Some(revision));
        let ui = self.ui();
        ui.set_queue_current(current.map_or(-1, |i| i as i32));
        ui.set_queue_queued_end(queued_end as i32);
        self.drop_stale_next();
        self.persist_soon();
        self.prefetch_next();
    }

    /// Drops the track queued in the player should it no longer be next.
    pub(in crate::app) fn drop_stale_next(&self) {
        let stale = {
            let mut state = self.state.borrow_mut();
            let State {
                queue, playback, ..
            } = &mut *state;
            let next = queue.peek_next().map(|t| t.id.as_str());
            let stale = playback
                .queued
                .as_ref()
                .is_some_and(|(id, ..)| Some(id.as_str()) != next);
            if stale {
                playback.unqueue();
            }
            stale
        };
        if stale {
            self.player.clear_next();
        }
    }

    pub(in crate::app) fn save_queue_as_playlist(self: &Rc<Self>) {
        let (ids, queued, thumb): (Vec<String>, bool, Option<String>) = {
            let state = self.state.borrow();
            let tracks: Vec<_> = state.queue.items().filter(|t| !t.is_local()).collect();
            let thumb = tracks.iter().find_map(|t| t.thumb.clone());
            let ids = tracks.iter().map(|t| t.id.clone()).collect();
            (ids, !state.queue.is_empty(), thumb)
        };
        if ids.is_empty() {
            if queued {
                self.toast(tr!("Local files can't be saved to a YouTube playlist"));
            }
            return;
        }
        let today = crate::app::local_now();
        let title = tr!("Queue {} {}", i18n::day_month(today.date()), today.year());
        self.save_playlist(title, ids, thumb, |_, _| {});
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_shifts_indices_and_anchor_around_inserted_rows() {
        let mut sel = Selection {
            rows: BTreeSet::from([1, 3, 5]),
            anchor: Some(3),
        };
        sel.shift_inserted(3);
        assert_eq!(sel.rows.iter().copied().collect::<Vec<_>>(), [1, 4, 6]);
        assert_eq!(sel.anchor, Some(4));

        sel.shift_inserted(5);
        assert_eq!(sel.rows.iter().copied().collect::<Vec<_>>(), [1, 4, 7]);
        assert_eq!(sel.anchor, Some(4));
    }
}
