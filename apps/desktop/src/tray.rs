//! The tray (menu bar) icon and its menu.
//!
//! tray-icon reports menu clicks through a process-wide handler that may run
//! on any thread. The handler only forwards a [`TrayCommand`] into a channel;
//! a task on GPUI's main thread awaits that channel and acts on it. Nothing
//! polls, so the idle app does no periodic wakeups.

use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{App, Global};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::tray_image;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayCommand {
    Open,
    Quit,
}

/// Keeps the tray icon alive for the lifetime of the app.
struct Tray {
    _icon: TrayIcon,
}

impl Global for Tray {}

#[derive(Debug)]
pub(crate) struct TrayError(String);

impl std::fmt::Display for TrayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Create the tray icon. Must run on the main thread, inside GPUI's event loop.
pub(crate) fn install(cx: &mut App) -> Result<(), TrayError> {
    let open = MenuItem::new("Open BetterSync", true, None);
    let quit = MenuItem::new("Quit BetterSync", true, None);
    let menu = Menu::new();
    menu.append_items(&[&open, &PredefinedMenuItem::separator(), &quit])
        .map_err(|e| TrayError(format!("building tray menu: {e}")))?;

    let ids: [(MenuId, TrayCommand); 2] = [
        (open.id().clone(), TrayCommand::Open),
        (quit.id().clone(), TrayCommand::Quit),
    ];
    let (tx, mut rx) = mpsc::unbounded::<TrayCommand>();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
        if let Some((_, cmd)) = ids.iter().find(|(id, _)| *id == event.id) {
            // Fails only once the app is shutting down; nothing to do then.
            let _ = tx.unbounded_send(*cmd);
        }
    })));

    cx.spawn(async move |cx| {
        while let Some(cmd) = rx.next().await {
            tracing::debug!(?cmd, "tray command");
            let handled = cx.update(|cx| match cmd {
                TrayCommand::Open => crate::main_window::open_or_focus(cx),
                TrayCommand::Quit => crate::quit(cx),
            });
            if handled.is_err() {
                break; // app is gone
            }
        }
    })
    .detach();

    let icon = tray_icon()?;
    let builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("BetterSync");
    // macOS: a template image is tinted by the system to match the menu bar.
    #[cfg(target_os = "macos")]
    let builder = builder.with_icon_templated(icon);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.with_icon(icon);
    let tray = builder
        .build()
        .map_err(|e| TrayError(format!("creating tray icon: {e}")))?;

    cx.set_global(Tray { _icon: tray });
    Ok(())
}

fn tray_icon() -> Result<Icon, TrayError> {
    // macOS menu bar icons are monochrome templates; elsewhere use the brand
    // colour, which reads on both light and dark taskbars.
    let colour = if cfg!(target_os = "macos") {
        [0, 0, 0]
    } else {
        [0x25, 0x63, 0xeb]
    };
    let size = tray_image::SIZE;
    Icon::from_rgba(tray_image::cloud_rgba(colour), size, size)
        .map_err(|e| TrayError(format!("tray icon image: {e}")))
}
