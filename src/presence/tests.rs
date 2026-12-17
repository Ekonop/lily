use super::*;

const NOW_MS: i64 = 1_800_000_000_000;

fn track() -> Track {
    Track {
        video_id: "dQw4w9WgXcQ".into(),
        title: "Never Gonna Give You Up".into(),
        artist: "Rick Astley".into(),
        album: Some("Whenever You Need Somebody".into()),
        artwork_url: Some("https://lh3.googleusercontent.com/abc=w544-h544".into()),
        duration: 213.0,
        position: 30.5,
        paused: false,
    }
}

#[test]
fn clamps_text_to_discord_limits() {
    assert_eq!(clamp_text("  Song  ").as_deref(), Some("Song"));
    assert_eq!(clamp_text("   "), None);
    assert_eq!(clamp_text("A").map(|t| utf16_len(&t)), Some(TEXT_MIN_UNITS));

    let long = "é".repeat(TEXT_MAX_UNITS + 10);
    let clamped = clamp_text(&long).unwrap();
    assert_eq!(utf16_len(&clamped), TEXT_MAX_UNITS);
    assert!(clamped.ends_with(ELLIPSIS));

    let exact = "x".repeat(TEXT_MAX_UNITS);
    assert_eq!(clamp_text(&exact).as_deref(), Some(exact.as_str()));

    // Trailing whitespace before the cut is trimmed before appending the ellipsis.
    let spaced = format!("{}   extra", "a".repeat(TEXT_MAX_UNITS - 2));
    let clamped = clamp_text(&spaced).unwrap();
    assert_eq!(
        clamped,
        format!("{}{ELLIPSIS}", "a".repeat(TEXT_MAX_UNITS - 2))
    );
}

#[test]
fn clamps_astral_text_in_utf16_units() {
    // 100 characters but 200 UTF-16 units, as Discord counts them.
    let fancy = "𝓯".repeat(100);
    let clamped = clamp_text(&fancy).unwrap();
    assert!(utf16_len(&clamped) <= TEXT_MAX_UNITS);
    assert_eq!(clamped, format!("{}{ELLIPSIS}", "𝓯".repeat(63)));

    let exact = "😀".repeat(TEXT_MAX_UNITS / 2);
    assert_eq!(clamp_text(&exact).as_deref(), Some(exact.as_str()));

    // An emoji that would straddle the limit is dropped whole, never split.
    let straddling = format!("{}😀😀", "a".repeat(126));
    assert_eq!(
        clamp_text(&straddling).unwrap(),
        format!("{}{ELLIPSIS}", "a".repeat(126))
    );
}

fn validate_with(track: Track, options: Options) -> Result<Option<Presence>, &'static str> {
    track.validate_with(options, NOW_MS)
}

fn validate(track: Track) -> Result<Presence, &'static str> {
    validate_with(track, Options::default()).map(|p| p.expect("visible presence"))
}

#[test]
fn playing_track_spans_from_position() {
    let presence = validate(track()).unwrap();
    assert_eq!(
        presence.url,
        "https://music.youtube.com/watch?v=dQw4w9WgXcQ"
    );
    assert_eq!(
        presence.span,
        Some((NOW_MS - 30_500, NOW_MS - 30_500 + 213_000))
    );
}

#[test]
fn paused_or_unknown_duration_has_no_span() {
    let paused = validate(Track {
        paused: true,
        ..track()
    })
    .unwrap();
    assert_eq!(paused.span, None);
    let live = validate(Track {
        duration: 0.0,
        position: 900.0,
        ..track()
    })
    .unwrap();
    assert_eq!(live.span, None);
}

#[test]
fn rejects_missing_title_and_allows_missing_artist() {
    assert!(
        validate_with(
            Track {
                title: " ".into(),
                ..track()
            },
            Options::default()
        )
        .is_err()
    );
    let artistless = validate(Track {
        artist: String::new(),
        ..track()
    })
    .unwrap();
    assert_eq!(artistless.artist, None);
    let payload = serde_json::to_value(artistless.activity()).unwrap();
    assert!(payload.get("state").is_none());
}

