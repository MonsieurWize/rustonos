# Rustonos

Send the music stored on your Windows PC to Sonos speakers on the same Wi-Fi, over plain UPnP.
Native desktop app built with [Rune](https://github.com/anomalyco/rune).

![Now playing](docs/screenshots/now.png)
![Library](docs/screenshots/library.png)
![Queue](docs/screenshots/queue.png)

## What it does

- **Finds Sonos players** on your network automatically (SSDP) and lists each room in the sidebar.
- **Builds a library** from your Music folder, from files and folders you add or drop on the
  window, or from YouTube links, playlists and searches (zero manual setup — cached locally).
- **Plays on Sonos**: Rustonos embeds a small HTTP media server, gives the speaker a local URL for
  each track and drives playback over UPnP AVTransport and RenderingControl.
- **Controls the speaker**: play/pause, previous/next, seek, volume, and the Sonos queue, with
  status refreshed once a second.
- **Fits the desktop**: frameless window with integrated minimize, maximize and close controls
  (plus dragging, Aero Snap and Windows 11 Snap Layouts), dark and light themes that follow
  Windows, keyboard navigation, focus states, empty states, and a full-window drop target.

## Build and run on Windows

1. Install the Rust toolchain from <https://rustup.rs> (choose the MSVC toolchain) and the
   "Desktop development with C++" workload from the Visual Studio Installer.
2. In PowerShell, from this folder:

   ```powershell
   .\build-windows.ps1
   ```

   This runs `cargo build --release --locked` and copies the result to `dist\rustonos.exe`.
   The first build compiles Rune and takes a few minutes, so it needs an internet connection.
   You can also run it directly with `cargo run --release`.

3. Start `dist\rustonos.exe`. When Windows Firewall asks, allow Rustonos on **Private networks**
   (the speaker needs to reach the embedded media server). If you dismissed the prompt, allow
   `rustonos.exe` in *Windows Security → Firewall & network protection → Allow an app through
   firewall* on Private networks.

If Windows reports a missing `VCRUNTIME140.dll`, install the
[Microsoft Visual C++ Redistributable (x64)](https://aka.ms/vs/17/release/vc_redist.x64.exe).

## Using Rustonos

1. **Pick a speaker** in the sidebar. If none is listed, check that the PC and Sonos are on the
   same network and press **Rescan**.
2. Open **Library**. Rustonos scans your Music folder at launch. Press **Add music** to pick audio
   files, drag files and folders onto the window from Explorer, or press **YouTube** to paste a
   YouTube link, playlist (up to 25 tracks) or search query. MP3, FLAC, M4A/AAC, WAV, AIFF,
   OGG/Opus and WMA are included. Rustonos downloads its own standalone `yt-dlp` binary into its
   local app data folder on first use — nothing to install manually.
3. **Click a track** to play it. The tracks visible in the library (respecting the search field)
   become the Sonos queue, starting at that track. Libraries larger than 150 tracks are queued as a
   150-track window around the chosen track so playback starts quickly.
4. **Now playing** shows artwork derived from the track, the seek bar, transport buttons and
   volume. **Queue** shows every queued track; clicking one jumps to it. **Clear queue** stops the
   speaker and empties the queue.

Shortcuts:

| Key | Action |
| --- | --- |
| `Ctrl+1` / `Ctrl+2` / `Ctrl+3` | Now playing / Library / Queue |
| `Space` | Play or pause (when a text field is not focused) |
| `Left` / `Right` on the seek bar | Seek back / forward 5 seconds |
| `Left` / `Right` on the volume slider | Volume down / up 5% |

Set `RUSTONOS_THEME=dark` or `RUSTONOS_THEME=light` to override the Windows theme.

> Keep Rustonos open while music plays. Sonos streams the files directly from your PC through
> Rustonos's local HTTP server, so closing the app stops playback after the current buffer.

## How it works

- **Discovery**: an SSDP `M-SEARCH` for `urn:schemas-upnp-org:device:ZonePlayer:1`, then each
  player's device description XML is read for its room name, model and AVTransport /
  RenderingControl control URLs.
- **Playback**: `RemoveAllTracksFromQueue` → `AddURIToQueue` for each track with DIDL-Lite
  metadata → `SetAVTransportURI` to `x-rincon-queue:<UDN>#0` → `Seek TRACK_NR` → `Play`.
- **Media server**: an embedded `tiny_http` server bound on a random port serves
  `/media/<id>.<ext>` with byte-range support, `206 Partial Content` and DLNA headers so Sonos can
  stream and seek. URLs use this PC's LAN IPv4 address.
- **Status**: `GetTransportInfo`, `GetPositionInfo` and `GetVolume` are polled about once a second
  while idle between commands; polling pauses while a command is in flight so stale state cannot
  overwrite the UI.

## Limits

- No Spotify (DRM prevents direct UPnP streaming), AirPlay, line-in, grouping, or Sonos cloud
  features. YouTube requires an internet connection on first use so Rustonos can fetch its built-in
  `yt-dlp` engine (and `ffmpeg` only if a video lacks a Sonos-compatible audio stream).
- The PC running Rustonos must stay awake and on the same network as the speakers; a VPN or a
  guest-isolated Wi-Fi network will block discovery or streaming.
- Format support depends on the speaker (Sonos does not play every WMA/AIFF variant).
- The speaker's queue is replaced when you press play in Rustonos.

## Development

```sh
cargo test                 # UPnP parsing, SSDP/Range helpers, live media-server HTTP test
cargo run                  # opens the normal window
```

Rune renders headless snapshots without a display server, which is how the interface was checked
(`--snap` needs a debug build; release builds leave Rune's snapshot tooling out):

```sh
cargo run -- --list-scenes
cargo run -- --snap now.png --scene now --size 1180x760
cargo run -- --snap library.png --scene library --size 1180x760 --theme light
```

Scenes: `now`, `paused`, `library`, `source`, `queue`, `empty`, `library-empty`, `search-empty`,
`no-speakers`, `toast`, `importing`, `drop`. They use fixture data and do not touch the network.

Source layout:

| File | Role |
| --- | --- |
| `src/main.rs` | Rune app spec, scenes, shortcuts wiring |
| `src/model.rs` | `Speaker`, `Track`, `Playback`, `Tab`, helpers |
| `src/library.rs` | Folder walking and tag reading with `lofty` |
| `src/sources.rs` | YouTube link/playlist/search import (auto-bootstraps `yt-dlp` over HTTPS) with local metadata sidecars |
| `src/server.rs` | Embedded HTTP media server with Range/DLNA support |
| `src/sonos.rs` | SSDP discovery, description parsing, SOAP calls, DIDL |
| `src/app.rs` | State, background jobs, commands, 1 Hz polling |
| `src/ui.rs` | Theme, icons and every screen |

The UI was rendered and inspected on Linux through Rune's headless snapshots (dark and light), and
interactions were replayed with Rune's headless input scripts. The Sonos SOAP/SSDP code follows the
UPnP AVTransport and RenderingControl specifications but has not been exercised against a physical
speaker in this environment; if a command fails, Rustonos shows the speaker's UPnP error text in
the toast bar at the bottom of the window.

## License

MIT
