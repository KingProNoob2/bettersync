//! The reconciler's decision table, one test per cell (see
//! `docs/RECONCILER.md`). Each test sets up an in-memory folder that is in
//! sync, changes one or both sides, checks the plan, runs it with the model
//! executor, and checks that a second run has nothing to do.

use engine::reconcile::{ConflictKind, Guard, Op, Plan, ProblemKind, Side};
use testkit::{World, p};

/// Short descriptions of a plan's ops, sorted.
fn ops(plan: &Plan) -> Vec<String> {
    let mut v: Vec<String> = plan
        .ops
        .iter()
        .map(|o| match &o.op {
            Op::MkdirLocal { path, .. } => format!("mkdir-local {path}"),
            Op::MkdirRemote { path } => format!("mkdir-remote {path}"),
            Op::Upload { path, if_match, .. } => {
                format!(
                    "upload {path}{}",
                    if if_match.is_some() { " (replace)" } else { "" }
                )
            }
            Op::Download { path, replace, .. } => {
                format!(
                    "download {path}{}",
                    if replace.is_some() { " (replace)" } else { "" }
                )
            }
            Op::MoveLocal { from, to, .. } => format!("move-local {from} -> {to}"),
            Op::MoveRemote { from, to, .. } => format!("move-remote {from} -> {to}"),
            Op::DeleteLocal { path, .. } => format!("delete-local {path}"),
            Op::DeleteRemote { path, .. } => format!("delete-remote {path}"),
            Op::Record { item } => format!("record {}", item.path),
            Op::JournalMove { from, to } => format!("journal-move {from} -> {to}"),
            Op::Forget { path } => format!("forget {path}"),
        })
        .collect();
    v.sort();
    v
}

/// Ops that change files (not journal-only records).
fn transfers(plan: &Plan) -> Vec<String> {
    ops(plan)
        .into_iter()
        .filter(|o| {
            !o.starts_with("record ")
                && !o.starts_with("journal-move ")
                && !o.starts_with("forget ")
        })
        .collect()
}

/// A world with these local files ("x/" = directory) synced to the server.
fn synced(entries: &[&str]) -> World {
    synced_with(World::new(false), entries)
}

fn synced_with(mut w: World, entries: &[&str]) -> World {
    for e in entries {
        if let Some(dir) = e.strip_suffix('/') {
            w.local.mkdir(&p(dir)).unwrap();
        } else {
            w.local.write(&p(e), &format!("content of {e}")).unwrap();
        }
    }
    w.sync_until_quiet(4).unwrap();
    w.compare(&[]).unwrap();
    w
}

/// Run to quiescence and check both sides match, apart from `skip`.
fn settle(w: &mut World, skip: &[&str]) -> Plan {
    let plan = w.sync_until_quiet(4).unwrap();
    let skip: Vec<_> = skip.iter().map(|s| p(s)).collect();
    w.compare(&skip).unwrap();
    plan
}

fn conflict_kinds(plan: &Plan) -> Vec<(String, ConflictKind)> {
    plan.conflicts
        .iter()
        .map(|c| (c.path.to_string(), c.kind.clone()))
        .collect()
}

fn local_content(w: &World, path: &str) -> Option<String> {
    w.local.get(&p(path)).map(|n| n.content.clone())
}

fn remote_content(w: &World, path: &str) -> Option<String> {
    w.remote.get(&p(path)).map(|n| n.content.clone())
}

// ---------------------------------------------------------------------
// One side changed, the other didn't.

#[test]
fn local_new_file_is_uploaded() {
    let mut w = synced(&["d/"]);
    w.local.write(&p("d/new.txt"), "hello").unwrap();
    assert_eq!(ops(&w.plan()), ["upload /d/new.txt"]);
    settle(&mut w, &[]);
    assert_eq!(remote_content(&w, "d/new.txt").as_deref(), Some("hello"));
}

#[test]
fn local_new_folder_is_created_with_contents() {
    let mut w = synced(&[]);
    w.local.mkdir(&p("a")).unwrap();
    w.local.mkdir(&p("a/b")).unwrap();
    w.local.write(&p("a/b/f"), "x").unwrap();
    assert_eq!(
        ops(&w.plan()),
        ["mkdir-remote /a", "mkdir-remote /a/b", "upload /a/b/f"]
    );
    settle(&mut w, &[]);
}

#[test]
fn remote_new_file_is_downloaded() {
    let mut w = synced(&["d/"]);
    w.remote.write(&p("d/new.txt"), "from server").unwrap();
    assert_eq!(transfers(&w.plan()), ["download /d/new.txt"]);
    settle(&mut w, &[]);
    assert_eq!(
        local_content(&w, "d/new.txt").as_deref(),
        Some("from server")
    );
}

#[test]
fn remote_new_folder_is_created_with_contents() {
    let mut w = synced(&[]);
    w.remote.mkdir(&p("a")).unwrap();
    w.remote.write(&p("a/f"), "x").unwrap();
    assert_eq!(transfers(&w.plan()), ["download /a/f", "mkdir-local /a"]);
    settle(&mut w, &[]);
}

#[test]
fn local_edit_is_uploaded_over_the_known_version() {
    let mut w = synced(&["f"]);
    let etag = w.remote.get(&p("f")).unwrap().etag.clone();
    w.local.write(&p("f"), "edited").unwrap();
    let plan = w.plan();
    assert_eq!(ops(&plan), ["upload /f (replace)"]);
    assert!(matches!(&plan.ops[0].op, Op::Upload { if_match: Some(e), .. } if *e == etag));
    settle(&mut w, &[]);
    assert_eq!(remote_content(&w, "f").as_deref(), Some("edited"));
}

#[test]
fn remote_edit_is_downloaded() {
    let mut w = synced(&["f"]);
    w.remote.write(&p("f"), "edited remotely").unwrap();
    assert_eq!(transfers(&w.plan()), ["download /f (replace)"]);
    settle(&mut w, &[]);
    assert_eq!(local_content(&w, "f").as_deref(), Some("edited remotely"));
}

/// Nextcloud can keep a file's ETag when it's written again within the
/// same second; the new size still says it changed.
#[test]
fn remote_edit_with_the_same_etag_is_downloaded() {
    let mut w = synced(&["f"]);
    let etag = w.remote.get(&p("f")).unwrap().etag.clone();
    w.remote.write(&p("f"), "edited remotely").unwrap();
    w.remote.set_etag(&p("f"), &etag);
    assert_eq!(transfers(&w.plan()), ["download /f (replace)"]);
    settle(&mut w, &[]);
    assert_eq!(local_content(&w, "f").as_deref(), Some("edited remotely"));
}

#[test]
fn local_delete_is_deleted_on_the_server() {
    let mut w = synced(&["f", "g"]);
    w.local.remove(&p("f")).unwrap();
    assert_eq!(ops(&w.plan()), ["delete-remote /f"]);
    settle(&mut w, &[]);
    assert_eq!(w.remote.trash.len(), 1);
}

