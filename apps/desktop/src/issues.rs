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
use crate::latest::Latest;

/// Open the conflicts window.
/// The most room a message takes before it scrolls.
const MESSAGE_MAX: f32 = 120.;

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
    /// The runs started and whether one was going when this was loaded:
    /// a run can swap one error for another and leave the count as it was.
    run: (u64, bool),
    items: Result<Items, String>,
}

struct Issues {
    show: Show,
    status: Entity<Status>,
    /// The status revision last shown.
    seen: (u64, u64),
    loaded: HashMap<String, Loaded>,
    /// Folders being loaded: an older load is dropped when it lands.
    loading: Latest<String>,
    /// Conflicts being settled.
    busy: Vec<(String, String)>,
    message: Option<(bool, String)>,
    _subscription: Subscription,
}

impl Issues {
    fn new(show: Show, cx: &mut Context<Self>) -> Self {
        let status = app::status_model(cx);
        let subscription = cx.observe(&status, |this, status, cx| {
            // Nothing here shows transfers: a status where only they
            // changed is skipped.
            let revision = status.read(cx).revision();
            if revision == this.seen {
                return;
            }
            this.seen = revision;
            this.refresh(cx);
            cx.notify();
        });
        let mut this = Self {
            show,
            seen: status.read(cx).revision(),
            status,
            loaded: HashMap::new(),
            loading: Latest::default(),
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

    /// Load the folders whose count changed, or that ran, since their last
    /// load.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let status = self.status.read(cx).now.clone();
        let loading = &mut self.loading;
        self.loaded.retain(|id, _| {
            let kept = status.folders.iter().any(|f| f.id == *id);
            if !kept {
                loading.forget(id);
            }
            kept
        });
        for f in &status.folders {
            let count = self.count(f);
            let run = (
                f.runs_started,
                f.state == engine::supervisor::SyncState::Syncing,
            );
            if self
                .loaded
                .get(&f.id)
                .is_some_and(|l| l.count == count && (count == 0 || l.run == run))
            {
                continue;
            }
            // What was shown stays until the reload lands, so the list
            // doesn't blink at every run.
            let items = match self.loaded.remove(&f.id) {
                Some(l) if count > 0 => l.items,
                _ => Err(String::new()),
            };
            self.loaded
                .insert(f.id.clone(), Loaded { count, run, items });
            if count == 0 {
                self.loading.forget(&f.id);
                continue;
            }
            self.load(f.id.clone(), count, run, cx);
        }
    }

    fn load(&mut self, folder: String, count: usize, run: (u64, bool), cx: &mut Context<Self>) {
        let engine = app::engine(cx);
        let show = self.show;
        let conflicts = engine.conflicts(folder.clone());
        let errors = engine.errors(folder.clone());
        let ticket = self.loading.start(folder.clone());
        cx.spawn(async move |this, cx| {
            let items = match show {
                Show::Conflicts => conflicts.await.map(Items::Conflicts),
                Show::Errors => errors.await.map(Items::Errors),
            }
            .map_err(|e| e.to_string());
            let _ = this.update(cx, |this, cx| {
                if !this.loading.finish(&folder, ticket) {
                    return;
                }
                this.loaded.insert(folder, Loaded { count, run, items });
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
        .min_w_0()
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
    // No look at the disk while drawing (it's busy in a large sync, and
    // this draws often): if the file has gone since, revealing says so.
    if let Some(file) = file.filter(|_| side.is_some()) {
        col = col.child(
            div().pt_1().child(
                Button::new(id)
                    .xsmall()
                    .ghost()
                    .icon(IconName::Search)
                    .label(reveal_label.to_owned())
                    .on_click(move |_, _, cx| app::reveal(&file, cx)),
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
                            .min_w_0()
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
                    .flex_wrap()
                    .justify_end()
                    .gap_2()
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
                    .child({
                        let retrying = app::asked(folder, cx) == Some(app::Ask::Retry);
                        Button::new(SharedString::from(format!("retry-{id}")))
                            .small()
                            .icon(IconName::RefreshCw)
                            .label(if retrying { "Retrying…" } else { "Retry now" })
                            .loading(retrying)
                            .disabled(retrying)
                            .on_click(move |_, _, cx| app::retry_now(&id, cx))
                    }),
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
                    // Not checked on disk while drawing: revealing says
                    // so if it's gone.
                    .child(
                        Button::new(SharedString::from(format!("show-{}-{}", folder.id, e.path)))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Search)
                            .tooltip("Show in the file manager")
                            .accessibility_label(format!(
                                "Show {} in the file manager",
                                e.path.name()
                            ))
                            .on_click(move |_, _, cx| app::reveal(&file, cx)),
                    )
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
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .font_semibold()
                        .child(format!("Not synced ({})", f.not_synced_total)),
                )
                .when(f.not_synced_symlinks > 0, |el| {
                    el.child(crate::popover::ignore_symlinks_button(SharedString::from(
                        format!("ignore-symlinks-{}", f.id),
                    )))
                }),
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
                // Not checked on disk while drawing: revealing says so if
                // it's gone.
                .when(n.side != NotSyncedSide::Server, |el| {
                    el.child(
                        Button::new(SharedString::from(format!("ns-show-{}-{i}", f.id)))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Search)
                            .tooltip("Show in the file manager")
                            .accessibility_label(format!("Show {name} in the file manager"))
                            .on_click(move |_, _, cx| app::reveal(&file, cx)),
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
                        .id("issues-message")
                        .flex_shrink_0()
                        .max_h(px(MESSAGE_MAX))
                        .overflow_y_scroll()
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
