//! The commands that talk to a server.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, anyhow, bail};
use bytes::Bytes;
use engine::config::{self, Account, Config, ConfigError};
use engine::local_folder::FolderLock;
use nc_api::dav::PutOptions;
use nc_api::login::{self, LoginFlow};
use nc_api::push::PushListener;
use nc_api::upload::{BULK_MAX_FILE_SIZE, BULK_MAX_FILES, BulkFile, FinishOptions};
use nc_api::{Checksum, Client, Credentials, Entry, PushEvent, RetryPolicy, ServerStatus};
use sha1::{Digest, Sha1};

use crate::{Command, Ctx, format};

pub(crate) async fn run(ctx: &Ctx, command: Command, out: &mut impl Write) -> anyhow::Result<()> {
    // Commands that change a sync folder hold its lock until they end.
    let _lock = match &command {
        Command::Daemon { local, .. }
        | Command::Sync { local, .. }
        | Command::Exclude { local, .. }
        | Command::Include { local, .. }
        | Command::Resolve { local, .. }
        | Command::Adopt { local, .. } => Some(lock_folder(ctx, local)?),
        _ => None,
    };
    match command {
        Command::Login {
            server,
            user,
            no_browser,
            trust_certificate,
        } => {
            login(
                ctx,
                &server,
                user.as_deref(),
                no_browser,
                trust_certificate,
                out,
            )
            .await
        }
        Command::Logout => logout(ctx, out).await,
        Command::Info => info(ctx, out).await,
        Command::Ls { path, long } => ls(&client(ctx).await?, &path, long, out).await,
        Command::Stat { path } => stat(&client(ctx).await?, &path, out).await,
        Command::Get { remote, local } => get(&client(ctx).await?, &remote, local, out).await,
        Command::Put { args, chunk_size } => put(&client(ctx).await?, &args, chunk_size, out).await,
        Command::Mkdir { path } => {
            client(ctx).await?.mkcol(&path).await?;
            Ok(())
        }
        Command::Rm { path } => {
            client(ctx).await?.delete(&path, None).await?;
            Ok(())
        }
        Command::Mv { from, to } => {
            client(ctx)
                .await?
                .move_item(&from, &to, false, None)
                .await?;
            Ok(())
        }
        Command::Watch => watch(&client(ctx).await?, out).await,
        Command::Daemon {
            local,
            remote,
            exclude,
            yes,
            new_folder_limit,
        } => {
            crate::daemon::run(
                ctx,
                crate::daemon::DaemonArgs {
                    local,
                    remote,
                    exclude,
                    yes,
                    new_folder_limit: crate::sync::folder_limit(new_folder_limit),
                },
                out,
            )
            .await
        }
        Command::Sync {
            local,
            remote,
            exclude,
            yes,
            dry_run,
            retry_now,
            new_folder_limit,
        } => {
            crate::sync::run(
                ctx,
                crate::sync::SyncArgs {
                    local,
                    remote,
                    exclude,
                    yes,
                    dry_run,
                    retry_now,
                    new_folder_limit: crate::sync::folder_limit(new_folder_limit),
                },
                out,
            )
            .await
        }
        Command::Folders {
            local,
            remote,
            path,
        } => crate::selective::folders(ctx, &local, &remote, &path, out).await,
        Command::Exclude {
            local,
            remote,
            path,
            keep_local,
            trash_local,
        } => {
            crate::selective::exclude(ctx, &local, &remote, &path, keep_local, trash_local, out)
                .await
        }
        Command::Include {
            local,
            remote,
            path,
        } => crate::selective::include(ctx, &local, &remote, &path, out).await,
        Command::Conflicts { local, remote } => crate::conflicts::list(ctx, &local, &remote, out),
        Command::Resolve {
            local,
            remote,
            path,
            keep,
            exclude,
        } => {
            crate::conflicts::resolve(
                ctx,
                &local,
                &remote,
                &path,
                keep.into(),
                exclude.as_deref(),
                out,
            )
            .await
        }
        Command::Adopt {
            local,
            remote,
            journal,
            no_journal,
            exclude,
            yes,
            dry_run,
        } => {
            crate::adopt::adopt(
                ctx,
                crate::adopt::AdoptArgs {
                    local,
                    remote,
                    journal,
                    no_journal,
                    exclude,
                    yes,
                    dry_run,
                },
                out,
            )
            .await
        }
        Command::Accounts
        | Command::Paths
        | Command::Version
        | Command::Licenses
        | Command::Scan { .. }
        | Command::Official { .. } => {
            unreachable!("handled in main")
        }
    }
}

