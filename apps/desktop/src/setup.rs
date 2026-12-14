//! The setup wizard: server, login in the browser (Login Flow v2), local
//! folder (taking over one the official client synced), what to sync, done.
//! Also logging in again when an app password stops working.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::future::{AbortHandle, Abortable};
use gpui::{
    App, ClipboardItem, Context, Entity, IntoElement, ParentElement, PathPromptOptions, Render,
    SharedString, Styled, Subscription, Window, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{ActiveTheme, Disableable, Icon, IconName, Sizable, StyledExt};

use engine::config::{self, Account};
use engine::supervisor::{EngineHandle, NewFolder};
use nc_api::login::{self, LoginFlow};
use nc_api::{Client, Fingerprint, ServerStatus};

use crate::app::{self, Kind};
use crate::folder_tree::{self, FolderTree, Source};

/// Open the wizard to add an account and a folder.
pub(crate) fn open(cx: &mut App) {
    let options = app::window_options("Set up BetterSync", 580., 600., cx);
    app::show(Kind::Setup, options, cx, |window, cx| {
        cx.new(|cx| Setup::new(None, window, cx))
    });
}

/// Open the wizard to log in again to `account` if it needs it, else to
/// the first account that does.
pub(crate) fn open_login_again(account: Option<&str>, cx: &mut App) {
    let status = app::status(cx);
    let needs = |a: &&engine::supervisor::AccountStatus| a.needs_login;
    let Some(account) = (status.accounts.iter().filter(needs))
        .find(|a| Some(a.id.as_str()) == account)
        .or_else(|| status.accounts.iter().find(needs))
    else {
        return open(cx);
    };
    let again = Again {
        id: account.id.clone(),
        server: account.server.clone(),
        user: account.display_name.clone(),
    };
    app::close(Kind::Setup, cx);
    let options = app::window_options("Log in again", 520., 400., cx);
    app::show(Kind::Setup, options, cx, move |window, cx| {
        cx.new(|cx| {
            let mut setup = Setup::new(Some(again), window, cx);
            setup.connect(window, cx);
            setup
        })
    });
}

/// Open the wizard at the folder step, to add a folder to `account`.
pub(crate) fn open_add_folder(account: String, cx: &mut App) {
    let Some(server) = app::engine(cx)
        .config()
        .account(&account)
        .map(|a| a.server.clone())
    else {
        return open(cx);
    };
    app::close(Kind::Setup, cx);
    let options = app::window_options("Add a folder", 580., 600., cx);
    app::show(Kind::Setup, options, cx, move |window, cx| {
        cx.new(|cx| {
            let mut setup = Setup::new(None, window, cx);
            setup.account = Some((account, server));
            setup.step = Step::Folder;
            setup.local_changed(cx);
            setup
        })
    });
}

/// An account to log in to again.
#[derive(Debug, Clone)]
struct Again {
    id: String,
    server: String,
    user: String,
}

#[derive(Debug, Clone, PartialEq)]
enum Step {
    Server,
    Connecting,
    /// Waiting for the login in the browser.
    Login {
        url: String,
    },
    Folder,
    Choose,
    Adding,
    Done {
        folder: Option<PathBuf>,
    },
}

/// What the official client syncs for this account, to offer taking over.
#[derive(Debug, Clone)]
struct Official {
    local_path: PathBuf,
    remote_path: String,
}

struct Setup {
    step: Step,
    again: Option<Again>,
    server: Entity<InputState>,
    local: Entity<InputState>,
    remote: Entity<InputState>,
    /// After login: the account's id and server.
    account: Option<(String, String)>,
    official: Option<Official>,
    /// The official client's folder, to fill in once there's a window.
    pending_official: Option<Official>,
    adopt: bool,
    tree: Option<Entity<FolderTree>>,
    error: Option<String>,
    /// The server's certificate isn't trusted: its host and fingerprint,
    /// to show and offer to trust.
    untrusted: Option<(String, Fingerprint)>,
    /// The certificate the user chose to trust, saved with the account.
    trusted: Option<Fingerprint>,
    /// Stops a login still waiting for the browser.
    abort: Option<AbortHandle>,
    /// The login link was copied: the button says so.
    copied: bool,
    /// Start at login, as the last step shows it (once a folder is added).
    autostart: Option<bool>,
    _subscriptions: Vec<Subscription>,
}

impl Drop for Setup {
    fn drop(&mut self) {
        if let Some(a) = self.abort.take() {
            a.abort();
        }
    }
}

impl Setup {
    fn new(again: Option<Again>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let suggested = official_folders().first().map(|(url, _)| url.clone());
        let server_text = again
            .as_ref()
            .map(|a| a.server.clone())
            .or(suggested)
            .unwrap_or_default();
        let server = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("cloud.example.com")
                .default_value(server_text)
        });
        let local = cx.new(|cx| {
            InputState::new(window, cx).default_value(default_local().display().to_string())
        });
        let remote = cx.new(|cx| InputState::new(window, cx).default_value("/"));
        let subscriptions = vec![
            cx.subscribe_in(&server, window, |this, _, e: &InputEvent, window, cx| {
                if matches!(e, InputEvent::PressEnter { .. }) && this.step == Step::Server {
                    this.connect(window, cx);
                }
            }),
            cx.subscribe(&local, |this, _, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Change) {
                    this.local_changed(cx);
                }
            }),
        ];
        server.update(cx, |s, cx| s.focus(window, cx));
        Self {
            step: Step::Server,
            again,
            server,
            local,
            remote,
            account: None,
            official: None,
            pending_official: None,
            adopt: false,
            tree: None,
            error: None,
            untrusted: None,
            trusted: None,
            abort: None,
            copied: false,
            autostart: None,
            _subscriptions: subscriptions,
        }
    }

    /// Check the server and start the login in the browser.
    fn connect(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.server.read(cx).value().trim().to_owned();
        if typed.is_empty() {
            self.error = Some("Type your server's address.".into());
            cx.notify();
            return;
        }
        let engine = app::engine(cx);
        // Certificates trusted before (logging in again).
        for account in &engine.config().accounts {
            account.trust_certificate();
        }
        self.error = None;
        self.untrusted = None;
        self.step = Step::Connecting;
        cx.notify();
        let start = engine.spawn(start_login(typed));
        let trusted = self.trusted;
        cx.spawn(async move |this, cx| {
            let flow = match start.await {
                Ok(Ok(flow)) => flow,
                Ok(Err(StartError::Untrusted(host, fp))) => {
                    return this.update(cx, |s, cx| {
                        s.untrusted = Some((host, fp));
                        s.step = Step::Server;
                        cx.notify();
                    });
                }
                Ok(Err(StartError::Failed(e))) => {
                    return this.update(cx, |s, cx| s.failed(Step::Server, e, cx));
                }
                Err(e) => {
                    return this.update(cx, |s, cx| s.failed(Step::Server, e.to_string(), cx));
                }
            };
            let url = flow.login_url.to_string();
            // Debug builds only: leave the login page to whoever drives the
            // app (UI tests), not the default browser.
            if cfg!(debug_assertions) && std::env::var_os("BETTERSYNC_NO_BROWSER").is_some() {
                tracing::info!("login page (not opened): {url}");
            } else {
                cx.update(|cx| app::open_url(&url, cx));
            }
            let (abort, registration) = AbortHandle::new_pair();
            let expect = this.update(cx, |s, _| s.again.as_ref().map(|a| a.id.clone()))?;
            let wait = engine.spawn(Abortable::new(
                finish_login(engine.clone(), flow, expect, trusted),
                registration,
            ));
            this.update(cx, |s, cx| {
                s.abort = Some(abort);
                s.copied = false;
                s.step = Step::Login { url };
                cx.notify();
            })?;
            let done = wait.await;
            this.update(cx, |s, cx| {
                s.abort = None;
                match done {
                    Ok(Ok(Ok(account))) => s.logged_in(account, cx),
                    Ok(Ok(Err(e))) => s.failed(Step::Server, e, cx),
                    Ok(Err(_aborted)) => {}
                    Err(e) => s.failed(Step::Server, e.to_string(), cx),
                }
            })
        })
        .detach();
    }

    /// Trust the certificate shown, then connect again.
    fn trust_and_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((host, fp)) = self.untrusted.take() {
            nc_api::trust_certificate(&host, fp);
            self.trusted = Some(fp);
            self.connect(window, cx);
        }
    }

    fn cancel_login(&mut self, cx: &mut Context<Self>) {
        if let Some(a) = self.abort.take() {
            a.abort();
        }
        self.step = Step::Server;
        cx.notify();
    }

    fn failed(&mut self, back_to: Step, error: String, cx: &mut Context<Self>) {
        self.error = Some(error);
        self.step = back_to;
        cx.notify();
    }

    fn logged_in(&mut self, account: Account, cx: &mut Context<Self>) {
        if self.again.is_some() {
            self.step = Step::Done { folder: None };
            cx.notify();
            return;
        }
        self.official = official_folder_for(&account);
        self.account = Some((account.id.clone(), account.server.clone()));
        self.step = Step::Folder;
        cx.notify();
        if let Some(o) = self.official.clone() {
            // set_value needs a window; done on the next render.
            self.pending_official = Some(o);
        }
        self.local_changed(cx);
    }

    fn local_changed(&mut self, cx: &mut Context<Self>) {
        let path = PathBuf::from(self.local.read(cx).value().trim());
        self.adopt = adoptable(&path).is_some();
        cx.notify();
    }

    fn choose_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Sync this folder".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update_in(cx, |s, window, cx| {
                s.local.update(cx, |input, cx| {
                    input.set_value(path.display().to_string(), window, cx);
                });
                s.local_changed(cx);
            });
        })
        .detach();
    }

    /// Folder chosen: on to what to sync.
    fn go_to_choose(&mut self, cx: &mut Context<Self>) {
        let Some((account, _)) = self.account.clone() else {
            return;
        };
        let local = PathBuf::from(self.local.read(cx).value().trim());
        if !local.is_absolute() {
            self.error = Some("Choose the local folder with its full path.".into());
            cx.notify();
            return;
        }
        // The engine checks it again when adding; asking now says what's
        // wrong (the home folder, a synced one) before the user goes on.
        let checked = app::engine(cx).check_local_folder(local);
        cx.spawn(async move |this, cx| {
            let result = checked.await;
            let _ = this.update(cx, |s, cx| match result {
                Ok(_) => s.choose(account, cx),
                Err(e) => {
                    s.error = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// On to choosing what to sync, for a local folder that can be synced.
    fn choose(&mut self, account: String, cx: &mut Context<Self>) {
        self.error = None;
        let remote_path = remote_path(&self.remote.read(cx).value());
        let source = Source::New {
            account,
            remote_path,
        };
        match &self.tree {
            Some(tree) => tree.update(cx, |t, cx| t.set_source(source, cx)),
            None => self.tree = Some(folder_tree::new(source, cx)),
        }
        self.step = Step::Choose;
        cx.notify();
    }

    fn add(&mut self, cx: &mut Context<Self>) {
        let Some((account_id, _)) = self.account.clone() else {
            return;
        };
        let local_path = PathBuf::from(self.local.read(cx).value().trim());
        let new = NewFolder {
            account_id,
            local_path: local_path.clone(),
            remote_path: remote_path(&self.remote.read(cx).value()),
            adopt: self.adopt,
            exclude: self
                .tree
                .as_ref()
                .map(|t| t.read(cx).excluded())
                .unwrap_or_default(),
        };
        let added = app::engine(cx).add_folder(new);
        self.step = Step::Adding;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = added.await;
            let _ = this.update(cx, |s, cx| match result {
                Ok(_) => {
                    s.autostart = Some(start_at_login_after_setup(cx));
                    s.step = Step::Done {
                        folder: Some(local_path),
                    };
                    cx.notify();
                }
                Err(e) => s.failed(Step::Choose, e.to_string(), cx),
            });
        })
        .detach();
    }
}

/// After a folder is added: turn on start at login for the first folder of
/// a release build (a sync client that doesn't run doesn't sync), and say
/// whether it is on. Development builds leave it as it is: they'd register
/// themselves.
fn start_at_login_after_setup(cx: &App) -> bool {
    let first = app::engine(cx)
        .config()
        .accounts
        .iter()
        .map(|a| a.folders.len())
        .sum::<usize>()
        == 1;
    if first && !cfg!(debug_assertions) && !platform::autostart::is_enabled() {
        match platform::autostart::this_app()
            .and_then(|exe| platform::autostart::set_enabled(true, &exe))
        {
            Ok(()) => tracing::info!("start at login turned on"),
            Err(e) => tracing::warn!("turning on start at login: {e}"),
        }
    }
    platform::autostart::is_enabled()
}

// ---- Network steps, on the engine's runtime ----------------------------------

/// Why the login couldn't start.
enum StartError {
    /// The server's certificate isn't trusted: its host and fingerprint.
    Untrusted(String, Fingerprint),
    Failed(String),
}

impl From<nc_api::Error> for StartError {
    fn from(e: nc_api::Error) -> Self {
        Self::Failed(e.to_string())
    }
}

async fn start_login(typed: String) -> Result<LoginFlow, StartError> {
    let server = nc_api::client::normalize_server_url(&typed)?;
    let status = ServerStatus::fetch(&server).await.map_err(|e| {
        let host = server.host_str().unwrap_or_default();
        if e.is_certificate()
            && let Some(fp) = nc_api::refused_certificate(host)
        {
            return StartError::Untrusted(host.to_owned(), fp);
        }
        let hint = if typed.contains("://") {
            ""
        } else {
            " (https was assumed; for a plain-http test server, write http:// in front)"
        };
        StartError::Failed(format!("Can't reach {server}{hint}: {e}"))
    })?;
    status.check_available()?;
    Ok(LoginFlow::start(&server).await?)
}

/// Wait for the browser login, then add (or update) the account. Logging
/// in again (`expect`: the account's id) revokes the old app password, and
/// refuses a login as someone else.
async fn finish_login(
    engine: EngineHandle,
    flow: LoginFlow,
    expect: Option<String>,
    trusted: Option<Fingerprint>,
) -> Result<Account, String> {
    let done = flow
        .wait(Duration::from_secs(2), login::FLOW_LIFETIME)
        .await
        .map_err(|e| e.to_string())?;
    let (client, info) = Client::connect(&done.server, done.credentials.clone())
        .await
        .map_err(|e| e.to_string())?;
    let server = client.server().to_string();
    let existing = engine
        .config()
        .find_account(&server, &info.user.id)
        .cloned();
    if let Some(want) = expect
        && existing.as_ref().is_none_or(|a| a.id != want)
    {
        // Don't leave the new app password behind on the server.
        let _ = client.revoke_app_password().await;
        let wanted = engine
            .config()
            .account(&want)
            .map(|a| a.display_name.clone())
            .unwrap_or_default();
        return Err(format!(
            "That login is for {} ({}). Log in as {wanted} instead.",
            info.user.display_name, info.user.id
        ));
    }
    let previous = match &existing {
        Some(a) => engine.backend().client(a).await.ok(),
        None => None,
    };
    let mut account = existing.unwrap_or_else(|| Account {
        id: config::new_id(),
        server,
        login_name: String::new(),
        user_id: String::new(),
        display_name: String::new(),
        trusted_certificate: None,
        folders: Vec::new(),
    });
    if trusted.is_some() {
        account.trusted_certificate = trusted;
    }
    account.login_name = done.credentials.login_name.clone();
    account.user_id = info.user.id.clone();
    account.display_name = info.user.display_name.clone();
    let password = done.credentials.app_password.clone();
    engine
        .add_account(account.clone(), password.clone())
        .await
        .map_err(|e| e.to_string())?;
    if let Some(old) = previous
        && old.credentials().app_password != password
        && let Err(e) = old.revoke_app_password().await
    {
        tracing::warn!("could not revoke the previous app password: {e}");
    }
    Ok(account)
}

// ---- Helpers ---------------------------------------------------------------

fn default_local() -> PathBuf {
    #[allow(deprecated)]
    std::env::home_dir().unwrap_or_default().join("Nextcloud")
}

/// `/` for everything, else `/a/b`.
fn remote_path(typed: &str) -> String {
    let p = typed.trim().trim_matches('/');
    format!("/{p}")
}

/// Why `path` can be taken over without downloading, if it can.
fn adoptable(path: &Path) -> Option<&'static str> {
    if engine::adopt::find_official_journal(path).is_some() {
        return Some(
            "The official Nextcloud client synced this folder. BetterSync can take it over \
             without downloading anything again.",
        );
    }
    let has_files = std::fs::read_dir(path).is_ok_and(|mut d| {
        d.any(|e| e.is_ok_and(|e| !e.file_name().to_string_lossy().starts_with('.')))
    });
    has_files.then_some(
        "This folder has files already. BetterSync can match them with the server's by size \
         and date instead of downloading them again.",
    )
}

/// The official client's accounts: (server, user).
fn official_folders() -> Vec<(String, Option<String>)> {
    platform::official_config_candidates()
        .into_iter()
        .filter_map(|p| engine::official_config::load(&p).ok())
        .flat_map(|c| c.accounts)
        .map(|a| (a.url, a.user))
        .collect()
}

/// The official client's first folder for `account`: from its account
/// for the same server and user. One that doesn't say its user counts only
/// when it's the only one for that server: else it may be someone else's.
fn official_folder_for(account: &Account) -> Option<Official> {
    let on_server: Vec<_> = platform::official_config_candidates()
        .into_iter()
        .filter_map(|p| engine::official_config::load(&p).ok())
        .flat_map(|c| c.accounts)
        .filter(|a| same_server(&a.url, &account.server))
        .collect();
    let is_me = |u: &str| u == account.user_id || u == account.login_name;
    let mine = match on_server
        .iter()
        .find(|a| a.user.as_deref().is_some_and(is_me))
    {
        Some(a) => a,
        None => match on_server.as_slice() {
            [only] if only.user.is_none() => only,
            _ => return None,
        },
    };
    mine.folders
        .iter()
        .find(|f| !f.virtual_files)
        .map(|f| Official {
            local_path: f.local_path.clone(),
            remote_path: f.remote_path.clone(),
        })
}

fn same_server(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        nc_api::client::normalize_server_url(s)
            .map(|u| u.as_str().trim_end_matches('/').to_owned())
            .unwrap_or_default()
    };
    let (a, b) = (norm(a), norm(b));
    !a.is_empty() && a == b
}

// ---- Rendering ---------------------------------------------------------------

fn heading(title: &str, text: &str, cx: &App) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_lg().font_semibold().child(title.to_owned()))
        .child(
            div()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(text.to_owned()),
        )
}