#[test]
fn remote_delete_goes_to_the_local_trash() {
    let mut w = synced(&["f", "g"]);
    w.remote.remove(&p("f")).unwrap();
    assert_eq!(transfers(&w.plan()), ["delete-local /f"]);
    settle(&mut w, &[]);
    assert_eq!(w.local.trash[0].contents, ["content of f"]);
}

#[test]
fn local_folder_delete_is_one_op() {
    let mut w = synced(&["d/", "d/a", "d/sub/", "d/sub/b", "keep"]);
    w.local.remove(&p("d")).unwrap();
    assert_eq!(ops(&w.plan()), ["delete-remote /d"]);
    settle(&mut w, &[]);
}

#[test]
fn remote_folder_delete_is_one_op() {
    let mut w = synced(&["d/", "d/a", "d/sub/", "d/sub/b", "keep"]);
    w.remote.remove(&p("d")).unwrap();
    assert_eq!(transfers(&w.plan()), ["delete-local /d"]);
    settle(&mut w, &[]);
}

#[test]
fn local_rename_is_a_server_move() {
    let mut w = synced(&["d/", "d/f"]);
    w.local.rename(&p("d/f"), &p("d/g")).unwrap();
    assert_eq!(ops(&w.plan()), ["move-remote /d/f -> /d/g"]);
    settle(&mut w, &[]);
    assert_eq!(
        w.journal.get(&p("d/g")).map(|i| i.path.clone()),
        Some(p("d/g"))
    );
}

#[test]
fn remote_rename_is_a_local_move() {
    let mut w = synced(&["d/", "d/f"]);
    w.remote.rename(&p("d/f"), &p("d/g")).unwrap();
    assert_eq!(transfers(&w.plan()), ["move-local /d/f -> /d/g"]);
    settle(&mut w, &[]);
}

#[test]
fn local_folder_move_is_one_server_move() {
    let mut w = synced(&["a/", "a/f", "a/sub/", "a/sub/g", "b/"]);
    w.local.rename(&p("a"), &p("b/a2")).unwrap();
    assert_eq!(ops(&w.plan()), ["move-remote /a -> /b/a2"]);
    settle(&mut w, &[]);
}

#[test]
fn remote_folder_move_is_one_local_move() {
    let mut w = synced(&["a/", "a/f", "a/sub/", "a/sub/g", "b/"]);
    w.remote.rename(&p("a"), &p("b/a2")).unwrap();
    assert_eq!(transfers(&w.plan()), ["move-local /a -> /b/a2"]);
    settle(&mut w, &[]);
}

#[test]
fn local_touch_only_updates_the_journal() {
    let mut w = synced(&["f"]);
    w.local.touch(&p("f")).unwrap();
    assert_eq!(ops(&w.plan()), ["record /f"]);
    settle(&mut w, &[]);
}

#[test]
fn editor_save_with_same_content_only_updates_the_journal() {
    let mut w = synced(&["f"]);
    w.local.replace(&p("f"), "content of f").unwrap();
    assert_eq!(ops(&w.plan()), ["record /f"]);
    settle(&mut w, &[]);
}

#[test]
fn local_file_became_a_folder() {
    let mut w = synced(&["x"]);
    w.local.remove(&p("x")).unwrap();
    w.local.mkdir(&p("x")).unwrap();
    w.local.write(&p("x/inner"), "i").unwrap();
    assert_eq!(
        ops(&w.plan()),
        ["delete-remote /x", "mkdir-remote /x", "upload /x/inner"]
    );
    settle(&mut w, &[]);
}

#[test]
fn remote_folder_became_a_file() {
    let mut w = synced(&["x/", "x/inner"]);
    w.remote.remove(&p("x")).unwrap();
    w.remote.write(&p("x"), "now a file").unwrap();
    assert_eq!(transfers(&w.plan()), ["delete-local /x", "download /x"]);
    settle(&mut w, &[]);
}

// ---------------------------------------------------------------------
// Both sides changed.

#[test]
fn both_edited_to_the_same_content_is_no_conflict() {
    let mut w = synced(&["f"]);
    w.local.write(&p("f"), "same").unwrap();
    // The server knows the checksum (another BetterSync uploaded it).
    let sum = testkit::checksum("same");
    w.remote.put(&p("f"), "same", None, Some(sum)).unwrap();
    let plan = w.plan();
    assert!(plan.conflicts.is_empty());
    assert_eq!(ops(&plan), ["record /f"]);
    settle(&mut w, &[]);
}

#[test]
fn both_edited_differently_is_a_conflict() {
    let mut w = synced(&["f", "other"]);
    w.local.write(&p("f"), "mine").unwrap();
    w.remote.write(&p("f"), "theirs").unwrap();
    w.local.write(&p("other"), "unrelated edit").unwrap();
    let plan = w.plan();
    assert_eq!(
        conflict_kinds(&plan),
        [("/f".into(), ConflictKind::BothModified)]
    );
    // The rest of the folder keeps syncing; the conflict is left alone.
    assert_eq!(transfers(&plan), ["upload /other (replace)"]);
    settle(&mut w, &["f"]);
    assert_eq!(local_content(&w, "f").as_deref(), Some("mine"));
    assert_eq!(remote_content(&w, "f").as_deref(), Some("theirs"));
}

#[test]
fn both_created_the_same_file_is_no_conflict() {
    let mut w = synced(&[]);
    w.local.write(&p("f"), "same").unwrap();
    w.remote
        .put(&p("f"), "same", None, Some(testkit::checksum("same")))
        .unwrap();
    assert_eq!(ops(&w.plan()), ["record /f"]);
    settle(&mut w, &[]);
}

#[test]
fn both_created_different_files_is_a_conflict() {
    let mut w = synced(&[]);
    w.local.write(&p("f"), "mine").unwrap();
    w.remote.write(&p("f"), "theirs").unwrap();
    let plan = w.plan();
    assert_eq!(
        conflict_kinds(&plan),
        [("/f".into(), ConflictKind::BothCreated)]
    );
    assert!(transfers(&plan).is_empty());
    settle(&mut w, &["f"]);
}

#[test]
fn both_created_a_folder_merges_the_contents() {
    let mut w = synced(&[]);
    w.local.mkdir(&p("d")).unwrap();
    w.local.write(&p("d/mine"), "m").unwrap();
    w.remote.mkdir(&p("d")).unwrap();
    w.remote.write(&p("d/theirs"), "t").unwrap();
    let plan = w.plan();
    assert!(plan.conflicts.is_empty());
    assert_eq!(
        ops(&plan),
        ["download /d/theirs", "record /d", "upload /d/mine"]
    );
    settle(&mut w, &[]);
}

#[test]
fn file_and_folder_created_at_the_same_path_is_a_conflict() {
    let mut w = synced(&[]);
    w.local.write(&p("x"), "file").unwrap();
    w.remote.mkdir(&p("x")).unwrap();
    let plan = w.plan();
    assert_eq!(
        conflict_kinds(&plan),
        [("/x".into(), ConflictKind::BothCreated)]
    );
    settle(&mut w, &["x"]);
}

