use super::*;

const NAMES: [&str; 10] = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"];

impl Spread for u32 {
    fn artist(&self) -> &str {
        NAMES[*self as usize % 3]
    }

    fn album(&self) -> &str {
        ""
    }
}

impl Identity for u32 {
    type Id<'a> = u32;

    fn id(&self) -> u32 {
        *self
    }
}

/// An artist and an album, by index into `NAMES`.
impl Spread for (usize, usize) {
    fn artist(&self) -> &str {
        NAMES[self.0]
    }

    fn album(&self) -> &str {
        NAMES[self.1]
    }
}

fn neighbours(
    order: &[(usize, usize)],
    same: impl Fn(&(usize, usize), &(usize, usize)) -> bool,
) -> usize {
    order.windows(2).filter(|w| same(&w[0], &w[1])).count()
}

/// Ten artists of uneven sizes, none much more than a fifth, each across three albums.
fn library() -> Vec<(usize, usize)> {
    [60, 47, 41, 33, 29, 23, 19, 13, 11, 7]
        .into_iter()
        .enumerate()
        .flat_map(|(artist, n)| (0..n).map(move |i| (artist, i % 3)))
        .collect()
}

#[test]
fn shuffle_spreads_artists_and_albums() {
    let songs = library();
    let n = songs.len() as f64;
    let mut by_artist = [0usize; 10];
    songs.iter().for_each(|s| by_artist[s.0] += 1);
    // What a plain shuffle averages: (n - 1) times the chance two songs share an artist.
    let plain: f64 = (n - 1.0)
        * by_artist
            .iter()
            .map(|&k| (k as f64 / n).powi(2))
            .sum::<f64>();
    let (mut artists, mut albums) = (0, 0);
    for seed in 0..20 {
        let mut q = Queue::with_seed(seed);
        q.set(songs.clone(), 0, true);
        let order: Vec<_> = q.items().copied().collect();
        artists += neighbours(&order[1..], |a, b| a.0 == b.0);
        for artist in 0..10 {
            let own: Vec<_> = order.iter().copied().filter(|s| s.0 == artist).collect();
            albums += neighbours(&own, |a, b| a.1 == b.1);
        }
    }
    assert!(
        artists as f64 * 10.0 < plain * 20.0,
        "{artists} same-artist neighbours, where a plain shuffle averages {}",
        plain * 20.0
    );
    // A plain shuffle puts two of an artist's songs from one album together a third of the time.
    let plain_albums = (songs.len() - 10) as f64 / 3.0 * 20.0;
    assert!(
        albums as f64 * 5.0 < plain_albums,
        "{albums} same-album neighbours, where a plain shuffle averages {plain_albums}"
    );
}

#[test]
fn spreading_keeps_the_current_and_restores_the_order() {
    let songs = library();
    let mut q = Queue::with_seed(3);
    q.set(songs.clone(), 0, false);
    q.jump(40);
    q.set_shuffle(true);
    let order: Vec<_> = q.items().copied().collect();
    assert_eq!(&order[..41], &songs[..41], "what has played stays put");
    let mut sorted = order.clone();
    sorted.sort();
    let mut all = songs.clone();
    all.sort();
    assert_eq!(sorted, all, "nothing lost or doubled");
    q.advance(false);
    let playing = *q.current().unwrap();
    q.set_shuffle(false);
    assert_eq!(q.items().copied().collect::<Vec<_>>(), songs);
    assert_eq!(q.current(), Some(&playing));
}

#[test]
fn a_playlist_arriving_in_pages_is_spread_too() {
    let songs = library();
    let mut same = 0;
    for seed in 0..20 {
        let mut q = Queue::with_seed(seed);
        q.set(songs[..100].to_vec(), 0, true);
        for page in songs[100..].chunks(100) {
            q.extend(page.iter().copied());
        }
        let order: Vec<_> = q.items().copied().collect();
        same += neighbours(&order, |a, b| a.0 == b.0);
    }
    // A plain shuffle of these averages about 37 per queue.
    assert!(same < 20 * 12, "{same} same-artist neighbours in 20 queues");
}

