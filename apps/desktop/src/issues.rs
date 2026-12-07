//! The conflicts window (both versions side by side, settle each) and the
//! errors window (what failed and why, retry now; and what isn't synced at
//! all, and why).

use std::collections::HashMap;
use std::path::PathBuf;

use gpui::{
    AnyElement, App, Context, Entity, IntoElement, ParentElement, Render, SharedString, Styled,
    Subscription, Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{ActiveTheme, Disableable, Icon, IconName, Sizable, StyledExt};

use engine::conflicts::Resolution;
use engine::supervisor::{EngineStatus, NotSyncedSide};
use journal::{ConflictRecord, ConflictSide, Kind as ItemKind, PathError};

use crate::app::{self, Kind, Status};
use crate::format;

/// Open the conflicts window.
pub(crate) fn open_conflicts(cx: &mut App) {
    let options = app::window_options("Conflicts", 720., 560., cx);
    app::show(Kind::Conflicts, options, cx, |_, cx| {
        cx.new(|cx| Issues::new(Show::Conflicts, cx))
    });
}

/// Open the errors window.
pub(crate) fn open_errors(cx: &mut App) {
    let options = app::window_options("Sync problems", 680., 520., cx);
    app::show(Kind::Errors, options, cx, |_, cx| {
        cx.new(|cx| Issues::new(Show::Errors, cx))
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Show {
    Conflicts,
    Errors,
}

enum Items {
    Conflicts(Vec<ConflictRecord>),
    Errors(Vec<PathError>),
}

/// One folder's conflicts or errors, as loaded for a given count.
struct Loaded {
    /// The count in the status when this was loaded.
    count: usize,
    items: Result<Items, String>,
}

struct Issues {
    show: Show,
    status: Entity<Status>,
    loaded: HashMap<String, Loaded>,
    /// Conflicts being settled.
    busy: Vec<(String, String)>,
    message: Option<(bool, String)>,
    _subscription: Subscription,
}

impl Issues {
    fn new(show: Show, cx: &mut Context<Self>) -> Self {
        let status = app::status_model(cx);
        let subscription = cx.observe(&status, |this, _, cx| {
            this.refresh(cx);
            cx.notify();
        });
        let mut this = Self {
            show,
            status,
            loaded: HashMap::new(),
            busy: Vec::new(),
            message: None,
            _subscription: subscription,
        };
        this.refresh(cx);
        this
    }

    fn count(&self, f: &engine::supervisor::FolderStatus) -> usize {
        match self.show {
            Show::Conflicts => f.conflicts,
            Show::Errors => f.errors,
        }
    }

    /// Load the folders whose count changed since their last load.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let status = self.status.read(cx).now.clone();
        self.loaded
            .retain(|id, _| status.folders.iter().any(|f| f.id == *id));
        for f in &status.folders {
            let count = self.count(f);
            if self.loaded.get(&f.id).is_some_and(|l| l.count == count) {
                continue;
            }
            self.loaded.insert(
                f.id.clone(),
                Loaded {
                    count,
                    items: Err(String::new()),
                },
            );
            if count == 0 {
                continue;
            }
            self.load(f.id.clone(), count, cx);
        }
    }

    fn load(&mut self, folder: String, count: usize, cx: &mut Context<Self>) {
        let engine = app::engine(cx);
        let show = self.show;
        let conflicts = engine.conflicts(folder.clone());
        let errors = engine.errors(folder.clone());
        cx.spawn(async move |this, cx| {
            let items = match show {
                Show::Conflicts => conflicts.await.map(Items::Conflicts),
                Show::Errors => errors.await.map(Items::Errors),
            }
            .map_err(|e| e.to_string());
            let _ = this.update(cx, |this, cx| {
                this.loaded.insert(folder, Loaded { count, items });
                cx.notify();
            });
        })
        .detach();
    }

    fn resolve(
        &mut self,
        folder: String,
        c: &ConflictRecord,
        choice: Resolution,
        cx: &mut Context<Self>,
    ) {
        let key = (folder.clone(), c.path.as_str().to_owned());
        if self.busy.contains(&key) {
            return;
        }
        self.busy.push(key.clone());
        self.message = None;
        cx.notify();
        let done = app::engine(cx).resolve(folder.clone(), c.path.clone(), choice);
        cx.spawn(async move |this, cx| {
            let result = done.await;
            let _ = this.update(cx, |this, cx| {
                this.busy.retain(|k| *k != key);
                this.message = Some(match result {
                    Ok(r) => {
                        let mut text = format!("Settled {}.", r.path);
                        if let Some(copy) = r.copy {
                            text.push_str(&format!(" Your version is now {copy}."));
                        }
                        if r.trashed {
                            text.push_str(" Your version is in the trash.");
                        }
                        (true, text)
                    }
                    Err(e) => (false, e.to_string()),
                });
                // Reload this folder even if the count looks the same.
                this.loaded.remove(&folder);
                this.refresh(cx);
                cx.notify();
            });
        })
        .detach();
    }
}

// ---- Rendering ---------------------------------------------------------------

fn muted(text: impl Into<SharedString>, cx: &App) -> impl IntoElement {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

/// One version of a conflicted item.
fn side(
    title: &str,
    path: &sync_path::SyncPath,
    side: Option<&ConflictSide>,
    file: Option<PathBuf>,
    reveal_label: &str,
    id: SharedString,
    cx: &App,
) -> impl IntoElement {
    let mut col = div()
        .flex()
        .flex_col()
        .flex_1()
        .gap_1()
        .p_2()
        .rounded_md()
        .bg(cx.theme().muted.opacity(0.5))
        .child(div().text_xs().font_semibold().child(title.to_owned()));
    match side {
        None => col = col.child(muted("Deleted", cx)),
        Some(s) => {
            let what = match s.kind {
                ItemKind::Dir => "Folder".to_owned(),
                _ => format::size(s.size),
            };
            col = col
                .child(div().text_sm().child(what))
                .child(muted(format!("Changed {}", format::ago(s.mtime)), cx));
            // Only worth saying when this version is somewhere else.
            if s.path != *path {
                col = col.child(muted(format!("At {}", s.path), cx));
            }
        }
    }
    if let Some(file) = file.filter(|f| f.exists()) {
        col = col.child(
            div().pt_1().child(
                Button::new(id)
                    .xsmall()
                    .ghost()
                    .icon(IconName::Search)
                    .label(reveal_label.to_owned())
                    .on_click(move |_, _, _| app::reveal(&file)),
            ),
        );
    }
    col
}

impl Issues {
    fn conflict_row(
        &self,
        folder: &engine::supervisor::FolderStatus,
        c: &ConflictRecord,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let key = format!("{}-{}", folder.id, c.path);
        let id = |what: &str| SharedString::from(format!("{what}-{key}"));
        let busy = self
            .busy
            .contains(&(folder.id.clone(), c.path.as_str().to_owned()));
        let local_file = c
            .local
            .as_ref()
            .map(|l| l.path.to_local(&folder.local_path));
        let both_files = c.local.as_ref().is_some_and(|l| l.kind != ItemKind::Dir)
            && c.remote.as_ref().is_some_and(|r| r.kind != ItemKind::Dir);
        let button = |what: &str, label: &str, choice: Resolution, cx: &mut Context<Self>| {
            let folder = folder.id.clone();
            let c = c.clone();
            Button::new(id(what))
                .small()
                .label(label.to_owned())
                .disabled(busy)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.resolve(folder.clone(), &c, choice, cx);
                }))
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .text_color(cx.theme().warning)
                            .size_4(),
                    )
                    .child(
                        div()
                            .flex_1()
                            .font_semibold()
                            .truncate()
                            .child(c.path.to_string()),
                    )
                    .child(muted(format!("found {}", format::ago(c.found_at)), cx)),
            )
            .child(muted(format::conflict_kind(&c.kind).to_owned(), cx))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(side(
                        "On this computer",
                        &c.path,
                        c.local.as_ref(),
                        local_file,
                        "Show yours",
                        id("show-local"),
                        cx,
                    ))
                    .child(side(
                        "On the server",
                        &c.path,
                        c.remote.as_ref(),
                        c.staged.clone(),
                        "Show the server's",
                        id("show-server"),
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(div().flex_1())
                    .child(button("mine", "Keep mine", Resolution::KeepLocal, cx))
                    .child(button(
                        "server",
                        "Keep the server's",
                        Resolution::KeepServer,
                        cx,
                    ))
                    .when(both_files, |el| {
                        el.child(button("both", "Keep both", Resolution::KeepBoth, cx))
                    }),
            )
    }

    fn error_rows(
        &self,
        folder: &engine::supervisor::FolderStatus,
        errors: &[PathError],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = folder.id.clone();
        let now = format::now();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1())
                    .child(
                        Button::new(SharedString::from(format!("retry-{id}")))
                            .small()
                            .icon(IconName::RefreshCw)
                            .label("Retry now")
                            .on_click(move |_, _, cx| app::engine(cx).retry_now(&id)),
                    ),
            )
            .children(errors.iter().map(|e| {
                let file = e.path.to_local(&folder.local_path);
                let when = if e.retry_at > now {
                    format!(
                        "Failed {} time(s); next try in about {}",
                        e.attempts,
                        until(e.retry_at - now)
                    )
                } else {
                    format!(
                        "Failed {} time(s); tried again at the next sync",
                        e.attempts
                    )
                };
                div()
                    .flex()
                    .items_start()
                    .gap_2()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().border)
                    .child(
                        Icon::new(IconName::CircleX)
                            .text_color(cx.theme().danger)
                            .size_4(),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .font_semibold()
                                    .truncate()
                                    .child(e.path.to_string()),
                            )
                            .child(div().text_sm().child(e.message.clone()))
                            .child(muted(when, cx)),
                    )
                    .when(file.exists(), |el| {
                        el.child(
                            Button::new(SharedString::from(format!(
                                "show-{}-{}",
                                folder.id, e.path
                            )))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Search)
                            .tooltip("Show in the file manager")
                            .accessibility_label(format!(
                                "Show {} in the file manager",
                                e.path.name()
                            ))
                            .on_click(move |_, _, _| app::reveal(&file)),
                        )
                    })
            }))
            .into_any_element()
    }

    fn folder_section(
        &self,
        status: &EngineStatus,
        f: &engine::supervisor::FolderStatus,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let loaded = self.loaded.get(&f.id)?;
        let not_synced = self.show == Show::Errors && f.not_synced_total > 0;
        if loaded.count == 0 && !not_synced {
            return None;
        }
        let body: AnyElement = match &loaded.items {
            _ if loaded.count == 0 => div().into_any_element(),
            Err(e) if e.is_empty() => muted("Loading…", cx).into_any_element(),
            Err(e) => div()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(e.clone())
                .into_any_element(),
            Ok(Items::Conflicts(list)) => div()
                .flex()
                .flex_col()
                .gap_2()
                .children(
                    list.iter()
                        .map(|c| self.conflict_row(f, c, cx).into_any_element())
                        .collect::<Vec<_>>(),
                )
                .into_any_element(),
            Ok(Items::Errors(list)) => self.error_rows(f, list, cx),
        };
        let multiple = status.folders.len() > 1;
        Some(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .when(multiple, |el| {
                    el.child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(cx.theme().muted_foreground)
                            .child(f.local_path.display().to_string()),
                    )
                })
                .child(body)
                .when(not_synced, |el| el.child(not_synced_rows(f, cx)))
                .into_any_element(),
        )
    }
}

