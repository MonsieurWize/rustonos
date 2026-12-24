//! The whole interface: one window, a sidebar of speakers and a main stage with three views.

use std::borrow::Cow;

use rune::{
    Align, ChromeInsets, Color, Cursor, Cx, El, ElementShader, GridTrack, GrowthSpec, Key, LineCap,
    LoopSpec, ScrollPos, ScrollSpec, Shape, SurfaceFit, TextStyle, Tx, col, el, oklch, row, text,
    text_input,
};

use rune_kit::{Kit, MenuItem, PaletteSeed, ScrollBar, ScrollBarStyle, context_menu};

use crate::app::{self, Showing, State};
use crate::logging;
use crate::model::{LibraryTab, SettingsTab, Tab, Track, TransportKind, clock, hash_str};
use crate::theme::{self, Palette, ResolvedTheme, ThemeChoice};

/// Height of the custom titlebar band holding the window caption buttons (min / max / close).
pub const TITLEBAR_H: f32 = 34.0;

/// Height of the compact, sticky Now Playing bar that takes over as the hero scrolls away.
pub const NOW_BAR_H: f32 = 76.0;

/// Height of the full Now Playing hero block; scrolling this far collapses it into the bar.
const NOW_HERO_H: f32 = 384.0;

/// The app icon (transparent corners), shared by the sidebar brand and the OS window/taskbar icon.
pub const APP_ICON_PNG: &[u8] = include_bytes!("../assets/rustonos-icon.png");
const LOGO_SIZE: f32 = 30.0;

// ---------------------------------------------------------------------------
// Type scale
// ---------------------------------------------------------------------------

const BRAND: TextStyle = TextStyle::new(15.5, 650.0).tracking(-0.2);
const DISPLAY: TextStyle = TextStyle::new(31.0, 630.0).tracking(-0.7).lh(37.0);
const H2: TextStyle = TextStyle::new(22.0, 620.0).tracking(-0.35).lh(28.0);
const H3: TextStyle = TextStyle::new(13.5, 560.0).tracking(-0.05).lh(18.0);
const BODY: TextStyle = TextStyle::new(13.5, 420.0).lh(20.0);
const ARTIST: TextStyle = TextStyle::new(15.0, 470.0).tracking(-0.05).lh(21.0);
const META: TextStyle = TextStyle::new(12.0, 450.0).lh(16.0);
const SMALL: TextStyle = TextStyle::new(11.0, 450.0).lh(15.5);
const TINY: TextStyle = TextStyle::new(11.0, 450.0).lh(14.0);
const OVERLINE: TextStyle = TextStyle::new(10.0, 680.0).tracking(1.35).lh(13.0);
const ROW_TITLE: TextStyle = TextStyle::new(13.5, 520.0).tracking(-0.05).lh(18.0);
const ROW_SUB: TextStyle = TextStyle::new(12.0, 430.0).lh(16.0);
const TAB: TextStyle = TextStyle::new(12.5, 540.0).lh(16.0);
const BUTTON: TextStyle = TextStyle::new(12.5, 580.0).tracking(-0.05).lh(16.0);
const MONO: TextStyle = TextStyle::new(11.0, 500.0).mono().tracking(0.15);

// ---------------------------------------------------------------------------
// Icons, drawn as vector shapes in the element's own box
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Icon {
    Play,
    Pause,
    Prev,
    Next,
    Volume,
    Plus,
    Music,
    Queue,
    Search,
    Speaker,
    Drop,
    Check,
    Settings,
    Close,
}

fn icon(kind: Icon, size: f32, color: Color) -> El {
    el().size(size, size)
        .shape_with(move |[w, h], _| icon_shape(kind, w, h, color))
}

fn icon_shape(kind: Icon, w: f32, h: f32, c: Color) -> Shape {
    let s = Shape::new();
    let pts = |v: &[(f32, f32)]| v.iter().map(|&(x, y)| [x * w, y * h]).collect::<Vec<_>>();
    match kind {
        Icon::Play => s.fill(pts(&[(0.33, 0.17), (0.83, 0.5), (0.33, 0.83)]), c),
        Icon::Pause => s
            .rounded_rect([0.29 * w, 0.19 * h, 0.145 * w, 0.62 * h], 0.05 * w, c)
            .rounded_rect([0.565 * w, 0.19 * h, 0.145 * w, 0.62 * h], 0.05 * w, c),
        Icon::Prev => s
            .rounded_rect([0.2 * w, 0.19 * h, 0.11 * w, 0.62 * h], 0.05 * w, c)
            .fill(pts(&[(0.82, 0.17), (0.35, 0.5), (0.82, 0.83)]), c),
        Icon::Next => s
            .rounded_rect([0.69 * w, 0.19 * h, 0.11 * w, 0.62 * h], 0.05 * w, c)
            .fill(pts(&[(0.18, 0.17), (0.65, 0.5), (0.18, 0.83)]), c),
        Icon::Volume => {
            let body = pts(&[
                (0.1, 0.38),
                (0.28, 0.38),
                (0.5, 0.17),
                (0.5, 0.83),
                (0.28, 0.62),
                (0.1, 0.62),
            ]);
            let s = s.fill(body, c);
            arc(s, 0.52 * w, 0.5 * h, 0.2 * w, -0.62, 0.62, 0.085 * w, c)
        }
        Icon::Plus => s
            .rounded_rect([0.44 * w, 0.19 * h, 0.12 * w, 0.62 * h], 0.05 * w, c)
            .rounded_rect([0.19 * w, 0.44 * h, 0.62 * w, 0.12 * h], 0.05 * w, c),
        Icon::Music => {
            let head = circle_pts(0.37 * w, 0.73 * h, 0.16 * w, 0.12 * h, 16);
            s.fill(head, c)
                .line(
                    [0.51 * w, 0.73 * h],
                    [0.51 * w, 0.2 * h],
                    0.09 * w,
                    LineCap::Round,
                    c,
                )
                .line(
                    [0.51 * w, 0.2 * h],
                    [0.8 * w, 0.31 * h],
                    0.09 * w,
                    LineCap::Round,
                    c,
                )
        }
        Icon::Queue => s
            .line(
                [0.18 * w, 0.28 * h],
                [0.82 * w, 0.28 * h],
                0.1 * w,
                LineCap::Round,
                c,
            )
            .line(
                [0.18 * w, 0.5 * h],
                [0.82 * w, 0.5 * h],
                0.1 * w,
                LineCap::Round,
                c,
            )
            .line(
                [0.18 * w, 0.72 * h],
                [0.6 * w, 0.72 * h],
                0.1 * w,
                LineCap::Round,
                c,
            ),
        Icon::Search => {
            let r = 0.25 * w.min(h);
            let mut pts = Vec::new();
            for i in 0..=20 {
                let a = i as f32 / 20.0 * std::f32::consts::TAU;
                pts.push([0.42 * w + r * a.cos(), 0.42 * h + r * a.sin()]);
            }
            s.stroke(pts, 0.1 * w, c).line(
                [0.62 * w, 0.62 * h],
                [0.83 * w, 0.83 * h],
                0.11 * w,
                LineCap::Round,
                c,
            )
        }
        Icon::Speaker => s
            .stroke(
                rounded_rect_pts(0.2 * w, 0.08 * h, 0.6 * w, 0.84 * h, 0.15 * w.min(h)),
                0.085 * w.min(h),
                c,
            )
            .stroke(
                circle_outline(0.5 * w, 0.34 * h, 0.075 * w.min(h), 20),
                0.07 * w.min(h),
                c,
            )
            .stroke(
                circle_outline(0.5 * w, 0.64 * h, 0.16 * w.min(h), 24),
                0.085 * w.min(h),
                c,
            ),
        Icon::Drop => s
            .line(
                [0.5 * w, 0.16 * h],
                [0.5 * w, 0.6 * h],
                0.1 * w,
                LineCap::Round,
                c,
            )
            .line(
                [0.5 * w, 0.62 * h],
                [0.3 * w, 0.42 * h],
                0.1 * w,
                LineCap::Round,
                c,
            )
            .line(
                [0.5 * w, 0.62 * h],
                [0.7 * w, 0.42 * h],
                0.1 * w,
                LineCap::Round,
                c,
            )
            .line(
                [0.2 * w, 0.86 * h],
                [0.8 * w, 0.86 * h],
                0.1 * w,
                LineCap::Round,
                c,
            ),
        Icon::Check => s
            .line(
                [0.16 * w, 0.52 * h],
                [0.4 * w, 0.76 * h],
                0.12 * w,
                LineCap::Round,
                c,
            )
            .line(
                [0.4 * w, 0.76 * h],
                [0.84 * w, 0.26 * h],
                0.12 * w,
                LineCap::Round,
                c,
            ),
        Icon::Settings => {
            let m = w.min(h);
            let mut s = s.stroke(circle_outline(0.5 * w, 0.5 * h, 0.22 * m, 24), 0.085 * m, c);
            for i in 0..8 {
                let a = i as f32 / 8.0 * std::f32::consts::TAU;
                s = s.line(
                    [0.5 * w + 0.31 * m * a.cos(), 0.5 * h + 0.31 * m * a.sin()],
                    [0.5 * w + 0.43 * m * a.cos(), 0.5 * h + 0.43 * m * a.sin()],
                    0.095 * m,
                    LineCap::Round,
                    c,
                );
            }
            s
        }
        Icon::Close => s
            .line(
                [0.24 * w, 0.24 * h],
                [0.76 * w, 0.76 * h],
                0.11 * w.min(h),
                LineCap::Round,
                c,
            )
            .line(
                [0.76 * w, 0.24 * h],
                [0.24 * w, 0.76 * h],
                0.11 * w.min(h),
                LineCap::Round,
                c,
            ),
    }
}

fn arc(mut s: Shape, cx: f32, cy: f32, r: f32, a0: f32, a1: f32, width: f32, c: Color) -> Shape {
    let n = 12;
    let mut prev: Option<[f32; 2]> = None;
    for i in 0..=n {
        let a = a0 + (a1 - a0) * i as f32 / n as f32;
        let p = [cx + r * a.cos(), cy + r * a.sin()];
        if let Some(q) = prev {
            s = s.line(q, p, width, LineCap::Round, c);
        }
        prev = Some(p);
    }
    s
}

fn circle_pts(cx: f32, cy: f32, rx: f32, ry: f32, n: usize) -> Vec<[f32; 2]> {
    (0..n)
        .map(|i| {
            let a = i as f32 / n as f32 * std::f32::consts::TAU;
            [cx + rx * a.cos(), cy + ry * a.sin()]
        })
        .collect()
}

fn rounded_rect_pts(x: f32, y: f32, w: f32, h: f32, r: f32) -> Vec<[f32; 2]> {
    let r = r.min(w * 0.5).min(h * 0.5);
    let step = 5;
    let mut pts = Vec::with_capacity(4 * (step + 1) + 1);
    // Corners clockwise from top-left: (centre, start angle).
    let corners = [
        (x + r, y + r, std::f32::consts::PI),
        (x + w - r, y + r, -std::f32::consts::FRAC_PI_2),
        (x + w - r, y + h - r, 0.0),
        (x + r, y + h - r, std::f32::consts::FRAC_PI_2),
    ];
    for (cx, cy, a0) in corners {
        for i in 0..=step {
            let a = a0 + std::f32::consts::FRAC_PI_2 * i as f32 / step as f32;
            pts.push([cx + r * a.cos(), cy + r * a.sin()]);
        }
    }
    pts.push(pts[0]);
    pts
}

