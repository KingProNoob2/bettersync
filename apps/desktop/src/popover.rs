//! The popover under the tray icon: overall status, what needs the user,
//! current transfers, recent activity, and the main actions. A borderless
//! window that closes when it loses focus.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, Context, Entity, IntoElement, ParentElement, Pixels, Render, SharedString, Styled,
    Window, WindowBounds, WindowKind, WindowOptions, div, point, prelude::*, px, size,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::progress::Progress;
use gpui_component::{ActiveTheme, Icon, IconName, Sizable, StyledExt};

use engine::supervisor::{EngineStatus, Overall, SyncState};

use crate::app::{self, Kind, Status};
use crate::format;

const WIDTH: f32 = 360.;
const HEIGHT: f32 = 470.;
/// The most room the banners take before they scroll.
const BANNERS_MAX: f32 = 190.;

/// When the popover last closed itself because it lost the focus.
static LOST_FOCUS: Mutex<Option<Instant>> = Mutex::new(None);

/// Open the popover under the tray icon (its rectangle in physical pixels),
/// or close it if it's open.
pub(crate) fn toggle(icon: (f64, f64, f64, f64), cx: &mut App) {
    if app::window_of(Kind::Popover, cx).is_some() {
        app::close(Kind::Popover, cx);
        return;
    }
    // Pressing the tray icon can take the focus from the popover (Windows,
    // some Linux panels): it has closed itself by the time the click
    // arrives, and that click was meant to close it, not open it again.
    let lost = LOST_FOCUS.lock().ok().and_then(|mut l| l.take());
    if lost.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
        return;
    }
    let bounds = place(icon, cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: None,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        focus: true,
        show: true,
        ..Default::default()
    };
    app::show(Kind::Popover, options, cx, |window, cx| {
        let status = app::status_model(cx);
        cx.new(|cx| Popover::new(status, window, cx))
    });
}

/// Where the popover goes: under an icon at the top of the screen (macOS,
/// most Linux panels), above one at the bottom (Windows). tray-icon gives
/// physical pixels; the display whose bounds hold the icon at some common
/// scale tells which scale it is.
fn place((x, y, w, h): (f64, f64, f64, f64), cx: &App) -> Bounds<Pixels> {
    let popover = size(px(WIDTH), px(HEIGHT));
    let gap = 6.;
    for display in cx.displays() {
        let b = display.bounds();
        let v = display.visible_bounds();
        for scale in [2.0, 1.0, 1.5, 1.25, 1.75, 3.0] {
            #[allow(clippy::cast_possible_truncation)]
            let (lx, ly, lw, lh) = (
                (x / scale) as f32,
                (y / scale) as f32,
                (w / scale) as f32,
                (h / scale) as f32,
            );
            let centre = point(px(lx + lw / 2.), px(ly + lh / 2.));
            if !b.contains(&centre) {
                continue;
            }
            let left = f32::from(v.origin.x) + 8.;
            let right = f32::from(v.origin.x + v.size.width) - WIDTH - 8.;
            let px_x = (lx + lw / 2. - WIDTH / 2.).clamp(left, right.max(left));
            let top_half = centre.y < b.origin.y + b.size.height / 2.;
            let px_y = if top_half {
                (ly + lh + gap).max(f32::from(v.origin.y) + gap)
            } else {
                (ly - HEIGHT - gap).min(f32::from(v.origin.y + v.size.height) - HEIGHT - gap)
            };
            return Bounds::new(point(px(px_x), px(px_y)), popover);
        }
    }
    // Unknown: the top right of the main display.
    let v = cx
        .primary_display()
        .map(|d| d.visible_bounds())
        .unwrap_or_else(|| Bounds::new(point(px(0.), px(0.)), size(px(1280.), px(800.))));
    Bounds::new(
        point(
            v.origin.x + v.size.width - px(WIDTH + 8.),
            v.origin.y + px(gap),
        ),
        popover,
    )
}

struct Popover {
    status: Entity<Status>,
}

impl Popover {
    fn new(status: Entity<Status>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.observe(&status, |_, _, cx| cx.notify()).detach();
        // A popover goes away when you click elsewhere.
        cx.observe_window_activation(window, |_, window, _| {
            if !window.is_window_active() {
                if let Ok(mut lost) = LOST_FOCUS.lock() {
                    *lost = Some(Instant::now());
                }
                window.remove_window();
            }
        })
        .detach();
        Self { status }
    }
}

