//! A tree of server folders with a checkbox each: what a folder syncs.
//! Folders load one level at a time, when expanded.
//!
//! For a folder being set up ([`Source::New`]) the choices stay here until
//! the wizard adds the folder; for a synced folder ([`Source::Folder`]) each
//! click changes the engine at once.

use std::collections::{BTreeSet, HashMap, HashSet};

use futures::future::BoxFuture;
use gpui::{
    AnyElement, App, Context, ElementId, IntoElement, ParentElement, Render, SharedString, Styled,
    Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::{ActiveTheme, Disableable, IconName, Sizable};

use engine::selective::{FolderState, Subfolder};
use engine::supervisor::EngineError;
use sync_path::SyncPath;

use crate::latest::Latest;
use crate::{app, format};

/// Whose folders the tree shows.
#[derive(Debug, Clone)]
pub(crate) enum Source {
    /// A folder not added yet: `remote_path` of `account`.
    New {
        account: String,
        remote_path: String,
    },
    /// A synced folder (its id).
    Folder(String),
}

enum Listing {
    Loading,
    Loaded(Vec<Subfolder>),
    Failed(String),
}

pub(crate) struct FolderTree {
    source: Source,
    listings: HashMap<SyncPath, Listing>,
    /// Listings being loaded: an older one, or one of the previous source,
    /// is dropped when it lands.
    loading: Latest<SyncPath>,
    expanded: HashSet<SyncPath>,
    /// Left out, for [`Source::New`].
    excluded: BTreeSet<SyncPath>,
    /// A change in progress, for [`Source::Folder`].
    busy: Option<SyncPath>,
    /// The outcome of the last change.
    message: Option<(bool, String)>,
}

impl FolderTree {
    pub(crate) fn new(source: Source, cx: &mut Context<Self>) -> Self {
        let mut tree = Self {
            source,
            listings: HashMap::new(),
            loading: Latest::default(),
            expanded: HashSet::new(),
            excluded: BTreeSet::new(),
            busy: None,
            message: None,
        };
        tree.load(SyncPath::root(), cx);
        tree
    }

    /// The folders left out, for a new folder.
    pub(crate) fn excluded(&self) -> Vec<SyncPath> {
        self.excluded.iter().cloned().collect()
    }

    /// Point a new-folder tree at another server folder.
    pub(crate) fn set_source(&mut self, source: Source, cx: &mut Context<Self>) {
        self.source = source;
        self.listings.clear();
        self.loading.forget_all();
        self.expanded.clear();
        self.excluded.clear();
        self.message = None;
        self.load(SyncPath::root(), cx);
    }

    fn load(&mut self, dir: SyncPath, cx: &mut Context<Self>) {
        let engine = app::engine(cx);
        let listing: BoxFuture<'static, Result<Vec<Subfolder>, EngineError>> = match &self.source {
            Source::New {
                account,
                remote_path,
            } => Box::pin(engine.browse(account.clone(), remote_path.clone(), dir.clone())),
            Source::Folder(id) => Box::pin(engine.subfolders(id.clone(), dir.clone())),
        };
        self.listings.entry(dir.clone()).or_insert(Listing::Loading);
        let ticket = self.loading.start(dir.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = listing.await;
            let _ = this.update(cx, |tree, cx| {
                if !tree.loading.finish(&dir, ticket) {
                    return;
                }
                tree.listings.insert(
                    dir,
                    match result {
                        Ok(list) => Listing::Loaded(list),
                        Err(e) => Listing::Failed(e.to_string()),
                    },
                );
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_expanded(&mut self, path: SyncPath, cx: &mut Context<Self>) {
        if !self.expanded.remove(&path) {
            self.expanded.insert(path.clone());
            if !self.listings.contains_key(&path) {
                self.load(path, cx);
            }
        }
        cx.notify();
    }

    /// Whether `path` syncs, and whether its box can be clicked.
    fn checked(&self, f: &Subfolder) -> (bool, bool) {
        match &self.source {
            Source::New { .. } => {
                let inside_excluded = self.excluded.iter().any(|e| e.is_ancestor_of(&f.path));
                (
                    !inside_excluded && !self.excluded.contains(&f.path),
                    !inside_excluded,
                )
            }
            Source::Folder(_) => {
                let outer_excluded = f
                    .path
                    .parent()
                    .is_some_and(|parent| self.state_of(&parent) == Some(FolderState::Excluded));
                (
                    matches!(f.state, FolderState::Synced | FolderState::Partly),
                    self.busy.is_none() && !outer_excluded,
                )
            }
        }
    }

    fn state_of(&self, path: &SyncPath) -> Option<FolderState> {
        let parent = path.parent()?;
        match self.listings.get(&parent)? {
            Listing::Loaded(list) => list.iter().find(|f| f.path == *path).map(|f| f.state),
            _ => None,
        }
    }

    fn set(&mut self, path: SyncPath, sync: bool, cx: &mut Context<Self>) {
        match self.source.clone() {
            Source::New { .. } => {
                if sync {
                    self.excluded.remove(&path);
                } else {
                    self.excluded.retain(|e| !path.is_ancestor_of(e));
                    self.excluded.insert(path);
                }
                cx.notify();
            }
            Source::Folder(folder) => self.change(folder, path, sync, cx),
        }
    }

    /// Exclude or include a folder of a synced folder. A local copy without
    /// unsynced changes goes to the trash; one with changes stays.
    fn change(&mut self, folder: String, path: SyncPath, sync: bool, cx: &mut Context<Self>) {
        let engine = app::engine(cx);
        self.busy = Some(path.clone());
        self.message = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome: Result<String, EngineError> = async {
                if sync {
                    engine.include(folder.clone(), path.clone()).await?;
                    return Ok(format!("{path} will be downloaded."));
                }
                let check = engine.check_exclude(folder.clone(), path.clone()).await?;
                let trash = check.local_exists && check.unsynced.is_empty();
                engine.exclude(folder.clone(), path.clone(), trash).await?;
                Ok(if !check.local_exists {
                    format!("{path} is no longer synced.")
                } else if trash {
                    format!(
                        "{path} is no longer synced; its local copy ({}) is in the trash.",
                        format::size(check.bytes)
                    )
                } else {
                    format!(
                        "{path} is no longer synced. Its local copy stays where it is: {} \
                         file(s) in it have changes that aren't on the server.",
                        check.unsynced.len()
                    )
                })
            }
            .await;
            let _ = this.update(cx, |tree, cx| {
                tree.busy = None;
                tree.message = Some(match outcome {
                    Ok(m) => (true, m),
                    Err(e) => (false, e.to_string()),
                });
                let parent = path.parent().unwrap_or_default();
                tree.load(parent, cx);
                if tree.listings.contains_key(&path) {
                    tree.load(path, cx);
                }
            });
        })
        .detach();
    }

    fn rows(
        &self,
        dir: &SyncPath,
        depth: usize,
        out: &mut Vec<AnyElement>,
        cx: &mut Context<Self>,
    ) {
        let muted = cx.theme().muted_foreground;
        let indent = px(16. * depth as f32 + 4.);
        match self.listings.get(dir) {
            None | Some(Listing::Loading) => out.push(
                div()
                    .pl(indent + px(24.))
                    .py_1()
                    .text_sm()
                    .text_color(muted)
                    .child("Loading…")
                    .into_any_element(),
            ),
            Some(Listing::Failed(e)) => out.push(
                div()
                    .pl(indent + px(24.))
                    .py_1()
                    .text_sm()
                    .text_color(cx.theme().danger)
                    .child(e.clone())
                    .into_any_element(),
            ),
            Some(Listing::Loaded(list)) if list.is_empty() && dir.is_root() => out.push(
                div()
                    .py_1()
                    .text_sm()
                    .text_color(muted)
                    .child("No folders here: everything is synced.")
                    .into_any_element(),
            ),
            Some(Listing::Loaded(list)) => {
                for f in list {
                    let open = self.expanded.contains(&f.path);
                    let (checked, enabled) = self.checked(f);
                    let path = f.path.clone();
                    let key: SharedString = f.path.as_str().to_owned().into();
                    let waiting = f.state == FolderState::Undecided;
                    let expand_path = f.path.clone();
                    out.push(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .pl(indent)
                            .py(px(2.))
                            .child(
                                Button::new(ElementId::Name(format!("x-{key}").into()))
                                    .ghost()
                                    .xsmall()
                                    .icon(if open {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .tooltip(if open { "Collapse" } else { "Expand" })
                                    .accessibility_label(format!(
                                        "{} {}",
                                        if open { "Collapse" } else { "Expand" },
                                        f.path.name()
                                    ))
                                    .on_click(cx.listener(move |tree, _, _, cx| {
                                        tree.toggle_expanded(expand_path.clone(), cx);
                                    })),
                            )
                            .child(
                                Checkbox::new(ElementId::Name(format!("c-{key}").into()))
                                    .checked(checked)
                                    .disabled(!enabled)
                                    .label(f.path.name().to_owned())
                                    .on_click(cx.listener(move |tree, on: &bool, _, cx| {
                                        tree.set(path.clone(), *on, cx);
                                    })),
                            )
                            .child(div().flex_1())
                            .when(waiting, |row| {
                                row.child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().warning)
                                        .child("waiting for you"),
                                )
                            })
                            .when(self.busy.as_ref() == Some(&f.path), |row| {
                                row.child(div().text_xs().text_color(muted).child("…"))
                            })
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .min_w(px(64.))
                                    .flex()
                                    .justify_end()
                                    .child(format::size(f.size)),
                            )
                            .into_any_element(),
                    );
                    if open {
                        self.rows(&f.path, depth + 1, out, cx);
                    }
                }
            }
        }
    }
}

impl Render for FolderTree {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut rows = Vec::new();
        self.rows(&SyncPath::root(), 0, &mut rows, cx);
        div()
            .flex()
            .flex_col()
            .gap_2()
            .size_full()
            .child(
                div()
                    .id("folder-tree")
                    .flex_1()
                    .min_h(px(120.))
                    .overflow_y_scroll()
                    .border_1()
                    .border_color(cx.theme().border)
                    .rounded_md()
                    .p_1()
                    .children(rows),
            )
            .when_some(self.message.clone(), |el, (ok, text)| {
                el.child(
                    div()
                        .text_sm()
                        .text_color(if ok {
                            cx.theme().muted_foreground
                        } else {
                            cx.theme().danger
                        })
                        .child(text),
                )
            })
    }
}

/// A new tree for `source`.
pub(crate) fn new(source: Source, cx: &mut App) -> gpui::Entity<FolderTree> {
    cx.new(|cx| FolderTree::new(source, cx))
}
