//! Logging installs a global subscriber, so it gets its own test binary.

use platform::logging::{self, LogOptions};

#[test]
fn writes_to_rolling_file_and_rejects_second_init() {
    let tmp = tempfile::tempdir().unwrap();
    let opts = LogOptions::new(tmp.path().join("logs"), "test");

    let guard = logging::init(&opts).expect("first init");
    tracing::info!(answer = 42, "hello from the test");
    assert!(
        matches!(
            logging::init(&opts),
            Err(logging::LoggingError::AlreadyInitialised(_))
        ),
        "second init must fail instead of silently replacing the subscriber"
    );
    drop(guard); // flush

    let files: Vec<_> = std::fs::read_dir(tmp.path().join("logs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let name = files[0].file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with("test.") && name.ends_with(".log"),
        "{name}"
    );

    let contents = std::fs::read_to_string(&files[0]).unwrap();
    assert!(contents.contains("hello from the test"), "{contents}");
    assert!(contents.contains("answer=42"), "{contents}");
}