fn label(text: &str) -> impl IntoElement {
    div().text_sm().font_semibold().child(text.to_owned())
}

impl Setup {
    fn server_step(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let busy = self.step == Step::Connecting;
        let title = if self.again.is_some() {
            "Log in again"
        } else {
            "Connect to your Nextcloud"
        };
        let text = match &self.again {
            Some(a) => format!(
                "The server no longer accepts BetterSync's password for {}. Log in again \
                 in your browser to keep syncing.",
                a.user
            ),
            None => "Type the address you use to open Nextcloud in the browser. You'll \
                     log in there; BetterSync never sees your password."
                .into(),
        };
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(heading(title, &text, cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(label("Server address"))
                    .child(
                        Input::new(&self.server)
                            .aria_label("Server address")
                            .disabled(busy || self.again.is_some()),
                    ),
            )
            .when_some(self.untrusted.clone(), |el, (_, fp)| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_3()
                        .rounded_md()
                        .bg(cx.theme().warning.opacity(0.15))
                        .child(div().text_sm().child(
                            "This computer doesn't trust the server's certificate. It may be \
                             self-signed. Its SHA-256 fingerprint is:",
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
                                Button::new("trust")
                                    .small()
                                    .label("Trust this certificate and log in…")
                                    .on_click(cx.listener(|s, _, window, cx| {
                                        s.trust_and_connect(window, cx);
                                    })),
                            ),
                        ),
                )
            })
            .child(
                div().flex().justify_end().child(
                    Button::new("connect")
                        .when(self.untrusted.is_none(), |b| b.primary())
                        .label(if busy { "Connecting…" } else { "Log in…" })
                        .disabled(busy)
                        .on_click(cx.listener(|s, _, window, cx| s.connect(window, cx))),
                ),
            )
            .into_any_element()
    }

    fn login_step(&self, url: &str, cx: &mut Context<Self>) -> gpui::AnyElement {
        let url = url.to_owned();
        let copy = url.clone();
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(heading(
                "Log in in your browser",
                "Your browser opened the server's login page. Log in there and grant access; \
                 this window continues by itself.",
                cx,
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(Icon::new(IconName::LoaderCircle).size_4())
                    .child("Waiting for the login…"),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("reopen")
                            .label("Open the page again")
                            .on_click(move |_, _, cx| app::open_url(&url, cx)),
                    )
                    .child(
                        Button::new("copy")
                            .ghost()
                            .label(if self.copied {
                                "Copied"
                            } else {
                                "Copy the link"
                            })
                            .on_click(cx.listener(move |s, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                                s.copied = true;
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("cancel")
                            .ghost()
                            .label("Back")
                            .on_click(cx.listener(|s, _, _, cx| s.cancel_login(cx))),
                    ),
            )
            .into_any_element()
    }

    fn folder_step(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let local = PathBuf::from(self.local.read(cx).value().trim());
        let why = adoptable(&local);
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(heading(
                "Where should your files go?",
                "BetterSync keeps this folder on your computer the same as your files on \
                 the server.",
                cx,
            ))
            .when_some(self.official.clone(), |el, o| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .bg(cx.theme().primary.opacity(0.1))
                        .child(Icon::new(IconName::Info).size_4())
                        .child(div().flex_1().text_sm().child(format!(
                            "The official Nextcloud client syncs {} here.",
                            o.local_path.display()
                        )))
                        .child(
                            Button::new("use-official")
                                .small()
                                .label("Use it")
                                .on_click(cx.listener(move |s, _, window, cx| {
                                    let (path, remote) =
                                        (o.local_path.display().to_string(), o.remote_path.clone());
                                    s.local.update(cx, |i, cx| i.set_value(path, window, cx));
                                    s.remote.update(cx, |i, cx| i.set_value(remote, window, cx));
                                    s.local_changed(cx);
                                })),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(label("Folder on this computer"))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(div().flex_1().child(
                                Input::new(&self.local).aria_label("Folder on this computer"),
                            ))
                            .child(Button::new("choose").label("Choose…").on_click(cx.listener(
                                |s, _, window, cx| {
                                    s.choose_local(window, cx);
                                },
                            ))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(label("Folder on the server"))
                    .child(Input::new(&self.remote).aria_label("Folder on the server"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("/ syncs all your files. A folder that isn't there is created."),
                    ),
            )
            .when_some(why, |el, why| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            Checkbox::new("adopt")
                                .checked(self.adopt)
                                .label("Take over the files already in this folder")
                                .on_click(cx.listener(|s, on: &bool, _, cx| {
                                    s.adopt = *on;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .pl(px(24.))
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(why),
                        ),
                )
            })
            .child(
                div().flex().justify_end().child(
                    Button::new("next")
                        .primary()
                        .label("Next")
                        .on_click(cx.listener(|s, _, _, cx| s.go_to_choose(cx))),
                ),
            )
            .into_any_element()
    }

    fn choose_step(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let adding = self.step == Step::Adding;
        div()
            .flex()
            .flex_col()
            .gap_4()
            .size_full()
            .child(heading(
                "What should sync?",
                "Everything is checked. Uncheck folders you don't need on this computer; \
                 you can change this later in Settings.",
                cx,
            ))
            .children(
                self.tree
                    .clone()
                    .map(|t| div().flex_1().min_h(px(200.)).child(t)),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("back")
                            .ghost()
                            .label("Back")
                            .disabled(adding)
                            .on_click(cx.listener(|s, _, _, cx| {
                                s.step = Step::Folder;
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("start")
                            .primary()
                            .label(if adding {
                                "Starting…"
                            } else {
                                "Start syncing"
                            })
                            .disabled(adding)
                            .on_click(cx.listener(|s, _, _, cx| s.add(cx))),
                    ),
            )
            .into_any_element()
    }

    fn done_step(&self, folder: Option<PathBuf>, cx: &mut Context<Self>) -> gpui::AnyElement {
        let text = match &folder {
            Some(f) => format!(
                "BetterSync is syncing {}. The cloud in the menu bar shows how it's going; \
                 click it for details.",
                f.display()
            ),
            None => "You're logged in again; syncing continues.".into(),
        };
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::CircleCheck)
                            .text_color(cx.theme().success)
                            .size_6(),
                    )
                    .child(div().text_lg().font_semibold().child("All set")),
            )
            .child(div().text_sm().child(text))
            .when_some(self.autostart, |el, on| {
                el.child(
                    Checkbox::new("autostart")
                        .checked(on)
                        .label("Start BetterSync when I log in")
                        .on_click(cx.listener(|s, on: &bool, _, cx| {
                            let result = platform::autostart::this_app()
                                .and_then(|exe| platform::autostart::set_enabled(*on, &exe));
                            match result {
                                Ok(()) => s.autostart = Some(*on),
                                Err(e) => s.error = Some(format!("Start at login: {e}")),
                            }
                            cx.notify();
                        })),
                )
            })
            .child(
                div()
                    .flex()
                    .gap_2()
                    .justify_end()
                    .when_some(folder, |el, f| {
                        el.child(
                            Button::new("open-folder")
                                .label("Open the folder")
                                .on_click(move |_, _, cx| app::open_path(&f, cx)),
                        )
                    })
                    .child(
                        Button::new("close")
                            .primary()
                            .label("Done")
                            .on_click(|_, _, cx| app::close(Kind::Setup, cx)),
                    ),
            )
            .into_any_element()
    }
}

impl Render for Setup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(o) = self.pending_official.take() {
            let (path, remote) = (o.local_path.display().to_string(), o.remote_path);
            self.local.update(cx, |i, cx| i.set_value(path, window, cx));
            self.remote
                .update(cx, |i, cx| i.set_value(remote, window, cx));
            self.adopt = adoptable(&o.local_path).is_some();
        }
        // The folder choice fills the window (its tree scrolls); the other
        // steps scroll when they don't fit.
        let scrolling = |el: gpui::AnyElement| {
            div()
                .id("setup-step")
                .size_full()
                .overflow_y_scroll()
                .child(el)
                .into_any_element()
        };
        let body = match self.step.clone() {
            Step::Server | Step::Connecting => scrolling(self.server_step(cx)),
            Step::Login { url } => scrolling(self.login_step(&url, cx)),
            Step::Folder => scrolling(self.folder_step(cx)),
            Step::Choose | Step::Adding => self.choose_step(cx),
            Step::Done { folder } => scrolling(self.done_step(folder, cx)),
        };
        let error: Option<SharedString> = self.error.clone().map(Into::into);
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_4()
            .p_6()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(div().flex_1().min_h_0().child(body))
            .when_some(error, |el, e| {
                el.child(
                    div()
                        .flex()
                        .items_start()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .bg(cx.theme().danger.opacity(0.12))
                        .child(
                            Icon::new(IconName::CircleX)
                                .text_color(cx.theme().danger)
                                .size_4(),
                        )
                        .child(
                            div()
                                .id("setup-error")
                                .flex_1()
                                .min_w_0()
                                .max_h(px(120.))
                                .overflow_y_scroll()
                                .text_sm()
                                .child(e),
                        ),
                )
            })
    }
}