#[test]
fn edited_here_deleted_on_the_server_asks() {
    let mut w = synced(&["f"]);
    w.local.write(&p("f"), "edited").unwrap();
    w.remote.remove(&p("f")).unwrap();
    let plan = w.plan();
    assert_eq!(
        conflict_kinds(&plan),
        [(
            "/f".into(),
            ConflictKind::DeletedChanged {
                deleted_on: Side::Remote
            }
        )]
    );
    assert!(transfers(&plan).is_empty());
    settle(&mut w, &["f"]);
    assert_eq!(local_content(&w, "f").as_deref(), Some("edited"));
}

/// Q1: deleted here, edited on the server: ask.
#[test]
fn deleted_here_edited_on_the_server_asks() {
    let mut w = synced(&["f"]);
    w.local.remove(&p("f")).unwrap();
    w.remote.write(&p("f"), "edited").unwrap();
    let plan = w.plan();
    assert_eq!(
        conflict_kinds(&plan),
        [(
            "/f".into(),
            ConflictKind::DeletedChanged {
                deleted_on: Side::Local
            }
        )]
    );
    assert!(transfers(&plan).is_empty());
    settle(&mut w, &["f"]);
    assert_eq!(remote_content(&w, "f").as_deref(), Some("edited"));
}

#[test]
fn deleted_on_both_sides_is_forgotten() {
    let mut w = synced(&["f", "d/", "d/g"]);
    w.local.remove(&p("f")).unwrap();
    w.remote.remove(&p("f")).unwrap();
    w.local.remove(&p("d")).unwrap();
    w.remote.remove(&p("d")).unwrap();
    assert_eq!(ops(&w.plan()), ["forget /d", "forget /f"]);
    settle(&mut w, &[]);
    assert!(w.journal.items().is_empty());
}

#[test]
fn edited_here_renamed_on_the_server_does_both() {
    let mut w = synced(&["d/", "d/f"]);
    w.local.write(&p("d/f"), "edited").unwrap();
    w.remote.rename(&p("d/f"), &p("d/renamed")).unwrap();
    let plan = w.plan();
    assert!(plan.conflicts.is_empty());
    assert_eq!(
        transfers(&plan),
        [
            "move-local /d/f -> /d/renamed",
            "upload /d/renamed (replace)"
        ]
    );
    settle(&mut w, &[]);
    assert_eq!(remote_content(&w, "d/renamed").as_deref(), Some("edited"));
}

#[test]
fn renamed_here_edited_on_the_server_does_both() {
    let mut w = synced(&["d/", "d/f"]);
    w.local.rename(&p("d/f"), &p("d/renamed")).unwrap();
    w.remote.write(&p("d/f"), "edited").unwrap();
    let plan = w.plan();
    assert!(plan.conflicts.is_empty());
    assert_eq!(
        transfers(&plan),
        [
            "download /d/renamed (replace)",
            "move-remote /d/f -> /d/renamed"
        ]
    );
    settle(&mut w, &[]);
    assert_eq!(local_content(&w, "d/renamed").as_deref(), Some("edited"));
}

#[test]
fn renamed_the_same_way_on_both_sides() {
    let mut w = synced(&["f"]);
    w.local.rename(&p("f"), &p("g")).unwrap();
    w.remote.rename(&p("f"), &p("g")).unwrap();
    assert_eq!(ops(&w.plan()), ["journal-move /f -> /g"]);
    settle(&mut w, &[]);
}

/// Q2: renamed differently on the two sides: ask.
#[test]
fn renamed_differently_on_both_sides_asks() {
    let mut w = synced(&["f"]);
    w.local.rename(&p("f"), &p("mine")).unwrap();
    w.remote.rename(&p("f"), &p("theirs")).unwrap();
    let plan = w.plan();
    assert_eq!(
        conflict_kinds(&plan),
        [(
            "/f".into(),
            ConflictKind::BothMoved {
                local: p("mine"),
                remote: p("theirs")
            }
        )]
    );
    assert!(transfers(&plan).is_empty());
    settle(&mut w, &["mine", "theirs"]);
}

#[test]
fn folder_deleted_here_with_an_edit_inside_on_the_server() {
    let mut w = synced(&["d/", "d/edited", "d/untouched"]);
    w.local.remove(&p("d")).unwrap();
    w.remote.write(&p("d/edited"), "new").unwrap();
    let plan = w.plan();
    assert_eq!(
        conflict_kinds(&plan),
        [(
            "/d/edited".into(),
            ConflictKind::DeletedChanged {
                deleted_on: Side::Local
            }
        )]
    );
    // The untouched file goes; the folder stays for the edited one.
    assert_eq!(transfers(&plan), ["delete-remote /d/untouched"]);
    settle(&mut w, &["d"]);
    assert!(w.remote.get(&p("d/edited")).is_some());
}

#[test]
fn folder_deleted_on_the_server_with_a_new_file_inside_here() {
    let mut w = synced(&["d/", "d/old"]);
    w.remote.remove(&p("d")).unwrap();
    w.local.write(&p("d/new"), "mine").unwrap();
    let plan = w.plan();
    assert_eq!(
        conflict_kinds(&plan),
        [(
            "/d/new".into(),
            ConflictKind::DeletedChanged {
                deleted_on: Side::Remote
            }
        )]
    );
    assert_eq!(transfers(&plan), ["delete-local /d/old"]);
    settle(&mut w, &["d"]);
    assert_eq!(local_content(&w, "d/new").as_deref(), Some("mine"));
}

#[test]
fn file_became_a_folder_here_and_was_edited_on_the_server() {
    let mut w = synced(&["x"]);
    w.local.remove(&p("x")).unwrap();
    w.local.mkdir(&p("x")).unwrap();
    w.remote.write(&p("x"), "edited").unwrap();
    let plan = w.plan();
    assert_eq!(
        conflict_kinds(&plan),
        [("/x".into(), ConflictKind::TypeChanged)]
    );
    assert!(transfers(&plan).is_empty());
    settle(&mut w, &["x"]);
}

#[test]
fn moves_into_each_other_are_a_cycle_conflict() {
    let mut w = synced(&["a/", "b/"]);
    w.local.rename(&p("a"), &p("b/a")).unwrap();
    w.remote.rename(&p("b"), &p("a/b")).unwrap();
    let plan = w.plan();
    let kinds: Vec<_> = plan.conflicts.iter().map(|c| c.kind.clone()).collect();
    assert_eq!(kinds, [ConflictKind::MoveCycle, ConflictKind::MoveCycle]);
    assert!(transfers(&plan).is_empty());
    settle(&mut w, &["a", "b"]);
}

#[test]
fn rename_onto_a_name_created_on_the_other_side_is_a_clash() {
    let mut w = synced(&["x"]);
    w.local.rename(&p("x"), &p("y")).unwrap();
    w.remote.write(&p("y"), "new on server").unwrap();
    let plan = w.plan();
    let kinds: Vec<_> = plan.conflicts.iter().map(|c| c.kind.clone()).collect();
    assert_eq!(kinds, [ConflictKind::NameClash, ConflictKind::NameClash]);
    settle(&mut w, &["x", "y"]);
}

