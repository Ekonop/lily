<div align="center">

<img src="docs/banner.svg" width="100%" alt="Lily: a native YouTube Music client for Windows">

<br>

[![Release](https://img.shields.io/github/v/release/Visxoz/lily?style=flat&labelColor=18181b&color=d65db1&label=release)](https://github.com/Visxoz/lily/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/Visxoz/lily/total?style=flat&labelColor=18181b&color=d65db1&label=downloads)](https://github.com/Visxoz/lily/releases)
[![Windows 10 and 11](https://img.shields.io/badge/Windows-10%20%7C%2011-0078d4?style=flat&labelColor=18181b&logo=windows11&logoColor=white)](#install)
[![Licence](https://img.shields.io/github/license/Visxoz/lily?style=flat&labelColor=18181b&color=3f3f46&label=licence)](LICENSE)

<br>

<a href="https://github.com/Visxoz/lily/releases/latest"><img src="docs/download.svg" width="300" alt="Download for Windows"></a>&nbsp;&nbsp;<a href="https://github.com/Visxoz/Lily-ios"><img src="docs/iphone.svg" width="300" alt="Lily for iPhone"></a>

<br>

<img src="docs/hero.svg" width="100%" alt="Lily in the dark look on NewJeans' artist page, playing Ditto, with the lyrics panel beside it showing the sung line in Korean with its romanisation and English translation beneath">

<img src="docs/hero-captions.svg" width="100%" alt="Lyrics word by word, translated and romanised; moving covers, from Spotify Canvas and Apple Music covers; and native, one 39 MB exe drawn by the GPU">

<br>

**[Why Lily](#why-lily)** · **[And more](#and-more)** · **[Looks](#make-it-yours)** · **[Install](#install)** · **[Your account](#your-account)** · **[Under the hood](#under-the-hood)**

</div>

## Why Lily

<table>
<tr>
<td width="33%" valign="top">

### Moving covers
Turn on **Animated artwork** in **Settings ▸ Appearance** and the full-screen player plays the song's Spotify Canvas once you sign in to Spotify there, or else the album's moving cover from Apple Music, or Tidal's where Apple Music has none.

</td>
<td width="33%" valign="top">

### Lyrics, word by word
Synced lyrics beside the page or full screen, lit up word by word where Apple Music, QQ Music or KuGou time them so, with duets' second voice and backing vocals set apart. Click a line to jump to it, pick another source, search LRCLIB and NetEase by hand, or fall back to YouTube's captions, and nudge the timing. **Fill in censored words** restores asterisked words from agreeing sites; any lyrics can be translated, other scripts romanised, and a few lines shared as a picture.

</td>
<td width="33%" valign="top">

### Automix
Blends each song into the next like a DJ: over a fade-out or a quiet intro, on the beat and the bar when the tempos match, trading the bass so only one plays, and using singing detection and timed lyrics to keep two singers apart. Turn it on, or a plain crossfade, in **Settings ▸ Playback**. The optional **Automix models** download adds beat, bar and vocal detection locally on this PC; if you have beat detection already, click **Update** to add the vocal models. With Automix off, songs follow on gaplessly.

</td>
</tr>
<tr>
<td width="33%" valign="top">

### Sound
256 kbps Opus with Premium, a live codec and bitrate badge opening **Stats for nerds**, volume levelling, a ten-band equaliser with AutoEq's correction for your headphones, room, hall and cathedral reverb, crossfeed, mono and balance, and a speed control that keeps the pitch.

</td>
<td width="33%" valign="top">

### Keeps playing offline
Download songs, albums and playlists, and play your own music folders beside them; failed downloads show why they stopped so you can retry one or all of them. With **Play your own audio files** on, matching FLAC and M4A files from your folders play in place of the stream. While a song plays, the next ones are read ahead in full, so a dropped connection needn't stop the music.

</td>
<td width="33%" valign="top">

### Smart Shuffle
Click shuffle until it sparkles and Lily slips a recommended song, marked with a sparkle, in after every three or four of yours. Plain shuffle spreads each artist's songs apart, so the same voice rarely comes twice in a row.

</td>
</tr>
<tr>
<td width="33%" valign="top">

### Replay and Release Radar
**Replay** counts what you play on your PC: your top songs, artists and albums for Today, Yesterday, This week, Last week, a month, a year, all time or custom dates, per-artist stats (**You and this artist**) on artist pages, and a year's story to flick through and share. **Release Radar** gathers the new releases of the artists you follow and play.

</td>
<td width="33%" valign="top">

### Bring your playlists
Import a playlist straight from Spotify once you've signed in to it for moving covers, or from a CSV, M3U, M3U8 or text file (including Google Takeout and Exportify), and export any playlist to CSV, JSON or M3U8. Each imported song is matched to the same recording on YouTube Music, leaving out karaoke and sped-up versions.

</td>
<td width="33%" valign="top">

### Native
A single exe in Rust, drawn by the GPU, with a mini player that stays on top. It reopens on the song you left, at the second you left it, and minimised gets by on about 34 MB of RAM. Its taskbar icon's jump list offers Search, Downloads and Play, as do `lily.exe --search <words>`, `--downloads` and `--play <song link>`.

</td>
</tr>
</table>

<img src="docs/fullscreen.png" width="100%" alt="The full-screen player on Kanye West's Flashing Lights: Graduation's moving cover fills the window behind the album cover, its title and the next song, beside large synced lyrics">

<img src="docs/shots.svg" width="100%" alt="The queue beside Tame Impala's Currents, shuffled, with two Smart Shuffle picks marked with a sparkle among the album's songs, and the Downloads page, listing downloaded songs from several albums">

## And more

- **Google Cast**: send playback to Cast speakers and TVs on your local network, with synced queue and volume.
- **Podcasts**: search and save shows, each episode picks up where you left it, and any show can keep its own speed.
- **SponsorBlock**: skip non-music parts of music videos, and sponsors, promos, intros or outros in podcast episodes.
- **Block artists**: an artist's songs stay out of every queue unless you pick one yourself, and **Block AI music** keeps out the artists a community list names as AI.
- **Most replayed**: YouTube's heat map sits faintly under the seek bar, and **Best part** jumps to the song's peak.
- **Sleep timer**: stop after a preset or custom duration up to 12 hours, at the end of the song, or after a few more songs.
- **Queue options**: avoid duplicates when queuing tracks, or keep your queue intact when clicking a song in a list.
- **Browsing and search**: filter tracks on any page with **Find in this page** (`Ctrl+Shift+F`), search across Settings, pick your **Start page**, and hide cards from **Listen again** (restorable in Settings).
- **Keep screen on**: keep the display awake while playing in the full player or with lyrics open, yielding to Windows Battery Saver.
- **History**: remove a play, with Undo, or pause history altogether.
- **Fade on skip**: turn it on in Settings and Next and Previous fade the song out rather than cut it.
- **Backup**: save your settings (and, if you choose, local playlists, Replay stats, hand-picked lyrics and song versions, and episode positions) to a file and restore them on another PC.

## Make it yours

<img src="docs/looks.svg" width="100%" alt="Three looks, Black, Dark and Light, and nine accents: Lily's orchid, Red, Orange, Green, Teal, Blue, Purple, Pink, or one from the artwork">

Lily speaks the language Windows shows, or one picked in Settings: English, Brazilian Portuguese, Chinese (Simplified), French, German, Italian, Japanese, Korean, Russian, Spanish and Turkish.

## Install

### Linux

This fork ships Linux builds only, from the [Linux releases](https://github.com/Ekonop/lily/releases). Unpack and run its installer:

```bash
tar -xzf lily-<version>-linux-x86_64.tar.gz
cd lily-<version>-linux-x86_64
./install-linux.sh        # the binary, the menu entry and the icon
```

`./install-linux.sh --prefix DIR` installs elsewhere and `--uninstall` removes it. Start Lily from the app menu so the desktop knows its app id (global shortcuts need it). See [`docs/linux-port/`](docs/linux-port/) for the port's notes.

On Linux, everything in this README works natively (Rust + Slint on FemtoVG, PipeWire/PulseAudio/ALSA audio, MPRIS, the StatusNotifierItem tray, the file chooser, start at sign-in), plus:

- **Global shortcuts** through the desktop's `GlobalShortcuts` portal (Settings ▸ Hotkeys)
- **Lossless** FLAC from Monochrome (Settings ▸ Playback, opt-in behind a consent dialog)
- **Wide stereo** beside crossfeed, mono and balance (Settings ▸ Sound)
- Desktop notifications, portal media keys, single-instance handover, data in `$XDG_DATA_HOME/lily`
- A **local MCP server** for coding agents: `lily --mcp` (stdio) with tools to search, play, queue, pause, skip, seek and set volume in the running app

Not yet on Linux: Jam's UI (its protocol and session are ported and tested, but not wired to the player).

### Windows and macOS

Grab one from the [latest release](https://github.com/Visxoz/lily/releases/latest):

- **Installer**, `lily_<version>_x64-setup.exe`: installs for your account only, with no admin prompt.
- **Portable**, `lily_<version>_x64-portable.exe`: put it anywhere and run it.

Both keep themselves up to date, checking each download against the release's SHA-256 checksums.

> [!NOTE]
> The app isn't code-signed yet, so SmartScreen may say it "protected your PC": choose **More info**, then **Run anyway**. If Smart App Control blocks it, right-click the file, choose **Properties**, tick **Unblock**, and run it again.

> [!WARNING]
> Lily is an unofficial client. It uses YouTube's undocumented API, which is against YouTube's terms of service. Google could ask you to confirm you're not a bot or sign the session out, and could in principle restrict the account. A separate account is the safest choice.

## Your account

Lily works signed out. Choose **Sign in** in the sidebar, then **Sign in with Google**, and sign in on Google's own page. You can sign in to more than one Google account and switch between accounts or brand channels in **Settings ▸ Account**. Home, Library and history become yours, and you can save albums and playlists, subscribe to artists, edit your own playlists, and pin songs, albums, playlists, shows and artists to the top of Library; pinned playlists also lead the sidebar. Library's **More** menu opens Replay, Release Radar, your uploads and playlist import. What you play counts towards your YouTube history unless you turn off **YouTube history** in **Settings ▸ Account**. Sign-ins are kept encrypted for your Windows account only. Signing in uses Microsoft Edge WebView2, which comes with Windows 11 and most Windows 10 PCs.

Discord's status and Last.fm and ListenBrainz scrobbling are in **Settings ▸ Account** too, including loving liked songs on Last.fm and setting the scrobble threshold.

## Under the hood

Everything you see and hear is native code, written in Rust. A browser engine (WebView2) appears only to show Google's or Spotify's sign-in page, and, out of sight, for the lyrics hub's Cloudflare check and to mint BotGuard PO tokens offline.

<details>
<summary><b>How it works</b></summary>
<br>

```mermaid
flowchart LR
    yt(["YouTube Music"]) -->|InnerTube API| pages["Pages, search,<br/>radio, lyrics"]
    yt -->|player endpoint| url["Stream URL<br/>visionOS, WEB_REMIX (PO token),<br/>then IOS_PRODUCER"]
    premium["Premium<br/>web player's code, cut down by oxc,<br/>run in a throwaway QuickJS"] -.-> url
    url --> dl["Download<br/>1 MB ranges, into memory"]
    dl --> dec["Decode<br/>Symphonia, libopus"]
    dec --> fx["Levelling, EQ,<br/>gapless, Automix"]
    fx --> out(["WASAPI"])
    pages --> ui["Slint UI<br/>Skia on Direct3D 12"]
```

Most YouTube clients get stream URLs that YouTube's player JavaScript has to unscramble. The visionOS client gets plain ones, so the app asks as that client and needs no JavaScript engine; if visionOS stops working, it falls back to the web client (`WEB_REMIX`) with an offline BotGuard PO token, and then to YouTube's iPhone producer app (`IOS_PRODUCER`). With Premium, the app unscrambles the web player's URLs itself, in a short-lived QuickJS context with a cut-down copy of the player.

The app talks only to YouTube's hosts, checked against an allowlist, plus GitHub for updates, AutoEq headphone corrections, the optional Automix models (`Visxoz/lily` `models-v1`) and, with **Block AI music** on, the list of AI artists; Apple Music's, Spotify's, Deezer's and Tidal's for moving covers (with the setting on, sent the playing song's title, artist and album; Deezer only where Apple Music has none, Tidal then only the song's ISRC); Better Lyrics' hub, lrc.red, LRCLIB, KuGou (Tencent Music, in China) and NetEase Cloud Music (`music.163.com`, in China) for lyrics (sent a song's title, artist and length while lyrics are open, and the hub its video ID too; KuGou only when the others have no word timing, NetEase only when the others have no timed lines or when you search by hand alongside LRCLIB); Better Lyrics' translation service and then Google Translate once you turn on **Translation** for lyrics without their own (sent the lyrics' lines and your Windows language); SponsorBlock (`sponsor.ajay.app`, sent only a short hash prefix of the video ID); and Last.fm and ListenBrainz if you connect them. Google Cast talks only to receivers on your local network over mDNS and TLS. Romanisation is made on the PC.

It follows a proxy set by hand in Windows' settings, or one of your own in **Settings ▸ Account**, used from Lily's next start, and keeps everything in `%APPDATA%\Lily`.

</details>

<details>
<summary><b>Building from source</b></summary>
<br>

You need Rust with the MSVC toolchain. Five crates (four of Slint's and `symphonia-format-mkv`) are built from `vendor/` with patches from `patches/` applied, so vendor them once after cloning, and again after updating Slint or Symphonia:

```powershell
./scripts/vendor-patched.ps1
```

```powershell
cargo run              # debug build with logging
cargo build --release  # target/release/lily.exe
cargo test
```

See the [offline performance checks](docs/performance.md) for a single-core benchmark run and instructions for reusing a test build.

Every release is built by [GitHub Actions](.github/workflows/release.yml), never on anyone's computer. To check a download (0.1.13 or later) came from there, run `gh attestation verify <exe> --repo Visxoz/lily`.

</details>

## Licence

Lily is free software under the [GNU General Public License, version 3](LICENSE). It builds on [Slint](https://slint.dev) under its GPL-3.0 option, and its YouTube Music client draws on [rustypipe](https://codeberg.org/ThetaDev/rustypipe)'s, which is GPL-3.0.

Lyrics come partly from [Better Lyrics](https://github.com/better-lyrics/better-lyrics)' lyrics hub. Thanks to Better Lyrics for it.

Headphone corrections come from [AutoEq](https://github.com/jaakkopasanen/AutoEq) under the MIT licence. Skip segments come from [SponsorBlock](https://sponsor.ajay.app) under CC BY-NC-SA 4.0.

The optional Automix models download [Beat This!](https://github.com/CPJKU/beat_this) (by Francesco Foscarin, Jan Schlüter and Gerhard Widmer, CPJKU, MIT licence), [EfficientSED FMN10](https://github.com/theMoro/EfficientSED/releases/tag/v0.0.1) and [Open-Unmix HQ](https://zenodo.org/records/3370489) (MIT licence) from [Visxoz/lily `models-v1`](https://github.com/Visxoz/lily/releases/tag/models-v1) to detect beats, bars and vocals locally on this PC. See the [model notes](docs/automix/README.md) and the [EfficientSED](docs/automix/LilyEvents-LICENSE.txt) and [Open-Unmix](docs/automix/LilyVocals-LICENSE.txt) licences.

**Block AI music** in **Settings ▸ Playback** uses the list of AI artists from [spotify-ai-blocker](https://github.com/CennoxX/spotify-ai-blocker), which includes [loved.music](https://loved.music)'s AI Artists list under CC BY 4.0. Thanks to all of them.

<br>

<div align="center">
<sub>Not affiliated with, endorsed by or connected to YouTube or Google. YouTube Music is a trademark of Google LLC.</sub>
</div>
