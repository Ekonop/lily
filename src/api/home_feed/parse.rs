//! The feed's shelves as sections.

use crate::api::{
    CardLayout, HomeChip, QueueMode, SHELF_SONGS, Section,
    convert::{ROW_THUMB, card_section, track_section},
    parse::{
        Browse, Browsed, Chip, Continued, List, Run, Sections, Shelf, each, locale, next_token,
    },
};

/// A track list should the shelf hold songs in rows, else its cards.
fn section(shelf: List, language: &str) -> Option<Section> {
    let header = &shelf.header.music_carousel_shelf_basic_header_renderer;
    let linked_title = header
        .title
        .runs
        .iter()
        .find_map(Run::browse_id)
        .and_then(super::linked)
        .or_else(|| shelf.more().and_then(|b| super::linked(&b.browse_id)));
    let raw = shelf.title();
    let title = linked_title
        .or_else(|| locale::home_shelf_title(&raw))
        .map_or(raw, str::to_owned);
    let has_avatar = header.thumbnail.pick(ROW_THUMB).is_some()
        && header.title.runs.first().is_none_or(|r| {
            !r.is_artist()
                && r.navigation_endpoint
                    .as_deref()
                    .and_then(|n| n.browse_endpoint.as_deref())
                    .and_then(Browse::card)
                    .is_none()
        });
    let mut tracks = Vec::new();
    let mut cards = Vec::new();
    let mut quick_picks = false;
    let unknown = super::slot(&title).is_none();
    // Tracks win over cards, so neither is read past the point it can count.
    for item in shelf.items() {
        if let Some(list) = item.music_responsive_list_item_renderer {
            if let Some(track) = list.track_in(language) {
                // Quick picks carries an `RDAMVM` radio playlist on the title
                // link; the play button may hold a plain `watchEndpoint`.
                if tracks.is_empty() && unknown {
                    quick_picks = list
                        .column(0)
                        .and_then(|c| c.runs.first())
                        .and_then(|r| r.navigation_endpoint.as_deref()?.watch_endpoint.as_deref())
                        .is_some_and(|w| w.playlist_id.starts_with("RDAMVM"));
                }
                tracks.push(track);
                if tracks.len() == SHELF_SONGS {
                    break;
                }
            }
        } else if tracks.is_empty()
            && let Some(two_row) = item.music_two_row_item_renderer
        {
            cards.extend((*two_row).card_in(language));
        }
    }
    let title = if quick_picks {
        super::SONG_MIXES
    } else if tracks.is_empty() && !cards.is_empty() && language != "en" && unknown && has_avatar {
        // Only non-English feeds fall back to the avatar header; English has a real shelf title.
        super::LISTEN_AGAIN
    } else {
        &title
    };
    track_section(title, tracks, QueueMode::Section)
        .or_else(|| card_section(title, cards, CardLayout::Carousel))
}

fn shelves(list: &Sections, language: &str) -> (Vec<Section>, Option<String>) {
    let shelves = each::<Shelf>(&list.contents)
        .filter_map(|s| {
            s.music_carousel_shelf_renderer
                .or(s.music_immersive_carousel_shelf_renderer)
                .or(s.music_shelf_renderer)
                .or(s.grid_renderer)
        })
        .filter_map(|shelf| section(*shelf, language))
        .collect();
    (shelves, next_token(&list.continuations))
}

/// A page's shelves and the continuation token of the next page.
pub(super) type Shelves = Result<(Vec<Section>, Option<String>), String>;

/// Chips that open another Home feed; any linking elsewhere is left out.
fn chips(list: &Sections) -> Vec<HomeChip> {
    each::<Chip>(&list.header.chip_cloud_renderer.chips)
        .filter_map(|chip| {
            let chip = chip.chip_cloud_chip_renderer?;
            let open = chip.navigation_endpoint.browse_endpoint?;
            (open.browse_id == "FEmusic_home" && !open.params.is_empty()).then(|| HomeChip {
                title: chip.text.text(),
                params: open.params,
            })
        })
        .filter(|chip| !chip.title.is_empty())
        .collect()
}

