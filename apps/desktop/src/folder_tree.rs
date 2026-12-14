//! A tree of server folders with a checkbox each: what a folder syncs.
//! Folders load one level at a time, when expanded.
//!
//! For a folder being set up ([`Source::New`]) the choices stay here until
//! the wizard adds the folder; for a synced folder ([`Source::Folder`]) each
//! click changes the engine at once.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use futures::future::BoxFuture;
use gpui::{
    AnyElement, App, Context, ElementId, IntoElement, ParentElement, Render, SharedString, Styled,
    Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::{ActiveTheme, Disableable, IconName, Sizable};

use engine::selective::{FolderState, Subfolder};
use engine::supervisor::{EngineError, EngineStatus, SyncState};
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
    message: Option<Message>,
}

/// What the last change did.
#[derive(Clone)]
enum Message {
    /// Done (`true`) or failed, in words.
    Text(bool, String),
    /// `path` is left out, but its local copy (`local`) stayed: `unsynced`
    /// in it aren't on the server.
    Kept {
        path: SyncPath,
        local: PathBuf,
        unsynced: Vec<SyncPath>,
    },
}

/// How many of the items keeping a local copy are named.
const NAMED: usize = 4;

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

    /// Point a new-folder tree at another server folder. The same one
    /// again (back in the wizard and on) keeps what the user chose.
    pub(crate) fn set_source(&mut self, source: Source, cx: &mut Context<Self>) {
        if same_source(&self.source, &source) {
            // Try a listing that failed again; keep the rest.
            let root = SyncPath::root();
            if matches!(self.listings.get(&root), Some(Listing::Failed(_))) {
                self.listings.remove(&root);
                self.load(root, cx);
            }
            return;
        }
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
    ///
    /// Excluding waits for a sync in progress to end; the engine checks the
    /// local copy only then, so a file changed while waiting stays.
    fn change(&mut self, folder: String, path: SyncPath, sync: bool, cx: &mut Context<Self>) {
        let engine = app::engine(cx);
        self.busy = Some(path.clone());
        self.message = (!sync && syncing(&engine.status_now(), &folder)).then(|| {
            Message::Text(
                true,
                "Waiting for the sync in progress to finish…".to_owned(),
            )
        });
        let root = engine
            .status_now()
            .folders
            .iter()
            .find(|f| f.id == folder)
            .map(|f| f.local_path.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome: Result<Message, EngineError> = async {
                if sync {
                    engine.include(folder.clone(), path.clone()).await?;
                    return Ok(Message::Text(true, format!("{path} will be downloaded.")));
                }
                // The engine checks the local copy once no sync runs, right
                // before leaving it out, and keeps it if anything in it
                // isn't synced.
                let check = engine.exclude(folder.clone(), path.clone(), true).await?;
                let trash = check.local_exists && check.unsynced.is_empty();
                Ok(if !check.local_exists {
                    Message::Text(true, format!("{path} is no longer synced."))
                } else if trash {
                    Message::Text(
                        true,
                        format!(
                            "{path} is no longer synced; its local copy ({}) is in the trash.",
                            format::size(check.bytes)
                        ),
                    )
                } else {
                    Message::Kept {
                        local: root.map(|r| path.to_local(&r)).unwrap_or_default(),
                        path: path.clone(),
                        unsynced: check.unsynced,
                    }
                })
            }
            .await;
            let _ = this.update(cx, |tree, cx| {
                tree.busy = None;
                tree.message = Some(match outcome {
                    Ok(m) => m,
                    Err(e) => Message::Text(false, e.to_string()),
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

    /// Move the local copy kept when `path` was left out to the trash, as
    /// the user asks after seeing what isn't on the server.
    fn trash_kept(&mut self, path: SyncPath, local: PathBuf, cx: &mut Context<Self>) {
        self.busy = Some(path.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let target = local.clone();
            let result = cx
                .background_executor()
                .spawn(async move { platform::move_to_trash(&target) })
                .await;
            let _ = this.update(cx, |tree, cx| {
                tree.busy = None;
                tree.message = Some(match result {
                    Ok(()) => Message::Text(true, format!("{path}'s local copy is in the trash.")),
                    Err(e) => Message::Text(
                        false,
                        format!("Couldn't move {} to the trash: {}", local.display(), e.message),
                    ),
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// The message about a local copy that stayed: what in it isn't on the
    /// server, and what the user can do about it.
    fn kept_message(
        &self,
        path: &SyncPath,
        local: &std::path::Path,
        unsynced: &[SyncPath],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let n = unsynced.len();
        let names: Vec<String> = unsynced
            .iter()
            .take(NAMED)
            .map(|u| {
                u.as_str()
                    .strip_prefix(path.as_str())
                    .and_then(|r| r.strip_prefix('/'))
                    .unwrap_or(u.as_str())
                    .to_owned()
            })
            .collect();
        let mut list = names.join(", ");
        if n > NAMED {
            list.push_str(&format!(" and {} more", n - NAMED));
        }
        let (count, verb) = if n == 1 {
            ("1 item".to_owned(), "isn't")
        } else {
            (format!("{n} items"), "aren't")
        };
        let busy = self.busy.is_some();
        let reveal_label = if cfg!(target_os = "macos") {
            "Show in Finder"
        } else if cfg!(windows) {
            "Show in Explorer"
        } else {
            "Show the folder"
        };
        let (shown, trashed) = (local.to_path_buf(), local.to_path_buf());
        let trash_path = path.clone();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .rounded_md()
            .bg(cx.theme().warning.opacity(0.12))
            .text_sm()
            .child(format!(
                "{path} is no longer synced, but its local copy was kept: {count} in it \
                 {verb} on the server ({list}). They'd be lost with it, so nothing was \
                 moved to the trash."
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        Button::new("kept-show")
                            .small()
                            .label(reveal_label)
                            .on_click(move |_, _, cx| app::reveal(&shown, cx)),
                    )
                    .child(
                        Button::new("kept-trash")
                            .small()
                            .danger()
                            .label("Move to trash anyway")
                            .disabled(busy || local.as_os_str().is_empty())
                            .on_click(cx.listener(move |tree, _, _, cx| {
                                tree.trash_kept(trash_path.clone(), trashed.clone(), cx);
                            })),
                    ),
            )
            .into_any_element()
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
                                // A long name gives way to the size and buttons.
                                div().flex_1().min_w_0().overflow_hidden().child(
                                    Checkbox::new(ElementId::Name(format!("c-{key}").into()))
                                        .checked(checked)
                                        .disabled(!enabled)
                                        .label(f.path.name().to_owned())
                                        .on_click(cx.listener(move |tree, on: &bool, _, cx| {
                                            tree.set(path.clone(), *on, cx);
                                        })),
                                ),
                            )
                            .when(waiting, |row| {
                                let path = f.path.clone();
                                row.child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().warning)
                                        .child("waiting for you"),
                                )
                                .child(
                                    Button::new(ElementId::Name(format!("d-{key}").into()))
                                        .xsmall()
                                        .label("Download")
                                        .disabled(self.busy.is_some())
                                        .on_click(cx.listener(move |tree, _, _, cx| {
                                            tree.set(path.clone(), true, cx);
                                        })),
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
            .when_some(self.message.clone(), |el, message| match message {
                Message::Text(ok, text) => el.child(
                    div()
                        .text_sm()
                        .text_color(if ok {
                            cx.theme().muted_foreground
                        } else {
                            cx.theme().danger
                        })
                        .child(text),
                ),
                Message::Kept {
                    path,
                    local,
                    unsynced,
                } => el.child(self.kept_message(&path, &local, &unsynced, cx)),
            })
    }
}

/// Whether `a` and `b` are the same server folder of the same account.
fn same_source(a: &Source, b: &Source) -> bool {
    match (a, b) {
        (
            Source::New {
                account: a,
                remote_path: p,
            },
            Source::New {
                account: b,
                remote_path: q,
            },
        ) => a == b && p == q,
        (Source::Folder(a), Source::Folder(b)) => a == b,
        _ => false,
    }
}

/// Whether a sync of `folder` is going on, as far as the status shows.
fn syncing(status: &EngineStatus, folder: &str) -> bool {
    status
        .folder(folder)
        .is_some_and(|f| f.state == SyncState::Syncing)
}

/// A new tree for `source`.
pub(crate) fn new(source: Source, cx: &mut App) -> gpui::Entity<FolderTree> {
    cx.new(|cx| FolderTree::new(source, cx))
}
