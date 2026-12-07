//! Settings: the account, the folders (with what each syncs), general,
//! network and advanced settings.

use std::collections::HashMap;
use std::path::Path;

use gpui::{
    AnyElement, App, Context, Entity, IntoElement, ParentElement, Render, SharedString, Styled,
    Subscription, Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::switch::Switch;
use gpui_component::tab::{Tab, TabBar};
use gpui_component::{ActiveTheme, Disableable, Icon, IconName, Sizable, StyledExt};

use engine::supervisor::{AccountStatus, FolderStatus, SyncState};
use nc_api::Quota;

use crate::app::{self, Kind, Paths, PrefsGlobal, Status};
use crate::folder_tree::{self, FolderTree, Source};
use crate::format;

const TABS: [&str; 5] = ["Account", "Folders", "General", "Network", "Advanced"];

/// Open the settings (on the folders).
pub(crate) fn open(cx: &mut App) {
    open_tab(1, cx);
}

/// Open the settings on tab `tab` (an index of [`TABS`]).
pub(crate) fn open_tab(tab: usize, cx: &mut App) {
    if let Some(h) = app::window_of(Kind::Settings, cx) {
        let _ = h.update(cx, |root, _, cx| {
            if let Ok(root) = root.downcast::<gpui_component::Root>() {
                let view = root.read(cx).view().clone();
                if let Ok(settings) = view.downcast::<Settings>() {
                    settings.update(cx, |s, cx| {
                        s.tab = tab;
                        cx.notify();
                    });
                }
            }
        });
    }
    let options = app::window_options("BetterSync Settings", 720., 600., cx);
    app::show(Kind::Settings, options, cx, move |window, cx| {
        cx.new(|cx| Settings::new(tab, window, cx))
    });
}

enum Loaded<T> {
    Loading,
    Done(T),
    Failed(String),
}

/// A destructive action waiting for a second click.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Confirm {
    LogOut(String),
    Remove(String),
    SyncAnyway(String),
}

struct Settings {
    tab: usize,
    status: Entity<Status>,
    quota: HashMap<String, Loaded<Quota>>,
    confirm: Option<Confirm>,
    busy: bool,
    trees: HashMap<String, Entity<FolderTree>>,
    autostart: bool,
    mass_delete: Entity<InputState>,
    new_folder_limit: Entity<InputState>,
    message: Option<(bool, String)>,
    _subscriptions: Vec<Subscription>,
}