fn circle_outline(cx: f32, cy: f32, r: f32, n: usize) -> Vec<[f32; 2]> {
    let mut pts = Vec::new();
    for i in 0..=n {
        let a = i as f32 / n as f32 * std::f32::consts::TAU;
        pts.push([cx + r * a.cos(), cy + r * a.sin()]);
    }
    pts
}

// ---------------------------------------------------------------------------
// Root
// ---------------------------------------------------------------------------

pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    let system_dark = cx.system_dark();
    let forced = theme::env_override();
    let resolved = theme::resolve(s.theme, system_dark, forced);
    let system = theme::resolve(ThemeChoice::System, system_dark, None);
    let p = resolved.palette;
    let selected = forced.unwrap_or(s.theme);
    cx.caption_color(p.text);
    cx.titlebar_height(TITLEBAR_H);
    let insets = cx.chrome_insets();
    let mut root = row()
        .w_full()
        .h_full()
        .fill(p.bg)
        .child(sidebar(s, &p, insets))
        .child(main(s, cx, &p, insets))
        .on_drop_files(|s: &mut State, files, _tx| {
            s.drop_hover = false;
            app::import_paths(s, files.to_vec());
        })
        .on_drop_hover(|s: &mut State, over, _tx| {
            s.drop_hover = over;
        });
    if s.drop_hover {
        root = root.child(drop_overlay(&p));
    }
    if s.settings_open {
        root = root.child(settings_dialog(s, &p, &system, selected));
    }
    let mut overlays = Vec::new();
    if s.track_menu.is_some() {
        track_context_menu(s, &resolved, &mut overlays);
    }
    rune_kit::root(root, overlays)
}

fn menu_kit(p: &Palette, dark: bool) -> Kit {
    let mut kit = Kit::from_palette(PaletteSeed {
        bg: p.bg,
        fg: p.text,
        accent: p.accent,
    });
    kit.c.layer_01 = p.surface;
    kit.c.surface_raised = p.surface;
    kit.c.text_base = p.text;
    kit.c.text_muted = p.muted;
    kit.c.text_faint = p.faint;
    kit.c.icon_base = p.muted;
    kit.c.icon_muted = p.muted;
    kit.c.icon_faint = p.faint;
    kit.c.border_base = p.border;
    kit.c.border_muted = p.hairline;
    kit.c.std_border = p.border;
    kit.c.hover = p.hover;
    kit.c.pressed = p.press;
    kit.ty.ui_compact = BUTTON;
    kit.ty.small = SMALL;
    kit.radius.md = 10.0;
    kit.dark = dark;
    kit
}

fn track_context_menu(s: &State, theme: &ResolvedTheme, overlays: &mut Vec<El>) {
    let Some(menu) = &s.track_menu else {
        return;
    };
    let p = &theme.palette;
    let Some(track) = s.library.iter().find(|track| track.id == menu.track_id) else {
        return;
    };
    let context = menu.action_context();
    let end_error = app::queue_action_status(s, &context, app::QueueAction::End).err();
    let next_error = app::queue_action_status(s, &context, app::QueueAction::Next).err();
    let add_context = context.clone();
    let next_context = context;
    let kit = menu_kit(p, theme.dark);
    let item = |key: &'static str, label: &'static str, icon_kind: Icon, error: Option<String>| {
        let mut item = MenuItem::new(label)
            .key(key)
            .lead(icon(icon_kind, 14.0, p.muted));
        if let Some(error) = error {
            item = item.aria_disabled(true).description(error);
        }
        item
    };
    let add = item(
        "library-add-queue",
        "Add to queue",
        Icon::Queue,
        end_error,
    )
    .on_select_tx(move |s: &mut State, tx: &mut Tx| {
        app::queue_track(s, add_context.clone(), app::QueueAction::End);
        tx.instant();
    });
    let next = item(
        "library-play-next",
        "Play next",
        Icon::Next,
        next_error,
    )
    .on_select_tx(move |s: &mut State, tx: &mut Tx| {
        app::queue_track(s, next_context.clone(), app::QueueAction::Next);
        tx.instant();
    });
    let playlist = item("library-add-playlist", "Add to playlist", Icon::Plus, None)
        .on_select_tx(|s: &mut State, tx: &mut Tx| app::close_track_menu(s, tx));
    context_menu("library-track-menu", el(), Some(menu.point))
        .label(format!("Actions for {}", track.title))
        .min_width(240.0)
        .max_width(360.0)
        .surface_fill(p.surface)
        .border_color(p.border)
        .selected_fill(p.accent_soft)
        .modal_secondary_repost(true)
        .item(add)
        .item(next)
        .item(playlist)
        .on_close_tx(|s: &mut State, tx: &mut Tx| app::close_track_menu(s, tx))
        .build_overlay(&kit, overlays);
}

// ---------------------------------------------------------------------------
// Sidebar
// ---------------------------------------------------------------------------

fn sidebar(s: &State, p: &Palette, insets: ChromeInsets) -> El {
    let brand_top = if insets.leading > 0.0 {
        insets.height.max(TITLEBAR_H) + 6.0
    } else {
        26.0
    };
    let brand = row()
        .w_full()
        .px(20.0)
        .pt(brand_top)
        .pb(18.0)
        .gap(10.0)
        .items_center()
        .window_drag()
        .child(logo(s, p))
        .child(
            col()
                .gap(0.0)
                .child(text("Rustonos").font(BRAND).color(p.text))
                .child(text("Sonos for Windows").font(TINY).color(p.faint)),
        );

    let section = row()
        .w_full()
        .px(20.0)
        .pt(8.0)
        .pb(8.0)
        .items_center()
        .child(text("SPEAKERS").font(OVERLINE).color(p.faint).grow(1.0))
        .child(
            ghost_button("rescan", "Rescan", p)
                .h(26.0)
                .px(8.0)
                .on_press(|s: &mut State, tx: &mut Tx| app::scan_again(s, tx)),
        );

    let mut list = col().w_full().px(12.0).gap(2.0);
    if s.speakers.is_empty() {
        if s.scanning {
            list = list.child(
                row()
                    .w_full()
                    .h(44.0)
                    .px(10.0)
                    .gap(10.0)
                    .items_center()
                    .child(el().size(8.0, 8.0).radius(4.0).fill(p.accent))
                    .child(text("Looking for speakers…").font(META).color(p.muted)),
            );
        } else {
            list = list.child(
                col()
                    .w_full()
                    .px(10.0)
                    .py(10.0)
                    .gap(8.0)
                    .child(
                        text("No Sonos speakers found. Check that this PC and the speaker are on the same Wi-Fi.")
                            .font(SMALL)
                            .color(p.muted)
                            .wrap(),
                    )
                    .child(
                        secondary_button("scan-sidebar", "Search again", p)
                            .on_press(|s: &mut State, tx: &mut Tx| app::scan_again(s, tx)),
                    ),
            );
        }
    } else {
        for (i, speaker) in s.speakers.iter().enumerate() {
            let active = s.active == Some(i);
            let playing = active && s.playback.is_playing();
            let initial = speaker
                .room
                .chars()
                .find(|c| c.is_alphanumeric())
                .and_then(|c| c.to_uppercase().next())
                .unwrap_or('S');
            let avatar = el()
                .size(30.0, 30.0)
                .radius(9.0)
                .center()
                .fill(if active { p.accent } else { p.surface_2 })
                .border(1.0, if active { Color::TRANSPARENT } else { p.border })
                .child(
                    text(initial.to_string())
                        .font(TextStyle::new(12.5, 650.0))
                        .color(if active { p.on_accent } else { p.muted }),
                );
            let tail = if playing {
                eq_bars(3.0, p.accent, p)
            } else {
                el().size(6.0, 6.0).radius(3.0).fill(if active {
                    p.accent
                } else {
                    p.faint.alpha(0.5)
                })
            };
            let row_el = row()
                .key(format!("speaker-{i}"))
                .role("button")
                .label(format!("{} {}", speaker.room, speaker.model))
                .a11y_selected(active)
                .focusable(true)
                .cursor(Cursor::Pointer)
                .w_full()
                .h(46.0)
                .px(8.0)
                .gap(10.0)
                .items_center()
                .radius(10.0)
                .fill(if active {
                    p.surface
                } else {
                    Color::TRANSPARENT
                })
                .border(1.0, if active { p.border } else { Color::TRANSPARENT })
                .hover_fill(if active { p.surface } else { p.hover })
                .press_fill(p.press)
                .on_press(move |s: &mut State, tx: &mut Tx| app::select_speaker(s, i, tx))
                .child(avatar)
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(1.0)
                        .child(text(speaker.room.clone()).font(H3).color(p.text).truncate())
                        .child(
                            text(speaker.model.clone())
                                .font(TINY)
                                .color(p.faint)
                                .truncate(),
                        ),
                )
                .child(tail);
            list = list.child(row_el);
        }
    }

    col()
        .key("sidebar")
        .w(240.0)
        .h_full()
        .fill(p.sidebar)
        .border(1.0, p.hairline)
        .child(brand)
        .child(section)
        .child(
            col()
                .w_full()
                .grow(1.0)
                .shrink()
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .pb(12.0)
                .child(list),
        )
        .child(
            col()
                .w_full()
                .padding(14.0)
                .gap(8.0)
                .child(desktop_toggle(s, p))
                .child(settings_button(p)),
        )
}

fn settings_button(p: &Palette) -> El {
    row()
        .key("settings")
        .role("button")
        .label("Settings")
        .focusable(true)
        .cursor(Cursor::Pointer)
        .w_full()
        .h(36.0)
        .px(10.0)
        .gap(9.0)
        .items_center()
        .radius(10.0)
        .fill(Color::TRANSPARENT)
        .hover_fill(p.hover)
        .press_fill(p.press)
        .on_press(|s: &mut State, tx: &mut Tx| app::open_settings(s, tx))
        .child(icon(Icon::Settings, 16.0, p.muted))
        .child(text("Settings").font(BUTTON).color(p.muted))
}

fn desktop_toggle(s: &State, p: &Palette) -> El {
    let on = s.desktop_enabled;
    let caption = if on {
        "All PC sound is mirrored to your Sonos."
    } else {
        "Stream all Windows sound to this speaker."
    };
    row()
        .key("desktop-audio")
        .role("checkbox")
        .label("Use Sonos as Windows audio output")
        .checked(on)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .w_full()
        .px(6.0)
        .py(5.0)
        .gap(9.0)
        .items_start()
        .radius(9.0)
        .hover_fill(p.hover)
        .press_fill(p.press)
        .on_press(|s: &mut State, tx: &mut Tx| app::toggle_desktop_audio(s, tx))
        .child(
            el().size(16.0, 16.0)
                .mt(1.0)
                .radius(5.0)
                .center()
                .fill(if on { p.accent } else { p.surface })
                .border(1.0, if on { p.accent } else { p.border })
                .child(if on {
                    icon(Icon::Check, 10.0, p.on_accent)
                } else {
                    el()
                }),
        )
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text("Use Sonos for PC audio")
                        .font(SMALL)
                        .color(if on { p.text } else { p.muted }),
                )
                .child(text(caption).font(TINY).color(p.faint).wrap()),
        )
}

