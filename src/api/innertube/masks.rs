//! Schema-verified `X-Goog-FieldMask` strings for InnerTube endpoints.

macro_rules! mask {
    // Most parsers read `parse::Runs` (which ignores `simpleText`), keeping headers lean.
    (text_plain) => {
        ".runs.text"
    };
    // Kept for `Value` parsers that still accept `simpleText` alongside `runs`.
    (text_any) => {
        "(simpleText,runs.text)"
    };
    (browse_ep) => {
        "browseEndpoint(browseId,browseEndpointContextSupportedConfigs.browseEndpointContextMusicConfig.pageType)"
    };
    // Artist carousels read `moreContentButton` params to tell Singles from Albums in any locale.
    (browse_ep_params) => {
        "browseEndpoint(browseId,params,browseEndpointContextSupportedConfigs.browseEndpointContextMusicConfig.pageType)"
    };
    (watch_ep) => {
        "watchEndpoint(videoId,playlistId,watchEndpointMusicSupportedConfigs.watchEndpointMusicConfig.musicVideoType)"
    };
    (watch_track_ep) => {
        "watchEndpoint(videoId,watchEndpointMusicSupportedConfigs.watchEndpointMusicConfig.musicVideoType)"
    };
    (watch_playlist_ep) => {
        "watchPlaylistEndpoint.playlistId"
    };
    (text_browse) => {
        concat!(".runs(text,navigationEndpoint.", mask!(browse_ep), ")")
    };
    (text_nav) => {
        concat!(
            ".runs(text,navigationEndpoint(",
            mask!(browse_ep),
            ",",
            mask!(watch_track_ep),
            "))"
        )
    };
    (home_text_nav) => {
        concat!(
            ".runs(text,navigationEndpoint(",
            mask!(browse_ep),
            ",",
            mask!(watch_ep),
            "))"
        )
    };
    (thumbs) => {
        "thumbnail.thumbnails(url,width)"
    };
    (thumb_renderer) => {
        concat!(".musicThumbnailRenderer.", mask!(thumbs))
    };
    // `nextRadioContinuationData` is invalid on sectionList, musicShelf and grid continuations.
    (cont_data) => {
        "continuations.nextContinuationData.continuation"
    };
    (cont_item) => {
        "continuationItemRenderer.continuationEndpoint(continuationCommand.token,commandExecutorCommand.commands.continuationCommand.token)"
    };
    // Only Search checks `liveBadgeRenderer` to filter livestreams out.
    (row_badges) => {
        "badges.musicInlineBadgeRenderer.icon.iconType"
    };
    (search_row_badges) => {
        "badges(musicInlineBadgeRenderer.icon.iconType,liveBadgeRenderer)"
    };
    (play_nav) => {
        "overlay.musicItemThumbnailOverlayRenderer.content.musicPlayButtonRenderer.playNavigationEndpoint"
    };
    (description_shelf) => {
        concat!(
            "description.musicDescriptionShelfRenderer.description",
            mask!(text_plain)
        )
    };
    (facepile) => {
        concat!(
            "facepile.avatarStackViewModel(text.content,rendererContext.commandContext.onTap.innertubeCommand.",
            mask!(browse_ep),
            ")"
        )
    };
    (save_button) => {
        "toggleButtonRenderer(isToggled,defaultServiceEndpoint.likeEndpoint.status,toggledServiceEndpoint.likeEndpoint.status)"
    };
    (header_menu) => {
        "menuRenderer(topLevelButtons.buttonRenderer.navigationEndpoint.watchPlaylistEndpoint.playlistId,items.menuNavigationItemRenderer.navigationEndpoint.watchPlaylistEndpoint.playlistId)"
    };
    (buttons_none) => {
        ""
    };
    (buttons_save) => {
        concat!(",buttons.", mask!(save_button))
    };
    (buttons_album_auth) => {
        concat!("buttons(", mask!(header_menu), ",", mask!(save_button), ")")
    };
    (buttons_album_anon) => {
        concat!("buttons.", mask!(header_menu))
    };
    (responsive_core) => {
        concat!(
            "title",
            mask!(text_plain),
            ",subtitle",
            mask!(text_browse),
            ",straplineTextOne",
            mask!(text_browse),
            ",secondSubtitle",
            mask!(text_plain),
            ",",
            mask!(description_shelf),
            ",thumbnail",
            mask!(thumb_renderer)
        )
    };
    (detail_core) => {
        concat!(
            "title",
            mask!(text_plain),
            ",subtitle",
            mask!(text_browse),
            ",secondSubtitle",
            mask!(text_plain),
            ",description",
            mask!(text_plain),
            ",thumbnail",
            mask!(thumb_renderer)
        )
    };
    (two_row) => {
        concat!(
            "musicTwoRowItemRenderer(",
            "title",
            mask!(text_plain),
            ",subtitle",
            mask!(text_browse),
            ",thumbnailRenderer",
            mask!(thumb_renderer),
            ",navigationEndpoint(",
            mask!(browse_ep),
            ",",
            mask!(watch_track_ep),
            "),subtitleBadges.musicInlineBadgeRenderer.icon.iconType)"
        )
    };
    // Browse-only card tile (albums, artists, playlists, podcasts) with no play/badge fields.
    (two_row_card) => {
        concat!(
            "musicTwoRowItemRenderer(",
            "title",
            mask!(text_plain),
            ",subtitle",
            mask!(text_browse),
            ",thumbnailRenderer",
            mask!(thumb_renderer),
            ",navigationEndpoint.",
            mask!(browse_ep),
            ")"
        )
    };
    (row_thumb) => {
        concat!(",thumbnail", mask!(thumb_renderer))
    };
    (no_thumb) => {
        ""
    };
    (list_item_core, $text:ident, $thumb:ident, $badges:ident, $item_data:expr) => {
        concat!(
            "flexColumns.musicResponsiveListItemFlexColumnRenderer.text",
            mask!($text),
            ",fixedColumns.musicResponsiveListItemFixedColumnRenderer.text",
            mask!(text_plain),
            mask!($thumb),
            ",",
            mask!($badges),
            ",",
            $item_data,
            ",",
            mask!(play_nav),
            ".",
            mask!(watch_track_ep)
        )
    };
    // Omits `playlistSetVideoId` on non-playlist lists so rows stay lean.
    (list_item_track_core) => {
        mask!(
            list_item_core,
            text_nav,
            row_thumb,
            row_badges,
            "playlistItemData.videoId"
        )
    };
    // Search rows keep `liveBadgeRenderer` so livestreams are dropped before parsing.
    (list_item_search_core) => {
        mask!(
            list_item_core,
            text_nav,
            row_thumb,
            search_row_badges,
            "playlistItemData.videoId"
        )
    };
    // Keeps `playlistSetVideoId` for playlist rows that dedupe or edit entries.
    (list_item_playlist_core) => {
        mask!(
            list_item_core,
            text_nav,
            row_thumb,
            row_badges,
            "playlistItemData(videoId,playlistSetVideoId)"
        )
    };
    // Signed-in Home keeps `watchEndpoint.playlistId` to spot Song mixes.
    (home_list_item) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(
                list_item_core,
                home_text_nav,
                row_thumb,
                row_badges,
                "playlistItemData.videoId"
            ),
            ",",
            mask!(like_status),
            ")"
        )
    };
    // Card-only list row (artists, albums, playlists, podcasts) skipping track columns and menus.
    (list_item_card) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            "flexColumns.musicResponsiveListItemFlexColumnRenderer.text",
            mask!(text_browse),
            ",thumbnail",
            mask!(thumb_renderer),
            ",navigationEndpoint.",
            mask!(browse_ep),
            ")"
        )
    };
    // Minimal song row for Explore's "Your artists" crawl: ID and artist links alone.
    (list_item_song_artists) => {
        concat!(
            "musicResponsiveListItemRenderer(playlistItemData.videoId,",
            mask!(play_nav),
            ".",
            mask!(watch_track_ep),
            ",flexColumns.musicResponsiveListItemFlexColumnRenderer.text",
            mask!(text_browse),
            ")"
        )
    };
    (like_status) => {
        "menu.menuRenderer.topLevelButtons.likeButtonRenderer.likeStatus"
    };
    (list_item_anon) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_track_core),
            ",navigationEndpoint.",
            mask!(browse_ep),
            ")"
        )
    };
    (list_item_track) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_track_core),
            ",",
            mask!(like_status),
            ")"
        )
    };
    (list_item_track_anon) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_track_core),
            ")"
        )
    };
    (list_item_playlist) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_playlist_core),
            ",",
            mask!(like_status),
            ")"
        )
    };
    (list_item_playlist_anon) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_playlist_core),
            ")"
        )
    };
    (list_item_search) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_search_core),
            ",navigationEndpoint.",
            mask!(browse_ep),
            ",",
            mask!(like_status),
            ")"
        )
    };
    (list_item_search_track_anon) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_search_core),
            ")"
        )
    };
    (list_item_delete) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_playlist_core),
            ",",
            mask!(like_status),
            ",",
            mask!(upload_delete_menu),
            ")"
        )
    };
    (list_item_delete_anon) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_playlist_core),
            ",",
            mask!(upload_delete_menu),
            ")"
        )
    };
    (list_item_history) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_track_core),
            ",",
            mask!(like_status),
            ",",
            mask!(history_menu),
            ")"
        )
    };
    // Album rows inherit the album cover, so drop row thumbnail and add credits browseId.
    (list_item_album_core) => {
        mask!(
            list_item_core,
            text_nav,
            no_thumb,
            row_badges,
            "playlistItemData.videoId"
        )
    };
    (credits_menu) => {
        "menu.menuRenderer.items.menuNavigationItemRenderer.navigationEndpoint.browseEndpoint.browseId"
    };
    (list_item_index) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_album_core),
            ",menu.menuRenderer(topLevelButtons.likeButtonRenderer.likeStatus,",
            "items.menuNavigationItemRenderer.navigationEndpoint.browseEndpoint.browseId),index",
            mask!(text_plain),
            ")"
        )
    };
    (list_item_index_anon) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_album_core),
            ",",
            mask!(credits_menu),
            ",index",
            mask!(text_plain),
            ")"
        )
    };
    (list_item_index_delete) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_album_core),
            ",",
            mask!(like_status),
            ",index",
            mask!(text_plain),
            ",",
            mask!(upload_delete_menu),
            ")"
        )
    };
    (list_item_index_delete_anon) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_album_core),
            ",index",
            mask!(text_plain),
            ",",
            mask!(upload_delete_menu),
            ")"
        )
    };
    (multi_row) => {
        concat!(
            "musicMultiRowListItemRenderer(",
            "title",
            mask!(text_plain),
            ",subtitle",
            mask!(text_plain),
            ",secondTitle.runs(text,navigationEndpoint.browseEndpoint.browseId),thumbnail",
            mask!(thumb_renderer),
            ",onTap.watchEndpoint.videoId,",
            "playbackProgress.musicPlaybackProgressRenderer.durationText",
            mask!(text_plain),
            ")"
        )
    };
    (nav_button) => {
        concat!(
            "musicNavigationButtonRenderer(buttonText",
            mask!(text_plain),
            ",clickCommand.browseEndpoint(browseId,params))"
        )
    };
    // Plain and immersive carousels share the basic header renderer.
    (carousel_header_plain) => {
        concat!(
            "musicCarouselShelfBasicHeaderRenderer(",
            "title",
            mask!(text_browse),
            ",moreContentButton.buttonRenderer.navigationEndpoint.",
            mask!(browse_ep),
            ")"
        )
    };
    // Home headers keep the avatar thumbnail so non-English feeds recognise Listen again.
    (carousel_header_home) => {
        concat!(
            "musicCarouselShelfBasicHeaderRenderer(",
            "title",
            mask!(text_browse),
            ",thumbnail",
            mask!(thumb_renderer),
            ",moreContentButton.buttonRenderer.navigationEndpoint.",
            mask!(browse_ep),
            ")"
        )
    };
    (carousel_header_title) => {
        concat!(
            "musicCarouselShelfBasicHeaderRenderer.title",
            mask!(text_plain)
        )
    };
    (home_shelves) => {
        concat!(
            "musicCarouselShelfRenderer(header.",
            mask!(carousel_header_home),
            ",contents(",
            mask!(two_row),
            ",",
            mask!(home_list_item),
            ")),",
            "musicImmersiveCarouselShelfRenderer(header.",
            mask!(carousel_header_home),
            ",contents(",
            mask!(two_row),
            ",",
            mask!(home_list_item),
            ")),",
            "musicShelfRenderer(title",
            mask!(text_plain),
            ",contents.",
            mask!(home_list_item),
            "),",
            "gridRenderer(header.gridHeaderRenderer.title",
            mask!(text_plain),
            ",items.",
            mask!(two_row),
            ")"
        )
    };
    // Nav buttons are only valid inside plain carousels and grids, never musicShelfRenderer or immersive carousels.
    (explore_shelves) => {
        concat!(
            "musicCarouselShelfRenderer(header.",
            mask!(carousel_header_plain),
            ",contents(",
            mask!(two_row),
            ",",
            mask!(list_item_anon),
            ",",
            mask!(multi_row),
            ",",
            mask!(nav_button),
            ")),",
            "musicImmersiveCarouselShelfRenderer(header.",
            mask!(carousel_header_plain),
            ",contents(",
            mask!(two_row),
            ",",
            mask!(list_item_anon),
            ")),",
            "musicShelfRenderer(title",
            mask!(text_plain),
            ",bottomEndpoint.",
            mask!(browse_ep),
            ",contents(",
            mask!(list_item_anon),
            ",",
            mask!(multi_row),
            ")),",
            "gridRenderer(header.gridHeaderRenderer.title",
            mask!(text_plain),
            ",items(",
            mask!(two_row),
            ",",
            mask!(nav_button),
            "))"
        )
    };
    (playlist_shelf, $row:ident) => {
        concat!(
            "(",
            mask!(cont_data),
            ",contents(",
            mask!($row),
            ",",
            mask!(multi_row),
            ",",
            mask!(cont_item),
            "))"
        )
    };
    (playlist_shelf_track) => {
        mask!(playlist_shelf, list_item_playlist)
    };
    (playlist_shelf_track_anon) => {
        mask!(playlist_shelf, list_item_playlist_anon)
    };
    (playlist_shelf_delete) => {
        mask!(playlist_shelf, list_item_delete)
    };
    (playlist_shelf_delete_anon) => {
        mask!(playlist_shelf, list_item_delete_anon)
    };
    // Keeps `playlistId` so the parser can reject a mismatched playlist answer.
    (playlist_page_shelf, $row:ident) => {
        concat!(
            "(playlistId,",
            mask!(cont_data),
            ",contents(",
            mask!($row),
            ",",
            mask!(multi_row),
            ",",
            mask!(cont_item),
            "))"
        )
    };
    (music_shelf, $row:ident) => {
        concat!(
            "(",
            mask!(cont_data),
            ",contents(",
            mask!($row),
            ",",
            mask!(multi_row),
            "))"
        )
    };
    (music_shelf_track) => {
        mask!(music_shelf, list_item_playlist)
    };
    (music_shelf_track_anon) => {
        mask!(music_shelf, list_item_playlist_anon)
    };
    (music_shelf_delete) => {
        mask!(music_shelf, list_item_delete)
    };
    (music_shelf_delete_anon) => {
        mask!(music_shelf, list_item_delete_anon)
    };
    (appended, $row:ident) => {
        concat!(
            mask!($row),
            ",",
            mask!(multi_row),
            ",",
            mask!(cont_item)
        )
    };
    (appended_track) => {
        mask!(appended, list_item_playlist)
    };
    (appended_track_anon) => {
        mask!(appended, list_item_playlist_anon)
    };
    (appended_delete) => {
        mask!(appended, list_item_delete)
    };
    (appended_delete_anon) => {
        mask!(appended, list_item_delete_anon)
    };
    (video_id_row) => {
        concat!(
            "musicResponsiveListItemRenderer(playlistItemData(videoId,playlistSetVideoId),",
            mask!(play_nav),
            ".watchEndpoint.videoId)"
        )
    };
    // Liked music card only counts rows, never needing `playlistSetVideoId`.
    (video_id_count_row) => {
        concat!(
            "musicResponsiveListItemRenderer(playlistItemData.videoId,",
            mask!(play_nav),
            ".watchEndpoint.videoId)"
        )
    };
    (video_id_multi_row) => {
        "musicMultiRowListItemRenderer.onTap.watchEndpoint.videoId"
    };
    (video_id_playlist_shelf) => {
        concat!(
            "(",
            mask!(cont_data),
            ",contents(",
            mask!(video_id_row),
            ",",
            mask!(video_id_multi_row),
            ",",
            mask!(cont_item),
            "))"
        )
    };
    (video_id_music_shelf) => {
        concat!(
            "(",
            mask!(cont_data),
            ",contents(",
            mask!(video_id_row),
            ",",
            mask!(video_id_multi_row),
            "))"
        )
    };
    (appended_video_ids) => {
        concat!(
            mask!(video_id_row),
            ",",
            mask!(video_id_multi_row),
            ",",
            mask!(cont_item)
        )
    };
    (history_menu) => {
        "menu.menuRenderer.items.menuServiceItemRenderer(icon.iconType,serviceEndpoint.feedbackEndpoint.feedbackToken)"
    };
    (upload_delete_menu) => {
        "menu.menuRenderer.items.menuNavigationItemRenderer.navigationEndpoint.confirmDialogEndpoint.content.confirmDialogRenderer.confirmButton.buttonRenderer.command.musicDeletePrivatelyOwnedEntityCommand.entityId"
    };
    (panel_item_core) => {
        concat!(
            "videoId,title",
            mask!(text_plain),
            ",longBylineText",
            mask!(text_browse),
            ",lengthText",
            mask!(text_plain),
            ",",
            mask!(thumbs),
            ",badges.musicInlineBadgeRenderer.icon.iconType,",
            "navigationEndpoint.watchEndpoint.watchEndpointMusicSupportedConfigs.watchEndpointMusicConfig.musicVideoType"
        )
    };
    (panel_item) => {
        concat!(
            "playlistPanelVideoRenderer(",
            mask!(panel_item_core),
            ",",
            mask!(like_status),
            ")"
        )
    };
    (panel_item_anon) => {
        concat!("playlistPanelVideoRenderer(", mask!(panel_item_core), ")")
    };
    (panel_length) => {
        concat!("playlistPanelVideoRenderer(videoId,lengthText", mask!(text_plain), ")")
    };
    (library_toggle) => {
        "playlistPanelVideoRenderer.menu.menuRenderer.items.toggleMenuServiceItemRenderer(defaultIcon.iconType,isToggled,defaultServiceEndpoint.feedbackEndpoint.feedbackToken,toggledServiceEndpoint.feedbackEndpoint.feedbackToken)"
    };
    (watch_next_tab) => {
        "contents.singleColumnMusicWatchNextResultsRenderer.tabbedRenderer.watchNextTabbedResultsRenderer.tabs.tabRenderer"
    };
    // Keeps `unselectable` so greyed-out Lyrics tabs are ignored.
    (watch_next_tabs_endpoint) => {
        concat!(
            mask!(watch_next_tab),
            "(unselectable,endpoint.",
            mask!(browse_ep),
            ")"
        )
    };
    (watch_next_panel, $item:ident) => {
        concat!(
            mask!(watch_next_tab),
            "(unselectable,endpoint.",
            mask!(browse_ep),
            ",content.musicQueueRenderer.content.playlistPanelRenderer.contents(",
            mask!($item),
            ",playlistPanelVideoWrapperRenderer.primaryRenderer.",
            mask!($item),
            "))"
        )
    };
    (plain_lyrics_body) => {
        concat!(
            "sectionListRenderer.contents.musicDescriptionShelfRenderer(description",
            mask!(text_any),
            ",footer",
            mask!(text_any),
            "),messageRenderer"
        )
    };
    // `visitorData` is appended dynamically in `InnerTube` only when signed out with none cached.
    (ctx_auth) => {
        "responseContext.serviceTrackingParams,"
    };
    (ctx_anon) => {
        ""
    };
    // Split first page from continuations to keep the header compact.
    (track_list_first, $ctx:ident, $p_shelf:ident, $m_shelf:ident) => {
        concat!(
            mask!($ctx),
            "contents(twoColumnBrowseResultsRenderer.secondaryContents.sectionListRenderer.contents(",
            "musicPlaylistShelfRenderer",
            mask!($p_shelf),
            ",musicShelfRenderer",
            mask!($m_shelf),
            "),singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents(",
            "musicPlaylistShelfRenderer",
            mask!($p_shelf),
            ",musicShelfRenderer",
            mask!($m_shelf),
            "))"
        )
    };
    (track_list_cont, $ctx:ident, $p_shelf:ident, $m_shelf:ident, $appended:ident) => {
        concat!(
            mask!($ctx),
            "continuationContents(musicPlaylistShelfContinuation",
            mask!($p_shelf),
            ",musicShelfContinuation",
            mask!($m_shelf),
            "),onResponseReceivedActions.appendContinuationItemsAction.continuationItems(",
            mask!($appended),
            ")"
        )
    };
    (playlist_page_with, $ctx:ident, $buttons:ident, $row:ident) => {
        concat!(
            mask!($ctx),
            "header(musicResponsiveHeaderRenderer(",
            mask!(responsive_core),
            ",",
            mask!(facepile),
            mask!($buttons),
            "),musicDetailHeaderRenderer(",
            mask!(detail_core),
            "),musicEditablePlaylistDetailHeaderRenderer(editHeader.musicPlaylistEditHeaderRenderer.privacy,header(musicResponsiveHeaderRenderer(",
            mask!(responsive_core),
            ",",
            mask!(facepile),
            mask!($buttons),
            "),musicDetailHeaderRenderer(",
            mask!(detail_core),
            ")))),contents(twoColumnBrowseResultsRenderer(tabs.tabRenderer.content.sectionListRenderer.contents(musicResponsiveHeaderRenderer(",
            mask!(responsive_core),
            ",",
            mask!(facepile),
            mask!($buttons),
            "),musicEditablePlaylistDetailHeaderRenderer(editHeader.musicPlaylistEditHeaderRenderer.privacy,header(musicResponsiveHeaderRenderer(",
            mask!(responsive_core),
            ",",
            mask!(facepile),
            mask!($buttons),
            "),musicDetailHeaderRenderer(",
            mask!(detail_core),
            ")))),secondaryContents.sectionListRenderer.contents(musicPlaylistShelfRenderer",
            mask!(playlist_page_shelf, $row),
            ",musicShelfRenderer",
            mask!(music_shelf, $row),
            ")),singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents(musicPlaylistShelfRenderer",
            mask!(playlist_page_shelf, $row),
            ",musicShelfRenderer",
            mask!(music_shelf, $row),
            "))"
        )
    };
    (album_with, $ctx:ident, $buttons:ident, $row:ident) => {
        concat!(
            mask!($ctx),
            "microformat.microformatDataRenderer.urlCanonical,",
            "header(musicResponsiveHeaderRenderer(",
            mask!(responsive_core),
            ",",
            mask!($buttons),
            "),musicDetailHeaderRenderer(",
            mask!(detail_core),
            ",menu.",
            mask!(header_menu),
            ")),contents(twoColumnBrowseResultsRenderer(tabs.tabRenderer.content.sectionListRenderer.contents.musicResponsiveHeaderRenderer(",
            mask!(responsive_core),
            ",",
            mask!($buttons),
            "),secondaryContents.sectionListRenderer.contents(musicShelfRenderer.contents.",
            mask!($row),
            ",musicCarouselShelfRenderer(header.",
            mask!(carousel_header_title),
            ",contents.",
            mask!(two_row_card),
            "))),singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents(musicShelfRenderer.contents.",
            mask!($row),
            ",musicCarouselShelfRenderer(header.",
            mask!(carousel_header_title),
            ",contents.",
            mask!(two_row_card),
            ")))"
        )
    };
    // The header for an alias's own ID, the top songs, and the carousels' song and video tiles.
    (artist_songs_with, $ctx:ident, $row:ident) => {
        concat!(
            mask!($ctx),
            "header(musicImmersiveHeaderRenderer(title",
            mask!(text_plain),
            ",shareEndpoint.shareEntityEndpoint.serializedShareEntity),musicVisualHeaderRenderer)",
            ",contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents(",
            "musicShelfRenderer.contents.",
            mask!($row),
            ",musicCarouselShelfRenderer.contents(musicTwoRowItemRenderer(title",
            mask!(text_plain),
            ",subtitle",
            mask!(text_browse),
            ",thumbnailRenderer",
            mask!(thumb_renderer),
            ",navigationEndpoint.",
            mask!(watch_track_ep),
            ",subtitleBadges.musicInlineBadgeRenderer.icon.iconType),",
            mask!($row),
            "))"
        )
    };
    // The visual header stays whole: it parses as the immersive one, reading all its fields.
    (artist_with, $ctx:ident, $row:ident) => {
        concat!(
            mask!($ctx),
            "header(musicImmersiveHeaderRenderer(title",
            mask!(text_plain),
            ",description",
            mask!(text_plain),
            ",thumbnail.musicThumbnailRenderer.",
            mask!(thumbs),
            ",shareEndpoint.shareEntityEndpoint.serializedShareEntity,",
            "subscriptionButton.subscribeButtonRenderer(subscriberCountText",
            mask!(text_plain),
            ",subscribed,channelId),",
            "startRadioButton.buttonRenderer.navigationEndpoint(watchEndpoint.playlistId,",
            mask!(watch_playlist_ep),
            ")),musicVisualHeaderRenderer),",
            "contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents(",
            "musicShelfRenderer(title",
            mask!(text_plain),
            ",bottomEndpoint.",
            mask!(browse_ep),
            ",contents.",
            mask!($row),
            "),musicCarouselShelfRenderer(header.musicCarouselShelfBasicHeaderRenderer(title",
            mask!(text_plain),
            ",moreContentButton.buttonRenderer.navigationEndpoint.",
            mask!(browse_ep_params),
            "),contents(",
            mask!(two_row),
            ",",
            mask!($row),
            ")))"
        )
    };
    (podcast_header_with, $ctx:ident, $buttons:ident) => {
        concat!(
            mask!($ctx),
            "header(musicResponsiveHeaderRenderer(title",
            mask!(text_plain),
            ",straplineTextOne",
            mask!(text_plain),
            ",",
            mask!(description_shelf),
            ",thumbnail",
            mask!(thumb_renderer),
            mask!($buttons),
            "),musicDetailHeaderRenderer(title",
            mask!(text_plain),
            ",description",
            mask!(text_plain),
            ",thumbnail",
            mask!(thumb_renderer),
            ")),contents.twoColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.musicResponsiveHeaderRenderer(title",
            mask!(text_plain),
            ",straplineTextOne",
            mask!(text_plain),
            ",",
            mask!(description_shelf),
            ",thumbnail",
            mask!(thumb_renderer),
            mask!($buttons),
            ")"
        )
    };
    (uploads_tabs_songs) => {
        concat!(
            "contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer(selected,content.sectionListRenderer.contents(",
            "musicShelfRenderer(",
            mask!(cont_data),
            ",contents.",
            mask!(list_item_delete),
            "),itemSectionRenderer.contents(musicShelfRenderer(",
            mask!(cont_data),
            ",contents.",
            mask!(list_item_delete),
            "),messageRenderer)))"
        )
    };
    (uploads_tabs_cards) => {
        concat!(
            "contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer(selected,content.sectionListRenderer.contents(",
            "musicShelfRenderer(",
            mask!(cont_data),
            ",contents.",
            mask!(list_item_card),
            "),gridRenderer(",
            mask!(cont_data),
            ",items(",
            mask!(two_row_card),
            ",",
            mask!(cont_item),
            ")),itemSectionRenderer.contents(musicShelfRenderer(",
            mask!(cont_data),
            ",contents.",
            mask!(list_item_card),
            "),gridRenderer(",
            mask!(cont_data),
            ",items(",
            mask!(two_row_card),
            ",",
            mask!(cont_item),
            ")),messageRenderer)))"
        )
    };
    (library_cards_grid) => {
        concat!(
            "gridRenderer(",
            mask!(cont_data),
            ",items(",
            mask!(two_row_card),
            ",",
            mask!(cont_item),
            "))"
        )
    };
    (library_cards_music_shelf) => {
        concat!(
            "musicShelfRenderer(",
            mask!(cont_data),
            ",contents.",
            mask!(list_item_card),
            ")"
        )
    };
    (library_songs_music_shelf) => {
        concat!(
            "musicShelfRenderer(",
            mask!(cont_data),
            ",contents.",
            mask!(list_item_playlist),
            ")"
        )
    };
    (library_song_artists_music_shelf) => {
        concat!(
            "musicShelfRenderer(",
            mask!(cont_data),
            ",contents.",
            mask!(list_item_song_artists),
            ")"
        )
    };
}