#[test]
fn extending_an_empty_shuffled_queue_starts_on_the_first() {
    for seed in 0..20 {
        let mut q = Queue::with_seed(seed);
        q.set(Vec::new(), 0, true);
        q.extend(0..10u32);
        assert_eq!(q.current_index(), Some(0), "seed {seed}");
        assert_eq!(q.current(), Some(&0), "seed {seed}");
        let mut sorted = items(&q);
        sorted.sort();
        assert_eq!(sorted, (0..10).collect::<Vec<_>>());
    }
}

#[test]
fn shuffle_is_the_same_for_the_same_seed() {
    let shuffled = || {
        let mut q = Queue::with_seed(7);
        q.set(library(), 3, true);
        q.extend((0..50).map(|i| (i % 10, 0)));
        q.items().copied().collect::<Vec<_>>()
    };
    assert_eq!(shuffled(), shuffled());
}

fn queue(n: u32) -> Queue<u32> {
    let mut q = Queue::with_seed(42);
    q.set((0..n).collect(), 0, false);
    q
}

fn items(q: &Queue<u32>) -> Vec<u32> {
    q.items().copied().collect()
}

#[test]
fn advances_and_stops_at_end() {
    let mut q = queue(3);
    assert_eq!(q.advance(false), Some(&1));
    assert_eq!(q.advance(false), Some(&2));
    assert_eq!(q.advance(false), None);
    assert_eq!(q.current(), Some(&2));
}

#[test]
fn repeat_modes() {
    let mut q = queue(2);
    q.repeat = Repeat::All;
    q.advance(false);
    assert_eq!(q.advance(false), Some(&0));

    q.repeat = Repeat::One;
    assert_eq!(q.advance(false), Some(&0));
    assert_eq!(q.advance(true), Some(&1), "skipping leaves repeat-one");
}

#[test]
fn back_wraps_only_with_repeat_all() {
    let mut q = queue(3);
    assert_eq!(q.back(), Some(&0));
    q.repeat = Repeat::All;
    assert_eq!(q.back(), Some(&2));
}

#[test]
fn replaces_in_place_through_shuffle() {
    let mut q = queue(10);
    q.jump(2);
    q.set_shuffle(true);
    let revision = q.revision();
    let at = q.items().position(|&i| i == 7).unwrap();
    assert_eq!(q.replace(|&i| i == 7, &70), [at]);
    assert_eq!(q.revision(), revision, "nothing moved");
    assert_eq!(q.current(), Some(&2));
    assert!(q.replace(|&i| i == 99, &0).is_empty(), "nothing to replace");

    q.set_shuffle(false);
    assert_eq!(items(&q), [0, 1, 2, 3, 4, 5, 6, 70, 8, 9]);
}

#[test]
fn adding_while_shuffled_keeps_the_upcoming_order() {
    let mut q = queue(20);
    q.set_shuffle(true);
    let before: Vec<u32> = items(&q)[1..].to_vec();
    q.extend(20..40);
    let kept: Vec<u32> = items(&q)[1..].iter().copied().filter(|&t| t < 20).collect();
    assert_eq!(kept, before);
}

#[test]
fn shuffle_keeps_current_and_restores_order() {
    let mut q = queue(20);
    q.jump(5);
    q.set_shuffle(true);
    let shuffled = items(&q);
    assert_eq!(&shuffled[..6], &[0, 1, 2, 3, 4, 5]);
    assert_ne!(shuffled, (0..20).collect::<Vec<_>>());
    let mut sorted = shuffled.clone();
    sorted.sort();
    assert_eq!(sorted, (0..20).collect::<Vec<_>>());

    q.advance(false);
    let playing = *q.current().unwrap();
    q.set_shuffle(false);
    assert_eq!(items(&q), (0..20).collect::<Vec<_>>());
    assert_eq!(q.current(), Some(&playing));
}

