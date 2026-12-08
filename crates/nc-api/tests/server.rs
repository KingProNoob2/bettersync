//! Integration tests against the docker test server (`docker/compose.yml`).
//!
//! ```sh
//! docker compose -f docker/compose.yml up -d --wait
//! BETTERSYNC_TEST_SERVER=http://localhost:8080 cargo test -p nc-api --test server
//! ```
//!
//! Without `BETTERSYNC_TEST_SERVER` every test returns early, so plain
//! `cargo test` works without a server. `BETTERSYNC_TEST_BIG_MB` sets the
//! size of the interrupted chunked upload (default 48 MiB; the Phase 1 exit
//! criterion is a run with 2048).

#![allow(clippy::print_stderr)] // progress notes for long-running tests

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use nc_api::dav::PutOptions;
use nc_api::login::{self, LoginFlow};
use nc_api::upload::{BulkFile, FinishOptions};
use nc_api::{
    Checksum, Client, Credentials, Depth, ErrorClass, MIN_SERVER_MAJOR, PushEvent, PushListener,
    RetryPolicy, ServerStatus, Url,
};
use sha1::{Digest, Sha1};
use tokio::io::AsyncWriteExt;

// Throwaway credentials of the local test server, see docker/README.md.
const USER: &str = "alice";
const PASSWORD: &str = "bettersync-alice-dev";

fn server() -> Option<Url> {
    let url = std::env::var("BETTERSYNC_TEST_SERVER").ok()?;
    Some(nc_api::client::normalize_server_url(&url).expect("BETTERSYNC_TEST_SERVER is a URL"))
}

macro_rules! server_or_skip {
    () => {
        match server() {
            Some(s) => s,
            None => {
                eprintln!("BETTERSYNC_TEST_SERVER not set; skipping");
                return;
            }
        }
    };
}

/// A logged-in client with its own app password, and a fresh scratch
/// directory that is removed again by [`Fixture::cleanup`].
struct Fixture {
    client: Client,
    dir: String,
}

impl Fixture {
    async fn new(server: &Url) -> Self {
        let creds = login::app_password_from_password(server, USER, PASSWORD)
            .await
            .expect("app password");
        let (client, _) = Client::connect(server, creds).await.expect("connect");
        let dir = format!("bsync-test-{:016x}", fastrand::u64(..));
        client.mkcol(&dir).await.expect("mkcol scratch dir");
        Self { client, dir }
    }

    fn path(&self, name: &str) -> String {
        format!("{}/{name}", self.dir)
    }

    async fn cleanup(self) {
        self.client
            .delete(&self.dir, None)
            .await
            .expect("delete scratch dir");
        self.client
            .revoke_app_password()
            .await
            .expect("revoke app password");
    }
}

fn sha1_checksum(data: &[u8]) -> Checksum {
    Checksum::new("SHA1", &Sha1::digest(data))
}

#[tokio::test]
async fn connect_reports_server_and_user() {
    let server = server_or_skip!();
    let status = ServerStatus::fetch(&server).await.unwrap();
    status.check_available().unwrap();

    let creds = login::app_password_from_password(&server, USER, PASSWORD)
        .await
        .unwrap();
    assert_ne!(creds.app_password, PASSWORD);
    let (client, info) = Client::connect(&server, creds).await.unwrap();
    assert_eq!(client.user_id(), USER);
    assert_eq!(info.user.id, USER);
    assert_eq!(info.user.display_name, "Alice");
    let caps = &info.capabilities;
    assert!(caps.version.major >= MIN_SERVER_MAJOR, "{:?}", caps.version);
    assert_eq!(caps.chunking.as_deref(), Some("1.0"));
    assert!(caps.supports_bulk_upload());
    assert!(
        caps.notify_push.is_some(),
        "notify_push missing from capabilities"
    );
    assert!(
        caps.forbidden_filename_extensions
            .iter()
            .any(|e| e == ".part")
    );

    client.revoke_app_password().await.unwrap();
    let err = client.capabilities().await.unwrap_err();
    assert_eq!(err.class(), ErrorClass::Auth, "{err}");
}

#[tokio::test]
async fn wrong_password_is_an_auth_error() {
    let server = server_or_skip!();
    let creds = Credentials {
        login_name: USER.into(),
        app_password: "not-the-password".into(),
    };
    let err = Client::connect(&server, creds).await.unwrap_err();
    assert_eq!(err.class(), ErrorClass::Auth, "{err}");
    assert_eq!(err.status(), Some(401));
}