/// Items left out of the sync until something about them changes.
fn not_synced_rows(f: &engine::supervisor::FolderStatus, cx: &App) -> AnyElement {
    let shown = f.not_synced.len();
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_sm()
                .font_semibold()
                .child(format!("Not synced ({})", f.not_synced_total)),
        )
        .child(muted(
            "These stay as they are, here and on the server, until what the message \
             describes changes. Nothing is retried.",
            cx,
        ))
        .children(f.not_synced.iter().enumerate().map(|(i, n)| {
            let file = PathBuf::from(&f.local_path).join(n.path.trim_start_matches('/'));
            let where_ = match n.side {
                NotSyncedSide::Local => "On this computer",
                NotSyncedSide::Server => "On the server",
                NotSyncedSide::Both => "Here and on the server",
            };
            let name = n.path.rsplit('/').next().unwrap_or_default().to_owned();
            div()
                .flex()
                .items_start()
                .gap_2()
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().border)
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .text_color(cx.theme().warning)
                        .size_4(),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .truncate()
                                .child(n.path.clone()),
                        )
                        .child(div().text_sm().child(n.why.clone()))
                        .child(muted(where_, cx)),
                )
                .when(n.side != NotSyncedSide::Server && file.exists(), |el| {
                    el.child(
                        Button::new(SharedString::from(format!("ns-show-{}-{i}", f.id)))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Search)
                            .tooltip("Show in the file manager")
                            .accessibility_label(format!("Show {name} in the file manager"))
                            .on_click(move |_, _, _| app::reveal(&file)),
                    )
                })
        }))
        .when(f.not_synced_total > shown, |el| {
            el.child(muted(
                format!("… and {} more.", f.not_synced_total - shown),
                cx,
            ))
        })
        .into_any_element()
}