pub(crate) fn load_config(ctx: &Ctx) -> anyhow::Result<Config> {
    Ok(Config::load(&ctx.dirs.config_file())?)
}

/// Change the config as it is on disk now: the app may have changed it
/// since this command read it.
fn update_config(ctx: &Ctx, f: impl FnOnce(&mut Config)) -> anyhow::Result<()> {
    Config::update(&ctx.dirs.config_file(), |c| {
        f(c);
        Ok::<_, ConfigError>(())
    })?;
    Ok(())
}

/// The lock that keeps the app and other `bsync` commands from syncing
/// `local` while this command does.
pub(crate) fn lock_folder(ctx: &Ctx, local: &Path) -> anyhow::Result<FolderLock> {
    FolderLock::try_acquire(&ctx.dirs.data, local)
        .with_context(|| format!("locking {}", local.display()))?
        .ok_or_else(|| {
            anyhow!(
                "another BetterSync process is syncing {} (the app, or another `bsync` \
                 command); try again when it is done",
                local.display()
            )
        })
}

/// The account selected with `--account`, or the only one there is.
pub(crate) fn pick_account(ctx: &Ctx, cfg: &Config) -> anyhow::Result<Account> {
    match (&ctx.account, cfg.accounts.as_slice()) {
        (Some(id), _) => cfg
            .account(id)
            .cloned()
            .ok_or_else(|| anyhow!("no account with id {id}; see `bsync accounts`")),
        (None, []) => bail!("not logged in; run `bsync login <server>` first"),
        (None, [only]) => Ok(only.clone()),
        (None, _) => bail!(
            "several accounts are configured; choose one with --account (see `bsync accounts`)"
        ),
    }
}

/// Run a blocking keychain call off the async threads.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> anyhow::Result<T> {
    Ok(tokio::task::spawn_blocking(f).await?)
}

async fn client(ctx: &Ctx) -> anyhow::Result<Client> {
    let account = pick_account(ctx, &load_config(ctx)?)?;
    client_for(ctx, &account).await
}

pub(crate) async fn client_for(ctx: &Ctx, account: &Account) -> anyhow::Result<Client> {
    let secrets = ctx.secrets.clone();
    let id = account.id.clone();
    let password = blocking(move || secrets.get(&id)).await??.ok_or_else(|| {
        anyhow!(
            "no app password stored for {}; log in again",
            account.login_name
        )
    })?;
    let server = nc_api::Url::parse(&account.server).context("server address in config")?;
    account.trust_certificate();
    Ok(Client::new(
        &server,
        Credentials {
            login_name: account.login_name.clone(),
            app_password: password,
        },
        &account.user_id,
    )?)
}