/// Do the user's part of Login Flow v2 without a browser: open the login
/// page in a cookie session and use the "log in with an app password"
/// form, like a user pasting an app password would.
async fn complete_flow_as_user(flow_url: &Url, user: &str, app_password: &str) {
    // reqwest is built without a default TLS provider (nc-api brings its
    // own config); this plain client needs one installed.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let http = reqwest::Client::builder()
        .cookie_store(true)
        .build()
        .unwrap();
    let page = http.get(flow_url.clone()).send().await.unwrap();
    let page_url = page.url().clone();
    let html = page.text().await.unwrap();

    let attr = |marker: &str| -> String {
        let start = html
            .find(marker)
            .unwrap_or_else(|| panic!("{marker} not in login page"))
            + marker.len();
        html[start..].split('"').next().unwrap().to_owned()
    };
    let request_token = attr("data-requesttoken=\"");
    let state_json = {
        use base64::Engine as _;
        let b64 = attr("id=\"initial-state-core-loginFlowAuth\" value=\"");
        let raw = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&raw).unwrap()
    };
    let state_token = state_json["stateToken"]
        .as_str()
        .expect("stateToken")
        .to_owned();

    let resp = http
        .post(page_url.join("/index.php/login/v2/apptoken").unwrap())
        .header("requesttoken", &request_token)
        .form(&[
            ("stateToken", state_token.as_str()),
            ("user", user),
            ("password", app_password),
        ])
        .send()
        .await
        .unwrap();
    assert!(
        resp.status().is_success(),
        "apptoken login: HTTP {}",
        resp.status()
    );
}

#[tokio::test]
async fn login_flow_v2() {
    let server = server_or_skip!();
    let flow = LoginFlow::start(&server).await.unwrap();
    assert_eq!(flow.login_url.host_str(), server.host_str());
    assert!(
        flow.poll().await.unwrap().is_none(),
        "flow done before login"
    );

    let helper = login::app_password_from_password(&server, USER, PASSWORD)
        .await
        .unwrap();
    complete_flow_as_user(&flow.login_url, USER, &helper.app_password).await;

    let done = flow
        .wait(Duration::from_millis(200), Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(done.server, server);
    assert_eq!(done.credentials.login_name, USER);
    // The app-password login hands the pasted app password back to the
    // client (a browser login would mint a new one).
    assert_eq!(done.credentials.app_password, helper.app_password);

    let (client, info) = Client::connect(&done.server, done.credentials)
        .await
        .unwrap();
    assert_eq!(info.user.id, USER);
    client.revoke_app_password().await.unwrap();
}

#[tokio::test]
async fn propfind_lists_seeded_tree() {
    let server = server_or_skip!();
    let fx = Fixture::new(&server).await;
    let (root, children) = fx.client.list("").await.unwrap();
    assert_eq!(root.path, "");
    assert!(root.is_dir());
    assert!(!root.etag.is_empty());
    let names: Vec<_> = children.iter().map(|e| e.path.as_str()).collect();
    for want in [
        "Documents",
        "Photos",
        "Nested",
        "Unicode",
        "Spaces and (parens)",
    ] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }

    let (_, unicode) = fx.client.list("/Unicode/").await.unwrap();
    let mut names: Vec<_> = unicode.iter().map(|e| e.name()).collect();
    names.sort_unstable();
    assert_eq!(names, ["Žluťoučký kůň.txt", "📁 emoji.txt"]);

    let f = fx.client.stat("Photos/odd-size.bin").await.unwrap();
    assert!(!f.is_dir());
    assert_eq!(f.size, 12345);
    assert!(f.file_id.is_some());
    assert!(f.mtime.is_some());
    assert!(
        f.permissions.can_write() && f.permissions.can_delete(),
        "{:?}",
        f.permissions
    );
    assert!(f.lock.is_none() && !f.is_encrypted);

    let deep = fx
        .client
        .propfind("Nested/a/b/c", Depth::One)
        .await
        .unwrap();
    assert_eq!(deep.len(), 2);
    assert_eq!(deep[1].path, "Nested/a/b/c/deep.txt");

    let err = fx.client.stat("does/not/exist").await.unwrap_err();
    assert!(err.is_not_found(), "{err}");
    assert_eq!(err.class(), ErrorClass::Item);
    fx.cleanup().await;
}