// Home, Explore & Browse

/// Signed-in Home's first page with the mood chips over it.
pub const HOME_FEED: &str = concat!(
    mask!(ctx_auth),
    "contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer(",
    "header.chipCloudRenderer.chips.chipCloudChipRenderer(text",
    mask!(text_plain),
    ",navigationEndpoint.browseEndpoint(browseId,params)),",
    mask!(cont_data),
    ",contents(",
    mask!(home_shelves),
    "))"
);

const BROWSE_AUTH: &str = concat!(
    mask!(ctx_auth),
    "contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer(",
    mask!(cont_data),
    ",contents(",
    mask!(home_shelves),
    ")),continuationContents.sectionListContinuation(",
    mask!(cont_data),
    ",contents(",
    mask!(home_shelves),
    "))"
);

const BROWSE_ANON: &str = concat!(
    mask!(ctx_anon),
    "contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer(",
    mask!(cont_data),
    ",contents(",
    mask!(explore_shelves),
    ")),continuationContents.sectionListContinuation(",
    mask!(cont_data),
    ",contents(",
    mask!(explore_shelves),
    "))"
);

/// Single-column section-list browse pages and continuations.
pub fn browse(authenticated: bool) -> &'static str {
    if authenticated {
        BROWSE_AUTH
    } else {
        BROWSE_ANON
    }
}