#[test]
fn rejects_malformed_video_ids() {
    for id in [
        "",
        "dQw4w9WgXc",
        "dQw4w9WgXcQQ",
        "dQw4w9WgX/Q",
        "dQw4w9WgXc&",
        "dQw4w9WgXcé",
    ] {
        assert!(
            validate(Track {
                video_id: id.into(),
                ..track()
            })
            .is_err(),
            "{id}"
        );
    }
    assert!(
        validate(Track {
            video_id: "a-_09AZaz-_".into(),
            ..track()
        })
        .is_ok()
    );
}

#[test]
fn rejects_out_of_range_numbers() {
    for duration in [-1.0, f64::NAN, f64::INFINITY, MAX_DURATION_SECS + 1.0] {
        assert!(
            validate(Track {
                duration,
                ..track()
            })
            .is_err(),
            "{duration}"
        );
    }
    for position in [-0.1, f64::NAN, 213.0 + POSITION_SLACK_SECS + 1.0] {
        assert!(
            validate(Track {
                position,
                ..track()
            })
            .is_err(),
            "{position}"
        );
    }
    assert!(
        validate(Track {
            position: 214.0,
            ..track()
        })
        .is_ok()
    );
}

#[test]
fn keeps_artwork_only_from_youtube_image_hosts() {
    let artwork = |url: &str| {
        validate(Track {
            artwork_url: Some(url.into()),
            ..track()
        })
        .unwrap()
        .artwork_url
    };
    assert!(artwork("https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg").is_some());
    assert!(artwork("https://lh3.googleusercontent.com/abc=w544-h544").is_some());
    assert!(artwork("https://yt3.ggpht.com/abc=s88").is_some());
    assert!(artwork("https://ytimg.com/x.jpg").is_some());

    assert!(artwork("http://i.ytimg.com/x.jpg").is_none());
    assert!(artwork("http://yt3.ggpht.com/abc=s88").is_none());
    assert!(artwork("https://evilytimg.com/x.jpg").is_none());
    assert!(artwork("https://evilggpht.com/x.jpg").is_none());
    assert!(artwork("https://i.ytimg.com.evil.com/x.jpg").is_none());
    assert!(artwork("https://googleusercontent.com.evil.com/x.jpg").is_none());
    assert!(artwork("javascript:alert(1)").is_none());
    assert!(artwork("not a url").is_none());
    let too_long = format!("https://i.ytimg.com/{}", "a".repeat(URL_MAX_CHARS));
    assert!(artwork(&too_long).is_none());
}

#[test]
fn strips_ytimg_query_params_before_length_check() {
    let long_sqp = "a".repeat(260);
    let url = format!(
        "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg?sqp=-oaymwEc{long_sqp}&rs=AOn4CLB"
    );
    assert!(url.len() > URL_MAX_CHARS);
    assert_eq!(
        trusted_artwork_url(&url).as_deref(),
        Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg")
    );

    // Non-standard filenames or non-11-char IDs keep their query and enforce the cap.
    let non_std = format!("https://i.ytimg.com/vi/short/hqdefault.jpg?sqp={long_sqp}");
    assert_eq!(trusted_artwork_url(&non_std), None);
    let other_param = "https://i.ytimg.com/vi/dQw4w9WgXcQ/maxresdefault.jpg?sqp=abc&custom=1";
    assert_eq!(
        trusted_artwork_url(other_param).as_deref(),
        Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/maxresdefault.jpg?custom=1")
    );
}

