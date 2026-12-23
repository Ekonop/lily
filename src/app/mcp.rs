//! The app's side of the MCP bridge: a timer on the UI thread answers the
//! tool calls the socket listener queued (`crate::mcp`).

use std::{rc::Rc, time::Duration};

use slint::{Timer, TimerMode};

use super::App;
use crate::{
    api::{Route, SearchKind, Section, Track},
    mcp::{Reply, Request},
};

type Sender = tokio::sync::oneshot::Sender<Reply>;

impl App {
    /// Starts the MCP socket listener and the UI-thread pump that answers it.
    pub(super) fn attach_mcp(self: &Rc<Self>) {
        crate::mcp::start_listener();
        let weak = Rc::downgrade(self);
        let pump = Timer::default();
        pump.start(TimerMode::Repeated, Duration::from_millis(40), move || {
            while let Some((request, reply)) = crate::mcp::next_request() {
                match weak.upgrade() {
                    Some(app) => app.handle_mcp(request, reply),
                    None => {
                        let _ = reply.send(Reply::err("Lily is not running"));
                    }
                }
            }
        });
        *self.mcp_pump.borrow_mut() = Some(pump);
    }

    fn handle_mcp(self: &Rc<Self>, request: Request, reply: Sender) {
        let text = |name: &str| {
            request
                .args
                .get(name)
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        match request.tool.as_str() {
            "lily_status" => {
                let _ = reply.send(self.mcp_status());
            }
            "lily_pause" => {
                self.set_paused(true);
                let _ = reply.send(Reply::ok("Paused"));
            }
            "lily_resume" => {
                self.set_paused(false);
                let _ = reply.send(Reply::ok("Playing"));
            }
            "lily_next" => {
                self.skip();
                let _ = reply.send(Reply::ok("Skipped to the next song"));
            }
            "lily_previous" => {
                self.previous();
                let _ = reply.send(Reply::ok("Went to the previous song"));
            }
            "lily_seek" => {
                let Some(seconds) = request.args.get("seconds").and_then(|v| v.as_f64()) else {
                    let _ = reply.send(Reply::err("lily_seek needs a 'seconds' number"));
                    return;
                };
                let seconds = seconds.max(0.0);
                self.seek_to(seconds);
                let _ = reply.send(Reply::ok(format!(
                    "Seeked to {}s",
                    seconds.round()
                )));
            }
            "lily_volume" => {
                let Some(level) = request.args.get("level").and_then(|v| v.as_f64()) else {
                    let _ = reply.send(Reply::err("lily_volume needs a 'level' from 0 to 100"));
                    return;
                };
                let volume = (level / 100.0).clamp(0.0, 1.0);
                self.set_volume(volume as f32, true);
                let _ = reply.send(Reply::ok(format!(
                    "Volume set to {}%",
                    (volume * 100.0).round()
                )));
            }
            "lily_search" => {
                let query = text("query");
                if query.is_empty() {
                    let _ = reply.send(Reply::err("lily_search needs a 'query'"));
                    return;
                }
                let limit = request
                    .args
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map_or(5, |n| n.clamp(1, 20) as usize);
                self.mcp_search(query, reply, move |_app, tracks, reply| {
                    if tracks.is_empty() {
                        let _ = reply.send(Reply::ok("No songs found"));
                        return;
                    }
                    let mut out = String::new();
                    for (index, track) in tracks.iter().take(limit).enumerate() {
                        let length = track
                            .duration
                            .map(|d| format!(" ({})", clock(d)))
                            .unwrap_or_default();
                        out.push_str(&format!(
                            "{}. {} — {} [{}]{}",
                            index + 1,
                            track.title,
                            track.artist_names(),
                            track.id,
                            length
                        ));
                        out.push('\n');
                    }
                    let _ = reply.send(Reply::ok(out.trim_end().to_owned()));
                });
            }
            "lily_play" => {
                let query = text("query");
                if query.is_empty() {
                    let _ = reply.send(Reply::err("lily_play needs a 'query'"));
                    return;
                }
                if let Some(link) = crate::launch::Link::parse(&query) {
                    match link {
                        crate::launch::Link::Song(id, start) => {
                            self.play_song(id, start);
                            let _ = reply.send(Reply::ok("Started playing that song"));
                        }
                        crate::launch::Link::Page(_) => {
                            let _ = reply.send(Reply::err(
                                "that link is an album, playlist or artist; pass a song name or song link instead",
                            ));
                        }
                    }
                    return;
                }
                if crate::api::is_video_id(&query) {
                    self.play_song(query, 0);
                    let _ = reply.send(Reply::ok("Started playing that song"));
                    return;
                }
                let ask = query.clone();
                self.mcp_search(query, reply, move |app, tracks, reply| match tracks.first() {
                    Some(track) => {
                        let title = format!("{} — {}", track.title, track.artist_names());
                        app.play_tracks(vec![track.clone()], false);
                        let _ = reply.send(Reply::ok(format!("Now playing {title}")));
                    }
                    None => {
                        let _ = reply.send(Reply::err(format!("No song found for \"{ask}\"")));
                    }
                });
            }
            "lily_queue" => {
                let query = text("query");
                if query.is_empty() {
                    let _ = reply.send(Reply::err("lily_queue needs a 'query'"));
                    return;
                }
                let next = request
                    .args
                    .get("next")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if let Some(crate::launch::Link::Song(id, _)) = crate::launch::Link::parse(&query) {
                    self.mcp_queue_known(
                        Track {
                            id,
                            ..Default::default()
                        },
                        next,
                        reply,
                    );
                    return;
                }
                let ask = query.clone();
                self.mcp_search(query, reply, move |app, tracks, reply| match tracks.first() {
                    Some(track) => {
                        let title = format!("{} — {}", track.title, track.artist_names());
                        app.enqueue_tracks(vec![track.clone()], next);
                        let _ = reply.send(Reply::ok(if next {
                            format!("{title} plays next")
                        } else {
                            format!("Added {title} to the queue")
                        }));
                    }
                    None => {
                        let _ = reply.send(Reply::err(format!("No song found for \"{ask}\"")));
                    }
                });
            }
            other => {
                let _ = reply.send(Reply::err(format!("unknown tool {other}")));
            }
        }
    }

    fn mcp_status(&self) -> Reply {
        let state = self.state.borrow();
        let paused = self.is_paused();
        let position = self.player.position();
        let volume = (state.settings.volume * 100.0).round() as i32;
        let queued = state.queue.len();
        match state.queue.current() {
            Some(track) => Reply::ok(format!(
                "{} — {} [{}]\n{} at {} / {} · volume {}% · {} in queue",
                track.title,
                track.artist_names(),
                track.id,
                if paused { "Paused" } else { "Playing" },
                clock(position.max(0.0) as u32),
                clock(track.duration.unwrap_or(0)),
                volume,
                queued
            )),
            None => Reply::ok(format!(
                "Nothing playing · volume {}% · {} in queue",
                volume, queued
            )),
        }
    }

    /// Searches YouTube Music for songs and hands the list to `then` on the
    /// UI thread. The error goes to `reply`.
    fn mcp_search(
        self: &Rc<Self>,
        query: String,
        reply: Sender,
        then: impl FnOnce(&Rc<App>, &[Track], Sender) + 'static,
    ) {
        let api = self.api.clone();
        let signed_in = self.state.borrow().signed_in;
        self.spawn(
            async move {
                api.page(&Route::Search(query, Some(SearchKind::Songs)), signed_in)
                    .await
            },
            move |app, result| match result {
                Ok(page) => {
                    let tracks: Vec<Track> = page
                        .sections
                        .iter()
                        .filter_map(|section| match section {
                            Section::Tracks { tracks, .. } => Some(tracks.clone()),
                            Section::Cards { .. } => None,
                        })
                        .flatten()
                        .collect();
                    then(app, &tracks, reply);
                }
                Err(e) => {
                    let _ = reply.send(Reply::err(format!("Search failed: {e}")));
                }
            },
        );
    }

    /// Queues a song whose id is already known, asking YouTube Music for its
    /// details through a search of that id.
    fn mcp_queue_known(self: &Rc<Self>, track: Track, next: bool, reply: Sender) {
        let id = track.id;
        self.mcp_search(id.clone(), reply, move |app, tracks, reply| {
            let found = tracks
                .iter()
                .find(|track| track.id == id)
                .cloned()
                .unwrap_or_else(|| Track {
                    id,
                    ..Default::default()
                });
            let title = if found.title.is_empty() {
                found.id.clone()
            } else {
                format!("{} — {}", found.title, found.artist_names())
            };
            app.enqueue_tracks(vec![found], next);
            let _ = reply.send(Reply::ok(if next {
                format!("{title} plays next")
            } else {
                format!("Added {title} to the queue")
            }));
        });
    }
}

fn clock(seconds: u32) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}