/// Signed-out Explore feed (`FEmusic_explore`): albums, trending tracks and genre chips.
pub const EXPLORE_HOME: &str = concat!(
    mask!(ctx_anon),
    "contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents(",
    "musicCarouselShelfRenderer(header.",
    mask!(carousel_header_plain),
    ",contents(",
    mask!(two_row_card),
    ",",
    mask!(list_item_anon),
    ",",
    mask!(nav_button),
    ")),musicShelfRenderer(title",
    mask!(text_plain),
    ",bottomEndpoint.",
    mask!(browse_ep),
    ",contents.",
    mask!(list_item_anon),
    "),gridRenderer(header.gridHeaderRenderer.title",
    mask!(text_plain),
    ",items(",
    mask!(two_row_card),
    ",",
    mask!(nav_button),
    ")))"
);

/// Charts browse page (`FEmusic_charts`): trending tracks, chart playlists and top artists.
pub const CHARTS_BROWSE: &str = concat!(
    mask!(ctx_anon),
    "contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents(",
    "musicCarouselShelfRenderer(header.",
    mask!(carousel_header_plain),
    ",contents(",
    mask!(two_row_card),
    ",",
    mask!(list_item_anon),
    ")),musicShelfRenderer(title",
    mask!(text_plain),
    ",bottomEndpoint.",
    mask!(browse_ep),
    ",contents.",
    mask!(list_item_anon),
    "))"
);

