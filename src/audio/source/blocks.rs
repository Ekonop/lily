//! The bytes held, by 1 MB block, and which range the download fetches next,
//! so a long stream can keep only the blocks around the read position.

use std::sync::Arc;

use super::{CHUNK, INITIAL_RANGE_LEN, KEEP_AHEAD, KEEP_BEHIND, SECOND_RANGE_LEN};

#[derive(Default)]
pub(super) struct State {
    /// Shared only when complete, so the cache can write one block off-lock
    /// while readers still play it and cancellation can free all the others.
    pub(super) blocks: Vec<Arc<Vec<u8>>>,
    /// Complete blocks spilled to the temporary spill file and freed from `blocks`.
    pub(super) spilled: Vec<bool>,
    /// Block currently being written to the spill file off-lock.
    pub(super) spilling: Option<usize>,
    pub(super) total: u64,
    /// Where the reader last read, which the download serves first.
    pub(super) pos: u64,
    /// Keeps only the blocks around `pos`, as the stream is too long to hold.
    pub(super) window: bool,
    pub(super) readers: usize,
    /// Every reader has gone, so a window has nothing left to follow.
    pub(super) abandoned: bool,
    /// Every byte is held.
    pub(super) done: bool,
    pub(super) cancelled: bool,
    pub(super) error: Option<String>,
    /// The error is the connection's, which outlasted `RIDE_OUT`.
    pub(super) dropped: bool,
}

impl State {
    pub(super) fn block_size(&self, block: usize) -> usize {
        match self.total {
            0 => CHUNK as usize,
            total => total.saturating_sub(block as u64 * CHUNK).min(CHUNK) as usize,
        }
    }

    pub(super) fn is_spilled(&self, block: usize) -> bool {
        self.spilled.get(block).copied().unwrap_or(false)
    }

    pub(super) fn mark_spilled(&mut self, block: usize) {
        if self.spilled.len() <= block {
            self.spilled.resize(block + 1, false);
        }
        self.spilled[block] = true;
    }

    pub(super) fn held(&self, block: usize) -> usize {
        if self.is_spilled(block) || self.spilling == Some(block) {
            self.block_size(block)
        } else {
            self.blocks.get(block).map_or(0, |bytes| bytes.len())
        }
    }

    /// The end of the bytes held unbroken from `pos`, or `pos` if its byte is missing.
    pub(super) fn run_end(&self, pos: u64) -> u64 {
        let mut block = (pos / CHUNK) as usize;
        while self.held(block) == CHUNK as usize {
            block += 1;
        }
        (block as u64 * CHUNK + self.held(block) as u64).max(pos)
    }

    /// Where the next range starts: the read position's block and on from it,
    /// then any gap from the start unless windowed. `None` once all a window may hold is.
    pub(super) fn next_range(&self) -> Option<u64> {
        if self.total == 0 {
            return Some(self.run_end(0));
        }
        let count = self.total.div_ceil(CHUNK) as usize;
        let from = ((self.pos / CHUNK) as usize).min(count - 1);
        let (ahead, behind) = if self.window {
            ((from + KEEP_AHEAD).min(count), 0)
        } else {
            (count, from)
        };
        let missing =
            |&b: &usize| (self.held(b) as u64) < (self.total - b as u64 * CHUNK).min(CHUNK);
        (from..ahead)
            .chain(0..behind)
            .find(missing)
            .map(|b| b as u64 * CHUNK + self.held(b) as u64)
    }

    /// Detaches a window's blocks away from the read position so callers can free them outside the lock.
    pub(super) fn take_evicted(&mut self) -> Vec<Arc<Vec<u8>>> {
        let mut freed = Vec::new();
        if !self.window {
            return freed;
        }
        for b in 0..self.blocks.len() {
            if !self.kept(b) && !self.blocks[b].is_empty() {
                freed.push(std::mem::take(&mut self.blocks[b]));
            }
        }
        freed
    }

    /// Drops a window's blocks away from the read position, to be fetched again if read.
    #[cfg(test)]
    pub(super) fn evict(&mut self) {
        drop(self.take_evicted());
    }

    /// Whether block `b` is within the window around the read position.
    pub(super) fn kept(&self, b: usize) -> bool {
        let from = (self.pos / CHUNK) as usize;
        !self.window || (b + KEEP_BEHIND >= from && b < from + KEEP_AHEAD)
    }