#[test]
fn swapped_names_go_through_a_temporary_name() {
    let mut w = synced(&["a", "b"]);
    w.local.rename(&p("a"), &p("tmp")).unwrap();
    w.local.rename(&p("b"), &p("a")).unwrap();
    w.local.rename(&p("tmp"), &p("b")).unwrap();
    let plan = w.plan();
    assert!(plan.conflicts.is_empty());
    assert_eq!(transfers(&plan).len(), 3, "{:#?}", ops(&plan));
    settle(&mut w, &[]);
    assert_eq!(remote_content(&w, "a").as_deref(), Some("content of b"));
    assert_eq!(remote_content(&w, "b").as_deref(), Some("content of a"));
}

#[test]
fn moved_out_of_a_folder_then_folder_deleted() {
    let mut w = synced(&["d/", "d/keep", "d/drop"]);
    w.local.rename(&p("d/keep"), &p("keep")).unwrap();
    w.local.remove(&p("d")).unwrap();
    let plan = w.plan();
    assert_eq!(
        ops(&plan),
        ["delete-remote /d", "move-remote /d/keep -> /keep"]
    );
    // The move must come first.
    let pos = |s: &str| {
        plan.ops
            .iter()
            .position(|o| matches!(&o.op, Op::DeleteRemote { .. }) == (s == "delete"))
            .unwrap()
    };
    assert!(pos("move") < pos("delete"));
    settle(&mut w, &[]);
    assert_eq!(
        remote_content(&w, "keep").as_deref(),
        Some("content of d/keep")
    );
}

#[test]
fn deleted_here_renamed_on_the_server_asks() {
    let mut w = synced(&["f"]);
    w.local.remove(&p("f")).unwrap();
    w.remote.rename(&p("f"), &p("g")).unwrap();
    let plan = w.plan();
    assert_eq!(
        conflict_kinds(&plan),
        [(
            "/f".into(),
            ConflictKind::DeletedChanged {
                deleted_on: Side::Local
            }
        )]
    );
    assert!(transfers(&plan).is_empty());
    settle(&mut w, &["g"]);
    assert!(w.remote.get(&p("g")).is_some());
}

#[test]
fn renamed_here_deleted_on_the_server_asks() {
    let mut w = synced(&["f"]);
    w.local.rename(&p("f"), &p("g")).unwrap();
    w.remote.remove(&p("f")).unwrap();
    let plan = w.plan();
    assert_eq!(
        conflict_kinds(&plan),
        [(
            "/f".into(),
            ConflictKind::DeletedChanged {
                deleted_on: Side::Remote
            }
        )]
    );
    assert!(transfers(&plan).is_empty());
    settle(&mut w, &["g"]);
    assert!(w.local.get(&p("g")).is_some());
}

#[test]
fn folder_renamed_here_with_a_new_file_inside_on_the_server() {
    let mut w = synced(&["d/", "d/f"]);
    w.local.rename(&p("d"), &p("e")).unwrap();
    w.remote.write(&p("d/new"), "theirs").unwrap();
    let plan = w.plan();
    assert!(plan.conflicts.is_empty());
    assert_eq!(
        transfers(&plan),
        ["download /e/new", "move-remote /d -> /e"]
    );
    settle(&mut w, &[]);
    assert_eq!(local_content(&w, "e/new").as_deref(), Some("theirs"));
}

#[test]
fn folder_renamed_on_the_server_with_an_edit_inside_here() {
    let mut w = synced(&["d/", "d/f"]);
    w.remote.rename(&p("d"), &p("e")).unwrap();
    w.local.write(&p("d/f"), "edited").unwrap();
    let plan = w.plan();
    assert!(plan.conflicts.is_empty());
    assert_eq!(
        transfers(&plan),
        ["move-local /d -> /e", "upload /e/f (replace)"]
    );
    settle(&mut w, &[]);
    assert_eq!(remote_content(&w, "e/f").as_deref(), Some("edited"));
}

#[test]
fn moved_into_a_folder_deleted_on_the_server_asks() {
    let mut w = synced(&["d/", "d/old", "f"]);
    w.local.rename(&p("f"), &p("d/f")).unwrap();
    w.remote.remove(&p("d")).unwrap();
    let plan = w.plan();
    // Like a file created in a folder the server deleted.
    assert_eq!(
        conflict_kinds(&plan),
        [(
            "/f".into(),
            ConflictKind::DeletedChanged {
                deleted_on: Side::Remote
            }
        )]
    );
    assert_eq!(transfers(&plan), ["delete-local /d/old"]);
    settle(&mut w, &["d", "f"]);
    assert_eq!(local_content(&w, "d/f").as_deref(), Some("content of f"));
}

#[test]
fn file_became_a_folder_on_both_sides_merges() {
    let mut w = synced(&["x"]);
    w.local.remove(&p("x")).unwrap();
    w.local.mkdir(&p("x")).unwrap();
    w.local.write(&p("x/mine"), "m").unwrap();
    w.remote.remove(&p("x")).unwrap();
    w.remote.mkdir(&p("x")).unwrap();
    let plan = w.plan();
    assert!(plan.conflicts.is_empty());
    assert_eq!(transfers(&plan), ["upload /x/mine"]);
    settle(&mut w, &[]);
}

#[test]
fn deleted_here_became_a_folder_on_the_server() {
    let mut w = synced(&["x"]);
    w.local.remove(&p("x")).unwrap();
    w.remote.remove(&p("x")).unwrap();
    w.remote.mkdir(&p("x")).unwrap();
    w.remote.write(&p("x/theirs"), "t").unwrap();
    let plan = w.plan();
    // The old file is gone on both sides; the new folder is new content.
    assert!(plan.conflicts.is_empty());
    assert_eq!(transfers(&plan), ["download /x/theirs", "mkdir-local /x"]);
    settle(&mut w, &[]);
}

#[test]
fn edited_here_became_a_folder_on_the_server() {
    let mut w = synced(&["x"]);
    w.local.write(&p("x"), "edited").unwrap();
    w.remote.remove(&p("x")).unwrap();
    w.remote.mkdir(&p("x")).unwrap();
    let plan = w.plan();
    assert_eq!(
        conflict_kinds(&plan),
        [("/x".into(), ConflictKind::TypeChanged)]
    );
    assert!(transfers(&plan).is_empty());
    settle(&mut w, &["x"]);
    assert_eq!(local_content(&w, "x").as_deref(), Some("edited"));
}

#[test]
fn became_a_folder_here_deleted_on_the_server() {
    let mut w = synced(&["x"]);
    w.local.remove(&p("x")).unwrap();
    w.local.mkdir(&p("x")).unwrap();
    w.local.write(&p("x/mine"), "m").unwrap();
    w.remote.remove(&p("x")).unwrap();
    let plan = w.plan();
    assert!(plan.conflicts.is_empty());
    assert_eq!(transfers(&plan), ["mkdir-remote /x", "upload /x/mine"]);
    settle(&mut w, &[]);
}