fn header(s: &EngineStatus, cx: &App) -> impl IntoElement {
    let overall = s.overall();
    let (icon, colour) = match overall {
        Overall::Synced => (IconName::CircleCheck, cx.theme().success),
        Overall::Syncing => (IconName::Loader, cx.theme().primary),
        Overall::Paused | Overall::NoFolders => (IconName::Info, cx.theme().muted_foreground),
        Overall::Offline | Overall::Conflict => (IconName::TriangleAlert, cx.theme().warning),
        Overall::Error => (IconName::CircleX, cx.theme().danger),
    };
    let account = s.accounts.first().map(|a| {
        let host = a
            .server
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/');
        let name = if a.display_name.is_empty() {
            &a.user_id
        } else {
            &a.display_name
        };
        format!("{name} on {host}")
    });
    div()
        .flex()
        .items_center()
        .gap_3()
        .px_4()
        .py_3()
        .child(Icon::new(icon).text_color(colour).size_5())
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .child(div().font_semibold().child(format::overall(s)))
                .children(account.map(|a| {
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .truncate()
                        .child(a)
                })),
        )
}

/// What needs the user, one line each.
fn banners(s: &EngineStatus, cx: &App) -> Vec<gpui::AnyElement> {
    let mut out = Vec::new();
    // The text wraps in the room the buttons leave; the buttons keep their
    // size.
    let shell = |text: String| {
        div()
            .flex()
            .items_center()
            .gap_2()
            .mx_3()
            .mb_2()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(cx.theme().warning.opacity(0.15))
            .child(
                div().flex_shrink_0().child(
                    Icon::new(IconName::TriangleAlert)
                        .text_color(cx.theme().warning)
                        .size_4(),
                ),
            )
            .child(div().flex_1().min_w_0().text_sm().child(text))
    };
    let buttons = || div().flex().flex_shrink_0().gap_1();
    let banner_for = |id: &'static str, key: SharedString, text: String, button: &'static str| {
        shell(text).child(
            buttons().child(Button::new(key).small().label(button).on_click(
                move |_, _, cx| match id {
                    "conflicts" => crate::issues::open_conflicts(cx),
                    "errors" | "not-synced" | "server-full" | "disk-full" => {
                        crate::issues::open_errors(cx);
                    }
                    "login" => crate::setup::open_login_again(None, cx),
                    _ => crate::settings::open(cx),
                },
            )),
        )
    };
    let banner = |id: &'static str, text: String, button: &'static str| {
        banner_for(id, id.into(), text, button)
    };
    if let Some(p) = &s.problem {
        out.push(banner("problem", p.clone(), "Settings").into_any_element());
    }
    if s.accounts.iter().any(|a| a.needs_login) {
        out.push(
            banner("login", "Log in again to keep syncing".into(), "Log in…").into_any_element(),
        );
    }
    let conflicts: usize = s.folders.iter().map(|f| f.conflicts).sum();
    if conflicts > 0 {
        out.push(
            banner(
                "conflicts",
                format!("{conflicts} item(s) changed on both sides"),
                "Resolve…",
            )
            .into_any_element(),
        );
    }
    let guarded: Vec<_> = s.folders.iter().filter(|f| f.guard.is_some()).collect();
    if !guarded.is_empty() {
        // Confirmed: it goes once the sync is past the check.
        let text = if guarded
            .iter()
            .all(|f| app::asked(f, cx) == Some(app::Ask::SyncAnyway))
        {
            "Syncing anyway, past the safety check…"
        } else {
            "A safety check stopped a sync"
        };
        out.push(banner("guard", text.into(), "Review…").into_any_element());
    }
    let server_full: usize = s.folders.iter().map(|f| f.server_full).sum();
    if server_full > 0 {
        out.push(
            banner(
                "server-full",
                format!("Your server storage is full: {server_full} file(s) not uploaded"),
                "Details…",
            )
            .into_any_element(),
        );
    }
    let disk_full: usize = s.folders.iter().map(|f| f.disk_full).sum();
    if disk_full > 0 {
        out.push(
            banner(
                "disk-full",
                format!("The disk is full: {disk_full} file(s) not downloaded"),
                "Details…",
            )
            .into_any_element(),
        );
    }
    // The rest: what the banners above don't already say.
    let errors: usize = s
        .folders
        .iter()
        .map(|f| f.errors.saturating_sub(f.server_full + f.disk_full))
        .sum();
    if errors > 0 {
        out.push(
            banner(
                "errors",
                format!("{errors} item(s) failed and will be tried again"),
                "Details…",
            )
            .into_any_element(),
        );
    }
    let not_synced: usize = s.folders.iter().map(|f| f.not_synced_total).sum();
    let symlinks: usize = s.folders.iter().map(|f| f.not_synced_symlinks).sum();
    if not_synced > 0 {
        let text = if symlinks == not_synced {
            format!("{not_synced} symbolic link(s) aren't synced")
        } else {
            format!("{not_synced} item(s) can't be synced")
        };
        out.push(
            shell(text)
                .child(
                    buttons()
                        .when(symlinks > 0, |el| {
                            el.child(ignore_symlinks_button("ignore-symlinks"))
                        })
                        .child(
                            Button::new("not-synced")
                                .small()
                                .label("Details…")
                                .on_click(|_, _, cx| crate::issues::open_errors(cx)),
                        ),
                )
                .into_any_element(),
        );
    }
    for f in &s.folders {
        if let SyncState::Error(m) = &f.state {
            // One per folder: each button needs its own id.
            let key = SharedString::from(format!("folder-error-{}", f.id));
            out.push(banner_for("folder-error", key, m.clone(), "Settings").into_any_element());
        }
    }
    let waiting: usize = s.folders.iter().map(|f| f.waiting).sum();
    if waiting > 0 {
        let size: u64 = s
            .folders
            .iter()
            .flat_map(|f| f.waiting_folders.iter())
            .filter_map(|w| w.size)
            .sum();
        let text = if size > 0 {
            format!(
                "{waiting} new large folder(s) wait for you ({})",
                format::size(size)
            )
        } else {
            format!("{waiting} new large folder(s) wait for you")
        };
        out.push(
            shell(text)
                .child(
                    buttons()
                        .child(
                            Button::new("waiting")
                                .small()
                                .label("Choose…")
                                .on_click(|_, _, cx| crate::settings::open(cx)),
                        )
                        .child(
                            Button::new("download-waiting")
                                .small()
                                .primary()
                                .label("Download")
                                .tooltip("Download all of them")
                                .on_click(|_, _, cx| app::download_waiting(None, cx)),
                        ),
                )
                .into_any_element(),
        );
    }
    out
}

