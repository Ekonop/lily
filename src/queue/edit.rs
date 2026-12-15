//! Edits from the queue panel and the player: songs put in, taken out and
//! moved, the current index following the song playing.

use std::collections::HashSet;

use super::{Entry, Identity, Queue, Spread};

impl<T: Clone + Spread> Queue<T> {
    /// The uid the next entry put in gets, so two reads bound the entries
    /// put in between them.
    pub fn uid_mark(&self) -> u64 {
        self.next_uid + 1
    }

    /// The current entry's uid, which stays its own as entries move.
    pub fn current_uid(&self) -> Option<u64> {
        self.current.map(|c| self.entries[c].uid)
    }

    pub fn find_uid(&self, uid: u64) -> Option<usize> {
        self.entries.iter().position(|e| e.uid == uid)
    }

    /// With their uids, which stay theirs as entries move.
    pub fn entries_after_with_uid(&self, index: usize) -> impl Iterator<Item = (u64, &T)> {
        index
            .checked_add(1)
            .and_then(|start| self.entries.get(start..))
            .into_iter()
            .flatten()
            .map(|e| (e.uid, &e.item))
    }

    /// The entries put in within `uids`, with Smart Shuffle's put in since
    /// its start.
    pub fn added(&self, uids: &std::ops::Range<u64>) -> Vec<usize> {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| uids.contains(&e.uid) || (e.recommended && e.uid >= uids.start))
            .map(|(i, _)| i)
            .collect()
    }

    pub fn mark_recommended(&mut self, indices: impl IntoIterator<Item = usize>) {
        for index in indices {
            if let Some(entry) = self.entries.get_mut(index)
                && !entry.recommended
            {
                entry.recommended = true;
                self.content_changes += 1;
            }
        }
    }

    /// Never the current, which a hand-edited session could name.
    pub fn mark_queued(&mut self, indices: impl IntoIterator<Item = usize>) {
        for index in indices {
            if Some(index) != self.current
                && let Some(entry) = self.entries.get_mut(index)
                && !entry.queued
            {
                entry.queued = true;
                self.content_changes += 1;
            }
        }
    }

    /// Does nothing unless `index` is after the current track.
    pub fn insert_recommended(&mut self, index: usize, item: T) {
        let Some(current) = self.current else { return };
        if index <= current || index > self.entries.len() {
            return;
        }
        let mut entry = self.entry(item);
        entry.recommended = true;
        self.entries.insert(index, entry);
    }

    /// Keeps the one playing and the user's own order. Returns whether any was removed.
    pub fn remove_recommended(&mut self) -> bool {
        let Some(current) = self.current else {
            return false;
        };
        let before = self.entries.len();
        let removed_before = self.entries[..current]
            .iter()
            .filter(|e| e.recommended)
            .count();
        let mut removed_uids = self.unshuffled.is_some().then(HashSet::new);
        let mut index = 0;
        self.entries.retain(|e| {
            let keep = !e.recommended || index == current;
            if !keep && let Some(uids) = &mut removed_uids {
                uids.insert(e.uid);
            }
            index += 1;
            keep
        });
        if self.entries.len() == before {
            return false;
        }
        if let (Some(order), Some(uids)) = (&mut self.unshuffled, removed_uids) {
            order.retain(|u| !uids.contains(u));
        }
        self.revision += 1;
        self.current = Some(current - removed_before);
        self.maybe_shrink();
        true
    }

    /// User-queued songs go right after the current one, ahead of earlier
    /// queued songs when `next` and behind them otherwise.
    pub fn enqueue(&mut self, items: impl IntoIterator<Item = T>, next: bool) {
        let mut items = items.into_iter().peekable();
        if items.peek().is_none() {
            return;
        }
        let at = if next {
            self.current.map_or(self.entries.len(), |c| c + 1)
        } else {
            self.queued_end()
        };
        let had_current = self.current.is_some();
        let mut added = Vec::new();
        for item in items {
            let mut entry = self.entry(item);
            entry.queued = had_current || !added.is_empty();
            added.push(entry);
        }
        self.entries.splice(at..at, added);
        if !had_current {
            self.current = Some(at);
        }
    }

    #[cfg(test)]
    pub fn play_next(&mut self, item: T) {
        self.enqueue([item], true);
    }

    #[cfg(test)]
    pub fn push(&mut self, item: T) {
        self.enqueue([item], false);
    }

    /// Never removes the current entry. Returns what went, in order, to put back.
    pub fn remove_many(&mut self, indices: impl IntoIterator<Item = usize>) -> Taken<T> {
        let mut taken = Taken {
            entries: Vec::new(),
            unshuffled: TakenOrder::None,
            revision: self.revision,
        };
        let Some(current) = self.current else {
            return taken;
        };
        let mut drop = vec![false; self.entries.len()];
        for index in indices {
            if index != current && index < drop.len() {
                drop[index] = true;
            }
        }
        let count = drop.iter().filter(|&&d| d).count();
        if count == 0 {
            return taken;
        }
        let mut kept = Vec::with_capacity(self.entries.len() - count);
        taken.entries.reserve_exact(count);
        for (index, entry) in std::mem::take(&mut self.entries).into_iter().enumerate() {
            if drop[index] {
                taken.entries.push((index, entry));
            } else {
                kept.push(entry);
            }
        }
        self.entries = kept;
        if let Some(order) = &mut self.unshuffled {
            if let [(_, entry)] = taken.entries.as_slice() {
                if let Some(pos) = order.iter().position(|&u| u == entry.uid) {
                    order.remove(pos);
                    taken.unshuffled = TakenOrder::Single(pos, entry.uid);
                }
            } else {
                taken.unshuffled = TakenOrder::Full(order.clone());
                let uids: HashSet<u64> = taken.entries.iter().map(|(_, e)| e.uid).collect();
                order.retain(|u| !uids.contains(u));
            }
        }
        self.revision += 1;
        taken.revision = self.revision;
        let before = taken.indices().take_while(|&i| i < current).count();
        self.current = Some(current - before);
        self.maybe_shrink();
        taken
    }

    /// Puts back what `remove_many` or `clear_upcoming` took, only while
    /// nothing else changed the entries since. The current one stays current.
    pub fn put_back(&mut self, taken: Taken<T>) -> bool {
        if taken.revision != self.revision || taken.entries.is_empty() {
            return false;
        }
        let current = self.current_uid();
        let mut kept = std::mem::take(&mut self.entries).into_iter();
        let mut entries = Vec::with_capacity(kept.len() + taken.entries.len());
        for (at, entry) in taken.entries {
            entries.extend(kept.by_ref().take(at.saturating_sub(entries.len())));
            entries.push(entry);
        }
        entries.extend(kept);
        self.entries = entries;
        // Found by uid, as a song may have ended meanwhile.
        self.current = current.and_then(|uid| self.find_uid(uid));
        match taken.unshuffled {
            TakenOrder::None => {}
            TakenOrder::Single(pos, uid) => {
                if let Some(order) = &mut self.unshuffled {
                    order.insert(pos.min(order.len()), uid);
                }
            }
            TakenOrder::Full(order) => {
                self.unshuffled = Some(order);
            }
        }
        self.revision += 1;
        true
    }

    /// The current index follows the current track, which may itself move.
    pub fn move_to(&mut self, from: usize, to: usize) -> bool {
        if from == to || from >= self.entries.len() || to >= self.entries.len() {
            return false;
        }
        self.revision += 1;
        if from < to {
            self.entries[from..=to].rotate_left(1);
        } else {
            self.entries[to..=from].rotate_right(1);
        }
        if let Some(current) = self.current {
            self.current = Some(if current == from {
                to
            } else if from < current && current <= to {
                current - 1
            } else if to <= current && current < from {
                current + 1
            } else {
                current
            });
        }
        self.settle(to..to + 1);
        true
    }

    /// Keeps the entries' queue order. Returns whether anything moved or changed.
    pub fn play_next_many(&mut self, indices: impl IntoIterator<Item = usize>) -> bool {
        let Some(current) = self.current else {
            return false;
        };
        let mut pick = vec![false; self.entries.len()];
        for index in indices {
            if index != current && index < pick.len() {
                pick[index] = true;
            }
        }
        let picked = pick.iter().filter(|&&p| p).count();
        if picked == 0 {
            return false;
        }
        let already_next = pick[..current].iter().all(|&p| !p)
            && pick[current + 1..].iter().take(picked).all(|&p| p);
        if already_next {
            let settled = self.settle(current + 1..current + 1 + picked);
            if settled {
                self.revision += 1;
            }
            return settled;
        }
        self.revision += 1;
        let mut kept = Vec::with_capacity(self.entries.len());
        let mut moved = Vec::with_capacity(picked);
        let mut after = Vec::with_capacity(self.entries.len() - current - 1);
        for (index, entry) in std::mem::take(&mut self.entries).into_iter().enumerate() {
            if pick[index] {
                moved.push(entry);
            } else if index <= current {
                kept.push(entry);
            } else {
                after.push(entry);
            }
        }
        let new_current = kept.len() - 1;
        self.current = Some(new_current);
        kept.append(&mut moved);
        kept.append(&mut after);
        self.entries = kept;
        self.settle(new_current + 1..new_current + 1 + picked);
        true
    }

    /// Entries landing in the queued run right after the current join it,
    /// others leave it; returns whether any flag changed.
    fn settle(&mut self, landed: std::ops::Range<usize>) -> bool {
        let Some(current) = self.current else {
            return false;
        };
        let shuffled = self.unshuffled.is_some();
        let mut one = None;
        let mut many = (shuffled && landed.len() > 1).then(|| HashSet::with_capacity(landed.len()));
        let mut changed = false;
        for index in landed {
            if index == current || index >= self.entries.len() {
                continue;
            }
            let queued =
                index > current && (index == current + 1 || self.entries[index - 1].queued);
            let entry = &mut self.entries[index];
            changed |= entry.queued != queued || (queued && entry.recommended);
            entry.queued = queued;
            if queued {
                entry.recommended = false;
                if let Some(uids) = &mut many {
                    uids.insert(entry.uid);
                } else if shuffled {
                    one = Some(entry.uid);
                }
            }
        }
        // Unranked so turning shuffle off keeps them behind the current, in
        // one pass however many landed.
        if let Some(order) = &mut self.unshuffled {
            if let Some(uids) = many {
                order.retain(|u| !uids.contains(u));
            } else if let Some(uid) = one {
                order.retain(|&u| u != uid);
            }
        }
        changed
    }

    /// Puts `item` in place of every entry `matches` picks, keeping their
    /// places, so the revision stays. Returns the indices replaced.
    pub fn replace(&mut self, matches: impl Fn(&T) -> bool, item: &T) -> Vec<usize> {
        let mut replaced = Vec::new();
        for (index, entry) in self.entries.iter_mut().enumerate() {
            if matches(&entry.item) {
                entry.item = item.clone();
                replaced.push(index);
                self.content_changes += 1;
            }
        }
        replaced
    }

    /// Returns what went, to put back, unless nothing followed the current.
    pub fn clear_upcoming(&mut self) -> Option<Taken<T>> {
        let current = self.current?;
        let kept = current + 1;
        if kept >= self.entries.len() {
            return None;
        }
        let unshuffled = self
            .unshuffled
            .clone()
            .map_or(TakenOrder::None, TakenOrder::Full);
        self.revision += 1;
        if let Some(order) = &mut self.unshuffled {
            if kept == 1 {
                let uid = self.entries[0].uid;
                order.retain(|&u| u == uid);
            } else if self.entries.len() - kept < kept {
                let dropped: HashSet<u64> = self.entries[kept..].iter().map(|e| e.uid).collect();
                order.retain(|u| !dropped.contains(u));
            } else {
                let keep: HashSet<u64> = self.entries[..kept].iter().map(|e| e.uid).collect();
                order.retain(|u| keep.contains(u));
            }
        }
        let entries = (kept..).zip(self.entries.split_off(kept)).collect();
        self.maybe_shrink();
        Some(Taken {
            entries,
            unshuffled,
            revision: self.revision,
        })
    }
}