fn settings_dialog(
    s: &State,
    p: &Palette,
    system: &ResolvedTheme,
    selected_theme: ThemeChoice,
) -> El {
    let header = row()
        .w_full()
        .gap(12.0)
        .items_start()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(text("Settings").font(H2).color(p.text))
                .child(
                    text("Network, Navidrome, theme and app information.")
                        .font(META)
                        .color(p.muted)
                        .truncate(),
                ),
        )
        .child(
            row()
                .key("settings-close")
                .role("button")
                .label("Close settings")
                .focusable(true)
                .cursor(Cursor::Pointer)
                .size(32.0, 32.0)
                .center()
                .radius(16.0)
                .hover_fill(p.hover)
                .press_fill(p.press)
                .on_press(|s: &mut State, tx: &mut Tx| app::close_settings(s, tx))
                .child(icon(Icon::Close, 13.0, p.muted)),
        );

    let tabs = settings_tabs(s, p);
    let content = match s.settings_tab {
        SettingsTab::Network => network_settings(s, p),
        SettingsTab::Theme => theme_settings(p, system, selected_theme),
        SettingsTab::Navidrome => navidrome_settings(s, p),
        SettingsTab::About => about_settings(s, p),
    };
    let footer_note = match s.settings_tab {
        SettingsTab::Network => "The choice is saved automatically.",
        SettingsTab::Theme => "Applied immediately and saved automatically.",
        SettingsTab::Navidrome => "Server details are saved locally in prefs.json.",
        SettingsTab::About => "",
    };
    let footer = row()
        .w_full()
        .gap(10.0)
        .items_center()
        .child(
            text(footer_note)
                .font(TINY)
                .color(p.faint)
                .grow(1.0),
        )
        .child(
            primary_button("settings-done", "Done", None, p)
                .on_press(|s: &mut State, tx: &mut Tx| app::close_settings(s, tx)),
        );

    let panel = col()
        .key("settings-dialog")
        .role("dialog")
        .label("Settings")
        .description("Network card, Navidrome server, theme and app information.")
        .modal_tx(true, app::close_settings)
        .w(540.0)
        .max_h(560.0)
        .padding(22.0)
        .gap(16.0)
        .radius(18.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .shadow(18.0, 48.0, p.shadow)
        .child(header)
        .child(tabs)
        .child(content)
        .child(footer);

    el().key("settings-backdrop")
        .absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .backdrop_blur(14.0)
        .fill(p.scrim)
        .child(panel)
}

fn settings_tabs(s: &State, p: &Palette) -> El {
    let entries = [
        (SettingsTab::Network, "Network", "settings-tab-network"),
        (SettingsTab::Theme, "Theme", "settings-tab-theme"),
        (SettingsTab::Navidrome, "Navidrome server", "settings-tab-navidrome"),
        (SettingsTab::About, "About", "settings-tab-about"),
    ];
    let mut bar = row()
        .key("settings-tabs")
        .role("tablist")
        .label("Settings sections")
        .w_full()
        .gap(2.0)
        .padding(3.0)
        .radius(11.0)
        .fill(p.bg)
        .border(1.0, p.hairline);
    for (tab, label, key) in entries {
        let active = s.settings_tab == tab;
        bar = bar.child(
            el().key(key)
                .role("tab")
                .label(label)
                .a11y_selected(active)
                .focusable(true)
                .cursor(Cursor::Pointer)
                .grow(1.0)
                .h(31.0)
                .center()
                .radius(8.0)
                .fill(if active {
                    p.surface_2
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(if active { p.surface_2 } else { p.hover })
                .press_fill(p.press)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.settings_tab = tab;
                    tx.instant();
                })
                .child(
                    text(label)
                        .font(TAB)
                        .color(if active { p.text } else { p.muted }),
                ),
        );
    }
    bar
}

fn theme_settings(p: &Palette, system: &ResolvedTheme, selected: ThemeChoice) -> El {
    let mut grid = col()
        .key("theme-choices")
        .role("radiogroup")
        .label("Theme")
        .w_full()
        .gap(8.0);

    for pair in ThemeChoice::ALL.chunks(2) {
        let mut line = row().w_full().gap(8.0);
        for &choice in pair {
            let preview = if choice == ThemeChoice::System {
                *system
            } else {
                theme::resolve(choice, system.dark, None)
            };
            let description = if choice == ThemeChoice::System {
                format!("Windows · now {}", system.label())
            } else {
                choice.description().to_string()
            };
            line = line.child(theme_card(
                choice,
                &preview.palette,
                &description,
                selected == choice,
                p,
            ));
        }
        grid = grid.child(line);
    }

    col()
        .w_full()
        .gap(10.0)
        .child(
            text("Choose a theme for the whole app. Fixed themes keep their look when Windows changes.")
                .font(SMALL)
                .color(p.muted)
                .wrap(),
        )
        .child(grid)
}

fn theme_card(
    choice: ThemeChoice,
    preview: &Palette,
    description: &str,
    selected: bool,
    p: &Palette,
) -> El {
    let swatch = row()
        .w(46.0)
        .h(42.0)
        .radius(7.0)
        .clip_rounded(7.0)
        .fill(preview.bg)
        .border(1.0, p.hairline)
        .child(el().w(11.0).h_full().fill(preview.sidebar))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .h_full()
                .px(5.0)
                .py(6.0)
                .gap(3.0)
                .child(el().w(13.0).h(4.0).radius(2.0).fill(preview.accent))
                .child(el().w(20.0).h(4.0).radius(2.0).fill(preview.text))
                .child(
                    row()
                        .w_full()
                        .gap(3.0)
                        .items_center()
                        .child(el().w(10.0).h(4.0).radius(2.0).fill(preview.muted))
                        .child(el().w(11.0).h(4.0).radius(2.0).fill(preview.surface)),
                ),
        );

    row()
        .key(format!("theme-{}", choice.key()))
        .role("radio")
        .label(format!("{} theme. {}", choice.label(), description))
        .checked(selected)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .grow(1.0)
        .min_w(0.0)
        .min_h(58.0)
        .padding(7.0)
        .gap(8.0)
        .items_center()
        .radius(10.0)
        .fill(if selected {
            p.accent_soft
        } else {
            Color::TRANSPARENT
        })
        .border(
            1.0,
            if selected {
                p.accent.alpha(0.65)
            } else {
                p.hairline
            },
        )
        .hover_fill(if selected { p.accent_soft } else { p.hover })
        .press_fill(p.press)
        .on_press(move |s: &mut State, tx: &mut Tx| app::select_theme(s, tx, choice))
        .child(swatch)
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(text(choice.label()).font(H3).color(p.text).truncate())
                .child(text(description).font(TINY).color(p.muted).truncate()),
        )
        .child(
            el().size(16.0, 16.0)
                .radius(8.0)
                .center()
                .fill(if selected {
                    p.accent
                } else {
                    Color::TRANSPARENT
                })
                .border(1.0, if selected { p.accent } else { p.border })
                .child(if selected {
                    icon(Icon::Check, 10.0, p.on_accent)
                } else {
                    el()
                }),
        )
}

fn navidrome_settings(s: &State, p: &Palette) -> El {
    let remote = s
        .library
        .iter()
        .filter(|track| track.remote_url.is_some())
        .count();
    let status = if s.nav_loading {
        "Syncing the Navidrome library…".to_string()
    } else if let Some(err) = &s.nav_error {
        format!("Sync failed: {}", app::short_error(err))
    } else if let Some(config) = &s.nav_config {
        format!("Connected to {} · {remote} Navidrome tracks", config.server)
    } else {
        "Connect a Navidrome (Subsonic) server to load its songs and covers.".to_string()
    };
    let status_color = if s.nav_error.is_some() {
        p.danger
    } else if s.nav_loading || s.nav_config.is_some() {
        p.accent
    } else {
        p.faint
    };

    let input_base = |edit: &rune::TextEdit, key: &str, label: &str, placeholder: &str| {
        text_input(edit, BODY)
            .key(key)
            .label(label)
            .placeholder(placeholder, p.faint)
            .color(p.text)
            .single_line()
            .h(38.0)
            .px(12.0)
            .py(9.0)
            .radius(10.0)
            .fill(p.surface)
            .border(1.0, p.border)
    };

    let url = input_base(&s.nav_url, "nav-url", "Navidrome server URL", "http://192.168.1.10:4533")
        .on_edit(|s: &mut State| &mut s.nav_url);
    let user = input_base(&s.nav_user, "nav-user", "Navidrome username", "Username")
        .on_edit(|s: &mut State| &mut s.nav_user);
    let password = input_base(
        &s.nav_password,
        "nav-password",
        "Navidrome password",
        "Password",
    )
    .secure()
    .on_edit(|s: &mut State| &mut s.nav_password);

    col()
        .w_full()
        .gap(10.0)
        .child(
            col()
                .w_full()
                .padding(14.0)
                .radius(12.0)
                .fill(p.bg)
                .border(1.0, p.hairline)
                .gap(10.0)
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .items_center()
                        .child(el().size(6.0, 6.0).radius(3.0).fill(status_color))
                        .child(text("NAVIDROME SERVER").font(OVERLINE).color(p.faint))
                        .child(el().grow(1.0)),
                )
                .child(
                    text(status)
                        .font(SMALL)
                        .color(if s.nav_error.is_some() {
                            p.danger
                        } else {
                            p.muted
                        })
                        .wrap(),
                )
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .items_center()
                        .child(url.grow(1.0).shrink().min_w(0.0))
                        .child(
                            primary_button(
                                "nav-connect",
                                if s.nav_loading {
                                    "Syncing…"
                                } else if s.nav_config.is_some() {
                                    "Sync"
                                } else {
                                    "Connect"
                                },
                                None,
                                p,
                            )
                            .on_press(app::connect_navidrome),
                        ),
                )
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .items_center()
                        .child(user.grow(1.0).shrink().min_w(0.0))
                        .child(password.grow(1.0).shrink().min_w(0.0)),
                ),
        )
        .child(
            text("All songs and album covers are fetched from Navidrome. Settings are saved locally in prefs.json.")
                .font(TINY)
                .color(p.faint)
                .wrap(),
        )
}

fn about_settings(s: &State, p: &Palette) -> El {
    let version = env!("CARGO_PKG_VERSION");
    let app = row()
        .w_full()
        .gap(12.0)
        .padding(14.0)
        .radius(12.0)
        .items_center()
        .fill(p.bg)
        .border(1.0, p.hairline)
        .child(logo(s, p))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(text("Rustonos").font(H3).color(p.text))
                .child(
                    text(format!("Version {version}"))
                        .font(META)
                        .color(p.muted),
                )
                .child(
                    text(env!("CARGO_PKG_DESCRIPTION"))
                        .font(SMALL)
                        .color(p.faint)
                        .wrap(),
                ),
        );

    let log_path = logging::file_path()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "Unavailable".to_string());
    let rows: [(&str, String); 3] = [
        ("LICENSE", "MIT".to_string()),
        ("BUILT WITH", "Rust and Rune".to_string()),
        ("LOG FILE", log_path),
    ];
    let mut details = col()
        .w_full()
        .gap(0.0)
        .radius(12.0)
        .fill(p.bg)
        .border(1.0, p.hairline);
    for (i, (label, value)) in rows.into_iter().enumerate() {
        if i > 0 {
            details = details.child(el().h(1.0).w_full().fill(p.hairline));
        }
        details = details.child(
            row()
                .w_full()
                .px(12.0)
                .py(9.0)
                .gap(12.0)
                .items_center()
                .child(text(label).font(OVERLINE).color(p.faint).w(82.0))
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .child(
                            text(value)
                                .font(if label == "LOG FILE" { TINY } else { SMALL })
                                .color(p.text)
                                .truncate(),
                        ),
                ),
        );
    }

    col()
        .w_full()
        .gap(10.0)
        .child(app)
        .child(details)
        .child(
            text("Preferences and logs are stored locally on this PC.")
                .font(TINY)
                .color(p.faint)
                .wrap(),
        )
}