#[test]
fn renamed_here_became_a_folder_on_the_server() {
    let mut w = synced(&["x"]);
    w.local.rename(&p("x"), &p("y")).unwrap();
    w.remote.remove(&p("x")).unwrap();
    w.remote.mkdir(&p("x")).unwrap();
    let plan = w.plan();
    // The file was deleted on the server (a new folder took its name) and
    // renamed here: ask.
    assert_eq!(
        conflict_kinds(&plan),
        [(
            "/x".into(),
            ConflictKind::DeletedChanged {
                deleted_on: Side::Remote
            }
        )]
    );
    // The new folder waits: its journal path still holds the conflict's base.
    assert!(transfers(&plan).is_empty());
    assert!(matches!(&plan.held[..], [h] if h.remote == Some(p("x"))));
    assert!(!plan.complete);
    settle(&mut w, &["x", "y"]);
}

// ---------------------------------------------------------------------
// Case, names, permissions, guards.

#[test]
fn case_only_rename_on_a_case_insensitive_disk() {
    let mut w = synced_with(World::new(true), &["readme"]);
    w.local.rename(&p("readme"), &p("README")).unwrap();
    assert_eq!(ops(&w.plan()), ["move-remote /readme -> /README"]);
    settle(&mut w, &[]);
}

#[test]
fn names_differing_only_in_case_on_a_case_insensitive_disk() {
    let mut w = synced_with(World::new(true), &[]);
    w.remote.write(&p("Notes"), "upper").unwrap();
    w.remote.write(&p("notes"), "lower").unwrap();
    let plan = w.plan();
    let problems: Vec<_> = plan
        .problems
        .iter()
        .map(|pr| (pr.path.clone(), pr.kind.clone()))
        .collect();
    assert_eq!(
        problems,
        [(p("notes"), ProblemKind::CaseClash { other: p("Notes") })]
    );
    assert_eq!(transfers(&plan), ["download /Notes"]);
}

#[test]
fn windows_names_are_not_downloaded() {
    let mut w = synced(&[]);
    w.windows_names = true;
    w.remote.write(&p("aux.txt"), "x").unwrap();
    w.remote.write(&p("fine.txt"), "y").unwrap();
    let plan = w.plan();
    assert!(
        matches!(&plan.problems[..], [pr] if pr.path == p("aux.txt") && matches!(pr.kind, ProblemKind::InvalidName(_)))
    );
    assert_eq!(transfers(&plan), ["download /fine.txt"]);
}

#[test]
fn edit_in_a_read_only_share_is_reported_not_uploaded() {
    let mut w = synced(&["share/", "share/f"]);
    w.remote.set_permissions(&p("share/f"), "RG");
    w.remote.set_permissions(&p("share"), "RG");
    w.sync_until_quiet(4).unwrap();
    w.local.write(&p("share/f"), "edited").unwrap();
    w.local.write(&p("share/new"), "new").unwrap();
    let plan = w.plan();
    let problems: Vec<_> = plan
        .problems
        .iter()
        .map(|pr| (pr.path.clone(), pr.kind.clone()))
        .collect();
    assert_eq!(
        problems,
        [
            (p("share/f"), ProblemKind::ReadOnly { action: "modify" }),
            (p("share/new"), ProblemKind::ReadOnly { action: "create" }),
        ]
    );
    assert!(transfers(&plan).is_empty());
}

#[test]
fn delete_in_a_read_only_share_is_reported() {
    let mut w = synced(&["share/", "share/f"]);
    w.remote.set_permissions(&p("share/f"), "RG");
    w.sync_until_quiet(4).unwrap();
    w.local.remove(&p("share/f")).unwrap();
    let plan = w.plan();
    let problems: Vec<_> = plan
        .problems
        .iter()
        .map(|pr| (pr.path.clone(), pr.kind.clone()))
        .collect();
    assert_eq!(
        problems,
        [(p("share/f"), ProblemKind::ReadOnly { action: "delete" })]
    );
    assert!(transfers(&plan).is_empty());
}

#[test]
fn unreadable_local_folder_is_not_deleted_on_the_server() {
    let mut w = synced(&["d/", "d/a", "d/b", "e"]);
    // The scanner couldn't list d: its contents are unknown.
    w.local.remove(&p("d/a")).unwrap();
    w.local_unknown = vec![p("d")];
    w.local.write(&p("e"), "edited").unwrap();
    let plan = w.plan();
    assert_eq!(transfers(&plan), ["upload /e (replace)"]);
    assert!(!plan.complete);
}

#[test]
fn ignored_files_are_never_synced_or_deleted() {
    let mut w = synced(&["d/", "d/f"]);
    w.local.write(&p("d/.DS_Store"), "junk").unwrap();
    w.remote.write(&p("d/~$doc.docx"), "lock").unwrap();
    assert!(ops(&w.plan()).iter().all(|o| o.starts_with("record ")));
    settle(&mut w, &[]);
    // Ignoring a synced file later doesn't delete it on the other side.
    w.ignore = engine::ignore::IgnoreRules::with_case("f", false).unwrap();
    w.local.remove(&p("d/f")).unwrap();
    assert!(transfers(&w.plan()).is_empty());
}

#[test]
fn excluded_folders_are_invisible() {
    let mut w = synced(&["keep/"]);
    w.remote.mkdir(&p("big")).unwrap();
    w.remote.write(&p("big/f"), "x").unwrap();
    w.excluded = vec![p("big")];
    assert!(transfers(&w.plan()).is_empty());
}

#[test]
fn empty_local_root_trips_the_lost_root_guard() {
    let mut w = synced(&["a", "b/", "b/c"]);
    w.local.remove(&p("a")).unwrap();
    w.local.remove(&p("b")).unwrap();
    assert_eq!(w.plan().guard, Some(Guard::LostRoot { side: Side::Local }));
}

