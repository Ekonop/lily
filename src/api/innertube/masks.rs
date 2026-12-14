//! Schema-verified `X-Goog-FieldMask` strings for InnerTube endpoints.

macro_rules! mask {
    (text_plain) => {
        "(simpleText,runs.text)"
    };
    (browse_ep) => {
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
        concat!(
            "(simpleText,runs(text,navigationEndpoint.",
            mask!(browse_ep),
            "))"
        )
    };
    (text_nav) => {
        concat!(
            "(simpleText,runs(text,navigationEndpoint(",
            mask!(browse_ep),
            ",",
            mask!(watch_track_ep),
            ")))"
        )
    };
    (home_text_nav) => {
        concat!(
            "(simpleText,runs(text,navigationEndpoint(",
            mask!(browse_ep),
            ",",
            mask!(watch_ep),
            ")))"
        )
    };
    (header_title) => {
        concat!(
            "(simpleText,runs(text,navigationEndpoint(",
            mask!(browse_ep),
            ",searchEndpoint.query)))"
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
    (row_badges) => {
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
            mask!(watch_ep),
            ",",
            mask!(watch_playlist_ep),
            "),subtitleBadges.musicInlineBadgeRenderer.icon.iconType)"
        )
    };
    (list_item_track_core, $text:ident) => {
        concat!(
            "flexColumns.musicResponsiveListItemFlexColumnRenderer.text",
            mask!($text),
            ",fixedColumns.musicResponsiveListItemFixedColumnRenderer.text",
            mask!(text_plain),
            ",thumbnail",
            mask!(thumb_renderer),
            ",",
            mask!(row_badges),
            ",playlistItemData(videoId,playlistSetVideoId),",
            mask!(play_nav),
            ".",
            mask!(watch_track_ep)
        )
    };
    (like_status) => {
        "menu.menuRenderer.topLevelButtons.likeButtonRenderer.likeStatus"
    };
    (list_item) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_track_core, text_nav),
            ",navigationEndpoint.",
            mask!(browse_ep),
            ",",
            mask!(like_status),
            ")"
        )
    };
    (list_item_anon) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_track_core, text_nav),
            ",navigationEndpoint.",
            mask!(browse_ep),
            ")"
        )
    };
    (list_item_track) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_track_core, text_nav),
            ",",
            mask!(like_status),
            ")"
        )
    };
    (list_item_track_anon) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_track_core, text_nav),
            ")"
        )
    };
    // Signed-in Home reads watchEndpoint.playlistId on flexColumns to spot Song mixes.
    (home_list_item) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_track_core, home_text_nav),
            ",",
            mask!(like_status),
            ")"
        )
    };
    (list_item_delete) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_track_core, text_nav),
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
            mask!(list_item_track_core, text_nav),
            ",",
            mask!(upload_delete_menu),
            ")"
        )
    };
    (list_item_history) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_track_core, text_nav),
            ",",
            mask!(like_status),
            ",",
            mask!(history_menu),
            ")"
        )
    };
    (list_item_index) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_track_core, text_nav),
            ",",
            mask!(like_status),
            ",index",
            mask!(text_plain),
            ")"
        )
    };
    (list_item_index_anon) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_track_core, text_nav),
            ",index",
            mask!(text_plain),
            ")"
        )
    };
    (list_item_index_delete) => {
        concat!(
            "musicResponsiveListItemRenderer(",
            mask!(list_item_track_core, text_nav),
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
            mask!(list_item_track_core, text_nav),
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
            ",secondTitle",
            mask!(text_browse),
            ",thumbnail",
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
    (carousel_header) => {
        concat!(
            "musicCarouselShelfBasicHeaderRenderer(",
            "title",
            mask!(header_title),
            ",thumbnail.musicThumbnailRenderer.",
            mask!(thumbs),
            ",moreContentButton.buttonRenderer.navigationEndpoint(",
            mask!(browse_ep),
            ",searchEndpoint.query))"
        )
    };
    // Nav buttons are only valid inside plain carousels and grids, never musicShelfRenderer or immersive carousels.
    (section_list_shelves, $row:ident) => {
        concat!(
            "musicCarouselShelfRenderer(header.",
            mask!(carousel_header),
            ",contents(",
            mask!(two_row),
            ",",
            mask!($row),
            ",",
            mask!(multi_row),
            ",",
            mask!(nav_button),
            ")),",
            "musicImmersiveCarouselShelfRenderer(header.",
            mask!(carousel_header),
            ",contents(",
            mask!(two_row),
            ",",
            mask!($row),
            ")),",
            "musicShelfRenderer(title",
            mask!(text_plain),
            ",",
            mask!(cont_data),
            ",bottomEndpoint(",
            mask!(browse_ep),
            ",searchEndpoint.query),contents(",
            mask!($row),
            ",",
            mask!(multi_row),
            ")),",
            "gridRenderer(header.gridHeaderRenderer.title",
            mask!(text_plain),
            ",",
            mask!(cont_data),
            ",items(",
            mask!(two_row),
            ",",
            mask!(nav_button),
            ",",
            mask!(cont_item),
            "))"
        )
    };
    (section_list, $row:ident) => {
        concat!(
            "(",
            mask!(cont_data),
            ",contents(",
            mask!(section_list_shelves, $row),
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
    (playlist_shelf_plain) => {
        mask!(playlist_shelf, list_item_anon)
    };
    (playlist_shelf_track) => {
        mask!(playlist_shelf, list_item_track)
    };
    (playlist_shelf_track_anon) => {
        mask!(playlist_shelf, list_item_track_anon)
    };
    (playlist_shelf_delete) => {
        mask!(playlist_shelf, list_item_delete)
    };
    (playlist_shelf_delete_anon) => {
        mask!(playlist_shelf, list_item_delete_anon)
    };
    // Keeps `playlistId` so Windows can guard against YouTube answering the wrong playlist.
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
    (music_shelf_plain) => {
        mask!(music_shelf, list_item)
    };
    (music_shelf_anon) => {
        mask!(music_shelf, list_item_anon)
    };
    (music_shelf_track) => {
        mask!(music_shelf, list_item_track)
    };
    (music_shelf_track_anon) => {
        mask!(music_shelf, list_item_track_anon)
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
        mask!(appended, list_item_track)
    };
    (appended_track_anon) => {
        mask!(appended, list_item_track_anon)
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
            mask!(text_plain),
            ",footer",
            mask!(text_plain),
            "),messageRenderer"
        )
    };
    (ctx_auth) => {
        "responseContext(visitorData,serviceTrackingParams)"
    };
    (ctx_anon) => {
        "responseContext.visitorData"
    };
    (track_list, $ctx:ident, $p_shelf:ident, $m_shelf:ident, $appended:ident) => {
        concat!(
            mask!($ctx),
            ",contents(twoColumnBrowseResultsRenderer.secondaryContents.sectionListRenderer.contents(",
            "musicPlaylistShelfRenderer",
            mask!($p_shelf),
            ",musicShelfRenderer",
            mask!($m_shelf),
            "),singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents(",
            "musicPlaylistShelfRenderer",
            mask!($p_shelf),
            ",musicShelfRenderer",
            mask!($m_shelf),
            ")),continuationContents(musicPlaylistShelfContinuation",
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
            ",header(musicResponsiveHeaderRenderer(",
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
            ",microformat.microformatDataRenderer.urlCanonical,",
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
            ",musicCarouselShelfRenderer(header.musicCarouselShelfBasicHeaderRenderer.title",
            mask!(text_plain),
            ",contents.",
            mask!(two_row),
            "))),singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents(musicShelfRenderer.contents.",
            mask!($row),
            ",musicCarouselShelfRenderer(header.musicCarouselShelfBasicHeaderRenderer.title",
            mask!(text_plain),
            ",contents.",
            mask!(two_row),
            ")))"
        )
    };
    // The header for an alias's own ID, the top songs, and the carousels' song and video tiles.
    (artist_songs_with, $ctx:ident, $row:ident) => {
        concat!(
            mask!($ctx),
            ",header(musicImmersiveHeaderRenderer(title",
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
            ",header(musicImmersiveHeaderRenderer(title",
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
            mask!(browse_ep),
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
            ",header(musicResponsiveHeaderRenderer(title",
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
    (uploads_tabs, $row:ident) => {
        concat!(
            "contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer(selected,content.sectionListRenderer.contents(",
            "musicShelfRenderer(",
            mask!(cont_data),
            ",contents.",
            mask!($row),
            "),gridRenderer(",
            mask!(cont_data),
            ",items(",
            mask!(two_row),
            ",",
            mask!(cont_item),
            ")),itemSectionRenderer.contents(musicShelfRenderer(",
            mask!(cont_data),
            ",contents.",
            mask!($row),
            "),gridRenderer(",
            mask!(cont_data),
            ",items(",
            mask!(two_row),
            ",",
            mask!(cont_item),
            ")),messageRenderer)))"
        )
    };
    (next_batch_with, $ctx:ident) => {
        concat!(
            mask!($ctx),
            ",continuationContents(gridContinuation(",
            mask!(cont_data),
            ",items(",
            mask!(two_row),
            ",",
            mask!(nav_button),
            ",",
            mask!(cont_item),
            ")),musicShelfContinuation",
            mask!(music_shelf_anon),
            ",musicPlaylistShelfContinuation",
            mask!(playlist_shelf_plain),
            "),onResponseReceivedActions.appendContinuationItemsAction.continuationItems(",
            mask!(two_row),
            ",",
            mask!(list_item_anon),
            ",",
            mask!(multi_row),
            ",",
            mask!(cont_item),
            ")"
        )
    };
}

// Home, Explore & Browse

const BROWSE_AUTH: &str = concat!(
    mask!(ctx_auth),
    ",contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer",
    mask!(section_list, home_list_item),
    ",continuationContents.sectionListContinuation",
    mask!(section_list, home_list_item)
);

const BROWSE_ANON: &str = concat!(
    mask!(ctx_anon),
    ",contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer",
    mask!(section_list, list_item_anon),
    ",continuationContents.sectionListContinuation",
    mask!(section_list, list_item_anon)
);

/// Signed-in Home's first page with the mood chips over it.
pub const HOME_FEED: &str = concat!(
    mask!(ctx_auth),
    ",contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer(",
    "header.chipCloudRenderer.chips.chipCloudChipRenderer(text",
    mask!(text_plain),
    ",navigationEndpoint.browseEndpoint(browseId,params)),",
    mask!(cont_data),
    ",contents(",
    mask!(section_list_shelves, home_list_item),
    "))"
);

/// A song's Related tab: its shelves at the answer's root.
pub const RELATED: &str = concat!(
    "contents.sectionListRenderer",
    mask!(section_list, list_item_track_anon)
);

/// Single-column section-list browse pages and continuations.
pub fn browse(authenticated: bool) -> &'static str {
    if authenticated {
        BROWSE_AUTH
    } else {
        BROWSE_ANON
    }
}

/// Moods & genres grid chips alone.
pub const MOODS_AND_GENRES: &str = concat!(
    mask!(ctx_anon),
    ",contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.gridRenderer.items.",
    mask!(nav_button)
);

/// Single genre page: title header plus playlist carousels and grids.
pub const GENRE_PAGE: &str = concat!(
    mask!(ctx_anon),
    ",header.musicHeaderRenderer.title",
    mask!(text_plain),
    ",contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer",
    mask!(section_list, list_item_anon)
);

/// Shelf and grid continuation batches from `/browse`, always asked signed out.
pub const NEXT_BATCH: &str = mask!(next_batch_with, ctx_anon);

// Playlists, Albums, Artists & Podcasts

const PLAYLIST_TRACKS_AUTH: &str = mask!(
    track_list,
    ctx_auth,
    playlist_shelf_track,
    music_shelf_track,
    appended_track
);

const PLAYLIST_TRACKS_ANON: &str = mask!(
    track_list,
    ctx_anon,
    playlist_shelf_track_anon,
    music_shelf_track_anon,
    appended_track_anon
);

const PLAYLIST_TRACKS_AUTH_DELETE: &str = mask!(
    track_list,
    ctx_auth,
    playlist_shelf_delete,
    music_shelf_delete,
    appended_delete
);

const PLAYLIST_TRACKS_ANON_DELETE: &str = mask!(
    track_list,
    ctx_anon,
    playlist_shelf_delete_anon,
    music_shelf_delete_anon,
    appended_delete_anon
);

/// Playlist track lists and continuations, keeping delete entities only for uploads.
pub fn playlist_tracks(authenticated: bool, include_delete_menu: bool) -> &'static str {
    match (authenticated, include_delete_menu) {
        (true, false) => PLAYLIST_TRACKS_AUTH,
        (false, false) => PLAYLIST_TRACKS_ANON,
        (true, true) => PLAYLIST_TRACKS_AUTH_DELETE,
        (false, true) => PLAYLIST_TRACKS_ANON_DELETE,
    }
}

const VIDEO_IDS_ONLY_AUTH: &str = mask!(
    track_list,
    ctx_auth,
    video_id_playlist_shelf,
    video_id_music_shelf,
    appended_video_ids
);

const VIDEO_IDS_ONLY_ANON: &str = mask!(
    track_list,
    ctx_anon,
    video_id_playlist_shelf,
    video_id_music_shelf,
    appended_video_ids
);

/// Minimal playlist video IDs and entry IDs for duplicate checking on `add_missing`.
pub fn video_ids_only(authenticated: bool) -> &'static str {
    if authenticated {
        VIDEO_IDS_ONLY_AUTH
    } else {
        VIDEO_IDS_ONLY_ANON
    }
}

const PLAYLIST_PAGE_AUTH: &str = mask!(playlist_page_with, ctx_auth, buttons_save, list_item_track);
const PLAYLIST_PAGE_ANON: &str = mask!(
    playlist_page_with,
    ctx_anon,
    buttons_none,
    list_item_track_anon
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

/// Artist releases alone for Release Radar, skipping top songs, bio, banner and radio buttons.
pub const ARTIST_RELEASES: &str = concat!(
    mask!(ctx_anon),
    ",header(musicImmersiveHeaderRenderer(title",
    mask!(text_plain),
    ",shareEndpoint.shareEntityEndpoint.serializedShareEntity),musicVisualHeaderRenderer(title",
    mask!(text_plain),
    ")),contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.musicCarouselShelfRenderer(header.musicCarouselShelfBasicHeaderRenderer(title",
    mask!(text_plain),
    ",moreContentButton.buttonRenderer.navigationEndpoint.",
    mask!(browse_ep),
    "),contents.",
    mask!(two_row),
    ")"
);

/// Artist discography grid (`MPAD`) for full album and single lists.
pub const ARTIST_DISCOGRAPHY: &str = concat!(
    mask!(ctx_anon),
    ",header.musicHeaderRenderer.title",
    mask!(text_plain),
    ",contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.gridRenderer(",
    mask!(cont_data),
    ",items(",
    mask!(two_row),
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
    ",contents.tabbedSearchResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.musicCardShelfRenderer(",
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

/// Filtered search shelf for one `SearchKind`.
pub const SEARCH_FILTERED: &str = concat!(
    mask!(ctx_anon),
    ",contents.tabbedSearchResultsRenderer.tabs.tabRenderer(selected,content.sectionListRenderer.contents.musicShelfRenderer(title",
    mask!(text_plain),
    ",",
    mask!(cont_data),
    ",contents(",
    mask!(list_item),
    ",",
    mask!(multi_row),
    ")))"
);

/// Continuation batch for `/search` (`SearchResponse` has no `onResponseReceivedActions`).
pub const SEARCH_CONTINUATION: &str = concat!(
    mask!(ctx_anon),
    ",continuationContents.musicShelfContinuation(",
    mask!(cont_data),
    ",contents(",
    mask!(list_item_anon),
    ",",
    mask!(multi_row),
    "))"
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
    mask!(text_plain),
    ",serviceEndpoint.feedbackEndpoint.feedbackToken)"
);

// Library, History & Uploads

/// Library list continuation batches (playlists, albums, artists, songs, podcasts).
pub const LIBRARY_SHELF: &str = concat!(
    mask!(ctx_auth),
    ",continuationContents(sectionListContinuation.contents(gridRenderer(",
    mask!(cont_data),
    ",items(",
    mask!(two_row),
    ",",
    mask!(cont_item),
    ")),musicShelfRenderer",
    mask!(music_shelf_plain),
    ",itemSectionRenderer.contents(gridRenderer(",
    mask!(cont_data),
    ",items(",
    mask!(two_row),
    ",",
    mask!(cont_item),
    ")),musicShelfRenderer",
    mask!(music_shelf_plain),
    ",messageRenderer)),gridContinuation(",
    mask!(cont_data),
    ",items(",
    mask!(two_row),
    ",",
    mask!(cont_item),
    ")),musicShelfContinuation",
    mask!(music_shelf_plain),
    "),onResponseReceivedActions.appendContinuationItemsAction.continuationItems(",
    mask!(two_row),
    ",",
    mask!(list_item),
    ",",
    mask!(multi_row),
    ",",
    mask!(cont_item),
    ")"
);

/// Liked music card (`VLLM`) cover and count without full track metadata.
pub const LIKED_MUSIC_CARD: &str = concat!(
    mask!(ctx_auth),
    ",header(musicResponsiveHeaderRenderer(secondSubtitle",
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
    mask!(video_id_row),
    ",",
    mask!(cont_item),
    ")),musicShelfRenderer(",
    mask!(cont_data),
    ",contents.",
    mask!(video_id_row),
    "))),singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents(musicPlaylistShelfRenderer(",
    mask!(cont_data),
    ",contents(",
    mask!(video_id_row),
    ",",
    mask!(cont_item),
    ")),musicShelfRenderer(",
    mask!(cont_data),
    ",contents.",
    mask!(video_id_row),
    ")))"
);

/// Listening history shelves with each row's remove-from-history feedback token.
pub const HISTORY: &str = concat!(
    mask!(ctx_auth),
    ",contents.singleColumnBrowseResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.musicShelfRenderer.contents.",
    mask!(list_item_history)
);

const UPLOADS_WITH_DELETE: &str =
    concat!(mask!(ctx_auth), ",", mask!(uploads_tabs, list_item_delete));
const UPLOADS_WITHOUT_DELETE: &str = concat!(mask!(ctx_auth), ",", mask!(uploads_tabs, list_item));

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
    ",header.musicHeaderRenderer.title",
    mask!(text_plain),
    ",",
    mask!(uploads_tabs, list_item_delete)
);

// Radio, Rating, Lyrics, Credits & Edits

/// Like button status plus the Lyrics tab endpoint from `/next`, warming the lyrics cache.
pub const RATING: &str = concat!(
    "playerOverlays.playerOverlayRenderer.actions.likeButtonRenderer.likeStatus,",
    "responseContext.serviceTrackingParams,",
    mask!(watch_next_tabs_endpoint)
);

const RADIO_AUTH: &str = concat!(mask!(ctx_auth), ",", mask!(watch_next_panel, panel_item));
const RADIO_ANON: &str = concat!(
    mask!(ctx_anon),
    ",",
    mask!(watch_next_panel, panel_item_anon)
);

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
    mask!(text_plain),
    ",containsSelectedVideos)"
);

/// Signed-in write calls whose response body isn't read (likes and playlist delete).
pub const SIGNED_IN_ONLY: &str = "responseContext.serviceTrackingParams";

/// Newly created playlist ID alone.
pub const CREATE_PLAYLIST_RESPONSE: &str = "responseContext.serviceTrackingParams,playlistId";

/// Write calls checked only for engagement-panel refusals.
pub const EDIT_RESPONSE: &str = "responseContext.serviceTrackingParams,actions";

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
    mask!(text_plain),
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
            ("browse(auth)", browse(true)),
            ("browse(anon)", browse(false)),
            ("HOME_FEED", HOME_FEED),
            ("RELATED", RELATED),
            ("MOODS_AND_GENRES", MOODS_AND_GENRES),
            ("GENRE_PAGE", GENRE_PAGE),
            ("NEXT_BATCH", NEXT_BATCH),
            ("playlist_tracks(auth,false)", playlist_tracks(true, false)),
            ("playlist_tracks(anon,false)", playlist_tracks(false, false)),
            ("playlist_tracks(auth,true)", playlist_tracks(true, true)),
            ("playlist_tracks(anon,true)", playlist_tracks(false, true)),
            ("video_ids_only(auth)", video_ids_only(true)),
            ("video_ids_only(anon)", video_ids_only(false)),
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
            ("ARTIST_RELEASES", ARTIST_RELEASES),
            ("ARTIST_DISCOGRAPHY", ARTIST_DISCOGRAPHY),
            ("podcast_header(auth)", podcast_header(true)),
            ("podcast_header(anon)", podcast_header(false)),
            ("SEARCH_TOP_RESULT", SEARCH_TOP_RESULT),
            ("SEARCH_FILTERED", SEARCH_FILTERED),
            ("SEARCH_CONTINUATION", SEARCH_CONTINUATION),
            ("SEARCH_SUGGESTIONS", SEARCH_SUGGESTIONS),
            ("SEARCH_HISTORY", SEARCH_HISTORY),
            ("LIBRARY_SHELF", LIBRARY_SHELF),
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
            MOODS_AND_GENRES,
            GENRE_PAGE,
            NEXT_BATCH,
            playlist_tracks(false, false),
            video_ids_only(false),
            playlist_page(false),
            album(false, false),
            RADAR_ALBUM,
            artist(false),
            artist_top_songs(false),
            ARTIST_RELEASES,
            ARTIST_DISCOGRAPHY,
            podcast_header(false),
            radio(false),
            SEARCH_TOP_RESULT,
            SEARCH_FILTERED,
            SEARCH_CONTINUATION,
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
        assert!(browse(true).contains("responseContext(visitorData,serviceTrackingParams)"));
        assert!(radio(true).contains("responseContext(visitorData,serviceTrackingParams)"));
    }

    #[test]
    fn commit_5_playlist_add_and_delete_fixes_and_windows_adaptations_hold() {
        // playlistAddToOptionRenderer has no thumbnail, and delete has no actions.
        assert!(GET_ADD_TO_PLAYLIST.contains("playlistId"));
        assert!(GET_ADD_TO_PLAYLIST.contains("title(simpleText,runs.text)"));
        assert!(GET_ADD_TO_PLAYLIST.contains("containsSelectedVideos"));
        assert!(!GET_ADD_TO_PLAYLIST.contains("thumbnail"));
        assert_eq!(SIGNED_IN_ONLY, "responseContext.serviceTrackingParams");
        assert!(!SIGNED_IN_ONLY.contains("actions"));

        // Windows parser adaptations.
        assert!(SEARCH_TOP_RESULT.contains(
            "buttons.buttonRenderer(icon.iconType,command.watchPlaylistEndpoint.playlistId)"
        ));
        for mask in [playlist_page(true), playlist_page(false)] {
            let shelves = bodies("musicPlaylistShelfRenderer(", mask);
            assert!(!shelves.is_empty());
            assert!(shelves.iter().all(|s| s.starts_with("playlistId,")));
        }
        for mask in [
            RATING,
            radio(true),
            radio(false),
            LYRICS_NEXT,
            LYRICS_NEXT_WITH_LENGTH,
        ] {
            assert!(mask.contains("tabs.tabRenderer(unselectable,endpoint.browseEndpoint("));
        }

        // Search masks never include browse-only `onResponseReceivedActions`.
        for mask in [
            SEARCH_TOP_RESULT,
            SEARCH_FILTERED,
            SEARCH_CONTINUATION,
            SEARCH_SUGGESTIONS,
        ] {
            assert!(!mask.contains("onResponseReceivedActions"));
        }

        // Delete entity command is kept only for uploads.
        assert!(!album(true, false).contains("musicDeletePrivatelyOwnedEntityCommand"));
        assert!(album(true, true).contains("musicDeletePrivatelyOwnedEntityCommand"));
        assert!(!uploads(false).contains("musicDeletePrivatelyOwnedEntityCommand"));
        assert!(uploads(true).contains("musicDeletePrivatelyOwnedEntityCommand"));
        assert!(!playlist_tracks(true, false).contains("musicDeletePrivatelyOwnedEntityCommand"));
        assert!(playlist_tracks(true, true).contains("musicDeletePrivatelyOwnedEntityCommand"));

        // Signed-in Home keeps watchEndpoint.playlistId; non-Home rows omit it.
        let home_rows = bodies("musicResponsiveListItemRenderer(", browse(true));
        assert!(!home_rows.is_empty());
        assert!(
            home_rows
                .iter()
                .all(|r| r.contains("watchEndpoint(videoId,playlistId,"))
        );
        for mask in [browse(false), playlist_tracks(true, false), SEARCH_FILTERED] {
            let rows = bodies("musicResponsiveListItemRenderer(", mask);
            assert!(!rows.is_empty());
            assert!(rows.iter().all(|r| !r.contains("playlistId")));
        }

        // Replays mask splits chapters cleanly.
        assert!(!replays_markers(false).contains("multiMarkersPlayerBarRenderer"));
        assert!(replays_markers(true).contains("multiMarkersPlayerBarRenderer"));

        // Trimmed payload masks stay lean.
        assert!(!LIKED_MUSIC_CARD.contains("flexColumns"));
        assert!(LIKED_MUSIC_CARD.contains("playlistItemData(videoId,playlistSetVideoId)"));
        assert!(ACCOUNTS_LIST.contains("pageIdToken.pageId"));
        assert!(ACCOUNTS_LIST.contains("serviceTrackingParams"));
        for mask in [artist(true), artist(false)] {
            assert!(mask.contains(",musicVisualHeaderRenderer),"));
        }
        // Playing an artist queues its carousels' songs and videos, but no release tiles.
        for mask in [artist_top_songs(true), artist_top_songs(false)] {
            let tiles = bodies("musicTwoRowItemRenderer(", mask);
            assert_eq!(tiles.len(), 1);
            assert!(tiles[0].contains("navigationEndpoint.watchEndpoint("));
            assert!(!mask.contains("subscriptionButton"));
        }
        assert!(artist_top_songs(true).contains("likeStatus"));
        for mask in [browse(true), browse(false)] {
            assert!(mask.contains(
                "musicImmersiveCarouselShelfRenderer(header.musicCarouselShelfBasicHeaderRenderer("
            ));
        }
        for mask in [
            playlist_tracks(false, false),
            playlist_page(false),
            album(false, false),
            artist(false),
            RELATED,
        ] {
            let rows = bodies("musicResponsiveListItemRenderer(", mask);
            assert!(!rows.is_empty());
            assert!(rows.iter().all(|r| !r.contains("likeButtonRenderer")));
            assert!(
                rows.iter()
                    .all(|r| !r.contains(",navigationEndpoint.browseEndpoint."))
            );
        }
        assert!(!radio(false).contains("likeButtonRenderer"));
        assert!(radio(true).contains("likeButtonRenderer"));
    }
}