fn network_settings(s: &State, p: &Palette) -> El {
    let using = match &s.network.interface {
        Some(iface) => format!(
            "{} · {}{}",
            iface.name,
            iface.ip,
            if s.network.automatic { " · automatic" } else { "" }
        ),
        None => format!("{} · no card detected", s.network.ip),
    };

    let current = row()
        .w_full()
        .gap(9.0)
        .padding(11.0)
        .radius(11.0)
        .items_center()
        .fill(p.bg)
        .border(1.0, p.hairline)
        .child(el().size(6.0, 6.0).radius(3.0).fill(p.accent))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(text("CURRENT CARD").font(OVERLINE).color(p.faint))
                .child(text(using).font(MONO).color(p.text).truncate()),
        );

    let selected_name = s
        .network_interface
        .as_deref()
        .filter(|name| s.interfaces.iter().any(|iface| iface.name == *name));
    let explicit_missing = s.network_interface.is_some() && selected_name.is_none();
    let auto_detail = match &s.network.interface {
        Some(iface) if explicit_missing => format!(
            "Saved card unavailable; using {} · {}",
            iface.name, iface.ip
        ),
        Some(iface) => format!("Best available: {} · {}", iface.name, iface.ip),
        None => format!("No network card detected (using {})", s.network.ip),
    };

    let mut choices = col()
        .key("network-choices")
        .role("radiogroup")
        .label("Network card")
        .w_full()
        .gap(6.0)
        .child(
            network_choice(
                "net-auto",
                "Automatic",
                &auto_detail,
                selected_name.is_none(),
                None,
                p,
            )
            .on_press(|s: &mut State, tx: &mut Tx| app::select_network_interface(s, tx, None)),
        );

    for (i, iface) in s.interfaces.iter().enumerate() {
        let name = iface.name.clone();
        let detail = iface.ip.to_string();
        let key = format!("net-{i}");
        let selected = selected_name == Some(name.as_str());
        let badge = iface.is_virtual().then_some("VIRTUAL");
        choices = choices.child(
            network_choice(&key, &name, &detail, selected, badge, p).on_press(
                move |s: &mut State, tx: &mut Tx| {
                    app::select_network_interface(s, tx, Some(name.clone()))
                },
            ),
        );
    }
    if s.interfaces.is_empty() {
        choices = choices.child(
            text("No IPv4 network cards detected on this PC.")
                .font(SMALL)
                .color(p.faint)
                .wrap(),
        );
    }

    let network = col()
        .w_full()
        .gap(8.0)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .items_center()
                .child(
                    text("NETWORK CARD")
                        .font(OVERLINE)
                        .color(p.faint)
                        .grow(1.0),
                )
                .child(
                    ghost_button("network-refresh", "Refresh", p)
                        .h(26.0)
                        .px(8.0)
                        .on_press(|s: &mut State, tx: &mut Tx| {
                            if !s.demo {
                                s.refresh_network();
                            }
                            tx.instant();
                        }),
                ),
        )
        .child(
            text("Sonos discovery and audio streaming use this card. Pick the Ethernet or Wi-Fi card on the same network as your Sonos speaker.")
                .font(SMALL)
                .color(p.muted)
                .wrap(),
        )
        .child(current)
        .child(
            col()
                .w_full()
                .max_h(196.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(choices),
        );

    let scan_text = if s.scanning {
        "Searching for Sonos speakers on this card…".to_string()
    } else if s.speakers.is_empty() {
        "No Sonos speakers found on this card yet.".to_string()
    } else {
        format!(
            "{} Sonos {} visible on this card.",
            s.speakers.len(),
            if s.speakers.len() == 1 {
                "speaker"
            } else {
                "speakers"
            }
        )
    };
    let status = row()
        .w_full()
        .gap(8.0)
        .items_center()
        .child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(if s.scanning || !s.speakers.is_empty() {
                    p.accent
                } else {
                    p.faint
                }),
        )
        .child(text(scan_text).font(SMALL).color(p.muted).truncate());

    col()
        .w_full()
        .gap(10.0)
        .child(network)
        .child(status)
}

fn network_choice(
    key: &str,
    title: &str,
    detail: &str,
    selected: bool,
    badge: Option<&str>,
    p: &Palette,
) -> El {
    let radio = el()
        .size(18.0, 18.0)
        .radius(9.0)
        .center()
        .fill(p.bg)
        .border(1.5, if selected { p.accent } else { p.border })
        .child(if selected {
            el().size(8.0, 8.0).radius(4.0).fill(p.accent)
        } else {
            el()
        });
    let mut row_el = row()
        .key(key)
        .role("radio")
        .label(format!("{title} {detail}"))
        .checked(selected)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .w_full()
        .min_h(52.0)
        .px(12.0)
        .py(8.0)
        .gap(10.0)
        .items_center()
        .radius(11.0)
        .fill(if selected {
            p.accent_soft
        } else {
            Color::TRANSPARENT
        })
        .border(
            1.0,
            if selected {
                p.accent.alpha(0.45)
            } else {
                p.hairline
            },
        )
        .hover_fill(if selected { p.accent_soft } else { p.hover })
        .press_fill(p.press)
        .child(radio)
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(text(title.to_string()).font(H3).color(p.text).truncate())
                .child(
                    text(detail.to_string())
                        .font(SMALL)
                        .color(p.muted)
                        .truncate(),
                ),
        );
    if let Some(badge) = badge {
        row_el = row_el.child(
            text(badge)
                .font(OVERLINE)
                .color(p.faint)
                .w(52.0)
                .align(Align::End),
        );
    }
    row_el
}

fn logo(s: &State, p: &Palette) -> El {
    if let Some(image) = &s.logo {
        return el()
            .size(LOGO_SIZE, LOGO_SIZE)
            .radius(8.0)
            .pixels_fit(image.pixels(), SurfaceFit::Fill);
    }
    row()
        .size(LOGO_SIZE, LOGO_SIZE)
        .radius(8.0)
        .gradient(p.accent, p.accent_end)
        .center()
        .items_center()
        .gap(2.0)
        .child(el().w(3.0).h(9.0).radius(1.5).fill(p.on_accent))
        .child(el().w(3.0).h(15.0).radius(1.5).fill(p.on_accent))
        .child(el().w(3.0).h(11.0).radius(1.5).fill(p.on_accent))
}

// ---------------------------------------------------------------------------
// Main stage
// ---------------------------------------------------------------------------

fn main(s: &State, cx: &mut Cx<State>, p: &Palette, insets: ChromeInsets) -> El {
    let has_chrome = insets.trailing > 0.0 || insets.leading > 0.0;
    let bar_h = if has_chrome {
        insets.height.max(TITLEBAR_H)
    } else {
        0.0
    };
    let mut stage = col()
        .key("main")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h_full()
        .fill(p.bg);
    if bar_h > 0.0 {
        stage = stage.child(titlebar(bar_h, insets));
    }
    stage = stage
        .child(header(s, p, has_chrome))
        .child(el().h(1.0).w_full().fill(p.hairline))
        .child(match s.tab {
            Tab::NowPlaying => now_playing(s, p),
            Tab::Library => library(s, p),
            Tab::Logs => logs(s, p),
        });
    if let Some((message, _)) = &s.toast {
        stage = stage.child(toast_bar(message, p));
    }
    let _ = cx;
    stage
}

fn titlebar(height: f32, insets: ChromeInsets) -> El {
    row()
        .key("titlebar")
        .w_full()
        .h(height)
        .pr(insets.trailing)
        .window_drag()
}

fn header(s: &State, p: &Palette, compact: bool) -> El {
    let room = s
        .active_speaker()
        .map(|sp| sp.room.clone())
        .unwrap_or_else(|| "Rustonos".to_string());
    let line = app::status_line(s);
    let dot_color = if s.active.is_none() {
        p.faint
    } else if s.playback.is_playing() {
        p.accent
    } else {
        p.muted
    };
    let row_el = row()
        .key("header")
        .w_full()
        .px(28.0)
        .gap(16.0)
        .items_center()
        .window_drag()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(3.0)
                .child(text(room).font(H2).color(p.text).truncate())
                .child(
                    row()
                        .gap(6.0)
                        .items_center()
                        .child(el().size(6.0, 6.0).radius(3.0).fill(dot_color))
                        .child(text(line).font(META).color(p.muted).truncate()),
                ),
        )
        .child(tabs(s, p));
    if compact {
        row_el.h(56.0).pb(12.0)
    } else {
        row_el.h(72.0)
    }
}

fn tabs(s: &State, p: &Palette) -> El {
    let entries = [
        (Tab::NowPlaying, "Now playing", "tab-now"),
        (Tab::Library, "Library", "tab-library"),
        (Tab::Logs, "Logs", "tab-logs"),
    ];
    let mut bar = row()
        .key("tabs")
        .role("tablist")
        .label("Views")
        .gap(2.0)
        .padding(3.0)
        .radius(11.0)
        .fill(p.surface)
        .border(1.0, p.hairline);
    for (tab, label, key) in entries {
        let active = s.tab == tab;
        bar = bar.child(
            el().key(key)
                .role("tab")
                .label(label)
                .a11y_selected(active)
                .focusable(true)
                .cursor(Cursor::Pointer)
                .h(31.0)
                .px(12.0)
                .center()
                .radius(8.0)
                .fill(if active {
                    p.surface_2
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(if active { p.surface_2 } else { p.hover })
                .press_fill(p.press)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.tab = tab;
                    tx.request_poll();
                })
                .child(
                    text(label)
                        .font(TAB)
                        .color(if active { p.text } else { p.muted }),
                ),
        );
    }
    bar
}

fn toast_bar(message: &str, p: &Palette) -> El {
    row()
        .w_full()
        .px(28.0)
        .h(38.0)
        .gap(8.0)
        .items_center()
        .fill(p.surface)
        .border(1.0, p.hairline)
        .child(el().size(6.0, 6.0).radius(3.0).fill(p.accent))
        .child(
            text(message)
                .font(META)
                .color(p.text)
                .grow(1.0)
                .shrink()
                .truncate(),
        )
        .child(
            ghost_button("toast-close", "Dismiss", p)
                .h(26.0)
                .px(8.0)
                .on_press(|s: &mut State| s.toast = None),
        )
}

fn drop_overlay(p: &Palette) -> El {
    el().absolute(0.0, 0.0)
        .w_full()
        .h_full()
        .center()
        .fill(p.bg.alpha(0.9))
        .child(
            col()
                .padding(36.0)
                .radius(22.0)
                .fill(p.surface)
                .border(1.5, p.accent)
                .border_dash(8.0, 6.0)
                .center()
                .gap(8.0)
                .child(icon(Icon::Drop, 34.0, p.accent))
                .child(text("Drop music to add it").font(H2).color(p.text))
                .child(
                    text("Audio files and folders are scanned and added to your library.")
                        .font(META)
                        .color(p.muted)
                        .align(Align::Center)
                        .wrap()
                        .max_w(360.0),
                ),
        )
}

// ---------------------------------------------------------------------------
// Now Playing
// ---------------------------------------------------------------------------