#[test]
fn many_deletions_trip_the_mass_delete_guard() {
    let names: Vec<String> = (0..40).map(|i| format!("f{i:02}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut w = synced(&refs);
    for n in &names[..20] {
        w.local.remove(&p(n)).unwrap();
    }
    let plan = w.plan();
    assert_eq!(
        plan.guard,
        Some(Guard::MassDelete {
            side: Side::Remote,
            count: 20,
            total: 40
        })
    );
    assert_eq!(plan.deletions(), (0, 20));
}

#[test]
fn a_second_run_after_sync_does_nothing() {
    let mut w = synced(&["a/", "a/b/", "a/b/c", "d"]);
    w.remote.write(&p("a/b/c"), "changed").unwrap();
    w.local.rename(&p("d"), &p("a/d")).unwrap();
    settle(&mut w, &[]);
    let (plan, failures) = w.sync();
    assert!(
        failures.is_empty() && plan.ops.is_empty(),
        "{:#?}",
        plan.ops
    );
    assert!(plan.complete);
}

// ---------------------------------------------------------------------
// A folder deleted on one side that holds what this sync can't see on the
// other side is kept there, so those items aren't deleted with it.

fn problem_at(plan: &Plan, path: &str) -> Option<ProblemKind> {
    plan.problems
        .iter()
        .find(|pr| pr.path == p(path))
        .map(|pr| pr.kind.clone())
}

#[test]
fn a_folder_deleted_here_keeps_its_excluded_server_folders() {
    let mut w = synced(&["keep", "d/", "d/f"]);
    w.remote.mkdir(&p("d/ex")).unwrap();
    w.remote
        .write(&p("d/ex/big"), "only on the server")
        .unwrap();
    w.excluded = vec![p("d/ex")];
    w.sync_until_quiet(4).unwrap();

    w.local.remove(&p("d")).unwrap();
    let plan = w.plan();
    // The folder stays on the server as it is, with a problem saying why.
    assert!(ops(&plan).is_empty(), "{:?}", ops(&plan));
    assert_eq!(
        problem_at(&plan, "d"),
        Some(ProblemKind::HoldsUnsyncedOnServer)
    );
    w.sync_until_quiet(4).unwrap();
    assert_eq!(
        remote_content(&w, "d/ex/big").as_deref(),
        Some("only on the server")
    );
    assert_eq!(remote_content(&w, "d/f").as_deref(), Some("content of d/f"));
    assert_eq!(local_content(&w, "d/f"), None);
}

#[test]
fn a_folder_deleted_here_keeps_server_items_that_cant_be_synced() {
    let mut w = synced(&["keep", "d/", "d/f"]);
    w.remote_unknown = vec![p("d/weird")];
    w.local.remove(&p("d")).unwrap();
    let plan = w.plan();
    assert!(
        !ops(&plan).contains(&"delete-remote /d".to_owned()),
        "{:?}",
        ops(&plan)
    );
    assert_eq!(
        problem_at(&plan, "d"),
        Some(ProblemKind::HoldsUnsyncedOnServer)
    );
}

#[test]
fn a_folder_deleted_on_the_server_keeps_local_items_that_cant_be_synced() {
    let mut w = synced(&["keep", "d/", "d/f"]);
    w.local_unknown = vec![p("d/link")];
    w.remote.remove(&p("d")).unwrap();
    let plan = w.plan();
    assert!(
        !ops(&plan).contains(&"delete-local /d".to_owned()),
        "{:?}",
        ops(&plan)
    );
    assert_eq!(problem_at(&plan, "d"), Some(ProblemKind::HoldsUnsyncable));
}

// ---------------------------------------------------------------------
// Review fixes: edits inside moved folders, stale checksums, unknown paths
// without a node, long swap names.

/// The file kept its place in the folder; only the folder moved. The edit
/// goes up as a new version of the same server file.
#[test]
fn edit_inside_a_folder_renamed_here_keeps_the_server_file() {
    let mut w = synced(&["keep", "a/", "a/x"]);
    let id = w.remote.get(&p("a/x")).unwrap().file_id.clone();
    w.local.rename(&p("a"), &p("b")).unwrap();
    w.local.write(&p("b/x"), "edited").unwrap();
    let plan = w.plan();
    assert!(plan.conflicts.is_empty());
    assert_eq!(
        transfers(&plan),
        ["move-remote /a -> /b", "upload /b/x (replace)"]
    );
    settle(&mut w, &[]);
    assert_eq!(remote_content(&w, "b/x").as_deref(), Some("edited"));
    assert_eq!(w.remote.get(&p("b/x")).unwrap().file_id, id);
    assert!(w.remote.trash.is_empty(), "{:?}", w.remote.trash);
}

#[test]
fn edit_inside_a_folder_moved_here_keeps_the_server_file() {
    let mut w = synced(&["keep", "top/", "top/a/", "top/a/x", "other/"]);
    let id = w.remote.get(&p("top/a/x")).unwrap().file_id.clone();
    w.local.rename(&p("top/a"), &p("other/a")).unwrap();
    w.local.write(&p("other/a/x"), "edited").unwrap();
    let plan = w.plan();
    assert_eq!(
        transfers(&plan),
        [
            "move-remote /top/a -> /other/a",
            "upload /other/a/x (replace)"
        ]
    );
    settle(&mut w, &[]);
    assert_eq!(w.remote.get(&p("other/a/x")).unwrap().file_id, id);
    assert!(w.remote.trash.is_empty(), "{:?}", w.remote.trash);
}

#[test]
fn edit_inside_a_folder_renamed_on_the_server_keeps_the_local_file() {
    let mut w = synced(&["keep", "a/", "a/x"]);
    w.remote.rename(&p("a"), &p("b")).unwrap();
    w.remote.write(&p("b/x"), "edited remotely").unwrap();
    let plan = w.plan();
    assert!(plan.conflicts.is_empty());
    assert_eq!(
        transfers(&plan),
        ["download /b/x (replace)", "move-local /a -> /b"]
    );
    settle(&mut w, &[]);
    assert_eq!(local_content(&w, "b/x").as_deref(), Some("edited remotely"));
    assert!(w.local.trash.is_empty(), "{:?}", w.local.trash);
}

/// Folder renamed and file edited here, the same file edited on the server:
/// one file changed on both sides, not a deletion and a new file.
#[test]
fn edit_inside_a_folder_renamed_here_and_on_the_server_is_both_modified() {
    let mut w = synced(&["keep", "a/", "a/x"]);
    w.local.rename(&p("a"), &p("b")).unwrap();
    w.local.write(&p("b/x"), "edited here").unwrap();
    w.remote.write(&p("a/x"), "edited there").unwrap();
    let plan = w.plan();
    let kinds: Vec<_> = plan.conflicts.iter().map(|c| c.kind.clone()).collect();
    assert_eq!(kinds, [ConflictKind::BothModified]);
    assert_eq!(transfers(&plan), ["move-remote /a -> /b"]);
    settle(&mut w, &["b/x"]);
    assert_eq!(local_content(&w, "b/x").as_deref(), Some("edited here"));
    assert_eq!(remote_content(&w, "b/x").as_deref(), Some("edited there"));
}

/// The server kept a stale checksum while the content (and size) changed.
#[test]
fn remote_edit_with_a_stale_checksum_is_downloaded() {
    let mut w = synced(&["keep", "f"]);
    let stale = w
        .journal
        .get(&p("f"))
        .and_then(|b| b.checksum.clone())
        .unwrap_or_else(|| testkit::checksum("content of f"));
    w.remote
        .put(&p("f"), "server edit, much longer", None, Some(stale))
        .unwrap();
    assert_eq!(transfers(&w.plan()), ["download /f (replace)"]);
    settle(&mut w, &[]);
    assert_eq!(
        local_content(&w, "f").as_deref(),
        Some("server edit, much longer")
    );
}

/// An item the server lists but that can't be synced has no node. Its
/// folder's new ETag must not be recorded, or the next run would see the
/// folder as unchanged and stop reporting the item.
#[test]
fn a_server_item_that_cant_be_synced_keeps_its_folder_unrecorded() {
    let mut w = synced(&["keep", "d/", "d/f"]);
    // The folder's ETag changes; the item itself isn't in the listing (as
    // discovery leaves out names it can't use).
    w.remote.write(&p("d/weird"), "server only").unwrap();
    w.remote.remove(&p("d/weird")).unwrap();
    w.remote_unknown = vec![p("d/weird")];
    let plan = w.plan();
    assert!(
        !ops(&plan).contains(&"record /d".to_owned()),
        "{:?}",
        ops(&plan)
    );
    assert!(!plan.complete);
}

#[test]
fn a_local_item_that_cant_be_synced_keeps_its_folder_unrecorded() {
    let mut w = synced(&["keep", "d/", "d/f"]);
    w.remote.write(&p("d/new"), "theirs").unwrap();
    w.local_unknown = vec![p("d/link")];
    let plan = w.plan();
    assert_eq!(transfers(&plan), ["download /d/new"]);
    assert!(
        !ops(&plan).contains(&"record /d".to_owned()),
        "{:?}",
        ops(&plan)
    );
    assert!(!plan.complete);
}

/// The temporary name of a swap stays within name length limits.
#[test]
fn swapped_long_names_go_through_a_short_enough_temporary_name() {
    let a = "a".repeat(250);
    let b = "b".repeat(250);
    let mut w = synced(&[&a, &b]);
    w.local.rename(&p(&a), &p("tmp")).unwrap();
    w.local.rename(&p(&b), &p(&a)).unwrap();
    w.local.rename(&p("tmp"), &p(&b)).unwrap();
    let plan = w.plan();
    assert!(plan.conflicts.is_empty() && plan.problems.is_empty());
    let mut temporary = 0;
    for o in &plan.ops {
        if let Op::MoveRemote { to, .. } = &o.op {
            assert!(to.name().len() <= 250, "{to}");
            if to.name().starts_with(".bsync-swap-") {
                temporary += 1;
            }
        }
    }
    assert_eq!(temporary, 1, "{:#?}", ops(&plan));
    settle(&mut w, &[]);
    assert_eq!(remote_content(&w, &a), Some(format!("content of {b}")));
    assert_eq!(remote_content(&w, &b), Some(format!("content of {a}")));
}

// ---------------------------------------------------------------------
// Folder ETags: a folder is recorded only when the journal will agree with
// everything the server has in it, including what moved out of it.

/// The server moved `d/c` to `x/c`, where a different file was created
/// here: a clash, so `c` stays where the journal has it. `d`'s new ETag
/// (from after the move) must not be recorded, or the next run would skip
/// listing `d`, rebuild `d/c` from the journal and lose the server's move.
#[test]
fn a_held_move_out_of_a_folder_keeps_the_folder_unrecorded() {
    let mut w = synced(&["keep", "d/", "d/c", "x/"]);
    w.skip_unchanged = true;
    w.remote.rename(&p("d/c"), &p("x/c")).unwrap();
    w.local.write(&p("x/c"), "a different file").unwrap();
    let first = w.plan();
    assert_eq!(
        conflict_kinds(&first),
        [
            ("/d/c".to_owned(), ConflictKind::NameClash),
            ("/x/c".to_owned(), ConflictKind::NameClash)
        ]
    );
    assert!(
        !ops(&first).contains(&"record /d".to_owned()),
        "{:?}",
        ops(&first)
    );
    assert!(w.apply(&first).is_empty());
    // The next run lists `d` again and still sees the move.
    let second = w.plan();
    assert_eq!(conflict_kinds(&second), conflict_kinds(&first));
    assert!(transfers(&second).is_empty(), "{:?}", ops(&second));
}

/// The same with the move held by a problem at its target (a name Windows
/// can't store).
#[test]
fn a_move_out_held_by_a_problem_keeps_the_folder_unrecorded() {
    let mut w = synced(&["keep", "d/", "d/c"]);
    w.skip_unchanged = true;
    w.windows_names = true;
    w.remote.rename(&p("d/c"), &p("bad:name")).unwrap();
    let first = w.plan();
    assert!(
        matches!(&first.problems[..], [pr] if matches!(pr.kind, ProblemKind::InvalidName(_))),
        "{:?}",
        first.problems
    );
    assert!(
        !ops(&first).contains(&"record /d".to_owned()),
        "{:?}",
        ops(&first)
    );
    assert!(w.apply(&first).is_empty());
    let second = w.plan();
    assert_eq!(second.problems, first.problems);
    assert!(transfers(&second).is_empty(), "{:?}", ops(&second));
}

// ---------------------------------------------------------------------
// Ignored items keep their folder: a folder deleted on one side that holds,
// on the other side, items the ignore rules skip (not those marked
// deletable with `]`) stays there with them. The rest of it is deleted.

#[test]
fn a_folder_deleted_on_the_server_keeps_ignored_local_files() {
    let mut w = synced(&["keep", "d/", "d/f", "d/sub/", "d/sub/g"]);
    w.ignore = engine::ignore::IgnoreRules::with_case("*.key\nbuild/", false).unwrap();
    w.local.write(&p("d/secret.key"), "only here").unwrap();
    w.local.mkdir(&p("d/build")).unwrap();
    w.local.write(&p("d/build/out"), "built here").unwrap();
    w.remote.remove(&p("d")).unwrap();
    let plan = w.plan();
    assert_eq!(
        transfers(&plan),
        ["delete-local /d/f", "delete-local /d/sub"],
        "{:?}",
        ops(&plan)
    );
    assert_eq!(
        problem_at(&plan, "d"),
        Some(ProblemKind::HoldsIgnored {
            kept_on: Side::Local
        })
    );
    assert!(!plan.complete);
    let last = settle(&mut w, &["d"]);
    assert_eq!(
        local_content(&w, "d/secret.key").as_deref(),
        Some("only here")
    );
    assert_eq!(
        local_content(&w, "d/build/out").as_deref(),
        Some("built here")
    );
    assert_eq!(local_content(&w, "d/f"), None);
    assert_eq!(
        problem_at(&last, "d"),
        Some(ProblemKind::HoldsIgnored {
            kept_on: Side::Local
        })
    );
    // Once they're gone, so is the folder.
    w.local.remove(&p("d/secret.key")).unwrap();
    w.local.remove(&p("d/build")).unwrap();
    assert_eq!(transfers(&w.plan()), ["delete-local /d"]);
}

#[test]
fn a_folder_deleted_on_the_server_takes_deletable_ignored_files_along() {
    let mut w = synced(&["keep", "d/", "d/f"]);
    w.local.write(&p("d/.DS_Store"), "junk").unwrap();
    w.remote.remove(&p("d")).unwrap();
    let plan = w.plan();
    assert_eq!(transfers(&plan), ["delete-local /d"]);
    assert!(plan.problems.is_empty(), "{:?}", plan.problems);
}

/// The kept local copy of a folder left out of syncing is kept with its
/// parent when the server deletes that.
#[test]
fn a_folder_deleted_on_the_server_keeps_the_local_copy_of_an_excluded_folder() {
    let mut w = synced(&["keep", "photos/", "photos/a", "photos/raw/", "photos/raw/r"]);
    // Left out, local copy kept (as `selective::exclude` with `Keep`).
    w.excluded = vec![p("photos/raw")];
    w.journal.remove_tree(&p("photos/raw")).unwrap();
    w.sync_until_quiet(4).unwrap();
    w.remote.remove(&p("photos")).unwrap();
    let plan = w.plan();
    assert_eq!(transfers(&plan), ["delete-local /photos/a"]);
    assert_eq!(
        problem_at(&plan, "photos"),
        Some(ProblemKind::HoldsIgnored {
            kept_on: Side::Local
        })
    );
    settle(&mut w, &["photos"]);
    assert_eq!(
        local_content(&w, "photos/raw/r").as_deref(),
        Some("content of photos/raw/r")
    );
}

#[test]
fn a_folder_deleted_here_keeps_ignored_server_files() {
    let mut w = synced(&["keep", "trip/", "trip/a.jpg", "trip/sub/", "trip/sub/b.jpg"]);
    w.skip_unchanged = true;
    w.ignore = engine::ignore::IgnoreRules::with_case("*.mov", false).unwrap();
    w.remote
        .write(&p("trip/clip.mov"), "only on the server")
        .unwrap();
    w.sync_until_quiet(4).unwrap();
    // `trip` is recorded with its ETag: the next run doesn't list it.
    assert_eq!(
        w.journal
            .get(&p("trip"))
            .unwrap()
            .remote
            .as_ref()
            .unwrap()
            .etag,
        w.remote.get(&p("trip")).unwrap().etag
    );
    w.local.remove(&p("trip")).unwrap();
    let plan = w.plan();
    assert_eq!(
        transfers(&plan),
        ["delete-remote /trip/a.jpg", "delete-remote /trip/sub"],
        "{:?}",
        ops(&plan)
    );
    assert_eq!(
        problem_at(&plan, "trip"),
        Some(ProblemKind::HoldsIgnored {
            kept_on: Side::Remote
        })
    );
    settle(&mut w, &["trip"]);
    assert_eq!(
        remote_content(&w, "trip/clip.mov").as_deref(),
        Some("only on the server")
    );
    assert_eq!(remote_content(&w, "trip/a.jpg"), None);
}

/// Moved into `a` on the server, somewhere else here: the move waits for
/// the user. `a`'s ETag (with `d` inside) must not be recorded while the
/// journal still has `d` at its old place.
#[test]
fn a_held_move_into_a_folder_keeps_the_folder_unrecorded() {
    let mut w = synced(&["keep", "a/", "a/x", "d/", "d/f"]);
    w.skip_unchanged = true;
    w.local.rename(&p("d"), &p("b")).unwrap();
    w.remote.rename(&p("d"), &p("a/d")).unwrap();
    let first = w.plan();
    assert!(
        matches!(&first.conflicts[..], [c] if matches!(c.kind, ConflictKind::BothMoved { .. })),
        "{:?}",
        conflict_kinds(&first)
    );
    assert!(
        !ops(&first).contains(&"record /a".to_owned()),
        "{:?}",
        ops(&first)
    );
    assert!(w.apply(&first).is_empty());
    let second = w.plan();
    assert_eq!(conflict_kinds(&second), conflict_kinds(&first));
}

/// The server folder was deleted and created again (a new file id: `rm -rf
/// proj && git clone … proj` elsewhere), and the local copy holds ignored
/// items. The new server folder takes the place of the old one: no
/// conflict, the old files go, the new ones come, the ignored ones stay.
#[test]
fn a_folder_recreated_on_the_server_merges_with_a_local_copy_holding_ignored_items() {
    let mut w = synced(&[
        "keep",
        "proj/",
        "proj/a",
        "proj/old",
        "proj/src/",
        "proj/src/m",
    ]);
    w.skip_unchanged = true;
    w.ignore = engine::ignore::IgnoreRules::with_case("node_modules/\n.env", false).unwrap();
    w.local.mkdir(&p("proj/node_modules")).unwrap();
    w.local.write(&p("proj/node_modules/x"), "dep").unwrap();
    w.local.write(&p("proj/.env"), "secret").unwrap();
    w.sync_until_quiet(4).unwrap();
    let old_id = w.remote.get(&p("proj")).unwrap().file_id.clone();
    w.remote.remove(&p("proj")).unwrap();
    w.remote.mkdir(&p("proj")).unwrap();
    w.remote.write(&p("proj/a"), "content of proj/a").unwrap();
    w.remote.write(&p("proj/new"), "new").unwrap();
    w.remote.mkdir(&p("proj/src")).unwrap();
    w.remote.write(&p("proj/src/m"), "changed").unwrap();
    assert_ne!(w.remote.get(&p("proj")).unwrap().file_id, old_id);
    let plan = w.plan();
    assert!(plan.conflicts.is_empty(), "{:?}", conflict_kinds(&plan));
    assert!(plan.problems.is_empty(), "{:?}", plan.problems);
    assert_eq!(
        transfers(&plan),
        [
            "delete-local /proj/old",
            "download /proj/a (replace)",
            "download /proj/new",
            "download /proj/src/m (replace)"
        ]
    );
    let last = settle(&mut w, &[]);
    assert!(last.conflicts.is_empty() && last.problems.is_empty());
    assert_eq!(local_content(&w, "proj/.env").as_deref(), Some("secret"));
    assert_eq!(
        local_content(&w, "proj/node_modules/x").as_deref(),
        Some("dep")
    );
    assert_eq!(local_content(&w, "proj/new").as_deref(), Some("new"));
    assert_eq!(local_content(&w, "proj/src/m").as_deref(), Some("changed"));
    assert_eq!(local_content(&w, "proj/old"), None);
    assert!(w.local.get(&p("proj")).is_some());
}

/// The same, created again under a name that differs only in case, on a
/// disk that ignores case: the local folder (with its ignored items) is
/// renamed to the new name, not kept beside it.
#[test]
fn a_folder_recreated_on_the_server_in_another_case_merges_with_a_local_copy_holding_ignored_items()
{
    let mut w = synced_with(World::new(true), &["keep", "proj/", "proj/a", "proj/old"]);
    w.ignore = engine::ignore::IgnoreRules::with_case(".env", true).unwrap();
    w.local.write(&p("proj/.env"), "secret").unwrap();
    w.sync_until_quiet(4).unwrap();
    w.remote.remove(&p("proj")).unwrap();
    w.remote.mkdir(&p("Proj")).unwrap();
    w.remote.write(&p("Proj/a"), "content of proj/a").unwrap();
    let plan = w.plan();
    assert!(plan.conflicts.is_empty(), "{:?}", conflict_kinds(&plan));
    assert!(plan.problems.is_empty(), "{:?}", plan.problems);
    let last = settle(&mut w, &[]);
    assert!(last.conflicts.is_empty() && last.problems.is_empty());
    assert_eq!(w.local.get(&p("proj")).unwrap().path, p("Proj"));
    assert_eq!(local_content(&w, "Proj/.env").as_deref(), Some("secret"));
    assert_eq!(
        local_content(&w, "Proj/a").as_deref(),
        Some("content of proj/a")
    );
    assert_eq!(local_content(&w, "Proj/old"), None);
}
