//! The main window. Phase 0 shows static app information only.
//!
//! The window is created on demand and fully removed when closed, so no
//! renderer state stays in memory while BetterSync sits in the tray.

use gpui::{
    App, Bounds, Context, FocusHandle, Hsla, IntoElement, ParentElement, Render, SharedString,
    Styled, TitlebarOptions, Window, WindowAppearance, WindowBounds, WindowOptions, div,
    prelude::*, px, rgb, size,
};

use crate::{AppInfo, CloseWindow};

/// Focus the open window, or open a new one.
pub(crate) fn open_or_focus(cx: &mut App) {
    if let Some(handle) = cx.windows().first().copied() {
        let _ = handle.update(cx, |_, window, _| window.activate_window());
        cx.activate(true);
        return;
    }

    let bounds = Bounds::centered(None, size(px(560.), px(320.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("BetterSync".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let info = cx.global::<AppInfo>().clone();
    let result = cx.open_window(options, |window, cx| {
        cx.new(|cx| {
            let focus_handle = cx.focus_handle();
            focus_handle.focus(window);
            cx.observe_window_appearance(window, |_, _, cx| cx.notify())
                .detach();
            MainWindow { info, focus_handle }
        })
    });
    match result {
        Ok(_) => {
            cx.activate(true);
            tracing::info!("main window opened");
        }
        Err(err) => tracing::error!(%err, "could not open the main window"),
    }
}

struct MainWindow {
    info: AppInfo,
    focus_handle: FocusHandle,
}

struct Palette {
    bg: Hsla,
    fg: Hsla,
    muted: Hsla,
}

impl Palette {
    fn for_appearance(appearance: WindowAppearance) -> Self {
        match appearance {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => Self {
                bg: rgb(0x1e1e1e).into(),
                fg: rgb(0xf5f5f7).into(),
                muted: rgb(0xa1a1a6).into(),
            },
            WindowAppearance::Light | WindowAppearance::VibrantLight => Self {
                bg: rgb(0xffffff).into(),
                fg: rgb(0x1d1d1f).into(),
                muted: rgb(0x6e6e73).into(),
            },
        }
    }
}

fn row(label: &'static str, value: SharedString, palette: &Palette) -> impl IntoElement {
    div()
        .flex()
        .gap_4()
        // The label column must not shrink; the value may, so long values
        // (like the log path) wrap instead of squeezing the label.
        .child(
            div()
                .flex_none()
                .w(px(90.))
                .text_color(palette.muted)
                .child(label),
        )
        .child(div().flex_1().min_w(px(0.)).child(value))
}

impl Render for MainWindow {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::for_appearance(window.appearance());
        div()
            .track_focus(&self.focus_handle)
            .on_action(|_: &CloseWindow, window, _| window.remove_window())
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .bg(palette.bg)
            .text_color(palette.fg)
            .text_sm()
            .child(div().text_xl().child("BetterSync"))
            .child(row("Version", self.info.version.clone(), &palette))
            .child(row("User agent", self.info.user_agent.clone(), &palette))
            .child(row("Logs", self.info.log_dir.clone(), &palette))
            .child(
                div()
                    .mt_2()
                    .text_color(palette.muted)
                    .child("Nothing syncs yet. Close this window: BetterSync stays in the tray."),
            )
    }
}