fn now_playing(s: &State, p: &Palette) -> El {
    if s.active_speaker().is_none() {
        let action = if s.scanning {
            secondary_button("empty-scanning", "Searching…", p)
        } else {
            primary_button("empty-scan", "Search for speakers", Some(Icon::Search), p)
                .on_press(|s: &mut State, tx: &mut Tx| app::scan_again(s, tx))
        };
        return empty_screen(
            p,
            Icon::Speaker,
            "No speaker selected",
            "Turn on your Sonos, keep this PC on the same Wi-Fi, then search again. Speakers appear here as soon as they answer.",
            vec![action],
        );
    }
    match app::now_showing(s) {
        Some(showing) => now_screen(s, &showing, p),
        None => empty_screen(
            p,
            Icon::Music,
            "Nothing playing",
            "Pick a track from your library and it starts on your Sonos. You can also drop audio files anywhere in this window.",
            vec![
                primary_button("empty-library", "Open library", Some(Icon::Music), p)
                    .on_press(|s: &mut State| s.tab = Tab::Library),
                secondary_button("empty-add", "Add music", p).on_press(app::add_music_dialog),
            ],
        ),
    }
}

/// Film-grain gradient laid over the CD artwork by a per-element WGSL shader.
const CD_FILTER_WGSL: &str = r#"
fn cd_hash(p: vec2<f32>) -> f32 {
    var q = fract(vec3<f32>(p.x, p.y, p.x) * 0.1031);
    q += dot(q, q.yzx + 33.33);
    return fract((q.x + q.y) * q.z);
}

@fragment
fn fs_main(in: RuneShaderIn) -> @location(0) vec4<f32> {
    let c = rune_sample_srgb(in.uv);
    if (c.a <= 0.0001) {
        return vec4<f32>(0.0);
    }
    let uv = in.uv;
    let sweep = clamp(dot(uv - vec2<f32>(0.5), vec2<f32>(0.7071, 0.7071)) + 0.5, 0.0, 1.0);
    let warm = vec3<f32>(1.0, 0.80, 0.52);
    let cool = vec3<f32>(0.28, 0.18, 0.52);
    let tint = mix(cool, warm, sweep);
    let sheen = clamp(1.0 - distance(uv, vec2<f32>(0.30, 0.24)) * 1.35, 0.0, 1.0);
    let grain_scale = max(u_rune.scale * 1.2, 1.0);
    let tick = floor(u_rune.time * 16.0);
    let n = cd_hash(floor(in.pos.xy / grain_scale) + vec2<f32>(tick * 11.0, tick * 5.0));
    let grain = (n - 0.5) * 0.16;
    let rgb = c.rgb + tint * (0.07 + sheen * 0.16) + vec3<f32>(grain);
    let vignette = 1.0 - smoothstep(0.34, 0.72, distance(uv, vec2<f32>(0.5))) * 0.22;
    return rune_from_srgb(vec4<f32>(clamp(rgb * vignette, vec3<f32>(0.0), vec3<f32>(1.0)), c.a));
}
"#;

fn now_screen(s: &State, showing: &Showing, p: &Palette) -> El {
    let playing = s.playback.is_playing();
    let duration = showing.duration;
    let elapsed = showing.elapsed.clamp(0.0, duration as f32);

    let hero = now_hero(s, showing, playing, duration, elapsed, p);
    let compact = now_compact_bar(s, showing, playing, duration, elapsed, p);
    let queue = now_queue_section(s, p);

    let hero_scale = s.now_hero_scale.clone();
    let hero_opacity = s.now_hero_opacity.clone();
    let bar_opacity = s.now_bar_opacity.clone();
    let bar_offset = s.now_bar_offset.clone();
    let queue_pad = s.now_queue_pad.clone();
    let scroll_tail = s.now_scroll_tail.clone();
    let queue_h = queue_section_height(s);

    let scroller = col()
        .key("now-scroll")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .on_scroll_offset(move |pos: ScrollPos| {
            let t = (pos.offset[1] / NOW_HERO_H).clamp(0.0, 1.0);
            let eased = t * t * (3.0 - 2.0 * t);
            hero_scale.set(1.0 - 0.14 * eased);
            hero_opacity.set((1.0 - (t - 0.45).max(0.0) / 0.55).clamp(0.0, 1.0));
            let bar_t = ((t - 0.35) / 0.65).clamp(0.0, 1.0);
            let bar_e = bar_t * bar_t * (3.0 - 2.0 * bar_t);
            bar_opacity.set(bar_e);
            bar_offset.set([0.0, -NOW_BAR_H * (1.0 - bar_e)]);
            queue_pad.set(NOW_BAR_H * eased);
            scroll_tail.set((pos.viewport[1] - queue_h - NOW_BAR_H).max(0.0));
        })
        .child(
            col()
                .w_full()
                .child(hero)
                .child(
                    el().key("now-queue-pad")
                        .w_full()
                        .h(0.0)
                        .live_height(&s.now_queue_pad),
                )
                .child(queue)
                .child(
                    el().key("now-scroll-tail")
                        .w_full()
                        .h(0.0)
                        .live_height(&s.now_scroll_tail),
                ),
        )
        .scroll_bar_styled(
            ScrollBarStyle::native(p.faint, p.muted)
                .inside()
                .always_visible(),
        );

    col()
        .key("now-stage")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .clip_y()
        .child(scroller)
        .child(
            compact
                .pin(Some(0.0), Some(0.0), Some(14.0), None)
                .h(NOW_BAR_H)
                .live_opacity(&s.now_bar_opacity)
                .live_offset(&s.now_bar_offset),
        )
}

fn now_hero(
    s: &State,
    showing: &Showing,
    playing: bool,
    duration: u32,
    elapsed: f32,
    p: &Palette,
) -> El {
    let meta = col()
        .gap(3.0)
        .child(
            text(showing.title.clone())
                .font(DISPLAY)
                .color(p.text)
                .wrap()
                .max_w(520.0),
        )
        .child(
            text(if showing.artist.is_empty() {
                "Unknown artist".to_string()
            } else {
                showing.artist.clone()
            })
            .font(ARTIST)
            .color(p.muted)
            .truncate(),
        )
        .child(
            text(if showing.album.is_empty() {
                "Unknown album".to_string()
            } else {
                showing.album.clone()
            })
            .font(TINY)
            .color(p.faint)
            .truncate(),
        );

    let controls = col()
        .gap(14.0)
        .pt(16.0)
        .child(progress_block(s, duration, elapsed, p))
        .child(transport_row(s, playing, showing.live, p))
        .child(volume_row(s, p));

    let mut info = col()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(0.0)
        .child(meta);
    if let Some(note) = source_note(s, showing, p) {
        info = info.child(note);
    }
    info = info.child(controls);

    col()
        .key("now-hero")
        .w_full()
        .h(NOW_HERO_H)
        .justify_center()
        .px(36.0)
        .pt(16.0)
        .pb(16.0)
        .origin(0.5, 0.0)
        .live_scale(&s.now_hero_scale)
        .live_opacity(&s.now_hero_opacity)
        .child(
            row()
                .w_full()
                .gap(40.0)
                .items_center()
                .child(cd_artwork(s, showing, p, 256.0, playing, "artwork"))
                .child(info),
        )
}

fn now_compact_bar(
    s: &State,
    showing: &Showing,
    playing: bool,
    duration: u32,
    elapsed: f32,
    p: &Palette,
) -> El {
    let prev = round_button("compact-prev", Icon::Prev, 34.0, false, p).label("Previous track");
    let prev = if showing.live {
        prev.disabled(true).opacity(0.35)
    } else {
        prev.on_press(|s: &mut State| app::previous_track(s))
    };
    let next = round_button("compact-next", Icon::Next, 34.0, false, p).label("Next track");
    let next = if showing.live {
        next.disabled(true).opacity(0.35)
    } else {
        next.on_press(|s: &mut State| app::next_track(s))
    };

    let info = col()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(3.0)
        .child(
            row()
                .w_full()
                .gap(7.0)
                .items_center()
                .child(if playing {
                    el().size(6.0, 6.0)
                        .radius(3.0)
                        .fill(p.accent)
                        .looping(LoopSpec::opacity(1.4, 0.0, 0.3, 1.0))
                } else {
                    el().w(0.0)
                })
                .child(
                    text(showing.title.clone())
                        .font(H3)
                        .color(p.text)
                        .truncate()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                ),
        )
        .child(
            text(if showing.artist.is_empty() {
                "Unknown artist".to_string()
            } else {
                showing.artist.clone()
            })
            .font(TINY)
            .color(p.muted)
            .truncate(),
        )
        .child(mini_progress(duration, elapsed, p));

    col()
        .key("now-compact")
        .w_full()
        .fill(p.bg)
        .gap(0.0)
        .child(
            row()
                .w_full()
                .grow(1.0)
                .shrink()
                .min_h(0.0)
                .px(28.0)
                .pr(14.0)
                .gap(14.0)
                .items_center()
                .child(cd_artwork(s, showing, p, 44.0, playing, "compact-artwork"))
                .child(info)
                .child(prev)
                .child(play_pause_button("compact-play-pause", playing, 40.0, p))
                .child(next),
        )
        .child(el().w_full().h(1.0).fill(p.hairline))
}

