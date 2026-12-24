# Rustonos

Rust desktop app (single binary crate, no workspace) that streams local audio files to Sonos
speakers over UPnP. The GUI is built with Rune, a pinned Git dependency — there is no HTML/CSS or
web stack.

## Commands

- `cargo test` — all verification: 5 unit tests covering SONOS XML/DIDL parsing, HTTP Range
  parsing, and a live localhost media-server test. No speakers or external network required.
- `cargo test <name>` — one test, e.g. `cargo test ranges_parse_for_seeking`.
- `cargo run` — GUI. Headless rendering:
  - `cargo run -- --list-scenes`
  - `cargo run -- --snap out.png --scene library --size 1180x760 --theme light`
- Snapshot flags only exist in debug builds; release builds omit Rune's snapshot tooling. Scenes
  use `State::load_demo` fixtures and skip network/polling via `State.demo`.
- `cargo build --release --locked` — release build. On Windows, `.\build-windows.ps1` runs that and
  copies the result to `dist\rustonos.exe`.
- There is no CI, lint, formatter, or clippy config. Do not claim verification beyond `cargo test`
  and snapshot output.

## Architecture

- `src/main.rs` — Rune `AppSpec`, `SCENES` registry, key dispatch. Adding a snapshot scene requires
  both a `SCENES` entry and a matching branch in `State::load_demo` (`src/app.rs`).
- `src/app.rs` — all `State`, background jobs, playback commands, 1 Hz status polling, shortcuts,
  and demo fixtures. Mutate state on the UI thread; blocking work goes through `rune::task::spawn`
  or `Latest`, with results applied via `handle.update` / `Tx`.
- `src/sonos.rs` — blocking SSDP discovery and SOAP AVTransport/RenderingControl calls. Never call
  it from rendering code.
- `src/server.rs` — embedded `tiny_http` server bound to `0.0.0.0:0`, serving
  `/media/<track.id>.<ext>` with Range/206 and DLNA headers. Tracks must be registered with the
  server before playback.
- `src/library.rs` — Music-folder walk and tag reading via `lofty`; caps scans at 4000 files and
  depth 8, skips dotfiles and symlinks.
- `src/model.rs` — `Track.id` is an FNV-1a hash of the path, stable across builds and embedded in
  media URLs. Do not replace it with sequential ids.
- Theme choice is stored in `State.theme` under the `theme` pref key. `System` follows Windows;
  fixed themes ignore OS changes. Adding a theme touches `theme.rs` (variant, key, label,
  description, `ALL`, resolution/palette, contrast test) and the picker picks it up automatically.
- `src/theme.rs` — `ThemeChoice` (stable keys, labels, `System` resolution), `ResolvedTheme` and
  semantic `Palette` tokens for the eight built-in themes. A theme's `dark` flag drives menu
  chrome and polarity-sensitive controls.
- `src/ui.rs` — entire view, icons, and text styles. `ui::view` resolves the saved theme once per
  frame and passes its palette everywhere; fixed themes must never read `cx.system_dark()`.
  `RUSTONOS_THEME=<theme-key>` forces a theme for snapshots/development (`dark` and `light` remain
  aliases).

## Gotchas

- Rune is not on crates.io; it is pinned to a Git revision in `Cargo.toml`/`Cargo.lock`. The first
  build downloads and compiles it. Keep `--locked`; do not bump the revision casually. Rune's API is
  unusual (`el()`, `row!`, `col!`, `text!`, `text_input!`, `TextStyle`, `Tx`); inspect the checkout
  under `~/.cargo/git/checkouts/rune-*` when unsure.
- Playback intentionally replaces the speaker's Sonos queue and caps one request at 150 tracks
  (`MAX_QUEUE`). Every Rustonos playback, including a single Library click, uses the real Sonos
  queue. Add to queue / Play next against an existing queue use exactly one `AddURIToQueue`; Queue
  row clicks move the selected track to the top with `ReorderTracksInQueue` (or just seek/play when
  already current) instead of rebuilding the queue. Queue editing is disabled for direct/external
  playback and restored tracks whose complete Sonos queue is unknown.
- Status polling pauses while speaker commands are in flight (`State.pending`) so stale responses
  cannot overwrite optimistic UI; transport mutations also cancel `State.status` first. Preserve
  this when changing `poll` or commands. Queue transport detection checks
  `GetMediaInfo.CurrentURI` because `GetPositionInfo.TrackURI` can be the media URL.
- Hardware audio buffering around queue additions is not covered by tests; localhost tests only
  prove SOAP request sequences.
- Sonos streams from the embedded server: the PC must stay awake, be reachable on the LAN, and be
  allowed through Windows Firewall on Private networks. VPNs and guest Wi-Fi break discovery and
  streaming. Hardware behavior is not covered by tests; only parsing and HTTP helpers are.
- `#![forbid(unsafe_code)]`; edition 2024, minimum Rust 1.90.
- Snapshot PNGs land in the repo root (ignored by `/*.png`); `dist/` is also ignored.

See `README.md` for user-facing behavior and limitations; update it when behavior changes.
