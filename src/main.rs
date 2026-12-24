//! Rustonos — send the music on this PC to Sonos speakers over UPnP.
//!
//! `cargo run` opens the window. On Windows, build with `cargo build --release`.
//! Headless snapshots: `cargo run -- --snap out.png --scene library`.

#![forbid(unsafe_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod desktop;
mod http;
mod library;
mod logging;
mod model;
mod navidrome;
mod network;
mod server;
mod sonos;
mod theme;
mod ui;

use std::time::Duration;

use rune::{App, AppSpec, Titlebar};

use crate::app::State;

const SCENES: &[(&str, fn(&mut State))] = &[
    ("now", |s| s.load_demo("now")),
    ("paused", |s| s.load_demo("paused")),
    ("desktop", |s| s.load_demo("desktop")),
    ("logs", |s| s.load_demo("logs")),
    ("library", |s| s.load_demo("library")),
    ("library-menu", |s| s.load_demo("library-menu")),
    ("navidrome", |s| s.load_demo("navidrome")),
    ("empty", |s| s.load_demo("empty")),
    ("library-empty", |s| s.load_demo("library-empty")),
    ("search-empty", |s| s.load_demo("search-empty")),
    ("no-speakers", |s| s.load_demo("no-speakers")),
    ("toast", |s| s.load_demo("toast")),
    ("importing", |s| s.load_demo("importing")),
    ("drop", |s| s.load_demo("drop")),
    ("settings", |s| s.load_demo("settings")),
    ("settings-theme", |s| s.load_demo("settings-theme")),
    ("settings-navidrome", |s| s.load_demo("settings-navidrome")),
    ("settings-about", |s| s.load_demo("settings-about")),
];

fn main() {
    let spec = AppSpec::<State> {
        min_size: Some((960.0, 620.0)),
        setup: Some(app::setup),
        poll: Some(app::poll),
        on_key: Some(app::on_key),
        scenes: SCENES,
        ..AppSpec::new("Rustonos", (1180.0, 760.0), || unreachable!(), ui::view)
    };
    rune::set_app_id("dev.rustonos.app");
    // Rune keeps one icon choice per platform. On Windows, use the executable's
    // resource: the native Win32 backend can silently discard RGBA icons when
    // creating their HICONs, leaving the default taskbar icon. Other platforms
    // use the PNG directly.
    #[cfg(windows)]
    rune::set_app_icon_resource(1);
    #[cfg(not(windows))]
    let _ = rune::set_app_icon(ui::APP_ICON_PNG);
    let app = App::new(spec)
        .titlebar(Titlebar::new(ui::TITLEBAR_H))
        .on_quit_cleanup(Duration::from_secs(8), app::on_quit_cleanup);
    let handle = app.handle();
    app.init(move || State::new(handle)).run();
}