impl<T: Clone + Spread + Identity> Queue<T> {
    /// Add to queue leaves out songs already waiting; Play next moves them up instead.
    /// Returns where the songs went and whether any were moved.
    pub fn enqueue_unique(
        &mut self,
        items: impl IntoIterator<Item = T>,
        next: bool,
    ) -> (std::ops::Range<usize>, bool) {
        let mut items: Vec<T> = items.into_iter().collect();
        if items.is_empty() {
            return (0..0, false);
        }
        let mut keep = Vec::with_capacity(items.len());
        let dupes: Vec<usize> = {
            let waiting: &[Entry<T>] = self.current.map_or(&[], |c| &self.entries[c + 1..]);
            let mut seen = HashSet::with_capacity(items.len());
            for item in &items {
                keep.push(seen.insert(item.id()));
            }
            if next && let Some(current) = self.current {
                waiting
                    .iter()
                    .enumerate()
                    .filter_map(|(offset, e)| {
                        seen.contains(&e.item.id()).then_some(current + 1 + offset)
                    })
                    .collect()
            } else {
                let mut dropped = false;
                for e in waiting {
                    dropped |= seen.remove(&e.item.id());
                    if seen.is_empty() {
                        return (0..0, false);
                    }
                }
                if dropped {
                    for (item, kept) in items.iter().zip(&mut keep) {
                        if *kept && !seen.contains(&item.id()) {
                            *kept = false;
                        }
                    }
                }
                Vec::new()
            }
        };
        let mut keep = keep.into_iter();
        items.retain(|_| keep.next().unwrap_or(false));
        if items.is_empty() {
            return (0..0, false);
        }
        let removed = !dupes.is_empty();
        if removed {
            self.remove_many(dupes);
        }
        let at = if next {
            self.current.map_or(self.entries.len(), |c| c + 1)
        } else {
            self.queued_end()
        };
        let added = items.len();
        self.enqueue(items, next);
        (at..at + added, removed)
    }
}

/// How `Taken` restores `Queue::unshuffled` on `put_back` without cloning
/// the full order vector when a single track is removed.
enum TakenOrder {
    None,
    Single(usize, u64),
    Full(Vec<u64>),
}

/// Entries taken out of a queue, with where each was, its shuffle order
/// before and the revision they left it at.
pub struct Taken<T> {
    entries: Vec<(usize, Entry<T>)>,
    unshuffled: TakenOrder,
    revision: u64,
}

impl<T> Taken<T> {
    pub fn indices(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        self.entries.iter().map(|&(at, _)| at)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