/// New release album shelves (`FEmusic_new_releases`) without tracks or navigation chips.
pub const RELEASE_TILES: &str = concat!(
    mask!(ctx_anon),
    "contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents(",
    "musicCarouselShelfRenderer.contents.",
    mask!(two_row_card),
    ",gridRenderer.items.",
    mask!(two_row_card),
    ")"
);

/// New albums & singles grid (`FEmusic_new_releases_albums`) alone.
pub const EXPLORE_GRID_ALBUMS: &str = concat!(
    mask!(ctx_anon),
    "contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.gridRenderer.items.",
    mask!(two_row_card)
);

/// New music videos grid (`FEmusic_new_releases_videos`) alone.
pub const EXPLORE_GRID_VIDEOS: &str = concat!(
    mask!(ctx_anon),
    "contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.gridRenderer.items.",
    mask!(two_row)
);

/// A song's Related tab: its shelves at the answer's root (no continuations, grids or nav buttons).
pub const RELATED: &str = concat!(
    "contents.sectionListRenderer.contents(",
    "musicCarouselShelfRenderer(header.",
    mask!(carousel_header_title),
    ",contents(",
    mask!(two_row),
    ",",
    mask!(list_item_track_anon),
    ")),musicShelfRenderer(title",
    mask!(text_plain),
    ",contents.",
    mask!(list_item_track_anon),
    "))"
);

/// Moods & genres grid chips alone.
pub const MOODS_AND_GENRES: &str = concat!(
    mask!(ctx_anon),
    "contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.gridRenderer.items.",
    mask!(nav_button)
);

/// Single genre page: title header plus playlist cards alone (no track/video/nav fields).
pub const GENRE_PAGE: &str = concat!(
    mask!(ctx_anon),
    "header.musicHeaderRenderer.title",
    mask!(text_plain),
    ",contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents(",
    "musicCarouselShelfRenderer(header.",
    mask!(carousel_header_title),
    ",contents(",
    mask!(two_row_card),
    ",",
    mask!(list_item_card),
    ")),musicShelfRenderer(title",
    mask!(text_plain),
    ",contents.",
    mask!(list_item_card),
    "),gridRenderer(header.gridHeaderRenderer.title",
    mask!(text_plain),
    ",items.",
    mask!(two_row_card),
    "))"
);

/// Artist discography (`MPAD`) continuation batch: album cards alone, always asked signed out.
pub const ARTIST_DISCOGRAPHY_CONT: &str = concat!(
    mask!(ctx_anon),
    "continuationContents.gridContinuation(",
    mask!(cont_data),
    ",items(",
    mask!(two_row_card),
    ",",
    mask!(cont_item),
    ")),onResponseReceivedActions.appendContinuationItemsAction.continuationItems(",
    mask!(two_row_card),
    ",",
    mask!(cont_item),
    ")"
);

// Playlists, Albums, Artists & Podcasts

const PLAYLIST_TRACKS_FIRST_AUTH: &str = mask!(
    track_list_first,
    ctx_auth,
    playlist_shelf_track,
    music_shelf_track
);

const PLAYLIST_TRACKS_FIRST_ANON: &str = mask!(
    track_list_first,
    ctx_anon,
    playlist_shelf_track_anon,
    music_shelf_track_anon
);

const PLAYLIST_TRACKS_CONT_AUTH: &str = mask!(
    track_list_cont,
    ctx_auth,
    playlist_shelf_track,
    music_shelf_track,
    appended_track
);

const PLAYLIST_TRACKS_CONT_ANON: &str = mask!(
    track_list_cont,
    ctx_anon,
    playlist_shelf_track_anon,
    music_shelf_track_anon,
    appended_track_anon
);

const PLAYLIST_TRACKS_CONT_AUTH_DELETE: &str = mask!(
    track_list_cont,
    ctx_auth,
    playlist_shelf_delete,
    music_shelf_delete,
    appended_delete
);

const PLAYLIST_TRACKS_CONT_ANON_DELETE: &str = mask!(
    track_list_cont,
    ctx_anon,
    playlist_shelf_delete_anon,
    music_shelf_delete_anon,
    appended_delete_anon
);

/// Playlist first batch of tracks (`contents` only).
pub fn playlist_tracks_first(authenticated: bool) -> &'static str {
    if authenticated {
        PLAYLIST_TRACKS_FIRST_AUTH
    } else {
        PLAYLIST_TRACKS_FIRST_ANON
    }
}

/// Playlist track continuations, keeping delete entities only for uploads.
pub fn playlist_tracks_cont(authenticated: bool, include_delete_menu: bool) -> &'static str {
    match (authenticated, include_delete_menu) {
        (true, false) => PLAYLIST_TRACKS_CONT_AUTH,
        (false, false) => PLAYLIST_TRACKS_CONT_ANON,
        (true, true) => PLAYLIST_TRACKS_CONT_AUTH_DELETE,
        (false, true) => PLAYLIST_TRACKS_CONT_ANON_DELETE,
    }
}

const VIDEO_IDS_FIRST_AUTH: &str = mask!(
    track_list_first,
    ctx_auth,
    video_id_playlist_shelf,
    video_id_music_shelf
);

const VIDEO_IDS_FIRST_ANON: &str = mask!(
    track_list_first,
    ctx_anon,
    video_id_playlist_shelf,
    video_id_music_shelf
);

const VIDEO_IDS_CONT_AUTH: &str = mask!(
    track_list_cont,
    ctx_auth,
    video_id_playlist_shelf,
    video_id_music_shelf,
    appended_video_ids
);