#[test]
fn a_shuffled_start_part_way_through_plays_every_track() {
    let mut q = Queue::with_seed(42);
    q.set((0..20).collect(), 10, true);
    let mut heard = vec![*q.current().unwrap()];
    while let Some(&t) = q.advance(false) {
        heard.push(t);
    }
    assert_eq!(heard[0], 10);
    heard.sort();
    assert_eq!(heard, (0..20).collect::<Vec<_>>());
    q.set_shuffle(false);
    assert_eq!(items(&q), (0..20).collect::<Vec<_>>());
}

#[test]
fn tracks_added_while_shuffled_mix_in_and_go_last_unshuffled() {
    let mut q = queue(10);
    q.set_shuffle(true);
    q.advance(false);
    q.advance(false);
    let played = items(&q)[..3].to_vec();
    q.extend(10..20);
    let order = items(&q);
    assert_eq!(&order[..3], played, "what has played stays put");
    assert!(
        order[3..10].iter().any(|&t| t >= 10),
        "mixed in among those still to play"
    );
    let mut sorted = order.clone();
    sorted.sort();
    assert_eq!(sorted, (0..20).collect::<Vec<_>>());
    q.set_shuffle(false);
    assert_eq!(items(&q), (0..20).collect::<Vec<_>>());
}

#[test]
fn tracks_added_while_shuffled_go_behind_one_played_next() {
    let mut q = queue(10);
    q.set_shuffle(true);
    q.play_next(99);
    q.extend(10..400);
    assert_eq!(q.peek_next(), Some(&99));
}

#[test]
fn unshuffle_keeps_tracks_added_while_shuffled_behind_their_neighbour() {
    let mut q = queue(5);
    q.set_shuffle(true);
    q.push(99);
    q.set_shuffle(false);
    assert_eq!(items(&q), [0, 99, 1, 2, 3, 4], "stays behind the current");

    let mut q = queue(5);
    q.jump(2);
    q.set_shuffle(true);
    q.play_next(99);
    q.advance(false);
    assert_eq!(q.current(), Some(&99));
    q.set_shuffle(false);
    assert_eq!(items(&q), [0, 1, 2, 99, 3, 4]);
    assert_eq!(
        q.current(),
        Some(&99),
        "the playing track stays where it is"
    );
    assert_eq!(q.advance(false), Some(&3));
}

#[test]
fn recommendations_go_after_the_current_track_only() {
    let mut q = queue(4);
    q.jump(1);
    let revision = q.revision();
    q.insert_recommended(1, 50);
    q.insert_recommended(0, 50);
    assert_eq!(items(&q), [0, 1, 2, 3], "never at or before the current");
    assert_eq!(q.revision(), revision);
    q.insert_recommended(2, 50);
    q.insert_recommended(5, 51);
    assert_eq!(items(&q), [0, 1, 50, 2, 3, 51]);
    assert_eq!(q.current(), Some(&1));
    assert!(q.is_recommended(2) && q.is_recommended(5));
    assert!(!q.is_recommended(1));
    assert_eq!(q.recommended().collect::<Vec<_>>(), [2, 5]);
    assert_ne!(q.revision(), revision);
}

#[test]
fn removing_recommendations_restores_the_users_order() {
    let mut q = queue(6);
    q.jump(1);
    q.set_shuffle(true);
    let shuffled = items(&q);
    q.insert_recommended(2, 50);
    q.insert_recommended(5, 51);
    q.advance(false);
    q.advance(false);
    assert_eq!(q.current(), Some(&shuffled[2]));
    let revision = q.revision();
    assert!(q.remove_recommended());
    assert_eq!(items(&q), shuffled, "the user's shuffled order is back");
    assert_eq!(
        q.current(),
        Some(&shuffled[2]),
        "the index moved with the track"
    );
    assert_ne!(q.revision(), revision);
    assert!(!q.remove_recommended(), "nothing left to remove");

    q.set_shuffle(false);
    assert_eq!(items(&q), [0, 1, 2, 3, 4, 5]);
}

#[test]
fn a_playing_recommendation_is_kept() {
    let mut q = queue(3);
    q.insert_recommended(1, 50);
    q.insert_recommended(3, 51);
    q.advance(false);
    assert_eq!(q.current(), Some(&50));
    assert!(q.remove_recommended());
    assert_eq!(items(&q), [0, 50, 1, 2]);
    assert_eq!(q.current(), Some(&50));
    assert!(q.is_recommended(1), "still marked as one");
}

