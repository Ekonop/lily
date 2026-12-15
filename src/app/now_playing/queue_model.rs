//! Slint asks for the visible rows and the full player's next-song preview.
//! Keep only their artwork here. The queue owns the tracks and their flags.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Weak,
};

use slint::{Image, Model, ModelNotify, ModelTracker};

use crate::{
    QueueItem,
    api::{self, Track},
    app::{App, s},
    queue::Queue,
};

pub(in crate::app) struct QueueModel {
    len: Cell<usize>,
    row: Box<dyn Fn(usize, Option<Image>) -> Option<QueueItem>>,
    art: RefCell<HashMap<usize, Image>>,
    notify: ModelNotify,
}

fn item(queue: &Queue<Track>, row: usize, selected: bool, art: Option<Image>) -> Option<QueueItem> {
    let track = queue.get(row)?;
    Some(QueueItem {
        id: s(&track.id),
        title: s(&track.title),
        artists: s(track.artist_names()),
        duration: s(track.duration.map(api::format_duration).unwrap_or_default()),
        // Only visible rows ask for art. Their loader checks the RAM cache
        // and accounts for each hit in RowArt's eviction queue.
        art: art.unwrap_or_default(),
        current: queue.current_index() == Some(row),
        recommended: queue.is_recommended(row),
        selected,
        local: track.is_local(),
        rating: track.rating.index(),
    })
}

impl QueueModel {
    pub(in crate::app) fn for_app(app: Weak<App>) -> Self {
        Self::new(move |row, art| {
            let app = app.upgrade()?;
            let state = app.state.try_borrow().ok()?;
            let selected = app.selection.try_borrow().ok()?.contains(row);
            item(&state.queue, row, selected, art)
        })
    }

    fn new(row: impl Fn(usize, Option<Image>) -> Option<QueueItem> + 'static) -> Self {
        Self {
            len: Cell::new(0),
            row: Box::new(row),
            art: RefCell::default(),
            notify: ModelNotify::default(),
        }
    }

    pub(super) fn reset(&self, len: usize) {
        self.len.set(len);
        self.art.borrow_mut().clear();
        self.notify.reset();
    }

    pub(super) fn changed(&self, row: usize) {
        if row < self.len.get() {
            self.notify.row_changed(row);
        }
    }

    pub(super) fn replaced(&self, row: usize) {
        self.art.borrow_mut().remove(&row);
        self.changed(row);
    }

    // Keep the list's scroll anchor and drag state through incremental edits.
    // Slint re-reads shifted rows, which must never inherit another song's art.
    pub(super) fn inserted(&self, at: usize, count: usize) {
        if at > self.len.get() || count == 0 {
            return;
        }
        self.art.borrow_mut().retain(|&row, _| row < at);
        self.len.set(self.len.get() + count);
        self.notify.row_added(at, count);
    }

    pub(super) fn removed(&self, at: usize) {
        if at >= self.len.get() {
            return;
        }
        self.art.borrow_mut().retain(|&row, _| row < at);
        self.len.set(self.len.get() - 1);
        self.notify.row_removed(at, 1);
    }

    pub(super) fn set_art(&self, row: usize, image: Image) {
        if row < self.len.get() {
            self.art.borrow_mut().insert(row, image);
            self.changed(row);
        }
    }

    pub(super) fn release_art(&self, row: usize) {
        if self.art.borrow_mut().remove(&row).is_some() {
            self.changed(row);
        }
    }

    pub(in crate::app) fn clear_art(&self) {
        self.reset(self.len.get());
    }
}

impl Model for QueueModel {
    type Data = QueueItem;

    fn row_count(&self) -> usize {
        self.len.get()
    }