const VIDEO_IDS_CONT_ANON: &str = mask!(
    track_list_cont,
    ctx_anon,
    video_id_playlist_shelf,
    video_id_music_shelf,
    appended_video_ids
);

/// Minimal playlist video IDs and entry IDs for duplicate checking (`contents` only).
pub fn video_ids_first(authenticated: bool) -> &'static str {
    if authenticated {
        VIDEO_IDS_FIRST_AUTH
    } else {
        VIDEO_IDS_FIRST_ANON
    }
}

/// Minimal playlist video IDs and entry IDs for duplicate-check continuations.
pub fn video_ids_cont(authenticated: bool) -> &'static str {
    if authenticated {
        VIDEO_IDS_CONT_AUTH
    } else {
        VIDEO_IDS_CONT_ANON
    }
}

const PLAYLIST_PAGE_AUTH: &str = mask!(
    playlist_page_with,
    ctx_auth,
    buttons_save,
    list_item_playlist
);
const PLAYLIST_PAGE_ANON: &str = mask!(
    playlist_page_with,
    ctx_anon,
    buttons_none,
    list_item_playlist_anon
);

/// Playlist page with ownership/save header plus first batch of tracks.
pub fn playlist_page(authenticated: bool) -> &'static str {
    if authenticated {
        PLAYLIST_PAGE_AUTH
    } else {
        PLAYLIST_PAGE_ANON
    }
}

const ALBUM_AUTH: &str = mask!(album_with, ctx_auth, buttons_album_auth, list_item_index);
const ALBUM_ANON: &str = mask!(
    album_with,
    ctx_anon,
    buttons_album_anon,
    list_item_index_anon
);
const ALBUM_AUTH_UPLOAD: &str = mask!(
    album_with,
    ctx_auth,
    buttons_album_auth,
    list_item_index_delete
);
const ALBUM_ANON_UPLOAD: &str = mask!(
    album_with,
    ctx_anon,
    buttons_album_anon,
    list_item_index_delete_anon
);

/// Album page with header, numbered track list and Other versions carousel.
pub fn album(authenticated: bool, is_upload: bool) -> &'static str {
    match (authenticated, is_upload) {
        (true, false) => ALBUM_AUTH,
        (false, false) => ALBUM_ANON,
        (true, true) => ALBUM_AUTH_UPLOAD,
        (false, true) => ALBUM_ANON_UPLOAD,
    }
}

/// Album video IDs alone for Release Radar release-date lookups.
pub const RADAR_ALBUM: &str = concat!(
    "contents(twoColumnBrowseResultsRenderer.secondaryContents.sectionListRenderer.contents.",
    "musicShelfRenderer.contents.musicResponsiveListItemRenderer(playlistItemData.videoId,",
    mask!(play_nav),
    ".watchEndpoint.videoId),",
    "singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.",
    "musicShelfRenderer.contents.musicResponsiveListItemRenderer(playlistItemData.videoId,",
    mask!(play_nav),
    ".watchEndpoint.videoId))"
);

const ARTIST_AUTH: &str = mask!(artist_with, ctx_auth, list_item_track);
const ARTIST_ANON: &str = mask!(artist_with, ctx_anon, list_item_track_anon);

/// Artist page with header, top songs and release/related carousels.
pub fn artist(authenticated: bool) -> &'static str {
    if authenticated {
        ARTIST_AUTH
    } else {
        ARTIST_ANON
    }
}

const ARTIST_SONGS_AUTH: &str = mask!(artist_songs_with, ctx_auth, list_item_track);
const ARTIST_SONGS_ANON: &str = mask!(artist_songs_with, ctx_anon, list_item_track_anon);

/// An artist's songs alone, which playing the artist queues; signed in, with their ratings.
pub fn artist_top_songs(authenticated: bool) -> &'static str {
    if authenticated {
        ARTIST_SONGS_AUTH
    } else {
        ARTIST_SONGS_ANON
    }
}

/// Artist header thumbnail and share entity alone for portrait lookups.
pub const ARTIST_THUMBNAIL: &str = "header(musicImmersiveHeaderRenderer(thumbnail.musicThumbnailRenderer.thumbnail.thumbnails(url,width),shareEndpoint.shareEntityEndpoint.serializedShareEntity),musicVisualHeaderRenderer)";

/// Artist releases alone for Release Radar, skipping top songs, bio, banner and radio buttons.
pub const ARTIST_RELEASES: &str = concat!(
    mask!(ctx_anon),
    "header(musicImmersiveHeaderRenderer(title",
    mask!(text_plain),
    ",shareEndpoint.shareEntityEndpoint.serializedShareEntity),musicVisualHeaderRenderer(title",
    mask!(text_plain),
    ")),contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.musicCarouselShelfRenderer(header.musicCarouselShelfBasicHeaderRenderer(title",
    mask!(text_plain),
    ",moreContentButton.buttonRenderer.navigationEndpoint.",
    mask!(browse_ep_params),
    "),contents.",
    mask!(two_row_card),
    ")"
);

/// Artist discography grid (`MPAD`) for full album and single lists.
pub const ARTIST_DISCOGRAPHY: &str = concat!(
    mask!(ctx_anon),
    "header.musicHeaderRenderer.title",
    mask!(text_plain),
    ",contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.gridRenderer(",
    mask!(cont_data),
    ",items(",
    mask!(two_row_card),
    ",",
    mask!(cont_item),
    "))"
);

const PODCAST_HEADER_AUTH: &str = mask!(podcast_header_with, ctx_auth, buttons_save);
const PODCAST_HEADER_ANON: &str = mask!(podcast_header_with, ctx_anon, buttons_none);

/// Podcast show header (`MPSP`) without duplicating the episodes list.
pub fn podcast_header(authenticated: bool) -> &'static str {
    if authenticated {
        PODCAST_HEADER_AUTH
    } else {
        PODCAST_HEADER_ANON
    }
}

// Search

/// Unfiltered search top-result card, including the artist mix button.
pub const SEARCH_TOP_RESULT: &str = concat!(
    mask!(ctx_anon),
    "contents.tabbedSearchResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.musicCardShelfRenderer(",
    "title",
    mask!(text_plain),
    ",subtitle",
    mask!(text_browse),
    ",thumbnail",
    mask!(thumb_renderer),
    ",onTap.",
    mask!(browse_ep),
    ",buttons.buttonRenderer(icon.iconType,command.",
    mask!(watch_playlist_ep),
    "))"
);

/// Filtered search shelf for track kinds (Songs, Videos, Episodes), always signed out.
pub const SEARCH_FILTERED_TRACKS: &str = concat!(
    mask!(ctx_anon),
    "contents.tabbedSearchResultsRenderer.tabs.tabRenderer(selected,content.sectionListRenderer.contents.musicShelfRenderer(",
    mask!(cont_data),
    ",contents.",
    mask!(list_item_search_track_anon),
    "))"
);

/// Filtered search shelf for card kinds (Artists, Albums, Playlists, Podcasts), signed out.
pub const SEARCH_FILTERED_CARDS: &str = concat!(
    mask!(ctx_anon),
    "contents.tabbedSearchResultsRenderer.tabs.tabRenderer(selected,content.sectionListRenderer.contents.musicShelfRenderer(",
    mask!(cont_data),
    ",contents.",
    mask!(list_item_card),
    "))"
);

/// Account-scoped search (Library / Uploads), signed in with shelf titles and mixed rows.
pub const SEARCH_FILTERED_SCOPED: &str = concat!(
    mask!(ctx_auth),
    "contents.tabbedSearchResultsRenderer.tabs.tabRenderer(selected,content.sectionListRenderer.contents.musicShelfRenderer(title",
    mask!(text_plain),
    ",contents.",
    mask!(list_item_search),
    "))"
);

/// Continuation batch for track `/search` (`SearchResponse` has no `onResponseReceivedActions`).
pub const SEARCH_CONT_TRACKS: &str = concat!(
    mask!(ctx_anon),
    "continuationContents.musicShelfContinuation(",
    mask!(cont_data),
    ",contents.",
    mask!(list_item_search_track_anon),
    ")"
);

/// Continuation batch for card `/search`.
pub const SEARCH_CONT_CARDS: &str = concat!(
    mask!(ctx_anon),
    "continuationContents.musicShelfContinuation(",
    mask!(cont_data),
    ",contents.",
    mask!(list_item_card),
    ")"
);

/// Search autocomplete strings alone.
pub const SEARCH_SUGGESTIONS: &str = concat!(
    "contents.searchSuggestionsSectionRenderer.contents.searchSuggestionRenderer.suggestion",
    mask!(text_plain)
);

/// The account's past searches among the suggestions, each with its removal token.
pub const SEARCH_HISTORY: &str = concat!(
    "responseContext.serviceTrackingParams,",
    "contents.searchSuggestionsSectionRenderer.contents.historySuggestionRenderer(suggestion",
    mask!(text_any),
    ",serviceEndpoint.feedbackEndpoint.feedbackToken)"
);

// Library, History & Uploads

