# DJ Playlist toolkit

Desktop app that takes a Spotify, YouTube, SoundCloud or Beatport playlist and downloads its tracks from Soulseek in lossless (FLAC / WAV), with optional conversion to AIFF for Pioneer DJ gear.

Built with [Tauri](https://tauri.app) (Rust + React).

---

## Installation

Download the latest installer from the [Releases](../../releases/latest) page:

| Platform | File |
|----------|------|
| Windows | `DJ Playlist toolkit_x64-setup.exe` (recommended) |
| Windows | `DJ Playlist toolkit_x64_en-US.msi` (alternative) |
| macOS (Intel + Apple Silicon) | `DJ Playlist toolkit_universal.dmg` |

**sldl**, **ffmpeg** and **yt-dlp** are downloaded automatically on first launch. No manual setup required.

---

The app looks for a new release each time it starts. On an untouched home page it installs it and restarts by itself; otherwise an update button appears at the top. Versions up to 0.2.11 don't have this: install the next one by hand.

## Usage

1. Paste a playlist link and hit **Analyser**:
   - **Spotify**: playlist or album link. No login needed, but only the first 100 tracks are read. For longer playlists, export a CSV from [exportify.net](https://exportify.net) and drop it on the app.
   - **SoundCloud**: playlist, track, or a profile's likes (`https://soundcloud.com/<user>/likes`).
   - **YouTube**: playlist link.
   - **Beatport**: playlist (`beatport.com/library/playlists/…`), release (`beatport.com/release/…`) or single track (`beatport.com/track/…`) link. Beatport blocks automated requests, so the app loads the page in a hidden Beatport window, shown only when there is something to do: tick "Verify you are human", or log in for a library playlist (releases and tracks need no account). The window closes on its own once the list is read. A track link also gives the track's length, which helps Soulseek pick the right version. Artist, title with its mix ("Original Mix" left out) and label are kept.
   - **Plain text**: "Ou colle une liste de morceaux en texte", one track per line as `Title - Artist` or `Artist - Title` (a switch picks the order). Leading numbers and timestamps are ignored.
2. Pick the tracks and the folder name. DJ sets are unticked by default and tagged "set": anything 25 min or longer, or 12 min or longer with a set-like title (set, mix, podcast, b2b, live at, @ venue…). "Inclure les sets" ticks them back.
3. Choose the quality: **FLAC / WAV** (a 320 kbps MP3 is accepted only when no lossless file exists) or **MP3 320**.
4. Optionally:
   - **Convertir en AIFF Pioneer**: AIFF 16-bit / 44.1 kHz with title, artist and cover art. Every FLAC / WAV / M4A in the folder is converted, earlier runs included. MP3s stay MP3.
   - **Secours SoundCloud** (SoundCloud sources): tracks not found on Soulseek are taken from SoundCloud. The artist's original file (FLAC/WAV) when downloads are allowed and a SoundCloud token is set in ⚙, named normally; otherwise the 160 kbps stream, with `(SC)` in the file name.
   - **Secours YouTube** (YouTube sources): tracks not found on Soulseek are taken from YouTube as MP3 320 (YouTube audio is ~160 kbps at best), with `(YT)` in the file name.
   - **Secours SoundCloud puis YouTube** (text lists, Beatport): tracks not found on Soulseek are searched on SoundCloud, then YouTube. A result must carry the title and the artist's name, last 3 to 20 min, and not be a snippet/preview or another version (remix, live…). Tags are set to the list's artist and title.
5. Enter your Soulseek account in ⚙ (a new username/password pair creates the account on first login). Optionally add your SoundCloud token (cookie `oauth_token` on soundcloud.com).
6. Hit **Télécharger**. Files land in `Music/SLDL/<playlist name>/`.

Running the same playlist again into the same folder only fetches tracks that are new or were missing.

---

## Dev

```bash
npm install
npm run tauri dev
```

Requires [Rust](https://rustup.rs) and [Node.js](https://nodejs.org) 20+.

```bash
cd src-tauri && cargo test --lib                 # unit tests
cd src-tauri && cargo test --lib -- --ignored    # live Spotify / SoundCloud checks
```
