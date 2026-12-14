//! The tray (menu bar) icon: its picture shows the overall state, a left
//! click opens the popover under it, and a right click opens its menu.
//!
//! tray-icon reports clicks through process-wide handlers that may run on
//! any thread. They only forward a [`TrayCommand`] into a channel; a task on
//! GPUI's main thread awaits it. Nothing polls.

use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{App, Global};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::app;
use crate::tray_image::{self, Badge};
use engine::supervisor::Overall;

#[derive(Debug, Clone, Copy, PartialEq)]
enum TrayCommand {
    /// Left click: the popover, under the icon (physical pixels).
    Popover {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    },
    PauseResume,
    PauseHour,
    SyncNow,
    Settings,
    Conflicts,
    Update,
    Quit,
}

/// Keeps the tray icon and its menu alive, for updating them.
struct Tray {
    icon: TrayIcon,
    status: MenuItem,
    pause: MenuItem,
    pause_hour: MenuItem,
    sync_now: MenuItem,
    conflicts: MenuItem,
    /// Checking for and installing updates; none when they're off.
    update: Option<MenuItem>,
    shown: Option<Overall>,
    /// The menu as last set, so a status change that doesn't change it
    /// (transfer progress, many times a second) costs nothing.
    menu_shown: Option<MenuShown>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MenuShown {
    text: String,
    all_paused: bool,
    folders: bool,
    conflicts: bool,
    update: Option<(String, bool)>,
}

impl Global for Tray {}

#[derive(Debug)]
pub(crate) struct TrayError(String);

impl std::fmt::Display for TrayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn badge(o: Overall) -> Badge {
    match o {
        Overall::NoFolders | Overall::Synced => Badge::None,
        Overall::Syncing => Badge::Dots,
        Overall::Paused => Badge::Pause,
        Overall::Offline => Badge::Slash,
        Overall::Conflict => Badge::Exclaim,
        Overall::Error => Badge::Cross,
    }
}

fn icon(o: Overall) -> Result<Icon, TrayError> {
    // macOS menu bar icons are monochrome templates; elsewhere use the
    // brand colour, which reads on both light and dark taskbars.
    let colour = if cfg!(target_os = "macos") {
        [0, 0, 0]
    } else {
        [0x25, 0x63, 0xeb]
    };
    let size = tray_image::SIZE;
    Icon::from_rgba(tray_image::icon_rgba(colour, badge(o)), size, size)
        .map_err(|e| TrayError(format!("tray icon image: {e}")))
}

/// Create the tray icon. Must run on the main thread, inside GPUI's event loop.
pub(crate) fn install(cx: &mut App) -> Result<(), TrayError> {
    let status = MenuItem::new("Starting…", false, None);
    let pause = MenuItem::new("Pause syncing", true, None);
    let pause_hour = MenuItem::new("Pause for 1 hour", true, None);
    let sync_now = MenuItem::new("Sync now", true, None);
    let settings = MenuItem::new("Settings…", true, None);
    let conflicts = MenuItem::new("Resolve conflicts…", false, None);
    let quit = MenuItem::new("Quit BetterSync", true, None);
    let updates = (crate::update::state(cx) != crate::update::UpdateState::Off)
        .then(|| MenuItem::new("Check for updates", true, None));
    let menu = Menu::new();
    menu.append_items(&[
        &status,
        &PredefinedMenuItem::separator(),
        &pause,
        &pause_hour,
        &sync_now,
        &PredefinedMenuItem::separator(),
        &conflicts,
        &settings,
    ])
    .map_err(|e| TrayError(format!("building tray menu: {e}")))?;
    if let Some(item) = &updates {
        menu.append(item)
            .map_err(|e| TrayError(format!("building tray menu: {e}")))?;
    }
    menu.append_items(&[&PredefinedMenuItem::separator(), &quit])
        .map_err(|e| TrayError(format!("building tray menu: {e}")))?;

    let mut ids: Vec<(MenuId, TrayCommand)> = vec![
        (pause.id().clone(), TrayCommand::PauseResume),
        (pause_hour.id().clone(), TrayCommand::PauseHour),
        (sync_now.id().clone(), TrayCommand::SyncNow),
        (settings.id().clone(), TrayCommand::Settings),
        (conflicts.id().clone(), TrayCommand::Conflicts),
        (quit.id().clone(), TrayCommand::Quit),
    ];
    if let Some(item) = &updates {
        ids.push((item.id().clone(), TrayCommand::Update));
    }
    let (tx, mut rx) = mpsc::unbounded::<TrayCommand>();
    let menu_tx = tx.clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
        if let Some((_, cmd)) = ids.iter().find(|(id, _)| *id == event.id) {
            // Fails only once the app is shutting down; nothing to do then.
            let _ = menu_tx.unbounded_send(*cmd);
        }
    })));
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        if let TrayIconEvent::Click {
            rect,
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            let _ = tx.unbounded_send(TrayCommand::Popover {
                x: rect.position.x,
                y: rect.position.y,
                w: f64::from(rect.size.width),
                h: f64::from(rect.size.height),
            });
        }
    }));

    cx.spawn(async move |cx| {
        while let Some(cmd) = rx.next().await {
            tracing::debug!(?cmd, "tray command");
            cx.update(|cx| run(cmd, cx));
        }
    })
    .detach();

    let builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("BetterSync");
    // macOS: a template image is tinted by the system to match the menu bar.
    #[cfg(target_os = "macos")]
    let builder = builder.with_icon_templated(icon(Overall::Synced)?);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.with_icon(icon(Overall::Synced)?);
    let tray = builder
        .build()
        .map_err(|e| TrayError(format!("creating tray icon: {e}")))?;

    cx.set_global(Tray {
        icon: tray,
        status,
        pause,
        pause_hour,
        sync_now: sync_now.clone(),
        conflicts,
        update: updates,
        shown: None,
        menu_shown: None,
    });
    update(cx);
    let model = app::status_model(cx);
    cx.observe(&model, |_, cx| update(cx)).detach();
    Ok(())
}

