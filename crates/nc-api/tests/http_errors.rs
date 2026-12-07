//! Server errors that are rare or hard to cause on a real server, against a
//! mock HTTP server: what each one becomes, and whether [`RetryPolicy`]
//! retries it. Runs without the docker test server.

use std::time::{Duration, Instant, SystemTime};

use nc_api::dav::PutOptions;
use nc_api::{Client, Credentials, Depth, Error, ErrorClass, RetryPolicy, Url};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const FILE: &str = "/remote.php/dav/files/alice/f.txt";
const PASSWORD: &str = "app-password-not-to-be-shown";

async fn setup() -> (MockServer, Client) {
    let server = MockServer::start().await;
    let url = Url::parse(&server.uri()).unwrap();
    let creds = Credentials {
        login_name: "alice".into(),
        app_password: PASSWORD.into(),
    };
    let client = Client::new(&url, creds, "alice").unwrap();
    (server, client)
}

/// Quick retries, so the tests don't wait.
fn fast(max_delay_ms: u64) -> RetryPolicy {
    RetryPolicy {
        max_attempts: 4,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(max_delay_ms),
    }
}

fn sabre(exception: &str, message: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<d:error xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns">
  <s:exception>{exception}</s:exception>
  <s:message>{message}</s:message>
</d:error>"#
    )
}

fn stored() -> ResponseTemplate {
    ResponseTemplate::new(201)
        .insert_header("OC-ETag", "\"e2\"")
        .insert_header("OC-FileId", "00000042ocabc")
}

async fn requests(server: &MockServer) -> usize {
    server.received_requests().await.unwrap().len()
}

async fn put(client: &Client, policy: RetryPolicy) -> Result<nc_api::dav::PutResult, Error> {
    let opts = PutOptions::default();
    policy.run("put", || client.put("f.txt", "x", &opts)).await
}

#[tokio::test]
async fn a_rejected_password_is_not_retried_or_shown() {
    let (server, client) = setup().await;
    Mock::given(method("PROPFIND"))
        .and(path(FILE))
        .respond_with(ResponseTemplate::new(401).set_body_string(sabre(
            r"Sabre\DAV\Exception\NotAuthenticated",
            "No public access to this resource., Username or password was incorrect",
        )))
        .mount(&server)
        .await;
    let err = fast(5)
        .run("stat", || client.propfind("f.txt", Depth::Zero))
        .await
        .unwrap_err();
    assert_eq!(err.class(), ErrorClass::Auth);
    assert_eq!(requests(&server).await, 1);
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains(PASSWORD), "{shown}");
    assert!(shown.contains("password was incorrect"), "{shown}");
}

#[tokio::test]
async fn a_locked_file_is_retried_until_it_is_free() {
    let (server, client) = setup().await;
    Mock::given(method("PUT"))
        .and(path(FILE))
        .respond_with(ResponseTemplate::new(423).set_body_string(sabre(
            r"OCA\DAV\Connector\Sabre\Exception\FileLocked",
            r#""f.txt" is locked"#,
        )))
        .up_to_n_times(2)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(FILE))
        .respond_with(stored())
        .mount(&server)
        .await;
    let stored = put(&client, fast(5)).await.unwrap();
    assert_eq!(stored.etag.as_deref(), Some("e2"));
    assert_eq!(requests(&server).await, 3);

    // Without retries: the error says what the server said.
    let (server, client) = setup().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(423).set_body_string(sabre(
            r"OCA\DAV\Connector\Sabre\Exception\FileLocked",
            r#""f.txt" is locked"#,
        )))
        .mount(&server)
        .await;
    let err = put(&client, RetryPolicy::NONE).await.unwrap_err();
    assert!(err.is_locked() && err.is_transient(), "{err:?}");
    assert!(err.to_string().contains("is locked"), "{err}");
}