#[test]
fn moves_entries_and_the_current_index_follows() {
    let mut q = queue(6);
    q.jump(2);
    let revision = q.revision();
    assert!(q.move_to(4, 1), "a later entry to before the current");
    assert_eq!(items(&q), [0, 4, 1, 2, 3, 5]);
    assert_eq!(q.current(), Some(&2));
    assert_eq!(q.current_index(), Some(3));
    assert_ne!(q.revision(), revision);

    assert!(q.move_to(0, 5), "an earlier entry to after the current");
    assert_eq!(items(&q), [4, 1, 2, 3, 5, 0]);
    assert_eq!(q.current_index(), Some(2));

    assert!(q.move_to(2, 0), "the current track itself");
    assert_eq!(items(&q), [2, 4, 1, 3, 5, 0]);
    assert_eq!(q.current_index(), Some(0));
    assert_eq!(q.current(), Some(&2));

    let revision = q.revision();
    assert!(!q.move_to(1, 1));
    assert!(!q.move_to(1, 9));
    assert_eq!(q.revision(), revision, "nothing to move changes nothing");
}

#[test]
fn moving_while_shuffled_restores_the_original_order() {
    let mut q = queue(8);
    q.jump(1);
    q.set_shuffle(true);
    q.move_to(7, 3);
    q.move_to(3, 6);
    q.advance(false);
    let playing = *q.current().unwrap();
    q.set_shuffle(false);
    assert_eq!(items(&q), (0..8).collect::<Vec<_>>());
    assert_eq!(q.current(), Some(&playing));
}

#[test]
fn removes_many_but_never_the_current() {
    let mut q = queue(7);
    q.jump(3);
    assert!(q.remove_many([5, 0, 3, 1, 99, 5]).indices().eq([0, 1, 5]));
    assert_eq!(items(&q), [2, 3, 4, 6]);
    assert_eq!(q.current(), Some(&3));
    assert_eq!(q.current_index(), Some(1));
    let revision = q.revision();
    assert!(q.remove_many([1]).is_empty(), "only the current: nothing");
    assert_eq!(q.revision(), revision);
}

#[test]
fn puts_back_removals_exactly_while_untouched() {
    let mut q = queue(8);
    q.jump(1);
    q.set_shuffle(true);
    q.play_next(9);
    let (before, order) = (items(&q), q.unshuffled.clone());
    let taken = q.remove_many([0, 2, 5, 7]);
    // A song ending meanwhile changes no revision, and stays current.
    q.advance(false);
    let playing = *q.current().unwrap();
    assert!(q.put_back(taken));
    assert_eq!(items(&q), before);
    assert_eq!(q.unshuffled, order);
    assert_eq!(q.current(), Some(&playing));
    assert!(q.is_queued(2), "flags come back with the entry");

    // Anything put in since refuses it, leaving the queue alone.
    let taken = q.remove_many([0]);
    q.push(42);
    let after = items(&q);
    assert!(!q.put_back(taken));
    assert_eq!(items(&q), after);
}

#[test]
fn puts_back_a_cleared_queue() {
    let mut q = queue(6);
    q.jump(2);
    let revision = q.revision();
    let taken = q.clear_upcoming().unwrap();
    assert!(taken.indices().eq(3..6));
    assert!(q.clear_upcoming().is_none(), "nothing left to clear");
    assert!(q.put_back(taken));
    assert_eq!(items(&q), [0, 1, 2, 3, 4, 5]);
    assert_eq!(q.current_index(), Some(2));
    assert!(
        q.revision() > revision + 1,
        "never back to an older revision"
    );
}