async fn login(
    ctx: &Ctx,
    server: &str,
    user: Option<&str>,
    no_browser: bool,
    trust: Option<nc_api::Fingerprint>,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let typed_scheme = server.contains("://");
    let server = nc_api::client::normalize_server_url(server)?;
    let host = server.host_str().unwrap_or_default().to_owned();
    // Certificates trusted before (logging in again), and the one given.
    for account in &load_config(ctx)?.accounts {
        account.trust_certificate();
    }
    if let Some(fp) = trust {
        nc_api::trust_certificate(&host, fp);
    }
    let contacting = || {
        let hint = if typed_scheme {
            ""
        } else {
            " (https was assumed; for a plain-http test server, write http:// in front)"
        };
        format!("contacting {server}{hint}")
    };
    let mut trusted = trust;
    let status = match ServerStatus::fetch(&server).await {
        Err(e) if e.is_certificate() => {
            let Some(fp) = nc_api::refused_certificate(&host) else {
                return Err(e).with_context(contacting);
            };
            if trust.is_some() {
                bail!(
                    "{server} presented another certificate than the one given; its SHA-256 \
                     fingerprint is {fp}"
                );
            }
            ask_to_trust(&server, fp)?;
            nc_api::trust_certificate(&host, fp);
            trusted = Some(fp);
            ServerStatus::fetch(&server)
                .await
                .with_context(contacting)?
        }
        r => r.with_context(contacting)?,
    };
    status.check_available()?;

    let (server, creds) = match user {
        Some(user) => {
            let password = read_password(user)?;
            let creds = login::app_password_from_password(&server, user, &password).await?;
            (server, creds)
        }
        None => {
            let flow = LoginFlow::start(&server).await?;
            writeln!(out, "Log in with your browser:\n\n  {}\n", flow.login_url)?;
            if !no_browser && open::that_detached(flow.login_url.as_str()).is_err() {
                writeln!(
                    out,
                    "(Could not open a browser; open the address yourself.)"
                )?;
            }
            writeln!(out, "Waiting for the login to finish…")?;
            out.flush()?;
            let done = flow
                .wait(Duration::from_secs(2), login::FLOW_LIFETIME)
                .await?;
            (done.server, done.credentials)
        }
    };

    let (client, info) = Client::connect(&server, creds.clone()).await?;
    let server_str = client.server().to_string();
    let cfg = load_config(ctx)?;
    let mut account = cfg
        .find_account(&server_str, &info.user.id)
        .cloned()
        .unwrap_or_else(|| Account {
            id: config::new_id(),
            server: server_str.clone(),
            login_name: String::new(),
            user_id: String::new(),
            display_name: String::new(),
            trusted_certificate: None,
            folders: Vec::new(),
        });
    let previous = if account.login_name.is_empty() {
        None
    } else {
        client_for(ctx, &account).await.ok()
    };
    account.login_name = creds.login_name.clone();
    account.user_id = info.user.id.clone();
    if trusted.is_some() {
        account.trusted_certificate = trusted;
    }
    account.display_name = info.user.display_name.clone();

    let (secrets, id, pw) = (
        ctx.secrets.clone(),
        account.id.clone(),
        creds.app_password.clone(),
    );
    blocking(move || secrets.set(&id, &pw)).await??;
    update_config(ctx, |cfg| {
        let mut account = account.clone();
        // The folders as they are now (the app may have added one).
        if let Some(now) = cfg.account(&account.id) {
            account.folders = now.folders.clone();
        }
        cfg.upsert_account(account);
    })?;

    // Logging in again replaces the old app password; revoke it on the server.
    if let Some(old) = previous
        && old.credentials().app_password != creds.app_password
        && let Err(err) = old.revoke_app_password().await
    {
        tracing::warn!(%err, "could not revoke the previous app password");
    }

    writeln!(
        out,
        "Logged in to {server_str} as {} ({}), Nextcloud {}.",
        info.user.display_name, info.user.id, info.capabilities.version.string
    )?;
    writeln!(out, "Account id: {}", account.id)?;
    Ok(())
}

/// Show the refused certificate `fp` of `server` and ask whether to trust
/// it; an error if not.
fn ask_to_trust(server: &nc_api::Url, fp: nc_api::Fingerprint) -> anyhow::Result<()> {
    let mut err = std::io::stderr().lock();
    writeln!(
        err,
        "This computer doesn't trust the certificate of {server} (it may be \
         self-signed).\nIts SHA-256 fingerprint is:\n\n  {fp}\n\nTrust it only if it's \
         the same as the server's own certificate, which on the server shows:\n\n  \
         openssl x509 -in CERTIFICATE.pem -noout -fingerprint -sha256\n"
    )?;
    if !std::io::stdin().is_terminal() {
        bail!(
            "the server's certificate isn't trusted; to trust it, log in with --trust-certificate {fp}"
        );
    }
    write!(err, "Trust this certificate? [y/N] ")?;
    err.flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    if !matches!(line.trim(), "y" | "Y" | "yes") {
        bail!("the server's certificate isn't trusted; not logged in");
    }
    Ok(())
}

fn read_password(user: &str) -> anyhow::Result<String> {
    if std::io::stdin().is_terminal() {
        Ok(rpassword::prompt_password(format!(
            "Password for {user}: "
        ))?)
    } else {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let pw = line.trim_end_matches(['\r', '\n']).to_owned();
        if pw.is_empty() {
            bail!("no password on stdin");
        }
        Ok(pw)
    }
}