/// Stop listing symbolic links as not synced (Settings → Advanced turns it
/// back).
pub(crate) fn ignore_symlinks_button(id: impl Into<gpui::ElementId>) -> Button {
    Button::new(id)
        .small()
        .ghost()
        .label("Ignore symlinks")
        .tooltip("Stop listing symbolic links. They still aren't synced.")
        .on_click(|_, _, cx| {
            if let Err(e) = crate::app::set_hide_symlinks(true, cx) {
                // It applies now, but not after a restart.
                crate::notify::tell(
                    "prefs",
                    "Symbolic links are hidden until BetterSync restarts".into(),
                    e,
                    cx,
                );
            }
        })
}

fn transfers(s: &EngineStatus, cx: &App) -> Option<impl IntoElement> {
    let list: Vec<_> = s.folders.iter().flat_map(|f| f.transfers.iter()).collect();
    if list.is_empty() {
        return None;
    }
    // The status lists only the first few of each folder's transfers.
    let total: usize = s.folders.iter().map(|f| f.transfers_total).sum();
    let more = total.saturating_sub(list.len().min(3));
    Some(
        div()
            .flex()
            .flex_col()
            .gap_2()
            .px_4()
            .py_2()
            .border_t_1()
            .border_color(cx.theme().border)
            .children(list.iter().take(3).map(|t| {
                #[allow(clippy::cast_precision_loss)]
                let pct = if t.total == 0 {
                    0.
                } else {
                    (t.done as f32 / t.total as f32 * 100.).min(100.)
                };
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .text_xs()
                            .child(
                                Icon::new(if t.upload {
                                    IconName::ArrowUp
                                } else {
                                    IconName::ArrowDown
                                })
                                .size_3(),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(t.path.name().to_owned()),
                            )
                            .child(div().text_color(cx.theme().muted_foreground).child(
                                if t.batched {
                                    // Sent with other small files: no
                                    // progress until the server answers.
                                    format!("{}, in a batch", format::size(t.total))
                                } else {
                                    format!("{} of {}", format::size(t.done), format::size(t.total))
                                },
                            )),
                    )
                    .child(Progress::new(SharedString::from(t.path.to_string())).value(pct))
            }))
            .children((more > 0).then(|| {
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("and {more} more"))
            })),
    )
}