#[test]
fn plays_a_selection_next_in_queue_order() {
    let mut q = queue(8);
    q.jump(3);
    assert!(q.play_next_many([6, 1, 3, 7]));
    assert_eq!(items(&q), [0, 2, 3, 1, 6, 7, 4, 5]);
    assert_eq!(q.current(), Some(&3));
    assert_eq!(q.current_index(), Some(2));
    assert_eq!(q.peek_next(), Some(&1));

    let revision = q.revision();
    assert!(!q.play_next_many([3, 4, 5]), "already next, in that order");
    assert!(!q.play_next_many([2]), "the current track never moves");
    assert!(!q.play_next_many([]));
    assert_eq!(q.revision(), revision);
}

#[test]
fn plays_a_selection_next_through_shuffle() {
    let mut q = queue(10);
    q.jump(4);
    q.set_shuffle(true);
    let shuffled = items(&q);
    assert!(q.play_next_many([8, 9]));
    assert_eq!(q.peek_next(), Some(&shuffled[8]));
    q.set_shuffle(false);
    let picked = [shuffled[8], shuffled[9]];
    let mut expected = vec![0, 1, 2, 3, 4];
    expected.extend(picked);
    expected.extend((5..10).filter(|i| !picked.contains(i)));
    assert_eq!(items(&q), expected, "picked, they stay next");
    assert_eq!(q.current(), Some(&4));
}

#[test]
fn a_shuffled_selection_played_next_keeps_its_order_and_loses_its_picks() {
    let mut q = queue(12);
    q.jump(2);
    q.set_shuffle(true);
    q.insert_recommended(4, 50);
    let shuffled = items(&q);
    let rows = [11, 4, 7, 9];
    let picked: Vec<u32> = [4, 7, 9, 11].iter().map(|&i| shuffled[i]).collect();
    assert!(q.play_next_many(rows));
    assert_eq!(&items(&q)[3..7], picked, "in queue order, right after");
    assert_eq!(q.queued().collect::<Vec<_>>(), [3, 4, 5, 6]);
    assert!(q.recommended().next().is_none(), "chosen now, not a pick");
    q.set_shuffle(false);
    let mut expected = vec![0, 1, 2];
    expected.extend(&picked);
    expected.extend((3..12).filter(|i| !picked.contains(i)));
    assert_eq!(items(&q), expected, "they stay next unshuffled");
}

#[test]
fn marks_restored_recommendations_and_queued() {
    let mut q = queue(4);
    q.mark_recommended([1, 3, 9]);
    q.mark_queued([0, 2, 9]);
    assert_eq!(q.queued().collect::<Vec<_>>(), [2], "never the current");
    assert_eq!(q.recommended().collect::<Vec<_>>(), [1, 3]);
    assert_eq!(
        q.entries()
            .filter(|(_, r)| *r)
            .map(|(i, _)| *i)
            .collect::<Vec<_>>(),
        [1, 3]
    );
}

#[test]
fn play_next_and_remove() {
    let mut q = queue(3);
    q.play_next(7);
    assert_eq!(items(&q), [0, 7, 1, 2]);
    q.jump(2);
    assert!(q.remove_many([0]).indices().eq([0]));
    assert_eq!(q.current(), Some(&1));
    assert!(
        q.remove_many([q.current_index().unwrap()]).is_empty(),
        "cannot remove the current track"
    );
}

#[test]
fn empty_queue_starts_with_first_push() {
    let mut q: Queue<u32> = Queue::with_seed(1);
    assert_eq!(q.advance(false), None);
    q.push(4);
    assert_eq!(q.current(), Some(&4));
}

#[test]
fn revision_tracks_changes_to_entries_only() {
    let mut q = queue(3);
    let r = q.revision();
    q.advance(false);
    q.jump(0);
    q.back();
    assert_eq!(q.revision(), r, "moving through the queue changes nothing");
    q.push(9);
    assert_ne!(q.revision(), r);
    let r = q.revision();
    q.set_shuffle(true);
    assert_ne!(q.revision(), r);
}