/// Library card lists (playlists, albums, artists, podcasts) — browse cards alone.
pub const LIBRARY_CARDS_SHELF: &str = concat!(
    mask!(ctx_auth),
    "continuationContents(sectionListContinuation.contents(",
    mask!(library_cards_grid),
    ",",
    mask!(library_cards_music_shelf),
    ",itemSectionRenderer.contents(",
    mask!(library_cards_grid),
    ",",
    mask!(library_cards_music_shelf),
    ",messageRenderer)),gridContinuation(",
    mask!(cont_data),
    ",items(",
    mask!(two_row_card),
    ",",
    mask!(cont_item),
    ")),musicShelfContinuation(",
    mask!(cont_data),
    ",contents.",
    mask!(list_item_card),
    ")),onResponseReceivedActions.appendContinuationItemsAction.continuationItems(",
    mask!(two_row_card),
    ",",
    mask!(list_item_card),
    ",",
    mask!(cont_item),
    ")"
);

/// Library songs shelf (`FEmusic_liked_videos`) — track rows alone.
pub const LIBRARY_SONGS_SHELF: &str = concat!(
    mask!(ctx_auth),
    "continuationContents(sectionListContinuation.contents(",
    mask!(library_songs_music_shelf),
    ",itemSectionRenderer.contents(",
    mask!(library_songs_music_shelf),
    ",messageRenderer)),musicShelfContinuation(",
    mask!(cont_data),
    ",contents.",
    mask!(list_item_playlist),
    ")),onResponseReceivedActions.appendContinuationItemsAction.continuationItems(",
    mask!(list_item_playlist),
    ",",
    mask!(cont_item),
    ")"
);

/// Minimal Library songs crawl for Explore's "Your artists": artist names and channel IDs alone.
pub const LIBRARY_SONG_ARTISTS_SHELF: &str = concat!(
    mask!(ctx_auth),
    "continuationContents(sectionListContinuation.contents(",
    mask!(library_song_artists_music_shelf),
    ",itemSectionRenderer.contents(",
    mask!(library_song_artists_music_shelf),
    ",messageRenderer)),musicShelfContinuation(",
    mask!(cont_data),
    ",contents.",
    mask!(list_item_song_artists),
    ")),onResponseReceivedActions.appendContinuationItemsAction.continuationItems(",
    mask!(list_item_song_artists),
    ",",
    mask!(cont_item),
    ")"
);

/// Liked music card (`VLLM`) cover and count without full track metadata or entry IDs.
pub const LIKED_MUSIC_CARD: &str = concat!(
    mask!(ctx_auth),
    "header(musicResponsiveHeaderRenderer(secondSubtitle",
    mask!(text_plain),
    ",thumbnail",
    mask!(thumb_renderer),
    "),musicDetailHeaderRenderer(secondSubtitle",
    mask!(text_plain),
    ",thumbnail",
    mask!(thumb_renderer),
    "),musicEditablePlaylistDetailHeaderRenderer.header(musicResponsiveHeaderRenderer(secondSubtitle",
    mask!(text_plain),
    ",thumbnail",
    mask!(thumb_renderer),
    "),musicDetailHeaderRenderer(secondSubtitle",
    mask!(text_plain),
    ",thumbnail",
    mask!(thumb_renderer),
    "))),contents(twoColumnBrowseResultsRenderer(tabs.tabRenderer.content.sectionListRenderer.contents(musicResponsiveHeaderRenderer(secondSubtitle",
    mask!(text_plain),
    ",thumbnail",
    mask!(thumb_renderer),
    "),musicEditablePlaylistDetailHeaderRenderer.header(musicResponsiveHeaderRenderer(secondSubtitle",
    mask!(text_plain),
    ",thumbnail",
    mask!(thumb_renderer),
    "),musicDetailHeaderRenderer(secondSubtitle",
    mask!(text_plain),
    ",thumbnail",
    mask!(thumb_renderer),
    "))),secondaryContents.sectionListRenderer.contents(musicPlaylistShelfRenderer(",
    mask!(cont_data),
    ",contents(",
    mask!(video_id_count_row),
    ",",
    mask!(cont_item),
    ")),musicShelfRenderer(",
    mask!(cont_data),
    ",contents.",
    mask!(video_id_count_row),
    "))),singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents(musicPlaylistShelfRenderer(",
    mask!(cont_data),
    ",contents(",
    mask!(video_id_count_row),
    ",",
    mask!(cont_item),
    ")),musicShelfRenderer(",
    mask!(cont_data),
    ",contents.",
    mask!(video_id_count_row),
    ")))"
);

/// Listening history shelves with each row's remove-from-history feedback token.
pub const HISTORY: &str = concat!(
    mask!(ctx_auth),
    "contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.musicShelfRenderer.contents.",
    mask!(list_item_history)
);

const UPLOADS_WITH_DELETE: &str = concat!(mask!(ctx_auth), mask!(uploads_tabs_songs));
const UPLOADS_WITHOUT_DELETE: &str = concat!(mask!(ctx_auth), mask!(uploads_tabs_cards));

/// Library uploads tabs, keeping the delete confirmation entity only on uploaded songs.
pub fn uploads(include_delete_menu: bool) -> &'static str {
    if include_delete_menu {
        UPLOADS_WITH_DELETE
    } else {
        UPLOADS_WITHOUT_DELETE
    }
}

/// Uploaded artist page with its title header and deletable songs shelf.
pub const UPLOADED_ARTIST: &str = concat!(
    mask!(ctx_auth),
    "header.musicHeaderRenderer.title",
    mask!(text_plain),
    ",",
    mask!(uploads_tabs_songs)
);

// Radio, Rating, Lyrics, Credits & Edits

/// Like button status plus the Lyrics tab endpoint from `/next`, warming the lyrics cache.
pub const RATING: &str = concat!(
    "playerOverlays.playerOverlayRenderer.actions.likeButtonRenderer.likeStatus,",
    "responseContext.serviceTrackingParams,",
    mask!(watch_next_tabs_endpoint)
);

const RADIO_AUTH: &str = concat!(mask!(ctx_auth), mask!(watch_next_panel, panel_item));
const RADIO_ANON: &str = concat!(mask!(ctx_anon), mask!(watch_next_panel, panel_item_anon));

/// Radio queue from `/next`, piggybacking the Lyrics tab endpoint.
pub fn radio(authenticated: bool) -> &'static str {
    if authenticated {
        RADIO_AUTH
    } else {
        RADIO_ANON
    }
}

/// Lyrics tab browse ID alone from `/next`.
pub const LYRICS_NEXT: &str = mask!(watch_next_tabs_endpoint);

/// Lyrics tab browse ID plus the queue item's length from `/next`.
pub const LYRICS_NEXT_WITH_LENGTH: &str = mask!(watch_next_panel, panel_length);

/// Timed lyrics from `ANDROID_MUSIC /browse`, also capturing plain text or "not available".
pub const TIMED_LYRICS: &str = concat!(
    "contents(elementRenderer.newElement.type.componentType.model.timedLyricsModel.lyricsData(",
    "sourceMessage,timedLyricsData(lyricLine,cueRange(startTimeMilliseconds,endTimeMilliseconds))),",
    mask!(plain_lyrics_body),
    ")"
);

/// The song's subtitle badges from `ANDROID_MUSIC /next`, where YouTube labels AI songs.
pub const AI_LABEL: &str = concat!(
    "playerOverlays.playerOverlayRenderer.subtitleBadges.",
    "musicInlineBadgeRenderer(icon.iconType,label.runs.text)"
);

/// Plain lyrics fallback from `WEB_REMIX /browse`.
pub const PLAIN_LYRICS: &str = concat!("contents(", mask!(plain_lyrics_body), ")");

/// Song credits dialog sections (`MPTC`).
pub const CREDITS: &str = concat!(
    "onResponseReceivedActions.openPopupAction.popup.dismissableDialogRenderer.sections.dismissableDialogContentSectionRenderer(title",
    mask!(text_plain),
    ",subtitle",
    mask!(text_plain),
    ")"
);

/// Account playlists list for "Save to playlist" (`playlistAddToOptionRenderer` has no `thumbnail`).
pub const GET_ADD_TO_PLAYLIST: &str = concat!(
    "responseContext.serviceTrackingParams,",
    "contents.addToPlaylistRenderer.playlists.playlistAddToOptionRenderer(",
    "playlistId,title",
    mask!(text_any),
    ",containsSelectedVideos)"
);

/// Signed-in write calls whose response body isn't read (likes and playlist delete).
pub const SIGNED_IN_ONLY: &str = "responseContext.serviceTrackingParams";

/// Newly created playlist ID alone.
pub const CREATE_PLAYLIST_RESPONSE: &str = "responseContext.serviceTrackingParams,playlistId";

/// Write calls checked only for engagement-panel refusals.
pub const EDIT_RESPONSE: &str =
    "responseContext.serviceTrackingParams,actions.showEngagementPanelEndpoint";

/// `browse/edit_playlist` status and refusal actions without `playlistEditResults`.
pub const EDIT_PLAYLIST_RESPONSE: &str = "responseContext.serviceTrackingParams,status,actions";

/// History removal feedback response.
pub const FEEDBACK_RESPONSE: &str =
    "responseContext.serviceTrackingParams,feedbackResponses.isProcessed";

/// A song's library button from `music/get_queue`: its state and both tokens.
pub const SONG_LIBRARY: &str = concat!(
    "responseContext.serviceTrackingParams,queueDatas.content(",
    mask!(library_toggle),
    ",playlistPanelVideoWrapperRenderer.primaryRenderer.",
    mask!(library_toggle),
    ")"
);

// Account, Replays & Player

/// Current profile picture from `WEB /guide`.
pub const GUIDE_PHOTO: &str = "userProfile.accountPhoto.thumbnails(url,width)";