#[test]
fn dedupe_ignores_jitter_but_not_seeks_or_pauses() {
    let base = validate(track()).unwrap();
    let jitter = track()
        .validate_with(Options::default(), NOW_MS + 1_500)
        .unwrap()
        .unwrap();
    let seeked = track()
        .validate_with(Options::default(), NOW_MS + 5_000)
        .unwrap()
        .unwrap();
    let paused = validate(Track {
        paused: true,
        ..track()
    })
    .unwrap();
    let artist_display = validate_with(
        track(),
        Options {
            display: DiscordDisplay::Artist,
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    let no_button = validate_with(
        track(),
        Options {
            show_button: false,
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    assert!(base.looks_like(&jitter));
    assert!(!base.looks_like(&seeked));
    assert!(!base.looks_like(&paused));
    assert!(!base.looks_like(&artist_display));
    assert!(!base.looks_like(&no_button));
}

#[test]
fn omits_assets_when_artwork_is_missing() {
    let no_art = validate(Track {
        artwork_url: None,
        ..track()
    })
    .unwrap();
    let payload = serde_json::to_value(no_art.activity()).unwrap();
    assert!(payload.get("assets").is_none());

    let paused_no_art = validate(Track {
        artwork_url: Some("https://evil.example/a.jpg".into()),
        paused: true,
        ..track()
    })
    .unwrap();
    let payload = serde_json::to_value(paused_no_art.activity()).unwrap();
    assert!(payload.get("assets").is_none());

    let with_art = validate(track()).unwrap();
    let payload = serde_json::to_value(with_art.activity()).unwrap();
    assert_eq!(
        payload["assets"]["large_image"],
        "https://lh3.googleusercontent.com/abc=w544-h544"
    );
    assert_eq!(
        payload["assets"]["large_text"],
        "Whenever You Need Somebody"
    );
}

#[test]
fn buffering_omits_span_without_marking_paused() {
    let buffering = validate_with(
        track(),
        Options {
            buffering: true,
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    assert!(!buffering.paused);
    assert_eq!(buffering.span, None);
    let payload = serde_json::to_value(buffering.activity()).unwrap();
    assert!(payload.get("timestamps").is_none());
    assert_eq!(
        payload["assets"]["large_text"],
        "Whenever You Need Somebody"
    );
}

#[test]
fn applies_display_style_button_pause_episode_and_speed_options() {
    let artist = validate_with(
        track(),
        Options {
            display: DiscordDisplay::Artist,
            show_button: false,
            speed: 1.25,
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    let payload = serde_json::to_value(artist.activity()).unwrap();
    assert_eq!(payload["status_display_type"], 1);
    assert_eq!(payload["details"], "Never Gonna Give You Up [1.25×]");
    assert_eq!(
        payload["details_url"],
        "https://music.youtube.com/watch?v=dQw4w9WgXcQ"
    );
    assert!(payload.get("buttons").is_none());

    // Artist display without an artist falls back to Song (Details = 2).
    let artistless = validate_with(
        Track {
            artist: String::new(),
            ..track()
        },
        Options {
            display: DiscordDisplay::Artist,
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        serde_json::to_value(artistless.activity()).unwrap()["status_display_type"],
        2
    );

    let app_display = validate_with(
        track(),
        Options {
            display: DiscordDisplay::App,
            speed: 2.0,
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    let payload = serde_json::to_value(app_display.activity()).unwrap();
    assert_eq!(payload["status_display_type"], 0);
    assert_eq!(payload["details"], "Never Gonna Give You Up [2×]");

    // Long title reserves UTF-16 budget for the speed badge.
    let long_speed = validate_with(
        Track {
            title: "a".repeat(TEXT_MAX_UNITS),
            ..track()
        },
        Options {
            speed: 1.25,
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(utf16_len(&long_speed.title), TEXT_MAX_UNITS);
    assert!(long_speed.title.ends_with("… [1.25×]"));

    // Paused hidden when `show_paused` is false; episodes hidden when `hide_episodes` is true.
    assert!(
        validate_with(
            Track {
                paused: true,
                ..track()
            },
            Options {
                show_paused: false,
                ..Default::default()
            }
        )
        .unwrap()
        .is_none()
    );
    assert!(
        validate_with(
            track(),
            Options {
                episode: true,
                hide_episodes: true,
                ..Default::default()
            }
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn invalid_update_sends_clear_and_clears_bypass_debounce() {
    let (tx, rx) = mpsc::channel();
    let handle = PresenceHandle {
        tx,
        dormant: Arc::new(Mutex::new(None)),
    };
    handle.update_with(
        Some(Track {
            title: "   ".into(),
            ..track()
        }),
        Options::default(),
    );
    assert!(matches!(rx.try_recv(), Ok(Message::Update(None))));

    let (_, worker_rx) = mpsc::channel();
    let mut worker = Worker::new(worker_rx);
    let now = Instant::now();
    worker.apply_update(Some(validate(track()).unwrap()), now);
    assert_eq!(worker.send_at, Some(now + DEBOUNCE));
    worker.apply_update(None, now);
    assert_eq!(worker.send_at, Some(now));
}

#[test]
fn serializes_expected_discord_rpc_wire_fields() {
    let playing = validate(track()).unwrap();
    let payload = serde_json::to_value(playing.activity()).unwrap();
    assert_eq!(payload["type"], 2);
    assert_eq!(payload["status_display_type"], 2);
    assert_eq!(payload["details"], "Never Gonna Give You Up");
    assert_eq!(
        payload["details_url"],
        "https://music.youtube.com/watch?v=dQw4w9WgXcQ"
    );
    assert_eq!(payload["state"], "Rick Astley");
    assert_eq!(payload["timestamps"]["start"], NOW_MS - 30_500);
    assert_eq!(payload["timestamps"]["end"], NOW_MS - 30_500 + 213_000);
    assert_eq!(payload["buttons"][0]["label"], LISTEN_BUTTON_LABEL);
    assert_eq!(
        payload["buttons"][0]["url"],
        "https://music.youtube.com/watch?v=dQw4w9WgXcQ"
    );

    let paused = validate(Track {
        paused: true,
        album: None,
        ..track()
    })
    .unwrap();
    let paused_payload = serde_json::to_value(paused.activity()).unwrap();
    assert_eq!(paused_payload["assets"]["large_text"], PAUSED_TEXT);
    assert!(paused_payload.get("timestamps").is_none());

    let no_album = validate(Track {
        album: None,
        ..track()
    })
    .unwrap();
    let no_album_payload = serde_json::to_value(no_album.activity()).unwrap();
    assert!(no_album_payload["assets"].get("large_text").is_none());
}

#[test]
fn short_lived_connection_keeps_doubling_backoff() {
    let (_, worker_rx) = mpsc::channel();
    let mut worker = Worker::new(worker_rx);
    let mut now = Instant::now();
    for wait_secs in [2, 4, 8, 16, 32, 60, 60] {
        let wait = Duration::from_secs(wait_secs);
        // pretend the pipe connected and dropped 1s later before stabilising
        worker.connected_at = Some(now);
        now += Duration::from_secs(1);
        worker.reset_backoff_if_stable(now);
        assert_eq!(worker.backoff, wait);
        worker.schedule_reconnect(now);
        assert_eq!(worker.connected_at, None);
        assert_eq!(worker.reconnect_at, now + wait);
        assert_eq!(worker.backoff, (wait * 2).min(RECONNECT_MAX));
        now = worker.reconnect_at;
    }
}

#[test]
fn stable_connection_resets_backoff_to_min() {
    let (_, worker_rx) = mpsc::channel();
    let mut worker = Worker::new(worker_rx);
    let start = Instant::now();
    for step in 0..5 {
        worker.schedule_reconnect(start + Duration::from_secs(step));
    }
    assert_eq!(worker.backoff, RECONNECT_MAX);

    let connected = start + Duration::from_secs(10);
    worker.connected_at = Some(connected);
    worker.reset_backoff_if_stable(connected + (STABLE_CONNECTION - Duration::from_secs(1)));
    assert_eq!(worker.backoff, RECONNECT_MAX);
    worker.reset_backoff_if_stable(connected + STABLE_CONNECTION);
    assert_eq!(worker.backoff, RECONNECT_MIN);

    // disconnecting after a stable session should also reset before scheduling
    worker.backoff = RECONNECT_MAX;
    worker.connected_at = Some(connected);
    let dropped = connected + STABLE_CONNECTION;
    worker.schedule_reconnect(dropped);
    assert_eq!(worker.connected_at, None);
    assert_eq!(worker.reconnect_at, dropped + RECONNECT_MIN);
    assert_eq!(worker.backoff, RECONNECT_MIN * 2);
}