fn activity(s: &EngineStatus, cx: &App) -> impl IntoElement {
    let list = div()
        .id("activity")
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .px_4()
        .py_2()
        .border_t_1()
        .border_color(cx.theme().border);
    if s.activity.is_empty() {
        return list.child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child("Nothing has happened yet."),
        );
    }
    list.child(
        div()
            .text_xs()
            .font_semibold()
            .text_color(cx.theme().muted_foreground)
            .mb_1()
            .child("Recent"),
    )
    .children(s.activity.iter().take(30).map(|a| {
        let failed = matches!(a.what, engine::supervisor::ActivityKind::Failed(_));
        div()
            .flex()
            .flex_col()
            .py_1()
            .child(div().text_sm().truncate().child(a.path.name().to_owned()))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .text_xs()
                    .text_color(if failed {
                        cx.theme().danger
                    } else {
                        cx.theme().muted_foreground
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(format::activity(&a.what)),
                    )
                    .child(format::ago(a.at)),
            )
    }))
}

impl Render for Popover {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = self.status.read(cx).now.clone();
        let paused =
            !s.folders.is_empty() && s.folders.iter().all(|f| f.state == SyncState::Paused);
        let first_folder = s.folders.first().map(|f| f.local_path.clone());
        let server = s.accounts.first().map(|a| a.server.clone());
        let setup_needed = s.accounts.is_empty() || s.folders.is_empty();

        let footer = div()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .py_2()
            .border_t_1()
            .border_color(cx.theme().border)
            .when(setup_needed, |d| {
                d.child(
                    Button::new("setup")
                        .primary()
                        .small()
                        .label("Set up syncing…")
                        .on_click(|_, _, cx| crate::setup::open(cx)),
                )
            })
            .when_some(first_folder, |d, folder| {
                d.child(
                    Button::new("open-folder")
                        .ghost()
                        .small()
                        .icon(IconName::FolderOpen)
                        .tooltip("Open the folder")
                        .accessibility_label("Open the folder")
                        .on_click(move |_, _, cx| app::open_path(&folder, cx)),
                )
            })
            .when_some(server, |d, server| {
                d.child(
                    Button::new("open-web")
                        .ghost()
                        .small()
                        .icon(IconName::Globe)
                        .tooltip("Open Nextcloud in the browser")
                        .accessibility_label("Open Nextcloud in the browser")
                        .on_click(move |_, _, cx| app::open_url(&server, cx)),
                )
            })
            .when(!s.folders.is_empty(), |d| {
                d.child(
                    Button::new("pause")
                        .ghost()
                        .small()
                        .label(if paused { "Resume" } else { "Pause" })
                        .on_click(move |_, _, cx| app::set_all_paused(!paused, cx)),
                )
            })
            .child(div().flex_1())
            .child(
                Button::new("settings")
                    .ghost()
                    .small()
                    .icon(IconName::Settings)
                    .tooltip("Settings")
                    .accessibility_label("Settings")
                    .on_click(|_, _, cx| crate::settings::open(cx)),
            )
            .child(
                Button::new("quit")
                    .ghost()
                    .small()
                    .label("Quit")
                    .tooltip("Quit BetterSync")
                    .on_click(|_, _, cx| crate::quit(cx)),
            );

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .border_1()
            .border_color(cx.theme().border)
            .rounded_lg()
            .overflow_hidden()
            .child(header(&s, cx))
            .child(
                // However many there are, they leave room for the rest: past
                // this height they scroll.
                div()
                    .id("banners")
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .max_h(px(BANNERS_MAX))
                    .overflow_y_scroll()
                    .children(banners(&s, cx)),
            )
            .children(transfers(&s, cx))
            .child(activity(&s, cx))
            .child(footer)
    }
}