/// Account name, handle and fallback picture from `REMIX /account/account_menu`.
pub const ACCOUNT_MENU: &str = "actions.openPopupAction.popup.multiPageMenuRenderer.header.activeAccountHeaderRenderer(accountName,channelHandle,accountPhoto.thumbnails(url,width)),responseContext.serviceTrackingParams";

/// Lightweight session validity check via `REMIX /account/account_menu`.
pub const SESSION_CHECK: &str = "actions.openPopupAction.popup.multiPageMenuRenderer.header.activeAccountHeaderRenderer.accountName,responseContext.serviceTrackingParams";

/// Channels the active login can act as, from `WEB /account/accounts_list`.
pub const ACCOUNTS_LIST: &str = concat!(
    "responseContext.serviceTrackingParams,",
    "actions.getMultiPageMenuAction.menu.multiPageMenuRenderer.sections.",
    "accountSectionListRenderer.contents.accountItemSectionRenderer.contents.accountItem(",
    "accountName,channelHandle,isDisabled,",
    "accountPhoto.thumbnails(url,width),",
    "serviceEndpoint.selectActiveIdentityEndpoint.supportedTokens.pageIdToken.pageId)"
);

const HEATMAP_MASK: &str = "frameworkUpdates.entityBatchUpdate.mutations.payload.macroMarkersListEntity.markersList(markerType,markers(startMillis,durationMillis,intensityScoreNormalized))";

const HEATMAP_AND_CHAPTERS_MASK: &str = concat!(
    "frameworkUpdates.entityBatchUpdate.mutations.payload.macroMarkersListEntity.markersList(markerType,markers(startMillis,durationMillis,intensityScoreNormalized)),",
    "playerOverlays.playerOverlayRenderer.decoratedPlayerBarRenderer.decoratedPlayerBarRenderer.playerBar.multiMarkersPlayerBarRenderer.markersMap(key,value.chapters.chapterRenderer(title",
    mask!(text_any),
    ",timeRangeStartMillis))"
);

/// Replays heat map, with chapter markers only for videos and episodes.
pub fn replays_markers(include_chapters: bool) -> &'static str {
    if include_chapters {
        HEATMAP_AND_CHAPTERS_MASK
    } else {
        HEATMAP_MASK
    }
}

/// Playback tracking URLs from signed-in `/player` for history reports.
pub const PLAYBACK_TRACKING: &str = "playbackTracking(videostatsPlaybackUrl.baseUrl,videostatsWatchtimeUrl.baseUrl,videostatsScheduledFlushWalltimeSeconds,videostatsDefaultFlushIntervalSeconds),responseContext.serviceTrackingParams";

/// Track publish date from signed-out `/player` for Release Radar.
pub const PUBLISH_DATE: &str = "microformat.microformatDataRenderer.publishDate";

#[cfg(test)]
mod tests {
    use super::*;

    fn all_masks() -> Vec<(&'static str, &'static str)> {
        vec![
            ("HOME_FEED", HOME_FEED),
            ("browse(auth)", browse(true)),
            ("browse(anon)", browse(false)),
            ("EXPLORE_HOME", EXPLORE_HOME),
            ("CHARTS_BROWSE", CHARTS_BROWSE),
            ("RELEASE_TILES", RELEASE_TILES),
            ("EXPLORE_GRID_ALBUMS", EXPLORE_GRID_ALBUMS),
            ("EXPLORE_GRID_VIDEOS", EXPLORE_GRID_VIDEOS),
            ("RELATED", RELATED),
            ("MOODS_AND_GENRES", MOODS_AND_GENRES),
            ("GENRE_PAGE", GENRE_PAGE),
            ("ARTIST_DISCOGRAPHY_CONT", ARTIST_DISCOGRAPHY_CONT),
            ("playlist_tracks_first(auth)", playlist_tracks_first(true)),
            ("playlist_tracks_first(anon)", playlist_tracks_first(false)),
            (
                "playlist_tracks_cont(auth,false)",
                playlist_tracks_cont(true, false),
            ),
            (
                "playlist_tracks_cont(anon,false)",
                playlist_tracks_cont(false, false),
            ),
            (
                "playlist_tracks_cont(auth,true)",
                playlist_tracks_cont(true, true),
            ),
            (
                "playlist_tracks_cont(anon,true)",
                playlist_tracks_cont(false, true),
            ),
            ("video_ids_first(auth)", video_ids_first(true)),
            ("video_ids_first(anon)", video_ids_first(false)),
            ("video_ids_cont(auth)", video_ids_cont(true)),
            ("video_ids_cont(anon)", video_ids_cont(false)),
            ("playlist_page(auth)", playlist_page(true)),
            ("playlist_page(anon)", playlist_page(false)),
            ("album(auth,false)", album(true, false)),
            ("album(anon,false)", album(false, false)),
            ("album(auth,true)", album(true, true)),
            ("album(anon,true)", album(false, true)),
            ("RADAR_ALBUM", RADAR_ALBUM),
            ("artist(auth)", artist(true)),
            ("artist(anon)", artist(false)),
            ("artist_top_songs(auth)", artist_top_songs(true)),
            ("artist_top_songs(anon)", artist_top_songs(false)),
            ("ARTIST_THUMBNAIL", ARTIST_THUMBNAIL),
            ("ARTIST_RELEASES", ARTIST_RELEASES),
            ("ARTIST_DISCOGRAPHY", ARTIST_DISCOGRAPHY),
            ("podcast_header(auth)", podcast_header(true)),
            ("podcast_header(anon)", podcast_header(false)),
            ("SEARCH_TOP_RESULT", SEARCH_TOP_RESULT),
            ("SEARCH_FILTERED_TRACKS", SEARCH_FILTERED_TRACKS),
            ("SEARCH_FILTERED_CARDS", SEARCH_FILTERED_CARDS),
            ("SEARCH_FILTERED_SCOPED", SEARCH_FILTERED_SCOPED),
            ("SEARCH_CONT_TRACKS", SEARCH_CONT_TRACKS),
            ("SEARCH_CONT_CARDS", SEARCH_CONT_CARDS),
            ("SEARCH_SUGGESTIONS", SEARCH_SUGGESTIONS),
            ("SEARCH_HISTORY", SEARCH_HISTORY),
            ("LIBRARY_CARDS_SHELF", LIBRARY_CARDS_SHELF),
            ("LIBRARY_SONGS_SHELF", LIBRARY_SONGS_SHELF),
            ("LIBRARY_SONG_ARTISTS_SHELF", LIBRARY_SONG_ARTISTS_SHELF),
            ("LIKED_MUSIC_CARD", LIKED_MUSIC_CARD),
            ("HISTORY", HISTORY),
            ("uploads(true)", uploads(true)),
            ("uploads(false)", uploads(false)),
            ("UPLOADED_ARTIST", UPLOADED_ARTIST),
            ("RATING", RATING),
            ("radio(auth)", radio(true)),
            ("radio(anon)", radio(false)),
            ("LYRICS_NEXT", LYRICS_NEXT),
            ("LYRICS_NEXT_WITH_LENGTH", LYRICS_NEXT_WITH_LENGTH),
            ("TIMED_LYRICS", TIMED_LYRICS),
            ("AI_LABEL", AI_LABEL),
            ("PLAIN_LYRICS", PLAIN_LYRICS),
            ("CREDITS", CREDITS),
            ("GET_ADD_TO_PLAYLIST", GET_ADD_TO_PLAYLIST),
            ("SIGNED_IN_ONLY", SIGNED_IN_ONLY),
            ("CREATE_PLAYLIST_RESPONSE", CREATE_PLAYLIST_RESPONSE),
            ("EDIT_RESPONSE", EDIT_RESPONSE),
            ("EDIT_PLAYLIST_RESPONSE", EDIT_PLAYLIST_RESPONSE),
            ("FEEDBACK_RESPONSE", FEEDBACK_RESPONSE),
            ("SONG_LIBRARY", SONG_LIBRARY),
            ("GUIDE_PHOTO", GUIDE_PHOTO),
            ("ACCOUNT_MENU", ACCOUNT_MENU),
            ("SESSION_CHECK", SESSION_CHECK),
            ("ACCOUNTS_LIST", ACCOUNTS_LIST),
            ("replays_markers(true)", replays_markers(true)),
            ("replays_markers(false)", replays_markers(false)),
            ("PLAYBACK_TRACKING", PLAYBACK_TRACKING),
            ("PUBLISH_DATE", PUBLISH_DATE),
        ]
    }