fn mini_progress(duration: u32, elapsed: f32, p: &Palette) -> El {
    let frac = if duration > 0 {
        (elapsed / duration as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let lead = frac * 2.0;
    let trail = (1.0 - frac).max(0.0) * 2.0;
    el().w_full()
        .h(4.0)
        .grid_columns(&[GridTrack::new(0.0, lead), GridTrack::new(0.0, trail)])
        .child(
            el().grid_place(0, 2, 0, 1)
                .h(4.0)
                .radius(2.0)
                .fill(p.surface_2),
        )
        .child(
            el().grid_place(0, 1, 0, 1)
                .h(4.0)
                .radius(2.0)
                .fill(if duration > 0 { p.accent } else { p.surface_2 }),
        )
}

fn source_note(s: &State, showing: &Showing, p: &Palette) -> Option<El> {
    if showing.live {
        let room = s
            .active_speaker()
            .map(|sp| sp.room.clone())
            .unwrap_or_else(|| "Sonos".to_string());
        Some(
            row()
                .w_full()
                .gap(8.0)
                .items_center()
                .pt(10.0)
                .child(text("LIVE FROM THIS PC").font(OVERLINE).color(p.accent))
                .child(
                    text(format!(
                        "All Windows sound is streaming to {room}. Uncheck PC audio in the sidebar to stop."
                    ))
                    .font(SMALL)
                    .color(p.muted)
                    .truncate(),
                ),
        )
    } else if showing.from_queue {
        if !s.queue.is_empty() && s.playback.transport == TransportKind::SonosQueue {
            None
        } else if app::is_restored_track(s) {
            Some(
                row()
                    .w_full()
                    .gap(8.0)
                    .items_center()
                    .pt(10.0)
                    .child(text("RESTORED TRACK").font(OVERLINE).color(p.accent))
                    .child(
                        text("Press Play to rebuild this track in a Sonos queue from the beginning.")
                            .font(SMALL)
                            .color(p.muted)
                            .truncate(),
                    ),
            )
        } else {
            Some(
                row()
                    .w_full()
                    .gap(8.0)
                    .items_center()
                    .pt(10.0)
                    .child(text("DIRECT PLAYBACK").font(OVERLINE).color(p.faint))
                    .child(
                        text("Started outside a Rustonos queue. Queue actions are unavailable.")
                            .font(SMALL)
                            .color(p.muted)
                            .truncate(),
                    ),
            )
        }
    } else {
        Some(
            row()
                .w_full()
                .gap(8.0)
                .items_center()
                .pt(10.0)
                .child(text("SOURCE").font(OVERLINE).color(p.faint))
                .child(
                    text("Started from another Sonos app. Transport and volume still work here.")
                        .font(SMALL)
                        .color(p.muted)
                        .truncate(),
                ),
        )
    }
}

/// Approximate height of the queue section, used to size the scroll tail so the hero can always
/// collapse into the sticky bar even when the queue is shorter than the viewport.
fn queue_section_height(s: &State) -> f32 {
    let header = 68.0;
    let total = s.queue.len();
    if total == 0 {
        header + 206.0
    } else {
        let rows = total as f32 * 56.0 + total.saturating_sub(1) as f32 * 2.0;
        header + 30.0 + 1.0 + 6.0 + rows + 36.0
    }
}

fn now_queue_section(s: &State, p: &Palette) -> El {
    let total = s.queue.len();
    let summary = match s.current {
        Some(i) if i < total => format!(
            "Playing track {} of {total} · Click a row to move it to the top",
            i + 1
        ),
        _ if total == 0 => "Nothing queued".to_string(),
        _ => format!(
            "{total} {} · Click a row to move it to the top",
            if total == 1 { "track" } else { "tracks" }
        ),
    };
    let header = row()
        .w_full()
        .px(32.0)
        .pt(12.0)
        .pb(10.0)
        .gap(12.0)
        .items_center()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(text("Queue").font(H2).color(p.text))
                .child(text(summary).font(META).color(p.muted).truncate()),
        )
        .child(
            secondary_button("clear-queue", "Clear queue", p)
                .on_press(|s: &mut State| app::clear_queue(s)),
        );

    let body = if total == 0 {
        queue_empty_inline(p)
    } else {
        let palette = *p;
        col()
            .w_full()
            .child(list_head(&["#", "", "TITLE", "ALBUM", "TIME", ""], p))
            .child(el().h(1.0).w_full().fill(p.hairline))
            .child(
                col()
                    .w_full()
                    .px(16.0)
                    .pt(6.0)
                    .pb(36.0)
                    .gap(2.0)
                    .growth(GrowthSpec::default())
                    .virtual_rows(
                        total,
                        56.0,
                        |s: &State, i| {
                            format!(
                                "q-{}-{}",
                                i,
                                s.queue.get(i).map(|t| t.id).unwrap_or_default()
                            )
                            .into()
                        },
                        move |s: &State, i| queue_row(s, &palette, i),
                    )
                    .on_visible_rows(|s: &mut State, range| {
                        app::request_queue_covers(s, range);
                        false
                    }),
            )
    };

    col()
        .key("now-queue")
        .w_full()
        .child(header)
        .child(body)
}

fn queue_empty_inline(p: &Palette) -> El {
    col()
        .w_full()
        .px(36.0)
        .pt(18.0)
        .pb(36.0)
        .center()
        .gap(8.0)
        .child(
            el().size(48.0, 48.0)
                .radius(16.0)
                .center()
                .fill(p.surface)
                .border(1.0, p.border)
                .child(icon(Icon::Queue, 20.0, p.muted)),
        )
        .child(text("The queue is empty").font(H3).color(p.text))
        .child(
            text("Play any track from the library to start a Sonos queue. Right-click library tracks to add them, and click a queued row to move it to the top and play it.")
                .font(SMALL)
                .color(p.muted)
                .align(Align::Center)
                .wrap()
                .max_w(420.0),
        )
        .child(
            primary_button("queue-library", "Open library", Some(Icon::Music), p)
                .on_press(|s: &mut State| s.tab = Tab::Library),
        )
}

fn cd_artwork(
    s: &State,
    showing: &Showing,
    p: &Palette,
    size: f32,
    playing: bool,
    key: &str,
) -> El {
    let seed = hash_str(&format!(
        "{}|{}|{}",
        showing.album, showing.artist, showing.title
    ));
    let hue = 18.0 + (seed % 360) as f32;
    let top = oklch(0.66, 0.15, hue);
    let bottom = oklch(0.34, 0.105, hue + 42.0);
    let letter = showing
        .album
        .chars()
        .chain(showing.title.chars())
        .find(|c| c.is_alphanumeric())
        .and_then(|c| c.to_uppercase().next())
        .unwrap_or('R');
    let radius = size / 2.0;
    let ring = (size * 0.012).max(1.0);
    let hub = (size * 0.21).max(12.0);
    let hole = (hub - ring * 2.0).max(4.0);

    let art = if let Some(image) = showing
        .cover_id
        .as_deref()
        .and_then(|id| s.covers.get(id))
    {
        el().absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .radius(radius)
            .pixels_fit(image.pixels(), SurfaceFit::Fill)
    } else {
        el().absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .radius(radius)
            .gradient(top, bottom)
            .center()
            .child(
                text(letter.to_string())
                    .font(TextStyle::new((size * 0.18).max(11.0), 650.0).tracking(-0.5))
                    .color(Color::WHITE.alpha(0.94)),
            )
    };

    let disc = el()
        .size(size, size)
        .radius(radius)
        .fill(p.surface_2)
        .clip_rounded(radius)
        .shadow((size * 0.07).max(4.0), (size * 0.14).max(10.0), p.shadow)
        .child(art)
        .child(
            el().absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .radius(radius)
                .radial_gradient(
                    [0.32, 0.25],
                    radius,
                    &[
                        (0.0, Color::WHITE.alpha(0.22)),
                        (0.35, Color::TRANSPARENT),
                        (0.82, Color::TRANSPARENT),
                        (1.0, Color::BLACK.alpha(0.26)),
                    ],
                ),
        )
        .child(
            col()
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .center()
                .child(
                    el().size(hub, hub)
                        .radius(hub / 2.0)
                        .fill(Color::BLACK.alpha(0.22))
                        .border(ring, Color::WHITE.alpha(0.35))
                        .center()
                        .child(
                            el().size(hole, hole)
                                .radius(hole / 2.0)
                                .fill(p.bg),
                        ),
                ),
        )
        .child(
            el().absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .radius(radius)
                .border((size * 0.008).max(1.0), Color::WHITE.alpha(0.16)),
        )
        .shader(ElementShader::new(CD_FILTER_WGSL).clock(playing));

    el().key(key)
        .size(size, size)
        .looping(LoopSpec::rotation(16.0))
        .time_scale(if playing { 1.0 } else { 0.0 })
        .child(disc)
}

fn progress_block(_s: &State, duration: u32, elapsed: f32, p: &Palette) -> El {
    let frac = if duration > 0 {
        (elapsed / duration as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let lead = frac * 2.0;
    let trail = (1.0 - frac).max(0.0) * 2.0;
    let bar = el()
        .key("progress")
        .role("slider")
        .label("Seek")
        .range_value(frac as f64, 0.0, 1.0)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .w_full()
        .h(20.0)
        .grid_columns(&[GridTrack::new(0.0, lead), GridTrack::new(0.0, trail)])
        .child(
            el().grid_place(0, 2, 0, 1)
                .h(4.0)
                .mt(8.0)
                .radius(2.0)
                .fill(p.surface_2),
        )
        .child(
            el().grid_place(0, 1, 0, 1)
                .h(4.0)
                .mt(8.0)
                .radius(2.0)
                .fill(if duration > 0 { p.accent } else { p.surface_2 }),
        )
        .on_drag(|s: &mut State, d, _tx| {
            let duration = app::current_duration(s);
            if duration == 0 {
                return;
            }
            let frac = (d.x / d.w.max(1.0)).clamp(0.0, 1.0);
            let target = (frac * duration as f32) as u32;
            app::preview_seek(s, target);
            if d.phase == rune::Phase::Up {
                app::seek_to(s, target);
            }
        })
        .on_key(
            |s: &mut State, ev: &rune::KeyEvent, _tx: &mut Tx| match ev.key {
                Key::Left => {
                    app::nudge_seek(s, -5);
                    true
                }
                Key::Right => {
                    app::nudge_seek(s, 5);
                    true
                }
                _ => false,
            },
        );

    col().w_full().gap(2.0).child(bar).child(
        row()
            .w_full()
            .justify_between()
            .child(
                text(clock(elapsed.floor().max(0.0) as u32))
                    .font(MONO)
                    .color(p.muted),
            )
            .child(
                text(if duration > 0 {
                    clock(duration)
                } else {
                    "--:--".into()
                })
                .font(MONO)
                .color(p.faint),
            ),
    )
}

fn transport_row(s: &State, playing: bool, live: bool, p: &Palette) -> El {
    let prev = round_button("prev", Icon::Prev, 44.0, false, p).label("Previous track");
    let prev = if live {
        prev.disabled(true).opacity(0.35)
    } else {
        prev.on_press(|s: &mut State| app::previous_track(s))
    };
    let next = round_button("next", Icon::Next, 44.0, false, p).label("Next track");
    let next = if live {
        next.disabled(true).opacity(0.35)
    } else {
        next.on_press(|s: &mut State| app::next_track(s))
    };
    let position = if live {
        text("LIVE").font(MONO).color(p.accent)
    } else {
        text(format!(
            "Track {} of {}",
            s.current.map(|i| i + 1).unwrap_or(0).max(1),
            s.queue.len().max(1)
        ))
        .font(MONO)
        .color(p.faint)
    };
    row()
        .w_full()
        .gap(14.0)
        .items_center()
        .child(prev)
        .child(play_pause_button("play-pause", playing, 56.0, p))
        .child(next)
        .child(el().grow(1.0))
        .child(position)
}

fn play_pause_button(key: &str, playing: bool, size: f32, p: &Palette) -> El {
    let button = el()
        .key(key)
        .role("button")
        .label(if playing { "Pause" } else { "Play" })
        .focusable(true)
        .cursor(Cursor::Pointer)
        .size(size, size)
        .radius(size / 2.0)
        .center()
        .fill(p.accent)
        .hover_fill(p.accent_hover)
        .press_fill(p.accent_hover)
        .hover_scale(1.03)
        .press_scale(0.96)
        .shadow(4.0, 14.0, p.shadow)
        .on_press(|s: &mut State| app::toggle_play(s))
        .child(icon(
            if playing { Icon::Pause } else { Icon::Play },
            size * 0.39,
            p.on_accent,
        ));

    button
}

fn round_button(key: &str, kind: Icon, size: f32, accent: bool, p: &Palette) -> El {
    el().key(key)
        .role("button")
        .focusable(true)
        .cursor(Cursor::Pointer)
        .size(size, size)
        .radius(size / 2.0)
        .center()
        .fill(if accent { p.accent } else { Color::TRANSPARENT })
        .hover_fill(if accent { p.accent_hover } else { p.hover })
        .press_fill(if accent { p.accent_hover } else { p.press })
        .child(icon(
            kind,
            size * 0.42,
            if accent { p.on_accent } else { p.text },
        ))
}

fn volume_row(s: &State, p: &Palette) -> El {
    let frac = s.volume.clamp(0.0, 1.0);
    let lead = frac * 2.0;
    let trail = (1.0 - frac).max(0.0) * 2.0;
    let slider = el()
        .key("volume")
        .role("slider")
        .label("Volume")
        .range_value(frac as f64, 0.0, 1.0)
        .range_step(0.05)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .grow(1.0)
        .shrink()
        .min_w(80.0)
        .h(28.0)
        .grid_columns(&[
            GridTrack::new(0.0, lead),
            GridTrack::fixed(14.0),
            GridTrack::new(0.0, trail),
        ])
        .child(
            el().grid_place(0, 3, 0, 1)
                .h(4.0)
                .mt(12.0)
                .radius(2.0)
                .fill(p.surface_2),
        )
        .child(
            el().grid_place(0, 2, 0, 1)
                .h(4.0)
                .mt(12.0)
                .radius(2.0)
                .fill(p.accent),
        )
        .child(
            el().grid_place(1, 1, 0, 1)
                .size(14.0, 14.0)
                .mt(7.0)
                .radius(7.0)
                .fill(p.text)
                .shadow(1.0, 6.0, p.shadow),
        )
        .on_drag(|s: &mut State, d, _tx| {
            let frac = (d.x / d.w.max(1.0)).clamp(0.0, 1.0);
            app::drag_volume(s, frac);
            if d.phase == rune::Phase::Up {
                app::commit_volume(s);
            }
        })
        .on_key(
            |s: &mut State, ev: &rune::KeyEvent, _tx: &mut Tx| match ev.key {
                Key::Left => {
                    app::nudge_volume(s, -0.05);
                    true
                }
                Key::Right => {
                    app::nudge_volume(s, 0.05);
                    true
                }
                _ => false,
            },
        );

    row()
        .w_full()
        .gap(10.0)
        .items_center()
        .child(icon(Icon::Volume, 17.0, p.muted))
        .child(slider)
        .child(
            text(format!("{:>3}%", (frac * 100.0).round() as u32))
                .font(MONO)
                .color(p.muted)
                .w(38.0)
                .align(Align::End),
        )
}

// ---------------------------------------------------------------------------
// Library
// ---------------------------------------------------------------------------

fn library(s: &State, p: &Palette) -> El {
    let total = s.library.len();
    let shown = s.visible.len();
    let local = s
        .library
        .iter()
        .filter(|track| track.remote_url.is_none())
        .count();
    let remote = total - local;
    let scoped_total = match s.library_tab {
        LibraryTab::All => total,
        LibraryTab::Local => local,
        LibraryTab::Navidrome => remote,
    };
    let summary = if s.library_loading && total == 0 {
        "Scanning your Music folder…".to_string()
    } else if s.nav_loading && total == 0 {
        "Loading Navidrome library…".to_string()
    } else if total == 0 {
        "Nothing here yet".to_string()
    } else if scoped_total == 0 {
        match s.library_tab {
            LibraryTab::Local => "No local tracks".to_string(),
            LibraryTab::Navidrome => "No Navidrome tracks".to_string(),
            LibraryTab::All => "Nothing here yet".to_string(),
        }
    } else if shown == scoped_total {
        let source = match s.library_tab {
            LibraryTab::Local => "Music folder",
            LibraryTab::Navidrome => "Navidrome",
            LibraryTab::All if remote == 0 => "Music folder",
            LibraryTab::All if local == 0 => "Navidrome",
            LibraryTab::All => "Music folder + Navidrome",
        };
        format!(
            "{scoped_total} {} · {source}",
            if scoped_total == 1 { "track" } else { "tracks" }
        )
    } else {
        format!("{shown} of {scoped_total} tracks")
    };

    let search = text_input(&s.query, BODY)
        .key("search")
        .label("Search library")
        .placeholder("Search music", p.faint)
        .color(p.text)
        .single_line()
        .w(320.0)
        .h(38.0)
        .px(12.0)
        .py(9.0)
        .radius(10.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .on_edit(|s: &mut State| {
            s.rebuild_visible();
            &mut s.query
        });

    let mut toolbar_row = row()
        .w_full()
        .gap(12.0)
        .items_center()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(text("Library").font(H2).color(p.text))
                .child(text(summary).font(META).color(p.muted).truncate()),
        )
        .child(
            secondary_button(
                "play-random",
                if s.random_loading {
                    "Loading…"
                } else {
                    "Lire aléatoire"
                },
                p,
            )
            .on_press(app::play_random),
        );
    if s.nav_config.is_none() {
        toolbar_row = toolbar_row.child(
            secondary_button_icon("nav-add", "Add Navidrome server", Some(Icon::Plus), p)
                .on_press(app::open_navidrome_settings),
        );
    }
    let toolbar_row = toolbar_row.child(
        primary_button(
            "add-music",
            if s.importing {
                "Adding…"
            } else {
                "Add music"
            },
            Some(Icon::Plus),
            p,
        )
        .on_press(app::add_music_dialog),
    );

    let toolbar = col()
        .w_full()
        .px(32.0)
        .pt(24.0)
        .pb(16.0)
        .gap(12.0)
        .child(toolbar_row)
        .child(
            row()
                .w_full()
                .gap(12.0)
                .items_center()
                .child(library_tabs(s, p))
                .child(el().grow(1.0))
                .child(search),
        );

    let body = if total == 0 && (s.library_loading || s.nav_loading) {
        empty_screen(
            p,
            Icon::Search,
            if s.library_loading {
                "Scanning your music"
            } else {
                "Loading Navidrome"
            },
            if s.library_loading {
                "Looking through your Music folder for MP3, FLAC, M4A, WAV and other audio files."
            } else {
                "Fetching songs and album covers from your Navidrome server."
            },
            vec![],
        )
    } else if total == 0 {
        let mut actions = vec![
            primary_button("library-add", "Add music", Some(Icon::Plus), p)
                .on_press(app::add_music_dialog),
        ];
        if s.nav_config.is_none() {
            actions.push(
                secondary_button_icon("library-nav", "Add Navidrome server", Some(Icon::Plus), p)
                    .on_press(app::open_navidrome_settings),
            );
        }
        empty_screen(
            p,
            Icon::Music,
            "Your library is empty",
            "Add audio files from anywhere on this PC, drop them straight onto this window, or load your Navidrome library.",
            actions,
        )
    } else if s.library_tab == LibraryTab::Navidrome && s.nav_loading && remote == 0 {
        empty_screen(
            p,
            Icon::Search,
            "Loading Navidrome",
            "Fetching songs and album covers from your Navidrome server.",
            vec![],
        )
    } else if s.library_tab == LibraryTab::Local && s.library_loading && local == 0 {
        empty_screen(
            p,
            Icon::Search,
            "Scanning your music",
            "Looking through your Music folder for MP3, FLAC, M4A, WAV and other audio files.",
            vec![],
        )
    } else if scoped_total == 0 {
        match s.library_tab {
            LibraryTab::Local => empty_screen(
                p,
                Icon::Music,
                "No local tracks",
                "Add audio files from this PC, or drop them straight onto this window.",
                vec![
                    primary_button("library-add-local", "Add music", Some(Icon::Plus), p)
                        .on_press(app::add_music_dialog),
                ],
            ),
            LibraryTab::Navidrome => empty_screen(
                p,
                Icon::Music,
                "No Navidrome tracks",
                "Sync your Navidrome library from Settings → Navidrome server.",
                vec![],
            ),
            LibraryTab::All => empty_screen(
                p,
                Icon::Music,
                "Your library is empty",
                "Add audio files from anywhere on this PC, drop them straight onto this window, or load your Navidrome library.",
                vec![],
            ),
        }
    } else if shown == 0 {
        empty_screen(
            p,
            Icon::Search,
            "No tracks match",
            "Try a different title, artist or album.",
            vec![
                secondary_button("clear-search", "Clear search", p).on_press(|s: &mut State| {
                    s.query.text.clear();
                    s.rebuild_visible();
                }),
            ],
        )
    } else {
        let palette = *p;
        col()
            .key("library-scroll")
            .w_full()
            .grow(1.0)
            .shrink()
            .min_h(0.0)
            .child(list_head(&["#", "", "TITLE", "ALBUM", "TIME", ""], p))
            .child(el().h(1.0).w_full().fill(p.hairline))
            .child(
                col()
                    .w_full()
                    .grow(1.0)
                    .min_h(0.0)
                    .scroll(ScrollSpec {
                        stick_bottom: false,
                    })
                    .child(
                        col()
                            .w_full()
                            .px(16.0)
                            .pt(8.0)
                            .pb(32.0)
                            .gap(2.0)
                            .growth(GrowthSpec::default())
                            .virtual_rows(
                                s.visible.len(),
                                56.0,
                                |s: &State, i| {
                                    Cow::Borrowed(
                                        s.visible_keys.get(i).map(String::as_str).unwrap_or(""),
                                    )
                                },
                                move |s: &State, i| library_row(s, &palette, i),
                            )
                            .on_visible_rows(|s: &mut State, range| {
                                app::request_visible_covers(s, range);
                                false
                            }),
                    )
                    .scroll_bar_styled(
                        ScrollBarStyle::native(p.faint, p.muted)
                            .inside()
                            .always_visible(),
                    ),
            )
    };

    col()
        .key("library")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .child(toolbar)
        .child(body)
}

fn library_tabs(s: &State, p: &Palette) -> El {
    let mut entries = vec![
        (LibraryTab::All, "All", "library-tab-all"),
        (LibraryTab::Local, "Local", "library-tab-local"),
    ];
    if s.nav_config.is_some() {
        entries.push((LibraryTab::Navidrome, "Navidrome", "library-tab-navidrome"));
    }
    let mut bar = row()
        .key("library-tabs")
        .role("tablist")
        .label("Library sources")
        .gap(2.0)
        .padding(3.0)
        .radius(11.0)
        .fill(p.bg)
        .border(1.0, p.hairline);
    for (tab, label, key) in entries {
        let active = s.library_tab == tab;
        bar = bar.child(
            el().key(key)
                .role("tab")
                .label(label)
                .a11y_selected(active)
                .focusable(true)
                .cursor(Cursor::Pointer)
                .h(31.0)
                .px(14.0)
                .center()
                .radius(8.0)
                .fill(if active {
                    p.surface_2
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(if active { p.surface_2 } else { p.hover })
                .press_fill(p.press)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    if s.library_tab != tab {
                        s.library_tab = tab;
                        s.rebuild_visible();
                        tx.instant();
                    }
                })
                .child(
                    text(label)
                        .font(TAB)
                        .color(if active { p.text } else { p.muted }),
                ),
        );
    }
    bar
}

fn list_head(labels: &[&str; 6], p: &Palette) -> El {
    row()
        .w_full()
        .h(30.0)
        .px(28.0)
        .gap(12.0)
        .items_center()
        .child(text(labels[0]).font(OVERLINE).color(p.faint).w(24.0))
        .child(el().w(36.0))
        .child(text(labels[2]).font(OVERLINE).color(p.faint).grow(1.0))
        .child(text(labels[3]).font(OVERLINE).color(p.faint).w(180.0))
        .child(
            text(labels[4])
                .font(OVERLINE)
                .color(p.faint)
                .w(52.0)
                .align(Align::End),
        )
        .child(el().w(30.0))
}

fn library_row(s: &State, p: &Palette, visible_index: usize) -> El {
    let Some(&library_index) = s.visible.get(visible_index) else {
        return row().h(56.0);
    };
    let Some(track) = s.library.get(library_index) else {
        return row().h(56.0);
    };
    let is_current = s.current.is_some()
        && s.queue.get(s.current.unwrap()).map(|t| t.id) == Some(track.id)
        && s.now_track.as_ref().map(|t| t.id) == Some(track.id);
    let playing = is_current && s.playback.is_playing();
    let palette = *p;
    let track_id = track.id;
    row()
        .key(format!("lib-row-{}-{}", visible_index, track.id))
        .role("button")
        .label(format!("Play {} by {}", track.title, track.artist))
        .focusable(true)
        .cursor(Cursor::Pointer)
        .w_full()
        .h(56.0)
        .px(12.0)
        .gap(12.0)
        .items_center()
        .radius(10.0)
        .fill(if is_current {
            p.accent_soft
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(if is_current { p.accent_soft } else { p.hover })
        .press_fill(p.press)
        .on_press(move |s: &mut State| app::play_from_library(s, library_index))
        .on_secondary_press(move |s: &mut State, point, tx: &mut Tx| {
            app::open_track_menu(s, track_id, point, tx);
        })
        .child(el().w(24.0).center().child(if playing {
            eq_bars(3.0, p.accent, &palette)
        } else {
            text(format!("{}", visible_index + 1))
                .font(MONO)
                .color(p.faint)
        }))
        .child(tiny_art(s, track, &palette))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text(track.title.clone())
                        .font(ROW_TITLE)
                        .color(if is_current { p.accent } else { p.text })
                        .truncate(),
                )
                .child(
                    text(if track.artist.is_empty() {
                        "Unknown artist".into()
                    } else {
                        track.artist.clone()
                    })
                    .font(ROW_SUB)
                    .color(p.muted)
                    .truncate(),
                ),
        )
        .child(
            text(if track.album.is_empty() {
                "—".into()
            } else {
                track.album.clone()
            })
            .font(ROW_SUB)
            .color(p.faint)
            .w(180.0)
            .truncate(),
        )
        .child(
            text(track.clock())
                .font(MONO)
                .color(p.muted)
                .w(52.0)
                .align(Align::End),
        )
        .child(
            el().size(30.0, 30.0)
                .radius(15.0)
                .center()
                .fill(if is_current { p.accent } else { p.surface_2 })
                .child(icon(
                    if playing { Icon::Pause } else { Icon::Play },
                    11.0,
                    if is_current { p.on_accent } else { p.muted },
                )),
        )
}

fn tiny_art(s: &State, track: &Track, p: &Palette) -> El {
    if let Some(image) = track
        .cover_id
        .as_deref()
        .and_then(|id| s.covers.get(id))
    {
        return el().size(36.0, 36.0)
            .radius(9.0)
            .fill(p.surface_2)
            .pixels_fit(image.pixels(), SurfaceFit::Fill);
    }
    let seed = hash_str(&format!("{}|{}|{}", track.album, track.artist, track.title));
    let hue = 18.0 + (seed % 360) as f32;
    let letter = track
        .album
        .chars()
        .chain(track.title.chars())
        .find(|c| c.is_alphanumeric())
        .and_then(|c| c.to_uppercase().next())
        .unwrap_or('R');
    let _ = p;
    el().size(36.0, 36.0)
        .radius(9.0)
        .gradient(oklch(0.66, 0.14, hue), oklch(0.38, 0.10, hue + 42.0))
        .center()
        .child(
            text(letter.to_string())
                .font(TextStyle::new(14.0, 650.0))
                .color(Color::WHITE.alpha(0.9)),
        )
}

// ---------------------------------------------------------------------------
// Queue rows
// ---------------------------------------------------------------------------

fn queue_row(s: &State, p: &Palette, index: usize) -> El {
    let Some(track) = s.queue.get(index) else {
        return row().h(56.0);
    };
    let is_current = s.current == Some(index);
    let playing = is_current && s.playback.is_playing();
    let palette = *p;
    row()
        .key(format!("q-row-{}-{}", index, track.id))
        .role("button")
        .label(format!("Move {} by {} to the top and play", track.title, track.artist))
        .a11y_selected(is_current)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .w_full()
        .h(56.0)
        .px(12.0)
        .gap(12.0)
        .items_center()
        .radius(10.0)
        .fill(if is_current {
            p.accent_soft
        } else {
            Color::TRANSPARENT
        })
        .hover_fill(if is_current { p.accent_soft } else { p.hover })
        .press_fill(p.press)
        .on_press(move |s: &mut State| app::play_from_queue(s, index))
        .child(el().w(24.0).center().child(if playing {
            eq_bars(3.0, p.accent, &palette)
        } else {
            text(format!("{}", index + 1)).font(MONO).color(p.faint)
        }))
        .child(tiny_art(s, track, &palette))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(1.0)
                .child(
                    text(track.title.clone())
                        .font(ROW_TITLE)
                        .color(if is_current { p.accent } else { p.text })
                        .truncate(),
                )
                .child(
                    text(if track.artist.is_empty() {
                        "Unknown artist".into()
                    } else {
                        track.artist.clone()
                    })
                    .font(ROW_SUB)
                    .color(p.muted)
                    .truncate(),
                ),
        )
        .child(
            text(if track.album.is_empty() {
                "—".into()
            } else {
                track.album.clone()
            })
            .font(ROW_SUB)
            .color(p.faint)
            .w(180.0)
            .truncate(),
        )
        .child(
            text(track.clock())
                .font(MONO)
                .color(p.muted)
                .w(52.0)
                .align(Align::End),
        )
        .child(
            el().size(30.0, 30.0)
                .radius(15.0)
                .center()
                .fill(if is_current { p.accent } else { p.surface_2 })
                .child(icon(
                    if playing { Icon::Pause } else { Icon::Play },
                    11.0,
                    if is_current { p.on_accent } else { p.muted },
                )),
        )
}

// ---------------------------------------------------------------------------
// Logs
// ---------------------------------------------------------------------------

fn logs(s: &State, p: &Palette) -> El {
    let lines = if s.demo {
        s.logs.clone()
    } else {
        logging::snapshot()
    };
    let summary = match logging::file_path() {
        Some(path) if lines.is_empty() => format!("Empty · {}", path.display()),
        Some(path) => format!("{} lines · {}", lines.len(), path.display()),
        None => format!("{} lines", lines.len()),
    };
    let header = row()
        .w_full()
        .px(32.0)
        .pt(24.0)
        .pb(16.0)
        .gap(12.0)
        .items_center()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(2.0)
                .child(text("Logs").font(H2).color(p.text))
                .child(text(summary).font(META).color(p.muted).truncate()),
        )
        .child(
            row()
                .gap(8.0)
                .child(
                    secondary_button("copy-logs", "Copy logs", p).on_press(
                        |s: &mut State, tx: &mut Tx| {
                            let lines = if s.demo {
                                s.logs.clone()
                            } else {
                                logging::snapshot()
                            };
                            tx.copy(lines.join("\n"));
                        },
                    ),
                )
                .child(
                    secondary_button("clear-logs", "Clear logs", p)
                        .on_press(|s: &mut State, tx: &mut Tx| app::clear_logs(s, tx)),
                ),
        );

    let body = if lines.is_empty() {
        empty_screen(
            p,
            Icon::Queue,
            "No activity yet",
            "Discovery, playback, PC audio capture and stream requests appear here while Rustonos runs.",
            vec![],
        )
    } else {
        let mut list = col()
            .w_full()
            .px(24.0)
            .pt(10.0)
            .pb(24.0)
            .gap(2.0)
            .selection_group(true);
        for line in &lines {
            let lower = line.to_ascii_lowercase();
            let color = if lower.contains("failed")
                || lower.contains("error")
                || lower.contains("refused")
                || lower.contains("rejected")
            {
                p.danger
            } else if lower.contains("started")
                || lower.contains("connected")
                || lower.contains("accepted")
                || lower.contains("playing")
                || lower.contains("captured")
            {
                p.text
            } else {
                p.muted
            };
            list = list.child(
                row()
                    .w_full()
                    .px(8.0)
                    .py(3.0)
                    .gap(10.0)
                    .items_start()
                    .radius(6.0)
                    .hover_fill(p.hover)
                    .child(
                        text(line.clone())
                            .font(TextStyle::new(11.5, 450.0).mono().lh(17.0))
                            .color(color)
                            .selectable(true)
                            .grow(1.0)
                            .shrink()
                            .min_w(0.0)
                            .wrap(),
                    ),
            );
        }
        col()
            .key("logs-scroll")
            .w_full()
            .grow(1.0)
            .shrink()
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: true,
            })
            .child(list)
    };

    col()
        .key("logs")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .child(header)
        .child(body)
}