impl Settings {
    fn new(tab: usize, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let status = app::status_model(cx);
        let prefs = cx.global::<PrefsGlobal>().prefs.clone();
        let mass_delete = cx
            .new(|cx| InputState::new(window, cx).default_value(prefs.mass_delete_max.to_string()));
        let new_folder_limit = cx.new(|cx| {
            InputState::new(window, cx).default_value(prefs.new_folder_limit_mb.to_string())
        });
        let subscriptions = vec![
            cx.observe(&status, |_, _, cx| cx.notify()),
            cx.subscribe(&mass_delete, |s, input, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                    let v = input.read(cx).value().trim().parse::<usize>();
                    s.save_number(v.ok().filter(|n| *n > 0), |p, n| p.mass_delete_max = n, cx);
                }
            }),
            cx.subscribe(&new_folder_limit, |s, input, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                    let v = input.read(cx).value().trim().parse::<u64>();
                    s.save_number(v.ok(), |p, n| p.new_folder_limit_mb = n, cx);
                }
            }),
        ];
        let mut settings = Self {
            tab,
            status,
            quota: HashMap::new(),
            confirm: None,
            busy: false,
            trees: HashMap::new(),
            autostart: platform::autostart::is_enabled(),
            mass_delete,
            new_folder_limit,
            message: None,
            _subscriptions: subscriptions,
        };
        settings.load_quotas(cx);
        settings
    }

    fn save_number<T: PartialEq + Copy>(
        &mut self,
        value: Option<T>,
        set: impl Fn(&mut app::Prefs, T),
        cx: &mut Context<Self>,
    ) {
        let Some(v) = value else {
            self.message = Some((false, "Type a whole number.".into()));
            cx.notify();
            return;
        };
        let prefs = cx.global_mut::<PrefsGlobal>();
        set(&mut prefs.prefs, v);
        prefs.save();
        self.message = Some((
            true,
            "Saved. It applies when BetterSync starts again.".into(),
        ));
        cx.notify();
    }

    fn load_quotas(&mut self, cx: &mut Context<Self>) {
        let engine = app::engine(cx);
        for account in engine.config().accounts {
            let id = account.id.clone();
            let backend = engine.backend().clone();
            let info = engine.spawn(async move {
                let client = backend.client(&account).await.map_err(|e| e.to_string())?;
                client.user_info().await.map_err(|e| e.to_string())
            });
            self.quota.insert(id.clone(), Loaded::Loading);
            cx.spawn(async move |this, cx| {
                let result = info.await;
                let _ = this.update(cx, |s, cx| {
                    s.quota.insert(
                        id,
                        match result {
                            Ok(Ok(info)) => Loaded::Done(info.quota),
                            Ok(Err(e)) => Loaded::Failed(e),
                            Err(e) => Loaded::Failed(e.to_string()),
                        },
                    );
                    cx.notify();
                });
            })
            .detach();
        }
    }

    /// Run an engine call; show its error, if any.
    fn run<F>(&mut self, done: F, ok: Option<String>, cx: &mut Context<Self>)
    where
        F: Future<Output = Result<(), engine::supervisor::EngineError>> + 'static,
    {
        self.busy = true;
        self.confirm = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = done.await;
            let _ = this.update(cx, |s, cx| {
                s.busy = false;
                s.message = match result {
                    Ok(()) => ok.map(|m| (true, m)),
                    Err(e) => Some((false, e.to_string())),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn log_out(&mut self, id: String, cx: &mut Context<Self>) {
        let engine = app::engine(cx);
        let Some(account) = engine.config().account(&id).cloned() else {
            return;
        };
        let backend = engine.backend().clone();
        let revoke = async move {
            if let Ok(client) = backend.client(&account).await
                && let Err(e) = client.revoke_app_password().await
            {
                tracing::warn!("revoking the app password: {e}");
            }
        };
        let done = engine.remove_account(id, revoke);
        self.run(
            done,
            Some("Logged out. Your files stay where they are.".into()),
            cx,
        );
    }

    fn toggle_tree(&mut self, folder: &str, cx: &mut Context<Self>) {
        if self.trees.remove(folder).is_none() {
            let tree = folder_tree::new(Source::Folder(folder.to_owned()), cx);
            self.trees.insert(folder.to_owned(), tree);
        }
        cx.notify();
    }
}

// ---- Tabs ------------------------------------------------------------------

fn section(title: &str, cx: &App) -> impl IntoElement {
    div()
        .text_xs()
        .font_semibold()
        .text_color(cx.theme().muted_foreground)
        .child(title.to_uppercase())
}

fn row(cx: &App) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded_md()
        .border_1()
        .border_color(cx.theme().border)
}

fn muted(text: impl Into<SharedString>, cx: &App) -> impl IntoElement {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

fn quota_text(q: &Quota) -> String {
    match (q.used, q.total, q.free) {
        (Some(used), Some(total), _) if total > 0 => {
            format!("{} of {} used", format::size(used), format::size(total))
        }
        (Some(used), _, Some(free)) => {
            format!("{} used, {} free", format::size(used), format::size(free))
        }
        (Some(used), _, _) => format!("{} used", format::size(used)),
        _ => "Storage use unknown".into(),
    }
}

impl Settings {
    fn account_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let status = self.status.read(cx).now.clone();
        let mut list = div()
            .flex()
            .flex_col()
            .gap_3()
            .child(section("Accounts", cx));
        if status.accounts.is_empty() {
            list = list.child(muted("No account yet.", cx));
        }
        for a in &status.accounts {
            list = list.child(self.account_row(a, cx));
        }
        list.child(
            div().child(
                Button::new("add-account")
                    .icon(IconName::Plus)
                    .label("Add an account…")
                    .on_click(|_, _, cx| crate::setup::open(cx)),
            ),
        )
        .into_any_element()
    }

    fn account_row(&self, a: &AccountStatus, cx: &mut Context<Self>) -> impl IntoElement {
        let id = a.id.clone();
        let confirming = self.confirm == Some(Confirm::LogOut(id.clone()));
        let quota: AnyElement = match self.quota.get(&a.id) {
            None | Some(Loaded::Loading) => muted("Checking storage…", cx).into_any_element(),
            Some(Loaded::Failed(e)) => muted(format!("Storage: {e}"), cx).into_any_element(),
            Some(Loaded::Done(q)) => {
                let bar = match (q.used, q.total) {
                    #[allow(clippy::cast_precision_loss)]
                    (Some(u), Some(t)) if t > 0 => Some(u as f32 / t as f32 * 100.),
                    _ => None,
                };
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(muted(quota_text(q), cx))
                    .when_some(bar, |el, pct| {
                        el.child(
                            gpui_component::progress::Progress::new(SharedString::from(format!(
                                "quota-{}",
                                a.id
                            )))
                            .value(pct),
                        )
                    })
                    .into_any_element()
            }
        };
        let server = a.server.clone();
        row(cx)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::User).size_5())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .child(div().font_semibold().child(a.display_name.clone()))
                            .child(muted(format!("{} on {}", a.user_id, a.server), cx)),
                    )
                    .child(
                        Button::new(SharedString::from(format!("web-{id}")))
                            .ghost()
                            .small()
                            .icon(IconName::ExternalLink)
                            .tooltip("Open in the browser")
                            .accessibility_label("Open Nextcloud in the browser")
                            .on_click(move |_, _, _| app::open_url(&server)),
                    ),
            )
            .child(quota)
            .when(a.needs_login, |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_sm()
                        .text_color(cx.theme().warning)
                        .child(Icon::new(IconName::TriangleAlert).size_4())
                        .child(
                            div()
                                .flex_1()
                                .child("The server wants you to log in again."),
                        )
                        .child(
                            Button::new("relogin")
                                .small()
                                .label("Log in…")
                                .on_click(|_, _, cx| crate::setup::open_login_again(cx)),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .when(confirming, |el| {
                        el.child(div().flex_1().text_sm().child(
                            "Log out? Syncing stops; the files stay on this computer and \
                             on the server.",
                        ))
                        .child(
                            Button::new("cancel-logout")
                                .small()
                                .ghost()
                                .label("Cancel")
                                .on_click(cx.listener(|s, _, _, cx| {
                                    s.confirm = None;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(!confirming, |el| el.child(div().flex_1()))
                    .child({
                        let id = id.clone();
                        Button::new(SharedString::from(format!("logout-{id}")))
                            .small()
                            .when(confirming, |b| b.danger())
                            .label(if confirming { "Log out" } else { "Log out…" })
                            .disabled(self.busy)
                            .on_click(cx.listener(move |s, _, _, cx| {
                                if s.confirm == Some(Confirm::LogOut(id.clone())) {
                                    s.log_out(id.clone(), cx);
                                } else {
                                    s.confirm = Some(Confirm::LogOut(id.clone()));
                                    cx.notify();
                                }
                            }))
                    }),
            )
    }

    fn folders_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let status = self.status.read(cx).now.clone();
        let mut list = div()
            .flex()
            .flex_col()
            .gap_3()
            .child(section("Folders", cx));
        if status.folders.is_empty() {
            list = list.child(muted("No folder syncs yet.", cx));
        }
        for f in &status.folders {
            list = list.child(self.folder_row(f, cx));
        }
        let account = status.accounts.first().map(|a| a.id.clone());
        list.child(
            div().child(
                Button::new("add-folder")
                    .icon(IconName::Plus)
                    .label("Add a folder…")
                    .on_click(move |_, _, cx| match &account {
                        Some(a) => crate::setup::open_add_folder(a.clone(), cx),
                        None => crate::setup::open(cx),
                    }),
            ),
        )
        .into_any_element()
    }

    fn folder_row(&self, f: &FolderStatus, cx: &mut Context<Self>) -> impl IntoElement {
        let id = f.id.clone();
        let paused = f.state == SyncState::Paused;
        let removing = self.confirm == Some(Confirm::Remove(id.clone()));
        let tree = self.trees.get(&f.id).cloned();
        let local = f.local_path.clone();
        let state_colour = match &f.state {
            SyncState::Error(_) | SyncState::NeedsLogin(_) => cx.theme().danger,
            SyncState::Retrying(_) => cx.theme().warning,
            _ => cx.theme().muted_foreground,
        };
        let key = |what: &str| SharedString::from(format!("{what}-{id}"));
        row(cx)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::Folder).size_5())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .font_semibold()
                                    .truncate()
                                    .child(f.local_path.display().to_string()),
                            )
                            .child(muted(format!("Server folder {}", f.remote_path), cx)),
                    )
                    .child(
                        Button::new(key("open"))
                            .ghost()
                            .small()
                            .icon(IconName::FolderOpen)
                            .tooltip("Open the folder")
                            .accessibility_label(format!("Open {}", f.local_path.display()))
                            .on_click(move |_, _, _| app::open_path(&local)),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(state_colour)
                    .child(format::folder_state(f)),
            )
            .when_some(f.guard.clone(), |el, g| {
                let id = id.clone();
                let sure = self.confirm == Some(Confirm::SyncAnyway(id.clone()));
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_2()
                        .rounded_md()
                        .bg(cx.theme().warning.opacity(0.15))
                        .child(div().text_sm().child(format::guard(&g)))
                        .child(
                            div().flex().gap_2().child(div().flex_1()).child(
                                Button::new(key("anyway"))
                                    .small()
                                    .when(sure, |b| b.danger())
                                    .label(if sure {
                                        "Yes, sync anyway"
                                    } else {
                                        "Sync anyway…"
                                    })
                                    .on_click(cx.listener(move |s, _, _, cx| {
                                        if s.confirm == Some(Confirm::SyncAnyway(id.clone())) {
                                            s.confirm = None;
                                            app::engine(cx).confirm(&id);
                                        } else {
                                            s.confirm = Some(Confirm::SyncAnyway(id.clone()));
                                        }
                                        cx.notify();
                                    })),
                            ),
                        ),
                )
            })
            .when(
                f.conflicts > 0 || f.errors > 0 || f.not_synced_total > 0,
                |el| {
                    el.child(
                        div()
                            .flex()
                            .gap_2()
                            .when(f.conflicts > 0, |el| {
                                el.child(
                                    Button::new(key("conflicts"))
                                        .small()
                                        .icon(IconName::TriangleAlert)
                                        .label(format!("{} conflict(s)…", f.conflicts))
                                        .on_click(|_, _, cx| crate::issues::open_conflicts(cx)),
                                )
                            })
                            .when(f.errors > 0, |el| {
                                el.child(
                                    Button::new(key("errors"))
                                        .small()
                                        .icon(IconName::CircleX)
                                        .label(format!("{} item(s) failed…", f.errors))
                                        .on_click(|_, _, cx| crate::issues::open_errors(cx)),
                                )
                            })
                            .when(f.not_synced_total > 0, |el| {
                                el.child(
                                    Button::new(key("not-synced"))
                                        .small()
                                        .icon(IconName::Info)
                                        .label(format!("{} not synced…", f.not_synced_total))
                                        .on_click(|_, _, cx| crate::issues::open_errors(cx)),
                                )
                            }),
                    )
                },
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child({
                        let id = id.clone();
                        Button::new(key("pause"))
                            .small()
                            .icon(if paused {
                                IconName::Play
                            } else {
                                IconName::Pause
                            })
                            .label(if paused { "Resume" } else { "Pause" })
                            .on_click(cx.listener(move |s, _, _, cx| {
                                let done = app::engine(cx).set_paused(Some(id.clone()), !paused);
                                s.run(done, None, cx);
                            }))
                    })
                    .child({
                        let id = id.clone();
                        Button::new(key("sync"))
                            .small()
                            .icon(IconName::RefreshCw)
                            .label("Sync now")
                            .disabled(paused)
                            .on_click(move |_, _, cx| app::engine(cx).sync_now(Some(&id)))
                    })
                    .child({
                        let id = id.clone();
                        Button::new(key("choose"))
                            .small()
                            .icon(if tree.is_some() {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .label("Choose what syncs")
                            .on_click(cx.listener(move |s, _, _, cx| s.toggle_tree(&id, cx)))
                    })
                    .child(div().flex_1())
                    .when(removing, |el| {
                        el.child(
                            Button::new(key("keep"))
                                .small()
                                .ghost()
                                .label("Cancel")
                                .on_click(cx.listener(|s, _, _, cx| {
                                    s.confirm = None;
                                    cx.notify();
                                })),
                        )
                    })
                    .child({
                        let id = id.clone();
                        Button::new(key("remove"))
                            .small()
                            .when(removing, |b| b.danger())
                            .label(if removing {
                                "Stop syncing"
                            } else {
                                "Remove…"
                            })
                            .disabled(self.busy)
                            .on_click(cx.listener(move |s, _, _, cx| {
                                if s.confirm == Some(Confirm::Remove(id.clone())) {
                                    let done = app::engine(cx).remove_folder(id.clone());
                                    s.trees.remove(&id);
                                    s.run(
                                        done,
                                        Some(
                                            "The folder no longer syncs. Its files stay on \
                                             both sides."
                                                .into(),
                                        ),
                                        cx,
                                    );
                                } else {
                                    s.confirm = Some(Confirm::Remove(id.clone()));
                                    cx.notify();
                                }
                            }))
                    }),
            )
            .when(removing, |el| {
                el.child(muted(
                    "Stop syncing this folder? Nothing is deleted: the files stay on this \
                     computer and on the server.",
                    cx,
                ))
            })
            .when_some(tree, |el, tree| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(muted(
                            "Unchecked folders aren't kept on this computer. Their local \
                             copy goes to the trash, unless it has changes that aren't on \
                             the server yet.",
                            cx,
                        ))
                        .child(div().h(px(260.)).child(tree)),
                )
            })
    }

    fn general_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let notifications = cx.global::<PrefsGlobal>().prefs.notifications;
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(section("General", cx))
            .child(
                row(cx)
                    .child(
                        Switch::new("autostart")
                            .checked(self.autostart)
                            .label("Start BetterSync when you log in")
                            .on_click(cx.listener(|s, on: &bool, _, cx| {
                                let result = platform::autostart::this_app()
                                    .and_then(|exe| platform::autostart::set_enabled(*on, &exe));
                                match result {
                                    Ok(()) => s.autostart = *on,
                                    Err(e) => {
                                        s.message = Some((false, format!("Start at login: {e}")));
                                    }
                                }
                                cx.notify();
                            })),
                    )
                    .child(muted(
                        "It starts in the menu bar, without opening a window.",
                        cx,
                    )),
            )
            .child(
                row(cx)
                    .child(
                        Switch::new("notifications")
                            .checked(notifications)
                            .label("Show notifications")
                            .on_click(cx.listener(|_, on: &bool, _, cx| {
                                let prefs = cx.global_mut::<PrefsGlobal>();
                                prefs.prefs.notifications = *on;
                                prefs.save();
                                cx.notify();
                            })),
                    )
                    .child(muted(
                        "For conflicts, a sync stopped by a safety check, and when the \
                         server wants you to log in again. Never for ordinary syncing.",
                        cx,
                    )),
            )
            .into_any_element()
    }

    fn network_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(section("Network", cx))
            .child(
                row(cx)
                    .child(div().font_semibold().child("Proxy"))
                    .child(muted(
                        "BetterSync uses the system's proxy settings, and the HTTPS_PROXY \
                         and NO_PROXY environment variables if they are set.",
                        cx,
                    )),
            )
            .child(
                row(cx)
                    .child(div().font_semibold().child("Bandwidth"))
                    .child(muted(
                        "Transfers use the full connection: at most four at a time, \
                         large files in resumable chunks. Limits come in a later version.",
                        cx,
                    )),
            )
            .into_any_element()
    }

    fn advanced_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let paths = cx.global::<Paths>().clone();
        let ignore = paths.ignore_file.clone();
        let logs = paths.log_dir.clone();
        let bundle_paths = paths.clone();
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(section("Advanced", cx))
            .child(
                row(cx)
                    .child(div().font_semibold().child("Safety check"))
                    .child(muted(
                        "Stop and ask before a sync deletes more than this many items on \
                         one side.",
                        cx,
                    ))
                    .child(
                        div().w(px(160.)).child(
                            Input::new(&self.mass_delete)
                                .aria_label("Safety check: most items deleted without asking"),
                        ),
                    ),
            )
            .child(
                row(cx)
                    .child(div().font_semibold().child("Large new folders"))
                    .child(muted(
                        "Ask before downloading a new server folder larger than this many \
                         MB. 0 downloads every new folder.",
                        cx,
                    ))
                    .child(
                        div().w(px(160.)).child(
                            Input::new(&self.new_folder_limit)
                                .aria_label("Large new folders: limit in MB"),
                        ),
                    ),
            )
            .child(
                row(cx)
                    .child(div().font_semibold().child("Ignored files"))
                    .child(muted(
                        "Patterns of files never to sync, one per line, in every folder \
                         (on top of the usual temporary files).",
                        cx,
                    ))
                    .child(
                        div().child(
                            Button::new("ignore")
                                .small()
                                .label("Edit the patterns…")
                                .on_click(move |_, _, _| edit_ignore_file(&ignore)),
                        ),
                    ),
            )
            .child(
                row(cx)
                    .child(div().font_semibold().child("Troubleshooting"))
                    .child(muted(
                        "A debug bundle has the logs and the settings (no passwords), for \
                         a bug report. Look through it before you share it.",
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                Button::new("bundle")
                                    .small()
                                    .label("Create a debug bundle")
                                    .on_click(cx.listener(move |s, _, _, cx| {
                                        let status = app::status(cx);
                                        s.message = Some(
                                            match crate::debug_bundle::create(
                                                &bundle_paths,
                                                &status,
                                            ) {
                                                Ok(dir) => {
                                                    app::reveal(&dir);
                                                    (true, format!("Saved in {}", dir.display()))
                                                }
                                                Err(e) => (false, format!("Debug bundle: {e}")),
                                            },
                                        );
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("logs")
                                    .small()
                                    .ghost()
                                    .label("Open the logs folder")
                                    .on_click(move |_, _, _| app::open_path(&logs)),
                            ),
                    ),
            )
            .child(
                row(cx)
                    .child(
                        div()
                            .font_semibold()
                            .child(format!("BetterSync {}", env!("CARGO_PKG_VERSION"))),
                    )
                    .child(muted(
                        format!("Settings: {}", paths.config_dir.display()),
                        cx,
                    ))
                    .child(muted(format!("Data: {}", paths.data_dir.display()), cx))
                    .child(muted(
                        "Free software under the GPL, version 3 or later.",
                        cx,
                    )),
            )
            .into_any_element()
    }
}

/// Open the ignore file in the default editor, creating it with a short
/// explanation first.
fn edit_ignore_file(file: &Path) {
    if !file.exists() {
        let text = "# Files BetterSync never syncs, in every folder: one pattern per line.\n\
                    # * matches within a name, ** across folders; a / at the end means\n\
                    # folders only. Examples:\n#   *.iso\n#   build/\n";
        if let Err(e) = std::fs::write(file, text) {
            tracing::error!("creating {}: {e}", file.display());
            return;
        }
    }
    app::open_path(file);
}

impl Render for Settings {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.tab {
            0 => self.account_tab(cx),
            1 => self.folders_tab(cx),
            2 => self.general_tab(cx),
            3 => self.network_tab(cx),
            _ => self.advanced_tab(cx),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(
                div().px_4().pt_3().child(
                    TabBar::new("tabs")
                        .selected_index(self.tab)
                        .children(TABS.iter().map(|t| Tab::new().label(*t)))
                        .on_click(cx.listener(|s, i: &usize, _, cx| {
                            s.tab = *i;
                            s.confirm = None;
                            s.message = None;
                            cx.notify();
                        })),
                ),
            )
            .when_some(self.message.clone(), |el, (ok, text)| {
                el.child(
                    div()
                        .mx_4()
                        .mt_3()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .text_sm()
                        .bg(if ok {
                            cx.theme().success.opacity(0.12)
                        } else {
                            cx.theme().danger.opacity(0.12)
                        })
                        .child(text),
                )
            })
            .child(
                div()
                    .id("settings-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_4()
                    .child(body),
            )
    }
}