async fn logout(ctx: &Ctx, out: &mut impl Write) -> anyhow::Result<()> {
    let account = pick_account(ctx, &load_config(ctx)?)?;
    match client_for(ctx, &account).await {
        Ok(client) => {
            if let Err(err) = client.revoke_app_password().await {
                writeln!(
                    out,
                    "Warning: could not revoke the app password on the server: {err}"
                )?;
            }
        }
        Err(err) => writeln!(out, "Warning: {err:#}")?,
    }
    let (secrets, id) = (ctx.secrets.clone(), account.id.clone());
    blocking(move || secrets.delete(&id)).await??;
    update_config(ctx, |cfg| {
        cfg.remove_account(&account.id);
    })?;
    writeln!(
        out,
        "Logged out {} from {}.",
        account.user_id, account.server
    )?;
    Ok(())
}

pub(crate) fn accounts(ctx: &Ctx, out: &mut impl Write) -> anyhow::Result<()> {
    let cfg = load_config(ctx)?;
    if cfg.accounts.is_empty() {
        writeln!(out, "No accounts. Run `bsync login <server>`.")?;
    }
    for a in &cfg.accounts {
        writeln!(out, "{}  {} on {}", a.id, a.user_id, a.server)?;
    }
    Ok(())
}

async fn info(ctx: &Ctx, out: &mut impl Write) -> anyhow::Result<()> {
    let client = client(ctx).await?;
    let caps = client.capabilities().await?;
    let user = client.user_info().await?;
    writeln!(out, "Server:     {}", client.server())?;
    writeln!(out, "Nextcloud:  {}", caps.version.string)?;
    writeln!(out, "User:       {} ({})", user.display_name, user.id)?;
    let used = user.quota.used.map_or("?".into(), format::size);
    let total = user.quota.total.map_or("unlimited".into(), format::size);
    writeln!(out, "Storage:    {used} used of {total}")?;
    writeln!(
        out,
        "Uploads:    chunking {}, bulk upload {}",
        caps.chunking.as_deref().unwrap_or("no"),
        caps.bulk_upload.as_deref().unwrap_or("no")
    )?;
    match &caps.notify_push {
        Some(p) => writeln!(out, "Push:       {}", p.websocket)?,
        None => writeln!(out, "Push:       not available (changes are polled)")?,
    }
    Ok(())
}

async fn ls(client: &Client, path: &str, long: bool, out: &mut impl Write) -> anyhow::Result<()> {
    let (me, mut children) = client.list(path).await?;
    if !me.is_dir() {
        children = vec![me];
    }
    children.sort_by(|a, b| a.name().cmp(b.name()));
    for e in &children {
        let name = if e.is_dir() {
            format!("{}/", e.name())
        } else {
            e.name().to_owned()
        };
        if long {
            writeln!(
                out,
                "{} {:>10}  {}  {:<8} {name}",
                if e.is_dir() { 'd' } else { '-' },
                format::size(e.size),
                e.mtime.map_or_else(|| "-".repeat(16), format::time),
                e.permissions.0,
            )?;
        } else {
            writeln!(out, "{name}")?;
        }
    }
    Ok(())
}

async fn stat(client: &Client, path: &str, out: &mut impl Write) -> anyhow::Result<()> {
    let e: Entry = client.stat(path).await?;
    writeln!(out, "path:        /{}", e.path)?;
    writeln!(out, "kind:        {:?}", e.kind)?;
    writeln!(out, "size:        {} ({})", e.size, format::size(e.size))?;
    writeln!(
        out,
        "modified:    {}",
        e.mtime.map_or("-".into(), format::time)
    )?;
    writeln!(out, "etag:        {}", e.etag)?;
    writeln!(out, "file id:     {}", e.file_id.as_deref().unwrap_or("-"))?;
    writeln!(out, "permissions: {}", e.permissions.0)?;
    if let Some(t) = &e.content_type {
        writeln!(out, "type:        {t}")?;
    }
    for c in &e.checksums {
        writeln!(out, "checksum:    {c}")?;
    }
    if let Some(l) = &e.lock {
        writeln!(
            out,
            "locked by:   {} ({:?})",
            l.owner_display_name.as_deref().unwrap_or(&l.owner),
            l.owner_type
        )?;
    }
    if e.is_encrypted {
        writeln!(out, "encrypted:   yes")?;
    }
    Ok(())
}