// ---------------------------------------------------------------------------
// Shared pieces
// ---------------------------------------------------------------------------

fn empty_screen(p: &Palette, kind: Icon, title: &str, body: &str, actions: Vec<El>) -> El {
    let mut col_el = col()
        .key("empty")
        .w_full()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .center()
        .gap(8.0)
        .px(40.0)
        .child(
            el().size(64.0, 64.0)
                .radius(20.0)
                .center()
                .fill(p.surface)
                .border(1.0, p.border)
                .child(icon(kind, 26.0, p.muted)),
        )
        .child(text(title).font(H2).color(p.text).mt(8.0))
        .child(
            text(body)
                .font(BODY)
                .color(p.muted)
                .align(Align::Center)
                .wrap()
                .max_w(400.0),
        );
    if !actions.is_empty() {
        let mut row_el = row().gap(10.0).mt(12.0);
        for action in actions {
            row_el = row_el.child(action);
        }
        col_el = col_el.child(row_el);
    }
    col_el
}

fn primary_button(key: &str, label: &str, kind: Option<Icon>, p: &Palette) -> El {
    let mut el = row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .h(38.0)
        .px(14.0)
        .gap(7.0)
        .radius(10.0)
        .center()
        .items_center()
        .fill(p.accent)
        .hover_fill(p.accent_hover)
        .press_fill(p.accent_hover)
        .hover_scale(1.015)
        .press_scale(0.98);
    if let Some(kind) = kind {
        el = el.child(icon(kind, 13.0, p.on_accent));
    }
    el.child(text(label).font(BUTTON).color(p.on_accent))
}

