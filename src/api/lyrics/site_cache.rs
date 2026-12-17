//! Lyrics sites' answers kept a few minutes, one fetch per song at a time.

use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use tokio::sync::watch;

use crate::lru::LruCache;

const CAP: usize = 32;
const TTL: Duration = Duration::from_secs(5 * 60);

struct State<K, V> {
    cache: LruCache<K, (Instant, V)>,
    inflight: HashMap<K, watch::Receiver<Option<V>>>,
}

fn lock<K, V>(state: &Mutex<State<K, V>>) -> MutexGuard<'_, State<K, V>> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Each fetch runs detached, so a caller giving up never cancels it for
/// others waiting on the same key.
pub(super) struct SiteCache<K, V> {
    state: Arc<Mutex<State<K, V>>>,
    /// Whether an answer is kept; failures and stalls are asked again.
    keep: fn(&V) -> bool,
}

/// Takes the key out of the in-flight map should its task end early.
struct Inflight<K: Eq + Hash, V> {
    state: Arc<Mutex<State<K, V>>>,
    key: Option<K>,
}

impl<K: Eq + Hash, V> Drop for Inflight<K, V> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            lock(&self.state).inflight.remove(&key);
        }
    }
}

impl<K, V> SiteCache<K, V>
where
    K: Eq + Hash + Clone + Send + 'static,
    V: Clone + Send + Sync + 'static,
{
    pub(super) fn new(keep: fn(&V) -> bool) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                cache: LruCache::new(CAP),
                inflight: HashMap::new(),
            })),
            keep,
        }
    }

    /// The kept or shared answer, else `fetch`'s; `None` when its task ended without one.
    pub(super) async fn get_or_fetch<F, Fut>(&self, key: K, fetch: F) -> Option<V>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = V> + Send + 'static,
    {
        let mut rx = {
            let mut state = lock(&self.state);
            if let Some(&(at, ref kept)) = state.cache.peek(&key) {
                if at.elapsed() < TTL {
                    let kept = kept.clone();
                    let _ = state.cache.get(&key);
                    return Some(kept);
                }
                state.cache.remove(&key);
            }
            if let Some(rx) = state.inflight.get(&key) {
                rx.clone()
            } else {
                let (tx, rx) = watch::channel(None);
                state.inflight.insert(key.clone(), rx.clone());
                let (shared, keep) = (Arc::clone(&self.state), self.keep);
                let fut = fetch();
                tokio::spawn(async move {
                    let mut guard = Inflight {
                        state: Arc::clone(&shared),
                        key: Some(key),
                    };
                    let answer = fut.await;
                    if let Some(key) = guard.key.take() {
                        let mut state = lock(&shared);
                        state.inflight.remove(&key);
                        if keep(&answer) {
                            state.cache.set(key, (Instant::now(), answer.clone()));
                        }
                    }
                    let _ = tx.send(Some(answer));
                });
                rx
            }
        };
        rx.wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|answer| (*answer).clone())
    }

    /// Drops expired answers and spare capacity while the app is idle.
    pub(super) fn trim(&self) {
        let mut state = lock(&self.state);
        state.cache.retain(|_, (at, _)| at.elapsed() < TTL);
        state.cache.shrink_to_fit();
        state.inflight.shrink_to_fit();
    }
}