/// `5 min`, `2 h`.
fn until(secs: i64) -> String {
    match secs {
        ..60 => "a minute".into(),
        60..3600 => format!("{} min", secs / 60),
        _ => format!("{} h", secs / 3600),
    }
}

impl Render for Issues {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let status = self.status.read(cx).now.clone();
        let sections: Vec<AnyElement> = status
            .folders
            .iter()
            .filter_map(|f| self.folder_section(&status, f, cx))
            .collect();
        let (title, intro, none) = match self.show {
            Show::Conflicts => (
                "Conflicts",
                "These items changed both here and on the server since the last sync. \
                 BetterSync left both versions alone: choose which to keep.",
                "No conflicts. Everything is settled.",
            ),
            Show::Errors => (
                "Sync problems",
                "Items that failed are tried again by themselves; fix what the message \
                 says, or retry now. Items that can't be synced at all are listed after \
                 them.",
                "Nothing failed, and everything can be synced.",
            ),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(div().text_lg().font_semibold().child(title))
            .child(muted(intro, cx))
            .when_some(self.message.clone(), |el, (ok, text)| {
                el.child(
                    div()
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
                    .id("issues")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .when(sections.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .pt(px(24.))
                                .child(
                                    Icon::new(IconName::CircleCheck)
                                        .text_color(cx.theme().success)
                                        .size_5(),
                                )
                                .child(div().text_sm().child(none)),
                        )
                    })
                    .children(sections),
            )
    }
}
