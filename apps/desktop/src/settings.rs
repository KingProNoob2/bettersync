//! Settings: the account, the folders (with what each syncs), general and
//! advanced settings.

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

const TABS: [&str; 4] = ["Account", "Folders", "General", "Advanced"];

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
    /// The status revision last shown: Settings shows no transfers, so
    /// a status where only they changed is skipped.
    seen: (u64, u64),
    quota: HashMap<String, Loaded<Quota>>,
    /// When each account's storage use was last asked for.
    quota_asked: HashMap<String, std::time::Instant>,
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
            cx.observe(&status, |s, status, cx| {
                let revision = status.read(cx).revision();
                if revision == s.seen {
                    return;
                }
                s.seen = revision;
                // An account added (or logged in again) while this is open.
                s.load_quotas(cx);
                cx.notify();
            }),
            cx.subscribe(&mass_delete, |s, input, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                    let v = input.read(cx).value().trim().parse::<usize>();
                    s.save_number(v.ok().filter(|n| *n > 0), |p| &mut p.mass_delete_max, cx);
                }
            }),
            cx.subscribe(&new_folder_limit, |s, input, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Blur | InputEvent::PressEnter { .. }) {
                    let v = input.read(cx).value().trim().parse::<u64>();
                    s.save_number(v.ok(), |p| &mut p.new_folder_limit_mb, cx);
                }
            }),
        ];
        let mut settings = Self {
            tab,
            seen: status.read(cx).revision(),
            status,
            quota: HashMap::new(),
            quota_asked: HashMap::new(),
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
        field: impl Fn(&mut app::Prefs) -> &mut T,
        cx: &mut Context<Self>,
    ) {
        let Some(v) = value else {
            self.message = Some((false, "Type a whole number.".into()));
            cx.notify();
            return;
        };
        let prefs = cx.global_mut::<PrefsGlobal>();
        // Leaving the field without changing it saves nothing.
        if *field(&mut prefs.prefs) == v {
            return;
        }
        *field(&mut prefs.prefs) = v;
        self.message = Some(match prefs.save() {
            Ok(()) => (
                true,
                "Saved. It applies when BetterSync starts again.".into(),
            ),
            Err(e) => (false, e),
        });
        cx.notify();
    }

    /// Load the storage use of accounts that don't have it yet, or whose
    /// last try failed and that are reachable again.
    fn load_quotas(&mut self, cx: &mut Context<Self>) {
        let engine = app::engine(cx);
        let status = self.status.read(cx).now.clone();
        let accounts = engine.config().accounts;
        self.quota
            .retain(|id, _| accounts.iter().any(|a| a.id == *id));
        for account in accounts {
            let retry = matches!(self.quota.get(&account.id), Some(Loaded::Failed(_)))
                && self
                    .quota_asked
                    .get(&account.id)
                    .is_none_or(|t| t.elapsed() > std::time::Duration::from_secs(60))
                && status
                    .accounts
                    .iter()
                    .any(|a| a.id == account.id && !a.needs_login)
                && status
                    .folders
                    .iter()
                    .filter(|f| f.account_id == account.id)
                    .any(|f| matches!(f.state, SyncState::Idle | SyncState::Syncing));
            if self.quota.contains_key(&account.id) && !retry {
                continue;
            }
            let id = account.id.clone();
            self.quota_asked
                .insert(id.clone(), std::time::Instant::now());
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
        // A certificate the system doesn't trust was refused (a
        // self-signed one, maybe changed since it was trusted).
        let refused = nc_api::Url::parse(&a.server)
            .ok()
            .and_then(|u| u.host_str().and_then(nc_api::refused_certificate));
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
                            .child(div().font_semibold().child(if a.display_name.is_empty() {
                                a.user_id.clone()
                            } else {
                                a.display_name.clone()
                            }))
                            .child(muted(format!("{} on {}", a.user_id, a.server), cx)),
                    )
                    .child(
                        Button::new(SharedString::from(format!("web-{id}")))
                            .ghost()
                            .small()
                            .icon(IconName::ExternalLink)
                            .tooltip("Open in the browser")
                            .accessibility_label("Open Nextcloud in the browser")
                            .on_click(move |_, _, cx| app::open_url(&server, cx)),
                    ),
            )
            .child(quota)
            .when_some(refused, |el, fp| {
                let id = id.clone();
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_2()
                        .rounded_md()
                        .bg(cx.theme().warning.opacity(0.15))
                        .child(div().text_sm().child(
                            "This computer doesn't trust the server's certificate, so nothing \
                             syncs. It may be self-signed, or have changed. Its SHA-256 \
                             fingerprint is:",
                        ))
                        .child(
                            div()
                                .text_sm()
                                .font_family("monospace")
                                .child(fp.to_string()),
                        )
                        .child(div().text_sm().child(
                            "Trust it only if it's the same as the fingerprint of your \
                             server's own certificate. Otherwise someone may be listening in.",
                        ))
                        .child(
                            div().flex().justify_end().child(
                                Button::new(SharedString::from(format!("trust-{id}")))
                                    .small()
                                    .label("Trust this certificate")
                                    .on_click(cx.listener(move |s, _, _, cx| {
                                        let done =
                                            app::engine(cx).trust_certificate(id.clone(), fp);
                                        s.run(
                                            done,
                                            Some(
                                                "Trusted. Syncing starts again with this \
                                                 certificate."
                                                    .into(),
                                            ),
                                            cx,
                                        );
                                    })),
                            ),
                        ),
                )
            })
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
                        .child({
                            let id = id.clone();
                            Button::new(SharedString::from(format!("relogin-{id}")))
                                .small()
                                .label("Log in…")
                                .on_click(move |_, _, cx| {
                                    crate::setup::open_login_again(Some(&id), cx);
                                })
                        }),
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
        // One button per account when there are several.
        let mut buttons = div().flex().flex_wrap().gap_2();
        if status.accounts.is_empty() {
            buttons = buttons.child(
                Button::new("add-folder")
                    .icon(IconName::Plus)
                    .label("Add a folder…")
                    .on_click(|_, _, cx| crate::setup::open(cx)),
            );
        }
        let several = status.accounts.len() > 1;
        for a in &status.accounts {
            let label = if several {
                let name = if a.display_name.is_empty() {
                    &a.user_id
                } else {
                    &a.display_name
                };
                format!("Add a folder for {name}…")
            } else {
                "Add a folder…".to_owned()
            };
            let id = a.id.clone();
            buttons = buttons.child(
                Button::new(SharedString::from(format!("add-folder-{id}")))
                    .icon(IconName::Plus)
                    .label(label)
                    .on_click(move |_, _, cx| crate::setup::open_add_folder(id.clone(), cx)),
            );
        }
        list.child(buttons).into_any_element()
    }

    fn folder_row(&self, f: &FolderStatus, cx: &mut Context<Self>) -> impl IntoElement {
        let id = f.id.clone();
        let paused = f.state == SyncState::Paused;
        let removing = self.confirm == Some(Confirm::Remove(id.clone()));
        let asked = app::asked(f, cx);
        // From the click until the run it asked for is over.
        let syncing = asked.is_some() || f.state == SyncState::Syncing;
        let going_anyway = asked == Some(app::Ask::SyncAnyway);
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
                            .on_click(move |_, _, cx| app::open_path(&local, cx)),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(state_colour)
                    .child(format::folder_state(f)),
            )
            .when_some(f.warning.as_deref(), |el, w| {
                el.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().warning)
                        .child(format::sentence(w)),
                )
            })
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
                        .when(going_anyway, |el| {
                            el.child(muted(
                                "Syncing anyway… This goes away once the sync is past the \
                                 check.",
                                cx,
                            ))
                        })
                        .when(!going_anyway, |el| {
                            el.child(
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
                                                app::sync_anyway(&id, cx);
                                            } else {
                                                s.confirm = Some(Confirm::SyncAnyway(id.clone()));
                                            }
                                            cx.notify();
                                        })),
                                ),
                            )
                        }),
                )
            })
            .when(!f.waiting_folders.is_empty(), |el| {
                el.child(self.waiting_box(f, cx))
            })
            .when(
                f.conflicts > 0 || f.errors > 0 || f.not_synced_total > 0,
                |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_wrap()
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
                    .flex_wrap()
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
                            .label(if syncing { "Syncing…" } else { "Sync now" })
                            .loading(syncing)
                            .disabled(paused || syncing)
                            .on_click(move |_, _, cx| app::sync_now(Some(&id), cx))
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
                            "Unchecked folders aren't synced, and their local copy goes to \
                             the trash. If something in it isn't on the server (a new or \
                             changed file, an ignored one), the copy stays, and you see \
                             what kept it.",
                            cx,
                        ))
                        .child(div().h(px(260.)).child(tree)),
                )
            })
    }

    /// New large server folders waiting in `f`: download or skip each, or
    /// download them all.
    fn waiting_box(&self, f: &FolderStatus, cx: &mut Context<Self>) -> impl IntoElement {
        let id = f.id.clone();
        let several = f.waiting_folders.len() > 1;
        let mut list = div().flex().flex_col().gap_1();
        for w in &f.waiting_folders {
            let key = |what: &str| SharedString::from(format!("{what}-{id}-{}", w.path));
            let size = w.size.map(format::size);
            let (get_id, get_path) = (id.clone(), w.path.clone());
            let (skip_id, skip_path) = (id.clone(), w.path.clone());
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::Folder).size_4())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .child(w.path.as_str().to_owned()),
                    )
                    .children(size.map(|s| muted(s, cx)))
                    .child(
                        Button::new(key("skip"))
                            .small()
                            .ghost()
                            .label("Don't sync")
                            .tooltip(
                                "Leave it on the server only; Choose what syncs brings it back",
                            )
                            .disabled(self.busy)
                            .on_click(cx.listener(move |s, _, _, cx| {
                                let done = app::engine(cx).exclude(
                                    skip_id.clone(),
                                    skip_path.clone(),
                                    false,
                                );
                                let name = skip_path.to_string();
                                s.run(
                                    async move { done.await.map(drop) },
                                    Some(format!("{name} stays on the server only.")),
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Button::new(key("get"))
                            .small()
                            .label("Download")
                            .disabled(self.busy)
                            .on_click(cx.listener(move |s, _, _, cx| {
                                let done =
                                    app::engine(cx).include(get_id.clone(), get_path.clone());
                                let name = get_path.to_string();
                                s.run(done, Some(format!("{name} will be downloaded.")), cx);
                            })),
                    ),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded_md()
            .bg(cx.theme().warning.opacity(0.15))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().min_w_0().text_sm().child(
                        "New large folders on the server wait for you before they're \
                         downloaded:",
                    ))
                    .when(several, |el| {
                        let id = id.clone();
                        el.child(
                            Button::new(SharedString::from(format!("get-all-{id}")))
                                .small()
                                .primary()
                                .label("Download all")
                                .disabled(self.busy)
                                .on_click(cx.listener(move |s, _, _, cx| {
                                    let done = app::engine(cx).include_waiting(id.clone());
                                    s.run(
                                        async move { done.await.map(drop) },
                                        Some("They will be downloaded.".into()),
                                        cx,
                                    );
                                })),
                        )
                    }),
            )
            .child(list)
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
                            .on_click(cx.listener(|s, on: &bool, _, cx| {
                                let prefs = cx.global_mut::<PrefsGlobal>();
                                prefs.prefs.notifications = *on;
                                s.message = prefs.save().err().map(|e| (false, e));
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

    fn advanced_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let paths = cx.global::<Paths>().clone();
        let ignore = paths.ignore_file.clone();
        let hide_symlinks = cx.global::<PrefsGlobal>().prefs.hide_symlinks;
        let logs = paths.log_dir.clone();
        let licenses_dir = paths.data_dir.clone();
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
                                .on_click(cx.listener(move |s, _, _, cx| {
                                    s.message = Some(match edit_ignore_file(&ignore) {
                                        Ok(()) => (
                                            true,
                                            "Opened in your text editor. Save it there; the \
                                             patterns apply when BetterSync starts again."
                                                .into(),
                                        ),
                                        Err(e) => (false, e),
                                    });
                                    cx.notify();
                                })),
                        ),
                    ),
            )
            .child(
                row(cx)
                    .child(
                        Switch::new("symlinks")
                            .checked(!hide_symlinks)
                            .label("List symbolic links as not synced")
                            .on_click(cx.listener(|s, on: &bool, _, cx| {
                                s.message =
                                    app::set_hide_symlinks(!*on, cx).err().map(|e| (false, e));
                                cx.notify();
                            })),
                    )
                    .child(muted(
                        "Symbolic links (symlinks) are never synced or followed, and a \
                         folder holding one isn't deleted. Turned off, they're left \
                         alone without a warning.",
                        cx,
                    )),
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
                                                    app::reveal(&dir, cx);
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
                                    .on_click(move |_, _, cx| app::open_path(&logs, cx)),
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
                    .child(muted(platform::licenses::COPYRIGHT, cx))
                    .child(muted(
                        "Free software under the GPL, version 3 or later. Not the official \
                         Nextcloud client, and not affiliated with Nextcloud GmbH.",
                        cx,
                    ))
                    .child(
                        div().pt_1().child(
                            Button::new("licenses")
                                .small()
                                .ghost()
                                .label("Licenses…")
                                .tooltip("BetterSync's license and those of the software in it")
                                .on_click(move |_, _, cx| {
                                    // A file, to open in the text editor:
                                    // it's long.
                                    let file = licenses_dir.join("licenses.txt");
                                    match std::fs::write(&file, platform::licenses::TEXT) {
                                        Ok(()) => app::open_path(&file, cx),
                                        Err(e) => crate::notify::tell(
                                            "licenses",
                                            "Couldn't show the licenses".into(),
                                            format!("{}: {e}", file.display()),
                                            cx,
                                        ),
                                    }
                                }),
                        ),
                    ),
            )
            .into_any_element()
    }
}

/// Open the ignore file in the default editor, creating it with a short
/// explanation first.
fn edit_ignore_file(file: &Path) -> Result<(), String> {
    if !file.exists() {
        let text = "# Files BetterSync never syncs, in every folder: one pattern per line.\n\
                    # * matches within a name, ** across folders; a / at the end means\n\
                    # folders only. Examples:\n#   *.iso\n#   build/\n";
        std::fs::write(file, text)
            .map_err(|e| format!("Couldn't create {}: {e}", file.display()))?;
    }
    open::that_detached(file).map_err(|e| format!("Couldn't open {}: {e}", file.display()))
}

impl Render for Settings {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.tab {
            0 => self.account_tab(cx),
            1 => self.folders_tab(cx),
            2 => self.general_tab(cx),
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
                        .id("settings-message")
                        .flex_shrink_0()
                        .max_h(px(120.))
                        .overflow_y_scroll()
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