#[tokio::test]
async fn put_get_move_delete() {
    let server = server_or_skip!();
    let fx = Fixture::new(&server).await;
    let c = &fx.client;
    let name = fx.path("ünï cödé #1 ?%&+ ;=.txt");
    let data = Bytes::from_static(b"hello, nextcloud\n");
    let checksum = sha1_checksum(&data);

    let put = c
        .put(
            &name,
            data.clone(),
            &PutOptions {
                mtime: Some(1_700_000_000),
                checksum: Some(checksum.clone()),
                create_only: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(put.mtime_accepted);
    let etag = put.etag.clone().expect("etag after PUT");
    let file_id = put.file_id.clone().expect("file id after PUT");

    let e = c.stat(&name).await.unwrap();
    assert_eq!(e.path, name);
    assert_eq!(e.size, data.len() as u64);
    assert_eq!(e.mtime, Some(1_700_000_000));
    assert_eq!(e.etag, etag);
    assert_eq!(e.file_id.as_deref(), Some(file_id.as_str()));
    assert_eq!(e.checksum("SHA1"), Some(&checksum));

    // Whole download, then a resumed one.
    let mut out = Vec::new();
    let dl = c.get(&name, None).await.unwrap();
    assert_eq!(dl.etag.as_deref(), Some(etag.as_str()));
    assert_eq!(dl.checksum.as_ref(), Some(&checksum));
    dl.write_to(&mut out).await.unwrap();
    assert_eq!(out, data);
    let mut tail = Vec::new();
    let dl = c.get(&name, Some(7)).await.unwrap();
    assert!(dl.partial);
    dl.write_to(&mut tail).await.unwrap();
    assert_eq!(tail, &data[7..]);

    // Conditional writes.
    let err = c
        .put(
            &name,
            "x",
            &PutOptions {
                create_only: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.is_precondition_failed(), "{err}");
    let err = c
        .put(
            &name,
            "x",
            &PutOptions {
                if_match: Some("stale".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.is_precondition_failed(), "{err}");
    let put2 = c
        .put(
            &name,
            "v2",
            &PutOptions {
                if_match: Some(etag.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_ne!(put2.etag.as_deref(), Some(etag.as_str()));
    assert_eq!(put2.file_id, put.file_id, "file id stays across overwrites");

    // Directories, moves (file id is stable), deletes.
    let sub = fx.path("sub dir");
    c.mkcol(&sub).await.unwrap();
    assert_eq!(c.mkcol(&sub).await.unwrap_err().status(), Some(405));
    assert_eq!(
        c.mkcol(&fx.path("missing/child"))
            .await
            .unwrap_err()
            .status(),
        Some(409)
    );
    let moved = format!("{sub}/renamed.txt");
    c.move_item(&name, &moved, false, None).await.unwrap();
    let e = c.stat(&moved).await.unwrap();
    assert_eq!(e.file_id.as_deref(), Some(file_id.as_str()));
    assert!(c.stat(&name).await.unwrap_err().is_not_found());

    c.put(&name, "blocker", &PutOptions::default())
        .await
        .unwrap();
    let err = c.move_item(&moved, &name, false, None).await.unwrap_err();
    assert!(err.is_precondition_failed(), "{err}");

    let err = c.delete(&moved, Some("stale")).await.unwrap_err();
    assert!(err.is_precondition_failed(), "{err}");
    c.delete(&moved, None).await.unwrap();
    assert!(c.stat(&moved).await.unwrap_err().is_not_found());
    assert!(
        c.delete("", None).await.is_err(),
        "deleting the root must be refused"
    );
    fx.cleanup().await;
}

/// Pseudo-random file of `len` bytes; returns its SHA1.
async fn write_random_file(path: &std::path::Path, len: u64) -> Checksum {
    let mut rng = fastrand::Rng::with_seed(len);
    let mut f = tokio::fs::File::create(path).await.unwrap();
    let mut hasher = Sha1::new();
    let mut left = len;
    let mut buf = vec![0u8; 1 << 20];
    while left > 0 {
        let n = usize::try_from(left.min(buf.len() as u64)).unwrap();
        rng.fill(&mut buf[..n]);
        hasher.update(&buf[..n]);
        f.write_all(&buf[..n]).await.unwrap();
        left -= n as u64;
    }
    f.flush().await.unwrap();
    Checksum::new("SHA1", &hasher.finalize())
}

#[tokio::test]
async fn chunked_upload_survives_interruption() {
    let server = server_or_skip!();
    let fx = Fixture::new(&server).await;
    let mb: u64 = std::env::var("BETTERSYNC_TEST_BIG_MB")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(48);
    let len = mb * 1024 * 1024 + 12_345; // a short last chunk
    let chunk = if mb >= 512 { 10 << 20 } else { 5 << 20 };
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path().join("big.bin");
    let checksum = write_random_file(&local, len).await;
    let dest = fx.path("big.bin");
    let started = std::time::Instant::now();

    // Start, and kill the transfer part way through (mid-chunk, like a crash).
    let upload = fx.client.chunked_upload(&dest, len, chunk).await.unwrap();
    let sent = Arc::new(AtomicU64::new(0));
    let task = {
        let (upload, local, sent) = (upload.clone(), local.clone(), sent.clone());
        tokio::spawn(async move {
            upload
                .send_file(&local, &[], RetryPolicy::NONE, |n| {
                    sent.store(n, Ordering::SeqCst)
                })
                .await
        })
    };
    while sent.load(Ordering::SeqCst) < len * 2 / 5 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    task.abort();
    let _ = task.await;
    let (id, chunk_size) = (upload.id().to_owned(), upload.chunk_size());
    drop(upload);

    // "Restart": reattach from persisted state and send only what's missing.
    let resumed = fx.client.resume_chunked_upload(&id, &dest, len, chunk_size);
    let have = resumed.uploaded_chunks().await.unwrap();
    let total = resumed.chunk_count();
    assert!(
        !have.is_empty() && have.len() < total as usize,
        "have {have:?} of {total}"
    );
    eprintln!("resuming: server has {} of {total} chunks", have.len());
    resumed
        .send_file(&local, &have, RetryPolicy::default(), |_| {})
        .await
        .unwrap();
    let done = resumed
        .finish(&FinishOptions {
            mtime: Some(1_600_000_000),
            checksum: Some(checksum.clone()),
            if_match: None,
            create_only: true,
        })
        .await
        .unwrap();
    assert!(done.etag.is_some());
    eprintln!("{mb} MiB uploaded in {:.1?}", started.elapsed());

    let e = fx.client.stat(&dest).await.unwrap();
    assert_eq!(e.size, len);
    assert_eq!(e.mtime, Some(1_600_000_000));
    assert!(
        resumed.uploaded_chunks().await.unwrap_err().is_not_found(),
        "session should be gone"
    );

    // Download and compare content.
    let mut dl = fx.client.get(&dest, None).await.unwrap();
    let mut hasher = Sha1::new();
    let mut got = 0u64;
    while let Some(b) = dl.chunk().await.unwrap() {
        hasher.update(&b);
        got += b.len() as u64;
    }
    assert_eq!(got, len);
    assert_eq!(Checksum::new("SHA1", &hasher.finalize()), checksum);

    // An aborted session disappears.
    let doomed = fx
        .client
        .chunked_upload(&fx.path("doomed.bin"), len, chunk)
        .await
        .unwrap();
    doomed
        .put_chunk(1, Bytes::from(vec![0u8; chunk as usize]))
        .await
        .unwrap();
    doomed.abort().await.unwrap();
    assert!(doomed.uploaded_chunks().await.unwrap_err().is_not_found());
    assert!(
        fx.client
            .stat(&fx.path("doomed.bin"))
            .await
            .unwrap_err()
            .is_not_found()
    );
    fx.cleanup().await;
}

/// The final MOVE of a chunked upload replaces a file only while it has the
/// ETag we know, and creates a new one only if nothing is there.
#[tokio::test]
async fn chunked_finish_guards_the_destination() {
    let server = server_or_skip!();
    let fx = Fixture::new(&server).await;
    let dest = fx.path("guarded.bin");
    let chunked = |byte: u8, create_only: bool, if_match: Option<String>| {
        let (client, dest) = (fx.client.clone(), dest.clone());
        let data = Bytes::from(vec![byte; 3000]);
        async move {
            let up = client.chunked_upload(&dest, 3000, 1024).await.unwrap();
            for i in 1..=up.chunk_count() {
                let r = up.chunk_range(i);
                up.put_chunk(i, data.slice(r.start as usize..r.end as usize))
                    .await
                    .unwrap();
            }
            // A different time per upload: the server keeps the ETag when
            // a chunked replace has the same size and time.
            up.finish(&FinishOptions {
                mtime: Some(1_600_000_000 + i64::from(byte)),
                checksum: None,
                if_match,
                create_only,
            })
            .await
        }
    };

    // New file, nothing there: created.
    chunked(1, true, None).await.unwrap();
    let etag = fx.client.stat(&dest).await.unwrap().etag;
    // New file, but something is there now: refused.
    let e = chunked(2, true, None).await.unwrap_err();
    assert!(e.is_precondition_failed(), "{e}");
    // Update with the ETag it has: replaced.
    chunked(3, false, Some(etag.clone())).await.unwrap();
    assert_eq!(first_byte(&fx, &dest).await, 3);
    // Update with an old ETag: refused.
    let e = chunked(4, false, Some(etag)).await.unwrap_err();
    assert!(e.is_precondition_failed(), "{e}");
    assert_eq!(first_byte(&fx, &dest).await, 3);
}

async fn first_byte(fx: &Fixture, path: &str) -> u8 {
    let mut dl = fx.client.get(path, None).await.unwrap();
    dl.chunk().await.unwrap().unwrap()[0]
}

#[tokio::test]
async fn bulk_upload_many_small_files() {
    let server = server_or_skip!();
    let fx = Fixture::new(&server).await;
    let mut files: Vec<BulkFile> = (0..40)
        .map(|i| BulkFile {
            path: fx.path(&format!("small {i:02} ž.txt")),
            mtime: Some(1_650_000_000 + i),
            data: Bytes::from(format!("file number {i}\n").repeat(usize::try_from(i).unwrap() + 1)),
        })
        .collect();
    files.push(BulkFile {
        path: fx.path("empty.txt"),
        mtime: None,
        data: Bytes::new(),
    });
    files.push(BulkFile {
        path: fx.path("no such dir/orphan.txt"),
        mtime: None,
        data: Bytes::from_static(b"x"),
    });

    let out = fx.client.bulk_upload(&files).await.unwrap();
    assert_eq!(out.len(), files.len());
    let (ok, failed): (Vec<_>, Vec<_>) = out.iter().partition(|o| o.result.is_ok());
    assert_eq!(ok.len(), files.len() - 1, "failures: {failed:?}");
    assert_eq!(failed[0].path, fx.path("no such dir/orphan.txt"));
    for o in &ok {
        let r = o.result.as_ref().unwrap();
        assert!(r.etag.is_some() && r.file_id.is_some(), "{o:?}");
    }

    let (_, listed) = fx.client.list(&fx.dir).await.unwrap();
    assert_eq!(listed.len(), files.len() - 1);
    for f in &files[..40] {
        let e = listed.iter().find(|e| e.path == f.path).expect("listed");
        assert_eq!(e.size, f.data.len() as u64);
        assert_eq!(e.mtime, f.mtime);
        let ours = out.iter().find(|o| o.path == f.path).unwrap();
        assert_eq!(e.file_id, ours.result.as_ref().unwrap().file_id);
    }
    fx.cleanup().await;
}

#[tokio::test]
async fn push_reports_file_changes() {
    let server = server_or_skip!();
    let fx = Fixture::new(&server).await;
    let caps = fx.client.capabilities().await.unwrap();
    let endpoint = caps.notify_push.expect("notify_push").websocket;
    let mut push = PushListener::start(endpoint, fx.client.credentials().clone());

    let first = tokio::time::timeout(Duration::from_secs(15), push.next())
        .await
        .unwrap();
    assert_eq!(first, Some(PushEvent::Connected));

    let put = fx
        .client
        .put(&fx.path("pushed.txt"), "push me", &PutOptions::default())
        .await
        .unwrap();
    let id: u64 = put.file_id.unwrap().parse().unwrap();
    let got = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match push.next().await {
                Some(PushEvent::FilesChanged { file_ids }) => break file_ids,
                Some(_) => continue,
                None => panic!("push listener ended"),
            }
        }
    })
    .await
    .expect("no notify_file within 20 s");
    if let Some(ids) = got {
        assert!(ids.contains(&id), "file id {id} not in {ids:?}");
    }
    drop(push);

    let bad = Credentials {
        login_name: USER.into(),
        app_password: "nope".into(),
    };
    let err = nc_api::push::PushConnection::connect(&caps_endpoint(&fx.client).await, &bad)
        .await
        .unwrap_err();
    assert_eq!(err.class(), ErrorClass::Auth, "{err}");
    fx.cleanup().await;
}

async fn caps_endpoint(c: &Client) -> Url {
    c.capabilities()
        .await
        .unwrap()
        .notify_push
        .unwrap()
        .websocket
}