#[tokio::test]
async fn retry_after_is_waited_for_up_to_the_policys_limit() {
    let (server, client) = setup().await;
    // Asks for 1 s; the policy allows at most 300 ms per wait.
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "1"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .respond_with(stored())
        .mount(&server)
        .await;
    let start = Instant::now();
    put(&client, fast(300)).await.unwrap();
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_millis(290) && waited < Duration::from_secs(1),
        "{waited:?}"
    );
}

#[tokio::test]
async fn too_many_requests_with_a_date() {
    let (server, client) = setup().await;
    let when = SystemTime::now() + Duration::from_secs(20);
    Mock::given(method("PUT"))
        .respond_with(
            ResponseTemplate::new(429).insert_header("Retry-After", httpdate::fmt_http_date(when)),
        )
        .mount(&server)
        .await;
    let err = put(&client, RetryPolicy::NONE).await.unwrap_err();
    assert!(err.is_transient());
    let after = err.retry_after().expect("Retry-After read");
    assert!(
        after > Duration::from_secs(15) && after <= Duration::from_secs(20),
        "{after:?}"
    );
}

#[tokio::test]
async fn maintenance_mode_is_not_retried() {
    let (server, client) = setup().await;
    Mock::given(method("PROPFIND"))
        .respond_with(ResponseTemplate::new(503).set_body_string(sabre(
            r"OCA\DAV\Exception\ServerMaintenanceMode",
            "System is in maintenance mode.",
        )))
        .mount(&server)
        .await;
    let err = fast(5)
        .run("list", || client.propfind("", Depth::One))
        .await
        .unwrap_err();
    assert!(err.is_maintenance(), "{err:?}");
    assert_eq!(requests(&server).await, 1);
}

#[tokio::test]
async fn a_full_server_fails_the_item_without_retrying() {
    let (server, client) = setup().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(507).set_body_string(sabre(
            r"Sabre\DAV\Exception\InsufficientStorage",
            "Insufficient space in /alice/files, 3 required, 0 available",
        )))
        .mount(&server)
        .await;
    let err = put(&client, fast(5)).await.unwrap_err();
    assert!(err.is_quota_exceeded(), "{err:?}");
    assert_eq!(err.class(), ErrorClass::Item);
    assert_eq!(requests(&server).await, 1);
}

#[tokio::test]
async fn a_changed_file_fails_its_precondition() {
    let (server, client) = setup().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(412).set_body_string(sabre(
            r"Sabre\DAV\Exception\PreconditionFailed",
            "An If-Match header was specified, but none of the specified ETags matched.",
        )))
        .mount(&server)
        .await;
    let opts = PutOptions {
        if_match: Some("old".into()),
        ..PutOptions::default()
    };
    let err = fast(5)
        .run("put", || client.put("f.txt", "x", &opts))
        .await
        .unwrap_err();
    assert!(err.is_precondition_failed(), "{err:?}");
    assert_eq!(requests(&server).await, 1);
    let sent = &server.received_requests().await.unwrap()[0];
    assert_eq!(sent.headers.get("If-Match").unwrap(), "\"old\"");
}

#[tokio::test]
async fn an_unexpected_success_status_is_an_invalid_response() {
    let (server, client) = setup().await;
    // A proxy or captive portal answering 200 with a page.
    Mock::given(method("PROPFIND"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>Log in to Wi-Fi</html>"))
        .mount(&server)
        .await;
    let err = client.propfind("", Depth::One).await.unwrap_err();
    assert!(matches!(err, Error::InvalidResponse(_)), "{err:?}");
    assert_eq!(err.class(), ErrorClass::Fatal);
}

#[tokio::test]
async fn a_huge_error_body_is_cut_short() {
    let (server, client) = setup().await;
    let huge = format!(
        "{}{}",
        sabre(r"Sabre\DAV\Exception\Forbidden", "nope"),
        " ".repeat(8 << 20)
    );
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(403).set_body_string(huge))
        .mount(&server)
        .await;
    let err = put(&client, RetryPolicy::NONE).await.unwrap_err();
    assert_eq!(err.status(), Some(403));
    assert_eq!(err.class(), ErrorClass::Item);
    assert!(err.to_string().contains("nope"), "{err}");
}