#[test]
fn peeks_the_skip_and_finds_entries_by_uid() {
    let mut q = queue(2);
    q.jump(1);
    assert_eq!(q.peek_skip(), None, "the queue's end");
    q.repeat = Repeat::One;
    assert_eq!(q.peek_next(), Some(&1));
    assert_eq!(q.peek_skip(), Some(&0), "past a repeat of it");
    let mut lone = queue(1);
    lone.repeat = Repeat::All;
    assert_eq!(lone.peek_skip(), Some(&0), "itself, which a skip stops on");

    // Autoplay's radio, then a song the user queued and a pick among the radio.
    let first = lone.uid_mark();
    lone.extend([10, 11]);
    let radio = first..lone.uid_mark();
    lone.push(20);
    lone.insert_recommended(2, 30);
    assert_eq!(items(&lone), [0, 20, 30, 10, 11]);
    assert_eq!(lone.added(&radio), [2, 3, 4]);
    let playing = lone.current_uid().unwrap();
    lone.move_to(0, 4);
    assert_eq!(lone.find_uid(playing), Some(4), "followed as it moves");
}

#[test]
fn queued_songs_stay_next_and_outlive_a_new_list() {
    let mut q = queue(5);
    q.jump(1);
    q.push(10);
    q.push(11);
    q.play_next(12);
    assert_eq!(items(&q), [0, 1, 12, 10, 11, 2, 3, 4]);
    assert_eq!(q.queued_end(), 5);
    q.set_shuffle(true);
    assert_eq!(&items(&q)[2..5], [12, 10, 11], "shuffling leaves them be");
    q.extend(20..40);
    assert_eq!(&items(&q)[2..5], [12, 10, 11], "so does a batch");
    q.advance(false);
    assert!(!q.is_queued(q.current_index().unwrap()));
    q.set((50..53).collect(), 1, true);
    assert_eq!(q.current(), Some(&51));
    assert_eq!(&items(&q)[1..3], [10, 11], "the one heard is let go");
    q.set_shuffle(false);
    assert_eq!(items(&q), [50, 51, 10, 11, 52]);
}

#[test]
fn playing_next_ones_already_next_queues_them() {
    let mut q = queue(5);
    assert!(q.play_next_many([1]), "nothing moves but the pick counts");
    assert_eq!(q.queued().collect::<Vec<_>>(), [1]);
    q.set(vec![7], 0, false);
    assert_eq!(items(&q), [7, 1]);
}

#[test]
fn dragging_into_or_out_of_the_queued_run_queues_or_frees() {
    let mut q = queue(6);
    q.push(10);
    assert!(q.move_to(4, 2), "a list song behind the queued one");
    assert_eq!(items(&q), [0, 10, 3, 1, 2, 4, 5]);
    assert_eq!(q.queued().collect::<Vec<_>>(), [1, 2]);
    assert!(q.move_to(1, 6), "the queued one down into the list");
    assert_eq!(q.queued().collect::<Vec<_>>(), [1]);
}

#[test]
fn shuffling_frees_queued_ones_cut_off_by_going_back() {
    let mut q = queue(5);
    q.enqueue([10, 11], false);
    q.advance(false);
    q.back();
    assert_eq!(
        q.queued().collect::<Vec<_>>(),
        [2],
        "the one heard left the run"
    );
    q.set_shuffle(true);
    assert!(q.queued().next().is_none());
    q.set(vec![7], 0, false);
    assert_eq!(items(&q), [7]);
}

#[test]
fn a_queued_song_heard_is_not_carried_again() {
    let mut q = queue(3);
    q.play_next(9);
    q.advance(false);
    q.back();
    q.set(vec![7], 0, false);
    assert_eq!(items(&q), [7]);
}

#[test]
fn enqueuing_into_an_empty_queue_starts_the_first_unqueued() {
    let mut q: Queue<u32> = Queue::with_seed(1);
    q.enqueue([10, 11, 12], false);
    assert_eq!(q.current(), Some(&10));
    assert_eq!(q.queued().collect::<Vec<_>>(), [1, 2]);
    q.set(vec![99], 0, false);
    assert_eq!(items(&q), [99, 11, 12]);
}

#[test]
fn clears_upcoming() {
    let mut q = queue(5);
    q.jump(1);
    q.clear_upcoming();
    assert_eq!(items(&q), [0, 1]);
}