fn run(cmd: TrayCommand, cx: &mut App) {
    match cmd {
        TrayCommand::Popover { x, y, w, h } => crate::popover::toggle((x, y, w, h), cx),
        TrayCommand::PauseResume => {
            let paused = app::status(cx)
                .folders
                .iter()
                .all(|f| f.state == engine::supervisor::SyncState::Paused);
            app::set_all_paused(!paused, cx);
        }
        TrayCommand::PauseHour => app::pause_for(std::time::Duration::from_secs(3600), cx),
        TrayCommand::SyncNow => app::sync_now(None, cx),
        TrayCommand::Settings => crate::settings::open(cx),
        TrayCommand::Conflicts => crate::issues::open_conflicts(cx),
        TrayCommand::Update => crate::update::menu_chosen(cx),
        TrayCommand::Quit => crate::quit(cx),
    }
}

/// Bring the menu in line with something other than the sync status (the
/// update state).
pub(crate) fn refresh(cx: &mut App) {
    update(cx);
}

/// The update item's text, and whether it can be chosen.
fn update_item(state: &crate::update::UpdateState) -> (String, bool) {
    use crate::update::UpdateState as U;
    match state {
        U::Off | U::Idle { up_to_date: false } => ("Check for updates".into(), true),
        U::Idle { up_to_date: true } => ("Check for updates (up to date)".into(), true),
        U::Checking => ("Checking for updates…".into(), false),
        U::Available(v) => (format!("Install BetterSync {v} and restart"), true),
        U::Installing => ("Installing the update…".into(), false),
        U::Failed => ("Update failed: try again".into(), true),
    }
}

/// Bring the icon and menu in line with the status.
fn update(cx: &mut App) {
    let status = app::status(cx);
    let overall = status.overall();
    let text = crate::format::overall(&status);
    let all_paused = !status.folders.is_empty()
        && status
            .folders
            .iter()
            .all(|f| f.state == engine::supervisor::SyncState::Paused);
    let conflicts: usize = status.folders.iter().map(|f| f.conflicts).sum();
    let Some(tray) = cx.try_global::<Tray>() else {
        return;
    };
    let menu = MenuShown {
        text,
        all_paused,
        folders: !status.folders.is_empty(),
        conflicts: conflicts > 0,
        update: tray
            .update
            .as_ref()
            .map(|_| update_item(&crate::update::state(cx))),
    };
    if tray.menu_shown.as_ref() != Some(&menu) {
        tray.status.set_text(&menu.text);
        tray.pause.set_text(if menu.all_paused {
            "Resume syncing"
        } else {
            "Pause syncing"
        });
        tray.pause.set_enabled(menu.folders);
        tray.pause_hour
            .set_enabled(menu.folders && !menu.all_paused);
        // Paused folders don't sync: the item would do nothing.
        tray.sync_now.set_enabled(!menu.all_paused && menu.folders);
        tray.conflicts.set_enabled(menu.conflicts);
        if let (Some(item), Some((text, enabled))) = (&tray.update, &menu.update) {
            item.set_text(text);
            item.set_enabled(*enabled);
        }
        let _ = tray
            .icon
            .set_tooltip(Some(format!("BetterSync: {}", menu.text)));
        cx.global_mut::<Tray>().menu_shown = Some(menu);
    }
    let tray = cx.global::<Tray>();
    if tray.shown != Some(overall) {
        match icon(overall) {
            #[cfg(target_os = "macos")]
            Ok(i) => {
                let _ = tray.icon.set_icon_templated(Some(i));
            }
            #[cfg(not(target_os = "macos"))]
            Ok(i) => {
                let _ = tray.icon.set_icon(Some(i));
            }
            Err(e) => tracing::error!("{e}"),
        }
        cx.global_mut::<Tray>().shown = Some(overall);
    }
}