fn secondary_button(key: &str, label: &str, p: &Palette) -> El {
    secondary_button_icon(key, label, None, p)
}

fn secondary_button_icon(key: &str, label: &str, kind: Option<Icon>, p: &Palette) -> El {
    let mut el = row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .h(38.0)
        .px(14.0)
        .gap(7.0)
        .center()
        .items_center()
        .radius(10.0)
        .fill(p.surface)
        .border(1.0, p.border)
        .hover_fill(p.hover)
        .press_fill(p.press)
        .press_scale(0.98);
    if let Some(kind) = kind {
        el = el.child(icon(kind, 13.0, p.text));
    }
    el.child(text(label).font(BUTTON).color(p.text))
}

fn ghost_button(key: &str, label: &str, p: &Palette) -> El {
    el().key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .cursor(Cursor::Pointer)
        .h(34.0)
        .px(10.0)
        .center()
        .radius(8.0)
        .fill(Color::TRANSPARENT)
        .hover_fill(p.hover)
        .press_fill(p.press)
        .child(text(label).font(TextStyle::new(12.0, 520.0)).color(p.muted))
}

/// Static level bars used as a "playing" mark.
fn eq_bars(scale: f32, color: Color, _p: &Palette) -> El {
    let heights = [6.0, 11.0, 8.0, 12.0];
    let mut bars = row().h(14.0).items_end().gap(2.0);
    for (i, h) in heights.iter().enumerate() {
        bars = bars.child(
            el().w(2.5)
                .h(h * scale / 3.0)
                .radius(1.25)
                .fill(color.alpha(if i == 1 { 1.0 } else { 0.72 })),
        );
    }
    bars
}

// Silence an unused-import warning when the palette helper is not referenced.
#[allow(dead_code)]
fn _keep(p: Color) -> Color {
    p
}