#[test]
fn pruning_removals_shrinks_unshuffled_order() {
    let mut q = queue(200);
    q.set_shuffle(true);
    let removed = q.remove_many(1..190);
    assert_eq!(removed.len(), 189);
    let order = q.unshuffled.as_ref().unwrap();
    assert_eq!(order.len(), q.len());
    assert!(order.capacity() <= 64);

    // Clearing upcoming prunes and shrinks `unshuffled` down to the remaining prefix.
    let mut q = queue(200);
    q.jump(3);
    q.set_shuffle(true);
    q.clear_upcoming();
    let order = q.unshuffled.as_ref().unwrap();
    assert_eq!(order.len(), 4);
    assert!(order.capacity() <= 64);
    q.set_shuffle(false);
    assert_eq!(items(&q), [0, 1, 2, 3]);

    // Removing recommendations also prunes any of them recorded in `unshuffled`.
    let mut q = queue(100);
    q.mark_recommended(1..95);
    q.set_shuffle(true);
    assert!(q.remove_recommended());
    let order = q.unshuffled.as_ref().unwrap();
    assert_eq!(order.len(), q.len());
    assert!(order.capacity() <= 64);
}

#[test]
fn add_to_queue_leaves_out_songs_already_waiting() {
    let mut q = queue(3);
    assert_eq!(q.enqueue_unique([1, 4, 4], false), (1..2, false));
    assert_eq!(items(&q), [0, 4, 1, 2]);
    assert_eq!(q.queued().collect::<Vec<_>>(), [1]);

    // skips everything without bumping revision when every song is already waiting
    let revision = q.revision();
    assert_eq!(q.enqueue_unique([4, 2, 1], false), (0..0, false));
    assert_eq!(items(&q), [0, 4, 1, 2]);
    assert_eq!(q.revision(), revision);
}

#[test]
fn play_next_moves_waiting_song_up() {
    let mut q = queue(3);
    assert_eq!(q.enqueue_unique([2], true), (1..2, true));
    assert_eq!(items(&q), [0, 2, 1]);
    assert_eq!(q.queued().collect::<Vec<_>>(), [1]);
    assert_eq!(q.current_index(), Some(0));
}

#[test]
fn playing_song_is_not_waiting() {
    let mut q = queue(2);
    assert_eq!(q.enqueue_unique([0], false), (1..2, false));
    assert_eq!(items(&q), [0, 0, 1]);

    // played history before the current track is not treated as waiting either
    let mut q = queue(3);
    q.jump(1);
    assert_eq!(q.enqueue_unique([0, 1], false), (2..4, false));
    assert_eq!(items(&q), [0, 1, 0, 1, 2]);

    let mut q = queue(3);
    q.jump(1);
    assert_eq!(q.enqueue_unique([0, 1], true), (2..4, false));
    assert_eq!(items(&q), [0, 1, 0, 1, 2]);
}

#[test]
fn play_next_removes_multiple_waiting_duplicates() {
    let mut q = Queue::with_seed(42);
    q.set(vec![2, 0, 2, 1, 2, 3, 1], 1, false);
    assert_eq!(q.enqueue_unique([2, 1, 2], true), (2..4, true));
    assert_eq!(items(&q), [2, 0, 2, 1, 3]);
    assert_eq!(q.current_index(), Some(1));
    assert_eq!(q.current(), Some(&0));
    assert_eq!(q.queued().collect::<Vec<_>>(), [2, 3]);
}

#[test]
fn play_next_unique_preserves_unshuffle_anchor() {
    let mut q = queue(8);
    q.jump(2);
    q.set_shuffle(true);
    let moved = items(&q)[6];
    assert_eq!(q.enqueue_unique([moved], true), (3..4, true));
    assert_eq!(q.peek_next(), Some(&moved));
    assert_eq!(q.queued().collect::<Vec<_>>(), [3]);

    q.set_shuffle(false);
    let mut expected = vec![0, 1, 2, moved];
    expected.extend((3..8).filter(|&i| i != moved));
    assert_eq!(items(&q), expected);
    assert_eq!(q.current(), Some(&2));
}