async fn get(
    client: &Client,
    remote: &str,
    local: Option<PathBuf>,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let name = remote
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    if name.is_empty() {
        bail!("give a remote file, not the root");
    }
    let target = match local {
        Some(p) if p.is_dir() => p.join(name),
        Some(p) => p,
        None => PathBuf::from(name),
    };
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let part = dir.join(format!(".{name}.bsync-part"));

    let dl = client.get(remote, None).await?;
    let mtime = dl.mtime;
    let mut file = tokio::fs::File::create(&part).await?;
    let written = match dl.write_to(&mut file).await {
        Ok(n) => n,
        Err(err) => {
            drop(file);
            let _ = tokio::fs::remove_file(&part).await;
            return Err(err.into());
        }
    };
    file.sync_all().await?;
    let file = file.into_std().await;
    if let Some(m) = mtime {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(u64::try_from(m).unwrap_or(0));
        file.set_modified(t)?;
    }
    drop(file);
    tokio::fs::rename(&part, &target).await?;
    writeln!(out, "{} ({})", target.display(), format::size(written))?;
    Ok(())
}

struct LocalFile {
    path: PathBuf,
    dest: String,
    len: u64,
    mtime: Option<i64>,
}

async fn put(
    client: &Client,
    args: &[String],
    chunk_mib: u64,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let bulk = args.len() > 2
        && client
            .capabilities()
            .await
            .context("reading server capabilities")?
            .supports_bulk_upload();
    upload(client, args, chunk_mib, bulk, out).await
}

/// `put`, with bulk upload for small files when `bulk` (more than one file,
/// and the server supports it). Every file is tried; any that failed make
/// it an error, so `bsync put … && rm …` never removes a file that isn't on
/// the server.
async fn upload(
    client: &Client,
    args: &[String],
    chunk_mib: u64,
    bulk: bool,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let (remote, locals) = args.split_last().expect("clap requires two or more");
    let into_dir = locals.len() > 1
        || remote.ends_with('/')
        || client.stat(remote).await.is_ok_and(|e| e.is_dir());

    let mut files = Vec::new();
    for l in locals {
        let path = PathBuf::from(l);
        let meta = std::fs::metadata(&path).with_context(|| format!("reading {l}"))?;
        if !meta.is_file() {
            bail!("{l} is not a regular file (directories sync in a later version)");
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| anyhow!("{l}: file name is not valid UTF-8"))?;
        let dest = if into_dir {
            format!("{}/{name}", remote.trim_end_matches('/'))
        } else {
            remote.clone()
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_secs()).ok());
        files.push(LocalFile {
            path,
            dest,
            len: meta.len(),
            mtime,
        });
    }

    let chunk_size = chunk_mib.max(1) * 1024 * 1024;
    let (small, rest): (Vec<_>, Vec<_>) = files
        .into_iter()
        .partition(|f| bulk && f.len <= BULK_MAX_FILE_SIZE && locals.len() > 1);

    let mut failed = 0usize;
    for batch in small.chunks(BULK_MAX_FILES) {
        let mut items = Vec::with_capacity(batch.len());
        for f in batch {
            items.push(BulkFile {
                path: f.dest.clone(),
                mtime: f.mtime,
                data: Bytes::from(tokio::fs::read(&f.path).await?),
            });
        }
        for o in client.bulk_upload(&items).await? {
            match o.result {
                Ok(_) => writeln!(out, "/{}", o.path)?,
                Err(msg) => {
                    failed += 1;
                    writeln!(out, "/{}: FAILED: {msg}", o.path)?;
                }
            }
        }
    }

    for f in rest {
        let sent = if f.len > chunk_size {
            put_chunked(client, &f, chunk_size).await
        } else {
            put_one(client, &f).await
        };
        let shown = nc_api::client::normalize_path(&f.dest);
        match sent {
            Ok(()) => writeln!(out, "/{shown} ({})", format::size(f.len))?,
            Err(e) if locals.len() == 1 => return Err(e),
            Err(e) => {
                failed += 1;
                writeln!(out, "/{shown}: FAILED: {e:#}")?;
            }
        }
    }
    if failed > 0 {
        bail!(
            "{failed} of {} file(s) failed to upload; see above",
            locals.len()
        );
    }
    Ok(())
}

async fn put_one(client: &Client, f: &LocalFile) -> anyhow::Result<()> {
    let data = Bytes::from(tokio::fs::read(&f.path).await?);
    let opts = PutOptions {
        mtime: f.mtime,
        checksum: Some(Checksum::new("SHA1", &Sha1::digest(&data))),
        ..Default::default()
    };
    client.put(&f.dest, data, &opts).await?;
    Ok(())
}