    /// Extracts every balanced `(...)` body immediately following `prefix`.
    fn bodies<'a>(prefix: &str, mask: &'a str) -> Vec<&'a str> {
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(pos) = mask[start..].find(prefix) {
            let open = start + pos + prefix.len();
            let mut depth = 1usize;
            let mut end = open;
            for (i, b) in mask[open..].bytes().enumerate() {
                match b {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            end = open + i;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if depth == 0 {
                out.push(&mask[open..end]);
            }
            start = open;
        }
        out
    }

    #[test]
    fn every_mask_respects_innertube_protobuf_schema_rules() {
        for (name, mask) in all_masks() {
            assert!(!mask.is_empty(), "{name} must not be empty");
            assert!(
                !mask.starts_with(',') && !mask.ends_with(',') && !mask.contains(",,"),
                "{name} has stray comma"
            );
            assert!(
                !mask.contains("visitorData"),
                "{name} hardcodes visitorData instead of appending dynamically"
            );
            assert!(
                !mask.bytes().any(|b| b.is_ascii_whitespace()),
                "{name} contains whitespace"
            );
            assert!(
                !mask.contains(".("),
                "{name} has illegal dot before parenthesis"
            );
            assert!(
                !mask.contains("nextRadioContinuationData"),
                "{name} uses invalid nextRadioContinuationData"
            );
            let mut depth = 0i32;
            for b in mask.bytes() {
                match b {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                assert!(depth >= 0, "{name} has unmatched closing parenthesis");
            }
            assert_eq!(depth, 0, "{name} has unclosed parenthesis");

            for body in bodies("musicShelfRenderer(", mask) {
                assert!(
                    !body.contains("musicNavigationButtonRenderer"),
                    "{name} puts nav buttons inside musicShelfRenderer"
                );
                assert!(
                    !body.contains("continuationItemRenderer"),
                    "{name} puts continuationItemRenderer inside musicShelfRenderer"
                );
            }
            for body in bodies("musicShelfContinuation(", mask) {
                assert!(
                    !body.contains("continuationItemRenderer"),
                    "{name} puts continuationItemRenderer inside musicShelfContinuation"
                );
            }
            for body in bodies("musicImmersiveCarouselShelfRenderer(", mask) {
                assert!(
                    !body.contains("musicNavigationButtonRenderer"),
                    "{name} puts nav buttons inside immersive carousel"
                );
            }
            for body in bodies("musicCarouselShelfRenderer(", mask) {
                assert!(
                    !body.contains("musicImmersiveCarouselShelfBasicHeaderRenderer"),
                    "{name} puts immersive header inside plain carousel"
                );
            }
            for body in bodies("musicResponsiveHeaderRenderer(", mask) {
                assert!(
                    !body.contains(",menu") && !body.starts_with("menu"),
                    "{name} puts menu directly on musicResponsiveHeaderRenderer"
                );
            }
            for body in bodies("playlistAddToOptionRenderer(", mask) {
                assert!(
                    !body.contains("thumbnail."),
                    "{name} puts invalid thumbnail on playlistAddToOptionRenderer"
                );
            }
        }
    }

    #[test]
    fn unauthenticated_masks_omit_service_tracking_params() {
        for mask in [
            browse(false),
            EXPLORE_HOME,
            CHARTS_BROWSE,
            RELEASE_TILES,
            EXPLORE_GRID_ALBUMS,
            EXPLORE_GRID_VIDEOS,
            MOODS_AND_GENRES,
            GENRE_PAGE,
            ARTIST_DISCOGRAPHY_CONT,
            playlist_tracks_first(false),
            playlist_tracks_cont(false, false),
            video_ids_first(false),
            video_ids_cont(false),
            playlist_page(false),
            album(false, false),
            RADAR_ALBUM,
            artist(false),
            artist_top_songs(false),
            ARTIST_THUMBNAIL,
            ARTIST_RELEASES,
            ARTIST_DISCOGRAPHY,
            podcast_header(false),
            radio(false),
            SEARCH_TOP_RESULT,
            SEARCH_FILTERED_TRACKS,
            SEARCH_FILTERED_CARDS,
            SEARCH_CONT_TRACKS,
            SEARCH_CONT_CARDS,
            SEARCH_SUGGESTIONS,
            LYRICS_NEXT,
            LYRICS_NEXT_WITH_LENGTH,
            TIMED_LYRICS,
            AI_LABEL,
            PLAIN_LYRICS,
            RELATED,
            CREDITS,
            GUIDE_PHOTO,
            replays_markers(false),
            replays_markers(true),
            PUBLISH_DATE,
        ] {
            assert!(!mask.contains("serviceTrackingParams"));
        }
        assert!(HOME_FEED.contains("responseContext.serviceTrackingParams"));
        assert!(browse(true).contains("responseContext.serviceTrackingParams"));
        assert!(radio(true).contains("responseContext.serviceTrackingParams"));
    }

    #[test]
    fn masks_cover_required_parser_fields() {
        // Signed-in and signed-out playlists keep `playlistId` and `playlistSetVideoId` to dedupe.
        for mask in [playlist_page(true), playlist_page(false)] {
            let shelves = bodies("musicPlaylistShelfRenderer(", mask);
            assert!(!shelves.is_empty());
            assert!(shelves.iter().all(|s| s.starts_with("playlistId,")));
            let rows = bodies("musicResponsiveListItemRenderer(", mask);
            assert!(!rows.is_empty());
            assert!(
                rows.iter()
                    .all(|r| r.contains("playlistItemData(videoId,playlistSetVideoId)"))
            );
        }
        for mask in [
            playlist_tracks_first(true),
            playlist_tracks_first(false),
            playlist_tracks_cont(true, false),
            playlist_tracks_cont(false, false),
        ] {
            let rows = bodies("musicResponsiveListItemRenderer(", mask);
            assert!(!rows.is_empty());
            assert!(
                rows.iter()
                    .all(|r| r.contains("playlistItemData(videoId,playlistSetVideoId)"))
            );
        }

        // Library masks wrap grids and shelves inside `itemSectionRenderer.contents` too.
        assert!(LIBRARY_CARDS_SHELF.contains("itemSectionRenderer.contents(gridRenderer("));
        assert!(LIBRARY_CARDS_SHELF.contains(",musicShelfRenderer("));
        assert!(LIBRARY_SONGS_SHELF.contains("itemSectionRenderer.contents(musicShelfRenderer("));
        assert!(
            LIBRARY_SONG_ARTISTS_SHELF.contains("itemSectionRenderer.contents(musicShelfRenderer(")
        );

        // Android and web plain-lyrics parsers read `simpleText` ahead of `runs`.
        for mask in [TIMED_LYRICS, PLAIN_LYRICS] {
            assert!(mask.contains("description(simpleText,runs.text)"));
            assert!(mask.contains("footer(simpleText,runs.text)"));
        }

        // Home masks cover mood grids, track durations, Quick picks and non-English Listen again.
        for mask in [HOME_FEED, browse(true)] {
            assert!(mask.contains("gridRenderer(header.gridHeaderRenderer.title"));
            assert!(mask.contains(
                "musicImmersiveCarouselShelfRenderer(header.musicCarouselShelfBasicHeaderRenderer("
            ));
            assert!(mask.contains(",thumbnail.musicThumbnailRenderer."));
            let rows = bodies("musicResponsiveListItemRenderer(", mask);
            assert!(!rows.is_empty());
            assert!(rows.iter().all(|r| {
                r.contains("fixedColumns.musicResponsiveListItemFixedColumnRenderer.text")
                    && r.contains("watchEndpoint(videoId,playlistId,")
            }));
        }

        // Album rows drop per-row thumbnails and include credits browseId for OMV rewrites.
        for mask in [album(true, false), album(false, false)] {
            let rows = bodies("musicResponsiveListItemRenderer(", mask);
            assert!(!rows.is_empty());
            assert!(
                rows.iter()
                    .all(|r| !r.contains("thumbnail.musicThumbnailRenderer"))
            );
            assert!(
                rows.iter()
                    .all(|r| r.contains("navigationEndpoint.browseEndpoint.browseId"))
            );
        }
        assert_eq!(
            EDIT_RESPONSE,
            "responseContext.serviceTrackingParams,actions.showEngagementPanelEndpoint"
        );

        // Search masks never include browse-only `onResponseReceivedActions`.
        for mask in [
            SEARCH_TOP_RESULT,
            SEARCH_FILTERED_TRACKS,
            SEARCH_FILTERED_CARDS,
            SEARCH_FILTERED_SCOPED,
            SEARCH_CONT_TRACKS,
            SEARCH_CONT_CARDS,
            SEARCH_SUGGESTIONS,
        ] {
            assert!(!mask.contains("onResponseReceivedActions"));
        }
        assert!(SEARCH_TOP_RESULT.contains(
            "buttons.buttonRenderer(icon.iconType,command.watchPlaylistEndpoint.playlistId)"
        ));

        // Watch-next tab masks keep `unselectable` so greyed-out Lyrics tabs are ignored.
        for mask in [
            RATING,
            radio(true),
            radio(false),
            LYRICS_NEXT,
            LYRICS_NEXT_WITH_LENGTH,
        ] {
            assert!(mask.contains("tabs.tabRenderer(unselectable,endpoint.browseEndpoint("));
        }

        // Delete confirmation entities stay present on upload paths.
        for mask in [
            album(true, true),
            uploads(true),
            playlist_tracks_cont(true, true),
        ] {
            assert!(mask.contains("musicDeletePrivatelyOwnedEntityCommand"));
        }

        // Artist pages keep visual headers whole; playing an artist queues its carousels' songs.
        for mask in [artist(true), artist(false)] {
            assert!(mask.contains(",musicVisualHeaderRenderer),"));
        }
        for mask in [artist_top_songs(true), artist_top_songs(false)] {
            let tiles = bodies("musicTwoRowItemRenderer(", mask);
            assert_eq!(tiles.len(), 1);
            assert!(tiles[0].contains("navigationEndpoint.watchEndpoint("));
        }

        assert!(GET_ADD_TO_PLAYLIST.contains("title(simpleText,runs.text)"));
        assert!(GET_ADD_TO_PLAYLIST.contains("containsSelectedVideos"));
        assert!(replays_markers(true).contains("multiMarkersPlayerBarRenderer"));
        assert!(!replays_markers(false).contains("multiMarkersPlayerBarRenderer"));
    }
}