    /// Adds `bytes` at `at`, which follows what its block holds.
    pub(super) fn put(&mut self, mut at: u64, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let b = (at / CHUNK) as usize;
            let size = self.block_size(b);
            if self.is_spilled(b) || self.spilling == Some(b) {
                let skip = bytes.len().min(CHUNK as usize - (at % CHUNK) as usize);
                bytes = &bytes[skip..];
                at += skip as u64;
                continue;
            }
            if self.blocks.len() <= b {
                self.blocks.resize(b + 1, Arc::default());
            }
            let block = Arc::make_mut(&mut self.blocks[b]);
            debug_assert_eq!(at, b as u64 * CHUNK + block.len() as u64);
            let n = bytes.len().min(CHUNK as usize - block.len());
            let new_len = block.len() + n;
            // Reserve no more than the next possible pause or queue boundary.
            if b > 0 || new_len > SECOND_RANGE_LEN as usize || size <= INITIAL_RANGE_LEN as usize {
                block.reserve_exact(size.saturating_sub(block.len()));
            } else if new_len > block.capacity() {
                let boundary = if new_len <= INITIAL_RANGE_LEN as usize {
                    INITIAL_RANGE_LEN
                } else {
                    SECOND_RANGE_LEN
                };
                let cap = (block.capacity() * 2)
                    .min(boundary as usize)
                    .min(size)
                    .max(new_len);
                block.reserve_exact(cap - block.len());
            }
            block.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
            at += n as u64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::source::tests::{MB, fill};

    fn sized(total: u64) -> State {
        State {
            total,
            ..State::default()
        }
    }

    #[test]
    fn fetches_a_seek_first_then_fills_the_gaps() {
        let mut state = sized(5 * MB + 100);
        state.put(0, &[0; 64 * 1024]);
        assert_eq!(state.next_range(), Some(64 * 1024), "on from the head");
        state.pos = 3 * MB + 10;
        assert_eq!(state.next_range(), Some(3 * MB), "the seek's block first");
        state.put(3 * MB, &[3; 1000]);
        assert_eq!(
            state.next_range(),
            Some(3 * MB + 1000),
            "then the rest of it"
        );
        fill(&mut state, 3);
        fill(&mut state, 4);
        assert_eq!(state.next_range(), Some(5 * MB), "on to the end");
        fill(&mut state, 5);
        assert_eq!(state.next_range(), Some(64 * 1024), "then the gap before");
        assert_eq!(state.run_end(state.pos), state.total);
        assert_eq!(state.run_end(MB), MB, "nothing held there");
        for block in 0..3 {
            fill(&mut state, block);
        }
        assert_eq!(state.next_range(), None);
        assert_eq!(state.run_end(0), state.total, "all of it");
    }

    #[test]
    fn a_stream_of_unknown_length_runs_on_across_blocks() {
        let mut state = State::default();
        state.put(0, &vec![1; MB as usize + 5]);
        assert_eq!(state.blocks.len(), 2);
        assert_eq!(state.next_range(), Some(MB + 5));
    }

    #[test]
    fn a_window_holds_only_blocks_around_the_reader() {
        let mut state = State {
            window: true,
            ..sized(100 * MB)
        };
        let (at, half) = (30, KEEP_AHEAD / 2);
        for block in 0..(at + half) as u64 {
            fill(&mut state, block);
        }
        state.pos = at as u64 * MB;
        state.evict();
        let held: Vec<_> = (0..100).filter(|&b| state.held(b) > 0).collect();
        assert_eq!(held, (at - KEEP_BEHIND..at + half).collect::<Vec<_>>());
        assert_eq!(
            state.next_range(),
            Some((at + half) as u64 * MB),
            "ahead, not the gap behind"
        );
        for block in (at + half) as u64..(at + KEEP_AHEAD) as u64 {
            fill(&mut state, block);
        }
        assert_eq!(state.next_range(), None, "far enough ahead");
        state.pos = 5 * MB;
        state.evict();
        assert!(
            state
                .blocks
                .iter()
                .skip(5 + KEEP_AHEAD)
                .all(|b| b.is_empty()),
            "dropped ahead too"
        );
        assert_eq!(
            state.next_range(),
            Some(5 * MB),
            "a seek back fetches again"
        );
    }

    #[test]
    fn long_file_sought_past_start_fetches_prefix_once_tail_is_held() {
        let mut state = sized(14 * MB);
        state.pos = 3 * MB;
        for block in 3..13 {
            assert_eq!(state.next_range(), Some(block * MB));
            fill(&mut state, block);
        }
        assert_eq!(state.next_range(), Some(13 * MB), "the tail first");
        fill(&mut state, 13);
        assert_eq!(state.next_range(), Some(0), "then wraps to the prefix");
        for block in 0..3 {
            assert_eq!(state.next_range(), Some(block * MB));
            fill(&mut state, block);
        }
        assert_eq!(state.next_range(), None);
    }

    #[test]
    fn block_zero_avoids_eager_one_mib_reservation_for_small_puts() {
        let mut state = sized(4 * MB);
        state.put(0, &[1; 64 * 1024]);
        assert_eq!(state.blocks[0].capacity(), 64 * 1024);
        state.put(64 * 1024, &[2; 192 * 1024]);
        assert_eq!(state.blocks[0].capacity(), 256 * 1024);
        for at in (256 * 1024..512 * 1024).step_by(64 * 1024) {
            state.put(at, &[3; 64 * 1024]);
        }
        assert_eq!(state.blocks[0].capacity(), 512 * 1024);
        state.put(512 * 1024, &[4; 64 * 1024]);
        assert_eq!(state.blocks[0].capacity(), MB as usize);
    }
}