async fn put_chunked(client: &Client, f: &LocalFile, chunk_size: u64) -> anyhow::Result<()> {
    let checksum = sha1_file(&f.path).await?;
    let upload = client.chunked_upload(&f.dest, f.len, chunk_size).await?;
    let show = std::io::stderr().is_terminal();
    let total = f.len;
    let result = upload
        .send_file(&f.path, &[], RetryPolicy::default(), |done| {
            if show {
                let pct = done.saturating_mul(100) / total.max(1);
                let _ = write!(std::io::stderr(), "\r{pct:>3}% of {}", format::size(total));
            }
        })
        .await;
    if show {
        let _ = writeln!(std::io::stderr());
    }
    if let Err(err) = result {
        let _ = upload.abort().await;
        return Err(err.into());
    }
    upload
        .finish(&FinishOptions {
            mtime: f.mtime,
            checksum: Some(checksum),
            if_match: None,
            create_only: false,
        })
        .await?;
    Ok(())
}

async fn sha1_file(path: &Path) -> anyhow::Result<Checksum> {
    use tokio::io::AsyncReadExt;
    let mut f = tokio::fs::File::open(path).await?;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(Checksum::new("SHA1", &hasher.finalize()))
}

async fn watch(client: &Client, out: &mut impl Write) -> anyhow::Result<()> {
    let caps = client.capabilities().await?;
    let endpoint = caps
        .notify_push
        .ok_or_else(|| {
            anyhow!("this server has no notify_push; BetterSync will poll for changes instead")
        })?
        .websocket;
    writeln!(out, "Listening on {endpoint} (Ctrl-C to stop)")?;
    out.flush()?;
    let mut push = PushListener::start(endpoint, client.credentials().clone());
    while let Some(event) = push.next().await {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
            .unwrap_or(0);
        let what = match event {
            PushEvent::Connected => "connected".to_owned(),
            PushEvent::Disconnected { reason } => format!("disconnected: {reason}"),
            PushEvent::FilesChanged {
                file_ids: Some(ids),
            } => format!("files changed: {ids:?}"),
            PushEvent::FilesChanged { file_ids: None } => "files changed".to_owned(),
            PushEvent::Activity => "activity".to_owned(),
            PushEvent::Notification => "notification".to_owned(),
            other => format!("{other:?}"),
        };
        writeln!(out, "{} UTC  {what}", format::time(now))?;
        out.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::upload;

    async fn bulk_server(answer: serde_json::Value) -> (MockServer, nc_api::Client) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/remote.php/dav/bulk"))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(&server)
            .await;
        let url = nc_api::Url::parse(&server.uri()).unwrap();
        let creds = nc_api::Credentials {
            login_name: "alice".into(),
            app_password: "secret".into(),
        };
        let client = nc_api::Client::new(&url, creds, "alice").unwrap();
        (server, client)
    }

    async fn put_two(answer: serde_json::Value) -> (anyhow::Result<()>, String) {
        let (_server, client) = bulk_server(answer).await;
        let tmp = tempfile::tempdir().unwrap();
        let mut args = Vec::new();
        for name in ["a.txt", "b.txt"] {
            let file = tmp.path().join(name);
            std::fs::write(&file, name).unwrap();
            args.push(file.display().to_string());
        }
        args.push("Archive/".into());
        let mut out = Vec::new();
        let result = upload(&client, &args, 10, true, &mut out).await;
        (result, String::from_utf8(out).unwrap())
    }

    #[tokio::test]
    async fn a_file_the_bulk_upload_refused_fails_the_command() {
        let (result, out) = put_two(serde_json::json!({
            "/Archive/a.txt": {"error": false, "etag": "\"e1\"", "fileid": "00000001oc"},
            "/Archive/b.txt": {"error": true, "message": "Parent folder doesn't exist"},
        }))
        .await;
        let err = result.unwrap_err();
        assert!(err.to_string().contains("1 of 2"), "{err}");
        assert!(out.contains("/Archive/b.txt: FAILED"), "{out}");

        let (result, out) = put_two(serde_json::json!({
            "/Archive/a.txt": {"error": false, "etag": "\"e1\"", "fileid": "00000001oc"},
            "/Archive/b.txt": {"error": false, "etag": "\"e2\"", "fileid": "00000002oc"},
        }))
        .await;
        result.unwrap();
        assert!(!out.contains("FAILED"), "{out}");
    }
}