    fn row_data(&self, row: usize) -> Option<QueueItem> {
        if row >= self.len.get() {
            return None;
        }
        (self.row)(row, self.art.borrow().get(&row).cloned())
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

#[cfg(test)]
mod tests {
    use std::{hint::black_box, rc::Rc, time::Instant};

    use super::*;
    use crate::{api::ArtistRef, settings};

    fn playlist(count: usize) -> Vec<Track> {
        (0..count)
            .map(|i| Track {
                id: format!("song{i:07}"),
                title: format!("Track {i} (live)"),
                duration: Some(165 + i as u32 % 90),
                artists: vec![ArtistRef {
                    name: format!("Artist {}", i % 80),
                    id: None,
                }],
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn only_materialises_requested_rows_and_reads_edits_in_place() {
        let mut queue = Queue::with_seed(1);
        queue.set(playlist(3000), 0, false);
        queue.mark_recommended([7]);
        let queue = Rc::new(RefCell::new(queue));
        let reads = Rc::new(Cell::new(0));
        let model = QueueModel::new({
            let queue = queue.clone();
            let reads = reads.clone();
            move |i, art| {
                reads.set(reads.get() + 1);
                item(&queue.borrow(), i, i == 7, art)
            }
        });
        model.reset(3000);
        assert_eq!(model.row_count(), 3000);
        assert!(model.row_data(3000).is_none());
        assert_eq!(reads.get(), 0);
        assert!(model.row_data(0).unwrap().current);
        let pick = model.row_data(7).unwrap();
        assert!(pick.recommended && pick.selected);
        assert_eq!(reads.get(), 2);

        let image = Image::from_rgba8(slint::SharedPixelBuffer::new(4, 4));
        model.set_art(7, image.clone());
        assert_eq!(model.row_data(7).unwrap().art.size().width, 4);
        model.release_art(7);
        assert_eq!(model.row_data(7).unwrap().art.size().width, 0);
        model.set_art(7, image);
        queue.borrow_mut().enqueue(playlist(2), true);
        model.inserted(1, 2);
        assert!(model.art.borrow().is_empty());
        assert_eq!(model.row_count(), 3002);
        assert_eq!(model.row_data(9).unwrap().id, pick.id);
        queue.borrow_mut().remove_many([1]);
        model.removed(1);
        assert_eq!(model.row_data(8).unwrap().id, pick.id);
        queue.borrow_mut().jump(8);
        model.changed(8);
        assert!(model.row_data(8).unwrap().current);
        assert!(!model.row_data(0).unwrap().current);
        model.set_art(8, Image::default());
        model.replaced(8);
        assert!(model.art.borrow().is_empty());
        model.reset(0);
        model.removed(0);
        model.inserted(1, 1);
        assert_eq!(model.row_count(), 0);
        assert!(model.row_data(0).is_none());
    }

    #[test]
    #[ignore = "manual comparison of queue refreshes with the same next-song preview"]
    fn benchmark_queue_rows() {
        // Optional local replay. Neither track data nor the file name is printed.
        if let Some(path) = std::env::var_os("LILY_BENCH_SESSION") {
            let session = settings::try_read_json_within::<settings::Session>(
                std::path::Path::new(&path),
                8 << 20,
            )
            .expect("cannot read benchmark session");
            if session.index < session.queue.len() {
                measure(session.queue, session.index);
            }
        }
        measure(playlist(500), 0);
        measure(playlist(3000), 0);
    }

    fn measure(tracks: Vec<Track>, start: usize) {
        let len = tracks.len();
        assert!(start < len);
        let mut queue = Queue::with_seed(1);
        queue.set(tracks, start, false);
        let queue = Rc::new(queue);
        let model = QueueModel::new({
            let queue = queue.clone();
            move |row, art| item(&queue, row, false, art)
        });
        let preview = (start + 1) % len;
        let old = slint::VecModel::<QueueItem>::default();
        // Same formatter on both paths. Omit the old extra download-index
        // lookup so the comparison isolates how many rows are built.
        let eager = || {
            old.set_vec(
                (0..len)
                    .map(|i| item(&queue, i, false, None).unwrap())
                    .collect::<Vec<_>>(),
            );
            black_box(old.row_data(preview));
        };
        let lazy = |count| {
            model.reset(len);
            for i in 0..count {
                black_box(model.row_data((preview + i) % len));
            }
        };
        eager();
        lazy(1);
        assert_eq!(
            old.row_data(preview).unwrap().id,
            model.row_data(preview).unwrap().id
        );
        let median = |repeats: u32, work: &dyn Fn()| {
            let mut times = [0u128; 9];
            for time in &mut times {
                let now = Instant::now();
                for _ in 0..repeats {
                    work();
                }
                *time = now.elapsed().as_nanos() / u128::from(repeats);
            }
            times.sort_unstable();
            times[4]
        };
        let before = median(3, &eager);
        let after = median(100, &|| lazy(1));
        let screen = median(12, &|| lazy(18.min(len)));
        eprintln!(
            "{len} tracks, formatting with preview: {before} -> {after} ns, with {} rows: {screen} ns, old row array alone: {} bytes",
            18.min(len),
            len * size_of::<QueueItem>()
        );
    }
}
