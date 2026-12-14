//! OS notifications for what needs the user: one per sync run that found
//! conflicts (not one per file), a safety check that stopped a sync, a
//! login that has to be renewed, new large server folders waiting.

use engine::supervisor::{EngineEvent, EngineHandle};
use gpui::{App, SystemNotification, SystemNotificationAction};

use crate::app::{self, PrefsGlobal};
use crate::format;

/// Turn engine events into notifications, and clicks on them into windows.
pub(crate) fn install(engine: &EngineHandle, cx: &mut App) {
    cx.set_app_identity("dev.bettersync.BetterSync", "BetterSync");
    cx.on_system_notification_response(|response, cx| {
        let tag = response.tag.as_ref();
        if tag.starts_with("conflicts") {
            crate::issues::open_conflicts(cx);
        } else if let Some(account) = tag.strip_prefix("login-") {
            crate::setup::open_login_again(Some(account), cx);
        } else if let Some(folder) = tag.strip_prefix("large-") {
            if response.action_id.as_deref() == Some("download") {
                app::download_waiting(Some(folder), cx);
            } else {
                crate::settings::open(cx);
            }
        } else if tag.starts_with("info-") {
            // Said all it had to say.
        } else {
            crate::settings::open(cx);
        }
    });
    let mut events = engine.events();
    cx.spawn(async move |cx| {
        loop {
            let event = match events.recv().await {
                Ok(e) => e,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            cx.update(|cx| show(&event, cx));
        }
    })
    .detach();
}

/// Tell the user how something they did turned out, when no window is
/// there to show it (the menu bar menu, the popover). Shown even with
/// notifications off: they asked.
pub(crate) fn tell(tag: &str, title: String, body: String, cx: &mut App) {
    cx.show_system_notification(SystemNotification {
        tag: format!("info-{tag}").into(),
        title: title.into(),
        body: body.into(),
        actions: Vec::new(),
    });
}

fn folder_name(id: &str, cx: &App) -> String {
    app::status(cx)
        .folder(id)
        .map_or_else(|| "a folder".into(), |f| format::short_path(&f.local_path))
}

fn show(event: &EngineEvent, cx: &mut App) {
    if !cx.global::<PrefsGlobal>().prefs.notifications {
        return;
    }
    let n = match event {
        EngineEvent::NewConflicts { folder, paths } => SystemNotification {
            tag: format!("conflicts-{folder}").into(),
            title: if paths.len() == 1 {
                "A file changed on both sides".into()
            } else {
                format!("{} items changed on both sides", paths.len()).into()
            },
            body: format!(
                "In {}. They wait until you choose which version to keep.",
                folder_name(folder, cx)
            )
            .into(),
            actions: vec![SystemNotificationAction {
                id: "resolve".into(),
                label: "Resolve…".into(),
            }],
        },
        EngineEvent::Guard { folder, .. } => SystemNotification {
            tag: format!("guard-{folder}").into(),
            title: "A sync was stopped".into(),
            body: format!(
                "It would delete many files in {}. Nothing was changed; review it in Settings.",
                folder_name(folder, cx)
            )
            .into(),
            actions: Vec::new(),
        },
        EngineEvent::NewLargeFolders { folder, folders } => {
            let size: u64 = folders.iter().filter_map(|f| f.size).sum();
            SystemNotification {
                tag: format!("large-{folder}").into(),
                title: match folders.as_slice() {
                    [one] => format!("{} waits for you", one.path.name()).into(),
                    _ => format!("{} new large folders wait for you", folders.len()).into(),
                },
                body: format!(
                    "{} on the server, in {}. It isn't downloaded until you say so.",
                    format::size(size),
                    folder_name(folder, cx)
                )
                .into(),
                actions: vec![SystemNotificationAction {
                    id: "download".into(),
                    label: "Download".into(),
                }],
            }
        }
        EngineEvent::NeedsLogin { account } => SystemNotification {
            tag: format!("login-{account}").into(),
            title: "Log in again".into(),
            body: "The server no longer accepts BetterSync's app password. Syncing waits until \
                   you log in."
                .into(),
            actions: Vec::new(),
        },
    };
    cx.show_system_notification(n);
}