/// The first page's shelves, next token and mood chips.
pub(super) type FirstPage = Result<(Vec<Section>, Option<String>, Vec<HomeChip>), String>;

pub(super) fn first_page(json: &str, language: &str) -> FirstPage {
    let page = Browsed::read(json)?;
    let list = page.sections()?;
    let (shelves, token) = shelves(list, language);
    Ok((shelves, token, chips(list)))
}

pub(super) fn next_page(json: &str, language: &str) -> Shelves {
    let answer: Continued = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let list = answer.continuation_contents.section_list_continuation;
    Ok(list
        .as_ref()
        .map(|s| shelves(s, language))
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::CardKind;

    const PAGE: &str = r#"{"contents":{"singleColumnBrowseResultsRenderer":{"tabs":[{"tabRenderer":{"content":{"sectionListRenderer":{
      "contents":[
        {"musicCarouselShelfRenderer":{"header":{"musicCarouselShelfBasicHeaderRenderer":{"title":{"runs":[{"text":"Listen again"}]}}},
          "contents":[
            {"musicTwoRowItemRenderer":{"title":{"runs":[{"text":"Matt Hardy 999"}]},
              "subtitle":{"runs":[{"text":"Song"},{"text":" • "},{"text":"Trippie Redd","navigationEndpoint":{"browseEndpoint":{"browseId":"UCa"}}},{"text":" & "},{"text":"Juice WRLD","navigationEndpoint":{"browseEndpoint":{"browseId":"UCb"}}}]},
              "thumbnailRenderer":{"musicThumbnailRenderer":{"thumbnail":{"thumbnails":[{"url":"https://lh3.googleusercontent.com/x=w226-h226","width":226}]}}},
              "navigationEndpoint":{"watchEndpoint":{"videoId":"44zDzdf08s4",
                "watchEndpointMusicSupportedConfigs":{"watchEndpointMusicConfig":{"musicVideoType":"MUSIC_VIDEO_TYPE_OMV"}}}}}},
            {"musicTwoRowItemRenderer":{"title":{"runs":[{"text":"Broken"}]},
              "thumbnailRenderer":{"musicThumbnailRenderer":{"thumbnail":{"thumbnails":[{"url":"x","width":"wide"}]}}},
              "navigationEndpoint":{"watchEndpoint":{"videoId":"broken"}}}},
            {"musicTwoRowItemRenderer":{"title":{"runs":[{"text":"My Supermix"}]},"subtitle":{"runs":[{"text":"Juice WRLD, MXZI"}]},
              "navigationEndpoint":{"browseEndpoint":{"browseId":"VLRDTMAK5uy_kset","browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_PLAYLIST"}}}}}}
          ]}},
        {"musicCarouselShelfRenderer":{"header":{"musicCarouselShelfBasicHeaderRenderer":{"title":{"runs":[{"text":"Quick picks"}]}}},
          "contents":[
            {"musicResponsiveListItemRenderer":{"playlistItemData":{"videoId":"TjsfgUkT0eg"},
              "flexColumns":[
                {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Plug Walk"}]}}},
                {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Rich The Kid","navigationEndpoint":{"browseEndpoint":{"browseId":"UCr"}}},{"text":" • 565M plays"}]}}},
                {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"The World Is Yours","navigationEndpoint":{"browseEndpoint":{"browseId":"MPREb_1"}}}]}}}]}}
          ]}}
      ],
      "continuations":[{"nextContinuationData":{"continuation":"TOKEN"}}]}}}}]}}}"#;

    #[test]
    fn parses_cards_and_track_shelves() {
        let (sections, token, chips) = first_page(PAGE, "en").unwrap();
        assert_eq!(token.as_deref(), Some("TOKEN"));
        assert!(chips.is_empty());
        let Section::Cards { title, cards, .. } = &sections[0] else {
            panic!("expected cards")
        };
        assert_eq!(title, "Listen again");
        assert_eq!(cards.len(), 2, "the item in an unexpected shape is skipped");
        assert_eq!(cards[0].kind, CardKind::Song);
        let track = cards[0].track.as_ref().unwrap();
        assert_eq!(track.id, "44zDzdf08s4");
        assert_eq!(track.artist_names(), "Trippie Redd, Juice WRLD");
        assert!(track.video, "an official music video");
        assert_eq!(cards[1].kind, CardKind::Playlist);
        assert_eq!(cards[1].id, "RDTMAK5uy_kset", "VL prefix is dropped");

        let Section::Tracks { title, tracks, .. } = &sections[1] else {
            panic!("expected tracks")
        };
        assert_eq!(title, "Song mixes");
        assert_eq!(tracks[0].title, "Plug Walk");
        assert_eq!(tracks[0].artist_names(), "Rich The Kid");
        assert_eq!(tracks[0].album.as_ref().unwrap().0, "MPREb_1");
        assert!(!tracks[0].video);
    }

    #[test]
    fn knows_linked_shelves_by_their_page() {
        let json = PAGE.replace(
            r#"[{"text":"Listen again"}]"#,
            r#"[{"text":"Replay","navigationEndpoint":{"browseEndpoint":{"browseId":"FEmusic_listen_again"}}}]"#,
        );
        let (sections, ..) = first_page(&json, "en").unwrap();
        assert_eq!(sections[0].title(), "Listen again");

        let by_more = PAGE.replace(
            r#"{"title":{"runs":[{"text":"Listen again"}]}}"#,
            r#"{"title":{"runs":[{"text":"Custom mixes"}]},"moreContentButton":{"buttonRenderer":{"navigationEndpoint":{"browseEndpoint":{"browseId":"FEmusic_mixed_for_you"}}}}}"#,
        );
        let (sections, ..) = first_page(&by_more, "ja").unwrap();
        assert_eq!(sections[0].title(), super::super::MIXED_FOR_YOU);
    }

    #[test]
    fn knows_renamed_quick_picks_by_its_radio_playlist() {
        // Play button has a plain watchEndpoint; RDAMVM sits on the title link.
        let json = PAGE
            .replace(r#""text":"Quick picks""#, r#""text":"Start radio from a song""#)
            .replace(
                r#""playlistItemData":{"videoId":"TjsfgUkT0eg"},"#,
                r#""playlistItemData":{"videoId":"TjsfgUkT0eg"},"overlay":{"musicItemThumbnailOverlayRenderer":{"content":{"musicPlayButtonRenderer":{"playNavigationEndpoint":{"watchEndpoint":{"videoId":"TjsfgUkT0eg"}}}}}},"#,
            )
            .replace(
                r#""text":"Plug Walk""#,
                r#""text":"Plug Walk","navigationEndpoint":{"watchEndpoint":{"videoId":"TjsfgUkT0eg","playlistId":"RDAMVMTjsfgUkT0eg"}}"#,
            );
        let (sections, token, _) = first_page(&json, "en").unwrap();
        assert!(token.is_some());
        assert_eq!(sections[1].title(), super::super::SONG_MIXES);

        // Releases in Quick picks' place before the rest of the feed arrives.
        let mut feed = super::super::Feed {
            held: sections,
            next: 0,
            token,
            pages_left: 4,
            locale: crate::api::ContentLocale::ENGLISH,
            mood: false,
        };
        feed.held.push(Section::Tracks {
            title: "Forgotten favorites".to_owned(),
            tracks: vec![crate::api::Track::default()],
            mode: QueueMode::Section,
            numbered: false,
        });
        assert!(!feed.done());
        let shown = feed.release();
        let titles: Vec<&str> = shown.iter().map(Section::title).collect();
        assert_eq!(
            titles,
            ["Listen again", "Song mixes", "Forgotten favorites"]
        );

        // A known shelf keeps its own title even if its songs start RDAMVM radios.
        let known = json.replace(
            r#""text":"Start radio from a song""#,
            r#""text":"Forgotten favorites""#,
        );
        let (sections, ..) = first_page(&known, "en").unwrap();
        assert_eq!(sections[1].title(), "Forgotten favorites");
    }

    #[test]
    fn rejects_other_pages() {
        assert!(first_page("{}", "en").is_err());
        assert!(next_page("{}", "en").unwrap().0.is_empty());
        assert!(first_page("not json", "en").is_err());
    }

    #[test]
    fn reads_continuation_pages() {
        let json = r#"{"continuationContents":{"sectionListContinuation":{
            "contents":[{"musicCarouselShelfRenderer":{"header":{"musicCarouselShelfBasicHeaderRenderer":{"title":{"runs":[{"text":"Mixed for you"}]}}},
              "contents":[{"musicTwoRowItemRenderer":{"title":{"runs":[{"text":"My Mix 1"}]},
                "navigationEndpoint":{"browseEndpoint":{"browseId":"VLRDTMAK5uy_a","browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_PLAYLIST"}}}}}}]}}],
            "continuations":[{"nextContinuationData":{"continuation":""}}]}}}"#;
        let (sections, token) = next_page(json, "en").unwrap();
        assert_eq!(sections.len(), 1);
        assert_eq!(token, None, "an empty token ends the feed");
    }

    #[test]
    fn avatar_header_only_rewrites_non_english_home_shelves() {
        let json = PAGE.replace(
            r#"{"title":{"runs":[{"text":"Listen again"}]}}"#,
            r#"{"title":{"runs":[{"text":"Your picks"}]},"thumbnail":{"musicThumbnailRenderer":{"thumbnail":{"thumbnails":[{"url":"https://lh3.googleusercontent.com/avatar=w120-h120","width":120}]}}}}"#,
        );
        let (en, ..) = first_page(&json, "en").unwrap();
        assert_eq!(en[0].title(), "Your picks", "English stays strict");
        let (ja, ..) = first_page(&json, "ja").unwrap();
        assert_eq!(ja[0].title(), super::super::LISTEN_AGAIN);

        // A user-channel shelf carrying an avatar isn't Listen again.
        let channel = PAGE.replace(
            r#"{"title":{"runs":[{"text":"Listen again"}]}}"#,
            r#"{"title":{"runs":[{"text":"Some channel","navigationEndpoint":{"browseEndpoint":{"browseId":"UCchan","browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_USER_CHANNEL"}}}}}]},"thumbnail":{"musicThumbnailRenderer":{"thumbnail":{"thumbnails":[{"url":"https://lh3.googleusercontent.com/avatar=w120-h120","width":120}]}}}}"#,
        );
        let (ja, ..) = first_page(&channel, "ja").unwrap();
        assert_eq!(ja[0].title(), "Some channel");
    }

    #[test]
    fn maps_localised_japanese_shelf_titles() {
        let json = PAGE
            .replace(r#""text":"Listen again""#, r#""text":"もう一度聴く""#)
            .replace(r#""text":"Quick picks""#, r#""text":"クイックピック""#);
        let (sections, ..) = first_page(&json, "ja").unwrap();
        assert_eq!(sections[0].title(), "Listen again");
        assert_eq!(sections[1].title(), "Song mixes");
    }

    #[test]
    fn reads_mood_chips_that_open_home_feeds() {
        let chip = |text: &str, id: &str, params: &str| {
            format!(
                r#"{{"chipCloudChipRenderer":{{"text":{{"runs":[{{"text":"{text}"}}]}},"navigationEndpoint":{{"browseEndpoint":{{"browseId":"{id}","params":"{params}"}}}}}}}}"#
            )
        };
        let header = format!(
            r#""header":{{"chipCloudRenderer":{{"chips":[{},{},{},{},{{"chipCloudChipRenderer":7}}]}}}},"contents":["#,
            chip("Relax", "FEmusic_home", "ggMRelax"),
            chip("Podcasts", "FEmusic_podcasts", "ggMPod"),
            chip("Blank", "FEmusic_home", ""),
            chip("Energise", "FEmusic_home", "ggMEnergy"),
        );
        let json = PAGE.replacen(r#""contents":["#, &header, 1);
        let (sections, _, chips) = first_page(&json, "en").unwrap();
        assert_eq!(sections.len(), 2, "the shelves still read");
        let read: Vec<(&str, &str)> = chips
            .iter()
            .map(|c| (c.title.as_str(), c.params.as_str()))
            .collect();
        assert_eq!(read, [("Relax", "ggMRelax"), ("Energise", "ggMEnergy")]);
    }
}
