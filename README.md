# Rustonos

Send the music stored on your Windows PC to Sonos speakers on the same Wi-Fi, over plain UPnP.
Native desktop app built with [Rune](https://github.com/anomalyco/rune).

![Now playing](docs/screenshots/now.png)
![Library](docs/screenshots/library.png)

## What it does

- **Finds Sonos players** on your network automatically (SSDP) and lists each room in the sidebar.
  If the PC has several network cards (Hyper-V/WSL/VPN virtual adapters, for example), open
  **Settings** at the bottom of the sidebar, pick the **Network** tab and choose the Ethernet or
  Wi-Fi card on the Sonos network: discovery and the embedded media server then use that card's
  IPv4 address. Settings also has **Theme** (eight built-in themes), **Navidrome server** and
  **About** (version and app info).
- **Builds a library** from your Music folder, from files and folders you add or drop on the
  window, and optionally from a **Navidrome (Subsonic) server**. Press **+ Add Navidrome server**
  in the Library to open the Navidrome server tab in Settings, then enter the server URL,
  username and password: the whole catalogue is loaded with its album covers, which also appear
  on Now playing. Settings are saved locally in `prefs.json`.
- **Plays on Sonos**: Rustonos embeds a small HTTP media server, gives the speaker a local URL for
  each track and drives playback over UPnP AVTransport and RenderingControl. Navidrome tracks are
  proxied through this server, with Range requests forwarded so seeking works.
- **Random play**: the **Lire aléatoire** button shuffles the whole library, or asks Navidrome for
  random songs across its entire catalogue. Libraries larger than one Sonos queue are capped to
  150 tracks; if Navidrome cannot be reached it falls back to shuffling the local library.
- **Controls the speaker**: play/pause, previous/next, seek, volume, and the Sonos queue, with
  status refreshed once a second.
- **Plays all PC sound on Sonos** (Windows): tick **Use Sonos for PC audio** at the bottom of the
  sidebar and Rustonos captures the default Windows audio output and streams it live to the
  selected speaker, without going through the library.
- **Fits the desktop**: frameless window with integrated minimize, maximize and close controls
  (plus dragging, Aero Snap and Windows 11 Snap Layouts), eight built-in themes that follow
  Windows in System mode or stay fixed, keyboard navigation, focus states, empty states, and a
  full-window drop target.
- **Built-in logs**: a **Logs** tab shows selectable, copyable lines for recent discovery,
  playback, PC audio capture and stream activity, also written to
  `%LOCALAPPDATA%\Rustonos\rustonos.log` for diagnostics.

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
   same network and press **Rescan**. On a PC with VM/VPN virtual adapters, open **Settings →
   Network** at the bottom of the sidebar and select the real Ethernet or Wi-Fi card (for example
   the one with the `192.168.x.x` LAN address); Rustonos rescans and streams on that card. The
   choice is saved in `prefs.json`.
2. Open **Library**. Rustonos scans your Music folder at launch. Press **Add music** to pick audio
   files, or drag files and folders onto the window from Explorer. MP3, FLAC, M4A/AAC, WAV, AIFF,
   OGG/Opus and WMA are included. The **All**, **Local** and **Navidrome** tabs (the last appears
   once a server is configured) filter the library; each list is sorted by date added, most recent
   first.
3. **Click a track** to start a real one-track Sonos queue with that track, without queuing the
   visible library. **Right-click a track** for **Add to queue**, **Play next**, and **Add to
   playlist** (the playlist action is a placeholder for now). Add to queue appends to the current
   Sonos queue; Play next inserts immediately after the current track without interrupting it.
   Once a Rustonos queue exists, both actions send one `AddURIToQueue` command and do not pause,
   seek, replace the transport URI, call Play, or clear the queue. If nothing is playing, either
   action starts the selected track in a new one-track Sonos queue. Queue editing is unavailable
   when the speaker is playing a direct or external source outside a Rustonos queue. Duplicate
   tracks are supported and the queue is capped at 150 tracks. **Lire aléatoire** plays a random
   selection from the whole library (or from the connected Navidrome catalogue).
4. **Navidrome**: open the Library, press **+ Add Navidrome server** to open **Settings →
   Navidrome server**, fill in the server URL (for example `http://192.168.1.10:4533`), username
   and password, then **Connect**. Once added, the **+ Add Navidrome server** button disappears
   from the Library and the server is managed from that Settings tab.
   Rustonos reads all songs and album art and adds them to the library next to local tracks;
   **Sync** refreshes them, and **Lire aléatoire** asks Navidrome for random songs even if you did
   not sync the whole library. The **Navidrome** filter uses the server's song `created` date added.
5. **Now playing** shows the current track on a spinning CD (artwork or artwork derived from the
   track) with a grain-gradient overlay, the seek bar, transport buttons and volume. While playing,
   the Play button pulses with an **ON LIVE** badge. The real Sonos queue Rustonos started, including
   one-track playback and random selections, sits below the player: scrolling collapses the player
   into a compact sticky bar at the top and reveals the queue underneath. Clicking a queued row
   moves that track to the top and plays it; if the row is already current, Rustonos only seeks and
   plays it without reordering. **Clear queue** stops the speaker and empties the queue. After a
   restart, Rustonos restores only the last track and its cover once the speaker status and
   library/Navidrome sync are available. The restored track is playback metadata, not a complete
   editable queue. The first Play rebuilds a real one-track Sonos queue and starts that track from
   the beginning; the full queue and playback position are not restored.
6. **To play the PC's own sound on Sonos** (Windows), tick the checkbox at the bottom of the
   sidebar. Everything playing on the PC's default output device now streams to the selected
   speaker; untick it to stop, or start a library track to return to normal playback. Switching
   speakers keeps streaming to the new room.

Shortcuts:

| Key | Action |
| --- | --- |
| `Ctrl+1` / `Ctrl+2` / `Ctrl+3` | Now playing / Library / Logs |
| `Space` | Play or pause (when a text field is not focused) |
| `Left` / `Right` on the seek bar | Seek back / forward 5 seconds |
| `Left` / `Right` on the volume slider | Volume down / up 5% |

### Themes

Open **Settings → Theme** to pick **System**, **Light**, **Dark**, **Midnight**, **Forest**,
**Sepia**, **Nord** or **High contrast**. The choice applies to the whole window immediately and is
saved in `prefs.json`. **System** follows Windows and switches between Light and Dark; every other
theme keeps its own palette when Windows changes.

For snapshots or development, `RUSTONOS_THEME` forces a theme by key: `system`, `light`, `dark`,
`midnight`, `forest`, `sepia`, `nord` or `high-contrast`. For example, in PowerShell:

```powershell
$env:RUSTONOS_THEME = 'midnight'
cargo run -- --snap settings-theme-midnight.png --scene settings-theme --size 1180x760
```

> Keep Rustonos open while music plays. Sonos streams the files directly from your PC through
> Rustonos's local HTTP server. On exit, Rustonos waits briefly for in-flight commands, asks the
> active speaker to stop when possible, and closes its local media and audio-stream servers.

## How it works

- **Discovery**: an SSDP `M-SEARCH` for `urn:schemas-upnp-org:device:ZonePlayer:1`, sent on the
  network card selected in Settings (or the best physical private-LAN card in automatic mode),
  then each player's device description XML is read for its room name, model and AVTransport /
  RenderingControl control URLs.
- **Playback**: every Rustonos Library, Random and Queue playback starts a real Sonos queue:
  `RemoveAllTracksFromQueue` → `AddURIToQueue` for each track with DIDL-Lite metadata →
  `SetAVTransportURI` to `x-rincon-queue:<RINCON_ID>#0` → `Seek TRACK_NR` → `Play`, including a
  single track. Right-click additions to an existing Rustonos queue use one `AddURIToQueue` with
  `EnqueueAsNext=0`: Add to queue appends (`DesiredFirstTrackNumberEnqueued=0`) and Play next
  inserts at the current track number + 1, with no pause, seek, transport-URI change, `Play`, or
  queue clearing.
  Clicking a Queue row moves it to the top with `ReorderTracksInQueue` and then seeks and plays it
  (or only seeks/plays when the row is already current), without clearing or re-adding the queue.
  Whether a speaker's firmware avoids audible rebuffering during a single `AddURIToQueue` still
  needs validation on physical hardware.
- **Media server**: an embedded `tiny_http` server bound on a random port serves
  `/media/<id>.<ext>` with byte-range support, `206 Partial Content` and DLNA headers so Sonos can
  stream and seek. URLs use the selected network card's IPv4 address. Navidrome tracks are proxied
  from the Subsonic `stream` endpoint through the same server, forwarding `Range` requests and
  requesting an estimated length for transcoded streams. Chunked responses without a length are
  buffered to a temporary file so Sonos receives accurate lengths and ranges.
- **Navidrome**: the Subsonic XML API (`ping`, `search3` with an album-list fallback,
  `getRandomSongs`, `getCoverArt`) is called over HTTP or HTTPS (rustls) with salted MD5 token
  authentication, so the password never appears in a URL. Cover art is fetched in background tasks
  and decoded by Rune's image cache; the password is stored in the app's local preferences.
- **Status**: `GetTransportInfo`, `GetPositionInfo` and `GetVolume` are polled about once a second
  while idle between commands; polling pauses while a command is in flight so stale state cannot
  overwrite the UI.
- **PC audio**: on Windows, WASAPI loopback captures the default playback device, converts its mix
  format to 48 kHz stereo 16-bit PCM and feeds a small live buffer with one queue per listener.
  Quiet periods are filled on the capture timeline with an inaudible low-level dither (Sonos
  abandons an all-zero stream). Each listener has an adaptive resampler driven by its queue fill
  and TCP backpressure, so clock drift between the PC and the speaker cannot accumulate latency
  or cause periodic dropouts. New connections start live without replaying old buffered audio,
  which Sonos rejects if it arrives as a large burst. A dedicated raw TCP server serves
  `/stream.wav` over HTTP/1.0 without chunked encoding (which Sonos rejects), sends a streaming
  WAV header and rejects Range probes. The speaker is pointed at it with `SetAVTransportURI` and
  an `audioBroadcast` DIDL item. Windows keeps using its normal output device; Rustonos mirrors
  it to Sonos.

## Limits

- Local files, a Navidrome/Subsonic server and this PC's system audio only: no Spotify, AirPlay,
  line-in, grouping, or Sonos cloud features.
- PC audio capture is Windows-only and follows the default playback device that was active when
  it was enabled.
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

Scenes: `now`, `paused`, `desktop`, `logs`, `library`, `library-menu`, `navidrome`, `empty`,
`library-empty`, `search-empty`, `no-speakers`, `toast`, `importing`, `drop`, `settings`,
`settings-theme`, `settings-navidrome`, `settings-about`.
They use fixture data and do not touch the network. To inspect another palette, set
`RUSTONOS_THEME` to a theme key from [Themes](#themes); for example in PowerShell:

```powershell
$env:RUSTONOS_THEME = 'forest'
cargo run -- --snap library.png --scene library --size 1180x760
```

Source layout:

| File | Role |
| --- | --- |
| `src/main.rs` | Rune app spec, scenes, shortcuts wiring |
| `src/model.rs` | `Speaker`, `Track`, `Playback`, `Tab`, helpers |
| `src/library.rs` | Folder walking and tag reading with `lofty` |
| `src/http.rs` | Shared HTTPS-capable rustls HTTP agent for Navidrome calls and streams |
| `src/navidrome.rs` | Subsonic/Navidrome XML API client, track and cover-art helpers |
| `src/server.rs` | Embedded HTTP media server with Range/DLNA, remote proxy and live-stream support |
| `src/network.rs` | Network-card enumeration, automatic/manual selection and preference wiring |
| `src/desktop.rs` | Windows WASAPI loopback capture, live WAV buffer and stream reader |
| `src/logging.rs` | In-app log ring buffer and persistent log file |
| `src/theme.rs` | Built-in themes, semantic palette tokens and theme resolution |
| `src/sonos.rs` | SSDP discovery, description parsing, SOAP calls, DIDL |
| `src/app.rs` | State, background jobs, commands, 1 Hz polling |
| `src/ui.rs` | Icons, text styles and every screen |

The UI was rendered and inspected through Rune's headless snapshots across the built-in themes, and
interactions were replayed with Rune's headless input scripts. The Sonos SOAP/SSDP code follows the
UPnP AVTransport and RenderingControl specifications and localhost tests prove request sequences,
but it has not been exercised against a physical speaker in this environment; hardware buffering
behavior during queue additions and other speaker-specific behavior still need validation. If a
command fails, Rustonos shows the speaker's UPnP error text in the toast bar at the bottom of the
window.

## License

MIT