#[test]
fn empty_queue_deduplicates_incoming_batch() {
    let mut q: Queue<u32> = Queue::with_seed(1);
    assert_eq!(q.enqueue_unique([], false), (0..0, false));
    assert_eq!(q.revision(), 0);

    assert_eq!(q.enqueue_unique([5, 6, 5, 7, 6], false), (0..3, false));
    assert_eq!(items(&q), [5, 6, 7]);
    assert_eq!(q.current(), Some(&5));
    assert_eq!(q.current_index(), Some(0));
    assert_eq!(q.queued().collect::<Vec<_>>(), [1, 2]);

    let mut q: Queue<u32> = Queue::with_seed(1);
    assert_eq!(q.enqueue_unique([8, 8, 9], true), (0..2, false));
    assert_eq!(items(&q), [8, 9]);
    assert_eq!(q.current(), Some(&8));
    assert_eq!(q.queued().collect::<Vec<_>>(), [1]);
}

#[test]
fn tap_keeps_queue_with_avoid_duplicates_moves_and_clears_queued_flag() {
    let mut q = queue(5);
    q.push(10);
    // queue is [0, 10, 1, 2, 3, 4] with 0 playing and 10 queued
    let current = q.current_index().unwrap();
    assert_eq!(
        q.enqueue_unique([3], true),
        (current + 1..current + 2, true)
    );
    assert_eq!(q.jump(current + 1), Some(&3));
    assert_eq!(items(&q), [0, 3, 10, 1, 2, 4]);
    assert_eq!(q.current_index(), Some(1));
    assert!(!q.is_queued(1));
    assert_eq!(q.queued().collect::<Vec<_>>(), [2]);
    // starting a fresh list carries the untouched queued song, not the jumped-to one
    q.set(vec![99], 0, false);
    assert_eq!(items(&q), [99, 10]);
}

#[test]
fn entries_after_keep_their_uids_through_moves() {
    let mut q = queue(4);
    let uids: Vec<u64> = q.entries.iter().map(|e| e.uid).collect();
    let after = |q: &Queue<u32>, i| -> Vec<(u64, u32)> {
        q.entries_after_with_uid(i).map(|(u, &t)| (u, t)).collect()
    };
    assert_eq!(after(&q, 1), [(uids[2], 2), (uids[3], 3)]);
    assert!(q.move_to(3, 1));
    assert_eq!(after(&q, 0), [(uids[3], 3), (uids[1], 1), (uids[2], 2)]);
    assert!(after(&q, 3).is_empty());
    assert!(after(&q, usize::MAX).is_empty());
}

#[test]
fn enqueue_unique_deduplicates_tracks_by_borrowed_id() {
    let track = |id: &str| crate::api::Track {
        id: id.into(),
        ..Default::default()
    };
    let mut q = Queue::with_seed(1);
    q.set(vec![track("a"), track("b"), track("c")], 0, false);
    assert_eq!(
        q.enqueue_unique([track("b"), track("d"), track("d")], false),
        (1..2, false)
    );
    assert_eq!(q.enqueue_unique([track("c")], true), (1..2, true));
    let ids: Vec<&str> = q.items().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["a", "c", "d", "b"]);
}

#[test]
fn next_matching_goes_round_only_on_repeat_and_never_to_the_current() {
    let mut q: Queue<u32> = Queue::with_seed(1);
    q.set(vec![0, 1, 2, 3, 4], 2, false);
    assert_eq!(q.next_matching(|&n| n % 2 == 0), Some(4));
    assert_eq!(q.next_matching(|&n| n < 2), None, "no wrap with repeat off");
    assert_eq!(q.next_matching(|&n| n == 2), None, "never the current");
    q.repeat = Repeat::All;
    assert_eq!(q.next_matching(|&n| n < 2), Some(0));
    assert_eq!(q.next_matching(|&n| n == 2), None);
    q.repeat = Repeat::One;
    assert_eq!(q.next_matching(|&n| n == 1), Some(1));
    assert_eq!(Queue::<u32>::with_seed(1).next_matching(|_| true), None);
}
