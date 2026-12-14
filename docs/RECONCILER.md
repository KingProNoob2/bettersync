# The reconciler

The reconciler decides what a sync run does. It compares the **base** (the journal: what both sides last agreed on) with the **local** scan and the **remote** listing, and returns a **plan**: ops with dependencies, conflicts, problems, held items and an optional guard.

It is pure (`engine::reconcile`): no I/O, no clock, no randomness. Everything below is tested without a disk or a server: cell by cell in `crates/engine/tests/decision_table.rs`, and with random histories in `crates/engine/tests/convergence.rs`.

For the policy behind the decisions (always ask when in doubt), see §3 and §7 of [PLAN.md](PLAN.md).

## Inputs and outputs

```rust
let plan = reconcile(&Input { scope, base, local, local_unknown, local_kept, local_ignored,
                              remote, remote_unknown, remote_scope_permissions, journal_total },
                     &Options { … });
```

- **`scope`**: the directory being reconciled (the root for a full run). All three sides cover it completely, so an item missing from `remote` really is gone from the server. One exception: the contents of a folder that is *settled* all the way down may be left out of all three sides together (see Trimming).
- **`local_unknown` / `remote_unknown`**: subtrees that couldn't be read (unreadable folders, failed listings, symlinks and other scanner problems). Nothing at or below them changes on either side, and the plan is not `complete`.
- **`local_kept`**: local folders holding names the scanner can't use. **`local_ignored`**: local folders directly holding items the ignore rules skip and that aren't marked deletable (`]`); the scanner doesn't return those as entries. Both keep a folder from being deleted here with them (see Fates).
- **`Options`**: ignore rules, selective-sync exclusions, build output folders (hidden on every side, deletable), whether the local disk is case-insensitive, whether to refuse names Windows can't store, `trust_size_and_mtime` (for adopting folders in Phase 6), and the mass-delete thresholds.

The plan:

| Field | Meaning |
|---|---|
| `ops` | `Op`s in an order where each comes after its `deps` (indexes of earlier ops). Paths are where things are when the op runs. |
| `conflicts` | Items paused until the user decides (§7). Nothing in them is touched. |
| `problems` | Items that can't be synced and need a fix, not a decision: `CaseClash`, `InvalidName`, `ReadOnly`, and folders kept because deleting them would take unsynced items along (`HoldsUnsyncable`, `HoldsUnsyncedOnServer`, `HoldsIgnored`). |
| `held` | Items left alone because they'd end up inside a conflict or problem, or because their path is still taken by one. Listed so the UI can say what they wait for. |
| `guard` | `LostRoot` or `MassDelete`: don't run without the user's go-ahead. The full plan is still returned so the UI can show it. |
| `complete` | Nothing was left out. Only then may the scope's ETag be recorded. |

### Ops

| Op | What the executor does |
|---|---|
| `MkdirLocal`, `MkdirRemote` | Create a directory. |
| `Upload { if_match }` | `PUT` with `If-Match: <etag>` when replacing a known version, `If-None-Match: *` for a new file. |
| `Download { replace }` | Download, then replace the local file only if it still has the scanned size and mtime (`LocalGuard`). `None`: there must be no file. |
| `MoveLocal`, `MoveRemote` | Rename or move; the target must not exist. Carries the journal subtree move. |
| `DeleteLocal { guard }` | Move to the OS trash; files only if unchanged since the scan. |
| `DeleteRemote { if_match }` | `DELETE` (to the server trash bin) with `If-Match`. A folder's ETag covers everything inside, so nothing changed since the listing is lost. `if_match: None` when this plan's own earlier ops changed something inside the folder: the executor lists it again and deletes only if it holds nothing unexpected. |
| `Record`, `JournalMove`, `Forget` | Journal only: both sides already agree. |

## Trimming (`trim.rs`)

Before reconciling, the engine passes the three sides through `reconcile::trim`. An item is *settled* when the journal has it, and both sides have it at the same path, with the same kind and exactly the recorded state (local: device, inode, size, mtime; server: file id, ETag, mtime, size, permissions). A settled folder whose whole subtree is settled on every side, with nothing unknown or kept in it, needs nothing, so its contents are left out of all three sides. The folder itself stays, so its name still takes part in clashes.

For leaving out a folder's *contents*, its own ETag, mtime and size don't count (only its kind, local device and inode, and server file id and permissions): they only sum up what's inside, and that is compared item by item. Each upload changes its folder's ETag (and its parents') on the server, so after uploading into every folder, every folder used to keep all its contents, and the reconciler saw every file. Now those folders are kept with their new state, their files are left out, and the plan records the new ETags.

This doesn't change the plan. Anything moved, deleted or created on any side makes its old and new parents (and their ancestors) unsettled, so they keep all their contents: deletions are still checked against everything inside, a new name against all its siblings, and a move is matched by inode or file id against its journal row. `trim` also fills in what the engine only knows to be as in the journal (server folders whose ETag didn't change, and the unscanned rest of a targeted run), and only where it isn't left out. With 100,000 files and little changed, the reconciler sees a few hundred items.

The property tests check that trimming doesn't change any plan (below).

## Pipeline

### 1. Nodes (`build.rs`)

Every base item, local item and remote item is matched to a **node**, which is one item's identity across the three trees. Local items match base items by `(device, inode)`, remote items by `oc:fileid`, in these passes:

1. Same identity, same path.
2. Same identity, different path: a **move**. A local file is believed to have moved only if its size and mtime are unchanged. Otherwise an editor's "write new file, rename over old" could look like a move from somewhere else. Directories always count. So does a file that kept its own place, the same name in the same parent node, when only a folder above it moved: that's an edit inside a moved folder, not a move (tests `edit_inside_a_folder_renamed_here_*`).
3. Same path, same kind, different identity: the same item (an editor's save-by-replace, a restore from a backup, a folder deleted and created again on the server). On a case-insensitive disk, a server folder created again under a name differing only in case also takes the place of the old one when the local copy holds hidden items (see Fates), since that copy can't be deleted and both can't exist here (tests `a_folder_recreated_on_the_server_*`).
4. Anything else is new. Two new items, one per side, at the same final parent and name are merged into one node, top-down, so new folders on both sides merge.

Before matching, **visibility** drops items that are ignored, excluded by selective sync, or outside the scope, together with everything inside them. Dropped items are invisible on every side, so ignoring a synced file later never deletes it anywhere.

A **type change** (file → folder) doesn't match in pass 3, so it becomes the old node, deleted on that side, plus a new node.

### 2. Placement

Each node gets a final parent and name. A node moved on one side takes that side's place. A node moved to different places on both sides is a `BothMoved` conflict and stays at its base place. If the moves would form a cycle (`a` moved into `b` here, `b` into `a` on the server), the nodes that moved get a `MoveCycle` conflict and go back to their base places.

### 3. Fates (deletions)

| Present | Fate |
|---|---|
| on both sides, or new | `Live` |
| on one side only, and nothing changed on the other since the base | `Delete { on }` the side where it still is |
| on neither | `Gone` (journal forgets it) |
| on one side only, but something changed on the other | `Kept`: nothing is deleted, the changed parts get a `DeletedChanged` conflict |

"Nothing changed on the other side" is checked recursively. For the node itself, it means not moved and (for files) same content. For a folder, every child of the base and every child the folder ends up with must be deletable too. A file created in the folder on the other side, or moved into it there, makes it not deletable. A child moved *out* on the side where the folder is gone is fine: it moves out on the other side before the folder is deleted.

**Things the sync can't see.** A folder is also not deletable on a side where it holds something the plan has no node for, since a recursive delete would take that along. Deleted on the server, the local folder is kept if it holds local items that can't be synced (`local_kept`) or anything in `local_unknown` (symlinks, unreadable folders): problem `HoldsUnsyncable`. Deleted here, the server folder is kept if it holds anything in `remote_unknown` (items with unusable names, failed listings) or a folder left out by selective sync (`excluded`, which includes undecided large folders): problem `HoldsUnsyncedOnServer`. The folder then stays as it is, contents included, until the user deletes it on that side (tests `a_folder_deleted_here_keeps_*`, `a_folder_deleted_on_the_server_keeps_*`).

Items hidden by the ignore rules or by selective sync are dropped before matching (see Visibility), so they have no node either. A folder that holds, on the side where it would be deleted, an ignored item not marked deletable with `]` (local: `local_ignored`, or ignored items in `local`; server: ignored items in the listing), or the kept local copy of an excluded folder, is not deletable there: its other contents are judged one by one as usual and deleted if they can be, and the folder stays with what it hides, with the problem `HoldsIgnored { kept_on }`. Only the top-most such folder is reported. Items marked deletable (`.DS_Store`, `Thumbs.db`, …) don't keep a folder. A server folder whose ETag didn't change isn't listed (see Discovery in [ARCHITECTURE.md](ARCHITECTURE.md#discovery)), and the journal has no rows for what it hides, so the engine lists a folder in full before it may be deleted on the server: a synced folder missing from the local scan, at or inside an unlisted one, is listed with everything in it (`discovery::list_unchanged`). (Tests `a_folder_deleted_*_keeps_ignored_*`, `a_folder_deleted_on_the_server_keeps_the_local_copy_of_an_excluded_folder`, `a_folder_deleted_on_the_server_takes_deletable_ignored_files_along`, and `tests/ignored.rs` through `sync_once`.)

**Partial base rows.** A base row may have only one side's state (conflict resolutions write them, see [ARCHITECTURE.md](ARCHITECTURE.md#conflicts)). It means the item isn't on the other side yet. Missing there is not a deletion: the node is `Live`, its content step creates it on that side (upload or mkdir, download or mkdir), and a folder with such a child is not deletable on that side. Only a side the base knows can be "gone".

A remote delete needs the `D` permission on the top-most deleted item; otherwise it's a `ReadOnly { action: "delete" }` problem.

### 4. Names and permissions

- **Clashes.** Two nodes with the same final parent and name are a `NameClash` conflict, except a new folder against a new file, which is `BothCreated`. On a case-insensitive disk, names that differ only in case are a `CaseClash` problem. The name already on the disk keeps its place (otherwise the first in byte order); the others aren't synced here.
- **Windows names** (`windows_names`): remote names Windows can't store become `InvalidName` problems and aren't downloaded.
- **Server permissions** (`oc:permissions`). Creating a file needs `C` on the parent folder, creating a folder needs `K` (at the top of the scope, the scope's own permissions count). Modifying needs `W`. Renaming needs `N`; moving to another folder needs `V`, plus `C` or `K` on the target folder. Refused changes are `ReadOnly` problems, and the local change is left as it is.

### 5. Content

For a live file present on both sides:

| Local changed | Remote changed | Result |
|---|---|---|
| no | no | nothing, or `Record` if only metadata drifted (a touch) |
| yes | no | `Upload` |
| no | yes | `Download` |
| yes | yes | `Record` if equal, else a `BothModified` conflict |

- **Local changed** means size or mtime differ from the base and no checksum shows it's the same.
- **Remote changed** means the ETag or the size differs and no checksum shows it's the same. (Nextcloud can keep a file's ETag when it is written again within the same second, so a new size counts on its own.)
- A checksum shows it's the same only with the same size too. A stale server checksum must not hide a new version (test `remote_edit_with_a_stale_checksum_is_downloaded`).
- **Equal** means the checksums match. With `trust_size_and_mtime`, the same size and the same mtime to the second also count as equal.

A new file on one side is transferred, and a new folder is created. A node new on both sides is `Record`ed (a folder: merged) if equal, else a `BothCreated` conflict.

**Hash candidates.** `hash_candidates()` lists the local files whose checksum could change the plan: changed on both sides, created on both sides with the same size, or a new mtime with the same size (maybe only touched). The engine hashes those and reconciles again with the checksums filled in. That's how a touched file, or the same edit made on both sides, costs no transfer and raises no conflict.

### 6. Blocking

A node is **blocked** if it's frozen (conflict, problem, inside an unknown subtree) or its final parent is blocked. Deleted nodes use their base parent. Nothing blocked gets an op. Blocked nodes outside the frozen item on some side are reported in `held`.

### 7. Scheduling (`schedule.rs`)

The decisions become concrete ops by running them against three simulated trees: local, remote and journal. In each round, every remaining action whose preconditions hold in the simulation is emitted and applied:

- **Move**: the source is where expected, the target's parent exists and the target name is free (case-insensitively on such disks).
- **Delete**: only doomed items are left inside. Moves out of a folder therefore come before its delete.
- **Create** (mkdir, upload, download): the parent exists and the name is free. Parents come before children.
- **JournalMove** and **Forget** for changes both sides already made.

If a round emits nothing while actions remain, a **swap** is broken: one item in a chain of moves into each other's names moves to a temporary name (`.bsync-swap-N-<name>`, with `<name>` cut short so the whole stays within 250 bytes, which fits the server's limit and every local file system's) first. Anything still left is reported: a NameClash conflict if its target is occupied by an item it doesn't know (a CaseClash problem if only the case differs), or `held`.

**Dependencies** come from the paths ops touch, in three namespaces (local, remote, journal). An op depends on every earlier op touching the same path, an ancestor, or (for moves and deletes, which act on whole subtrees) anything inside its path. The executor can run independent ops in parallel and stay correct.

**ETags.** `DeleteRemote` carries the folder's listed ETag, unless an earlier op of this plan changed something inside it (tracked per node, so it also works when the folder itself moved): then `if_match` is `None`. Folder ETags are recorded at the end, deepest first, and only for folders whose whole subtree is clean. A folder with a conflict inside keeps its old ETag, so the next run lists it again. "Inside" counts the journal's and the server's placement as well as the final one: a node held (blocked or left unordered) where the journal or the server has it in a folder, for example moved out of it on the server into a clash, keeps that folder unrecorded. Its ETag already says the node moved, the journal doesn't yet, and a recorded ETag would let the next run skip the folder and rebuild the node at its old place from the journal (tests `a_held_move_*_keeps_the_folder_unrecorded`). So does a folder with an unknown path at or below it, even one that has no node (an unusable server name, a local symlink): otherwise the next run would skip the folder and stop reporting it (tests `a_*_item_that_cant_be_synced_keeps_its_folder_unrecorded`).

### 8. Guards

Checked last, on the final plan:

- **LostRoot**: a full run (root scope) where the journal isn't empty, nothing is unknown, and one side is empty while the other isn't. Usually an unmounted drive or a wrong server path.
- **MassDelete**: a side would lose more than 500 items, or more than 25 % of the journal and at least 10. The minimum keeps small folders from tripping it on every cleanup. Items inside deleted folders are counted.

## Decision table

Every cell has a named test in `crates/engine/tests/decision_table.rs`. "Here" is local, "server" is remote. Each test also runs the plan to quiescence in the `testkit` model and checks both sides agree, except the paths left for the user.

### One side changed

| Here | Server | Result | Test |
|---|---|---|---|
| new file | — | upload | `local_new_file_is_uploaded` |
| new folder | — | mkdir on server, then its contents | `local_new_folder_is_created_with_contents` |
| — | new file | download | `remote_new_file_is_downloaded` |
| — | new folder | mkdir here, then its contents | `remote_new_folder_is_created_with_contents` |
| edited | — | upload with `If-Match` | `local_edit_is_uploaded_over_the_known_version` |
| — | edited | download, guarded | `remote_edit_is_downloaded` |
| — | edited, stale checksum (new size) | download | `remote_edit_with_a_stale_checksum_is_downloaded` |
| touched (same size, new mtime) | — | journal only | `local_touch_only_updates_the_journal` |
| saved with the same content (new inode) | — | journal only | `editor_save_with_same_content_only_updates_the_journal` |
| deleted | — | delete on server | `local_delete_is_deleted_on_the_server` |
| — | deleted | to the local trash | `remote_delete_goes_to_the_local_trash` |
| folder deleted | — | one server delete | `local_folder_delete_is_one_op` |
| — | folder deleted | one local trash | `remote_folder_delete_is_one_op` |
| renamed | — | server `MOVE` | `local_rename_is_a_server_move` |
| — | renamed | local rename | `remote_rename_is_a_local_move` |
| folder moved | — | one server `MOVE` | `local_folder_move_is_one_server_move` |
| — | folder moved | one local move | `remote_folder_move_is_one_local_move` |
| file became folder | — | delete file, create folder | `local_file_became_a_folder` |
| — | folder became file | delete folder, download file | `remote_folder_became_a_file` |

### Both sides changed

| Here | Server | Result | Test |
|---|---|---|---|
| edited | edited, same content | journal only | `both_edited_to_the_same_content_is_no_conflict` |
| edited | edited, different | `BothModified`, rest of folder syncs | `both_edited_differently_is_a_conflict` |
| new file | new file, same content | journal only | `both_created_the_same_file_is_no_conflict` |
| new file | new file, different | `BothCreated` | `both_created_different_files_is_a_conflict` |
| new folder | new folder | merged | `both_created_a_folder_merges_the_contents` |
| new file | new folder | `BothCreated` | `file_and_folder_created_at_the_same_path_is_a_conflict` |
| edited | deleted | `DeletedChanged` (ask) | `edited_here_deleted_on_the_server_asks` |
| deleted | edited | `DeletedChanged` (ask, Q1) | `deleted_here_edited_on_the_server_asks` |
| deleted | deleted | journal forgets | `deleted_on_both_sides_is_forgotten` |
| edited | renamed | rename here, then upload | `edited_here_renamed_on_the_server_does_both` |
| renamed | edited | rename on server, then download | `renamed_here_edited_on_the_server_does_both` |
| renamed | renamed the same | journal move | `renamed_the_same_way_on_both_sides` |
| renamed | renamed differently | `BothMoved` (ask, Q2) | `renamed_differently_on_both_sides_asks` |
| deleted | renamed | `DeletedChanged` (ask) | `deleted_here_renamed_on_the_server_asks` |
| renamed | deleted | `DeletedChanged` (ask) | `renamed_here_deleted_on_the_server_asks` |
| file became folder | edited | `TypeChanged` | `file_became_a_folder_here_and_was_edited_on_the_server` |
| edited | file became folder | `TypeChanged` | `edited_here_became_a_folder_on_the_server` |
| file became folder | file became folder | folders merged | `file_became_a_folder_on_both_sides_merges` |
| deleted | file became folder | old file forgotten, folder downloaded | `deleted_here_became_a_folder_on_the_server` |
| file became folder | deleted | old file forgotten, folder uploaded | `became_a_folder_here_deleted_on_the_server` |
| renamed | file became folder | `DeletedChanged`; the new folder is held until it's resolved, because the journal path is still taken | `renamed_here_became_a_folder_on_the_server` |

### Folders and their contents

| Here | Server | Result | Test |
|---|---|---|---|
| folder deleted | file inside edited | `DeletedChanged` for the file; untouched files deleted; folder kept | `folder_deleted_here_with_an_edit_inside_on_the_server` |
| new file inside | folder deleted | `DeletedChanged` for the file; the rest deleted here | `folder_deleted_on_the_server_with_a_new_file_inside_here` |
| file moved into folder | folder deleted | `DeletedChanged` for the file, like a new file | `moved_into_a_folder_deleted_on_the_server_asks` |
| file moved out, then folder deleted | — | move first, then delete | `moved_out_of_a_folder_then_folder_deleted` |
| folder renamed | new file inside | rename on server, download into the new name | `folder_renamed_here_with_a_new_file_inside_on_the_server` |
| file inside edited | folder renamed | rename here, upload into the new name | `folder_renamed_on_the_server_with_an_edit_inside_here` |
| folder renamed or moved, file inside edited | — | server `MOVE`, then upload over the same server file | `edit_inside_a_folder_renamed_here_keeps_the_server_file`, `edit_inside_a_folder_moved_here_keeps_the_server_file` |
| — | folder renamed, file inside edited | local move, then download | `edit_inside_a_folder_renamed_on_the_server_keeps_the_local_file` |
| folder renamed, file inside edited | file edited | server `MOVE`; `BothModified` for the file | `edit_inside_a_folder_renamed_here_and_on_the_server_is_both_modified` |
| `a` moved into `b` | `b` moved into `a` | `MoveCycle` for both | `moves_into_each_other_are_a_cycle_conflict` |

### Names

| Situation | Result | Test |
|---|---|---|
| renamed here onto a name created on the server | `NameClash` for both | `rename_onto_a_name_created_on_the_other_side_is_a_clash` |
| two files swapped names | three moves via a temporary name | `swapped_names_go_through_a_temporary_name` |
| two long names swapped | the temporary name is cut to 250 bytes | `swapped_long_names_go_through_a_short_enough_temporary_name` |
| case-only rename on a case-insensitive disk | server `MOVE` | `case_only_rename_on_a_case_insensitive_disk` |
| server names differ only in case, case-insensitive disk | first synced, `CaseClash` for the other | `names_differing_only_in_case_on_a_case_insensitive_disk` |
| server name Windows can't store | `InvalidName`, not downloaded | `windows_names_are_not_downloaded` |

### Permissions, visibility, guards

| Situation | Result | Test |
|---|---|---|
| edit or new file in a read-only share | `ReadOnly` ("modify", "create"), nothing uploaded | `edit_in_a_read_only_share_is_reported_not_uploaded` |
| delete in a read-only share | `ReadOnly` ("delete") | `delete_in_a_read_only_share_is_reported` |
| unreadable local folder | its contents untouched, plan not complete | `unreadable_local_folder_is_not_deleted_on_the_server` |
| item that can't be synced (no node) | its folders' ETags not recorded, plan not complete | `a_server_item_that_cant_be_synced_keeps_its_folder_unrecorded`, `a_local_item_that_cant_be_synced_keeps_its_folder_unrecorded` |
| ignored files, and files ignored after syncing | never synced or deleted | `ignored_files_are_never_synced_or_deleted` |
| selective-sync excluded folder | invisible | `excluded_folders_are_invisible` |
| build output (`target` next to `Cargo.toml`, `build` next to `build.gradle`, a tagged `target`) | invisible on every side, never uploaded or downloaded; a synced folder that becomes build output is left alone; it doesn't keep a deleted project | `tests/ignored.rs`: `build_output_is_neither_uploaded_nor_downloaded`, `a_synced_folder_that_becomes_build_output_is_left_alone`, `deleting_a_project_takes_its_build_output_along`, `a_tagged_target_folder_is_build_output_anywhere` |
| folder deleted on the server, ignored files in it here | the rest deleted; the folder stays with them, `HoldsIgnored` | `a_folder_deleted_on_the_server_keeps_ignored_local_files` |
| the same, only deletable (`]`) ignored files | folder deleted with them | `a_folder_deleted_on_the_server_takes_deletable_ignored_files_along` |
| folder deleted on the server, kept local copy of an excluded folder in it | the rest deleted; the folder stays with it, `HoldsIgnored` | `a_folder_deleted_on_the_server_keeps_the_local_copy_of_an_excluded_folder` |
| folder deleted here, server files ignored here in it | the rest deleted on the server; the folder stays there with them, `HoldsIgnored` | `a_folder_deleted_here_keeps_ignored_server_files` |
| move out of or into a folder held by a conflict or problem | the folder's ETag not recorded | `a_held_move_out_of_a_folder_keeps_the_folder_unrecorded`, `a_move_out_held_by_a_problem_keeps_the_folder_unrecorded`, `a_held_move_into_a_folder_keeps_the_folder_unrecorded` |
| local root emptied | `LostRoot` | `empty_local_root_trips_the_lost_root_guard` |
| half the files deleted | `MassDelete` | `many_deletions_trip_the_mass_delete_guard` |
| second run after a sync | no ops | `a_second_run_after_sync_does_nothing` |

Unit tests in `crates/engine/src/reconcile/tests.rs` cover hash candidates, subtree scopes and an unchanged tree. An ignored benchmark there reconciles 101k items: about 0.17 s when nothing changed and 0.36 s for a first sync where everything is new (release build, M-series Mac).

## Property tests

`crates/engine/tests/convergence.rs` uses proptest to generate random worlds: a synced starting tree, then random edits on each side. Edits include writes, replaces (new inode), touches, mkdirs, removes, renames and moves, same-content writes with checksums, and the same edit on both sides. Names are drawn from a small set that includes a case variant, so collisions, case clashes and swaps are common. Each case picks a case-sensitive or a case-insensitive disk. Each case is synced to quiescence with the `testkit` model executor, which checks every op's preconditions the way the real executor will (guards, `If-Match`, parents, free targets, dependency order). Then:

1. **No failures.** No op is refused by the model.
2. **Quiescence.** It settles within a few runs, and one more run plans nothing new, with the same conflicts.
3. **Convergence.** Both sides and the journal agree on everything outside conflicts, problems and held items.
4. **Completeness.** `complete` is true whenever nothing was left out.
5. **No loss.** Every file content that existed after the edits still exists on some side or in a trash.
6. **Trimming and ETags change nothing.** The plan with settled folders left out and unchanged server folders not listed (`World::plan` with `skip_unchanged`, as the engine plans: their contents come from the journal) equals the plan from the whole input. About half the generated cases have something to leave out. Every run plans this way, so a folder ETag recorded while the journal disagrees with the server shows up as a difference in a later run.

A second property, `edits_during_a_run_lose_nothing`, makes more edits between planning and executing, the way a user would while a sync runs. The guards must catch them, and nothing may be lost.

The default is 512 cases per property (`PROPTEST_CASES` to change it). 100,000 cases per property pass in about 50 s in a release build. `cargo test -p engine --test convergence -- --ignored --nocapture coverage_statistics` prints how often each conflict and op kind occurs in the generated cases. Every kind is exercised.

## The `testkit` model

`crates/testkit` holds in-memory fakes: `MemFs` (inodes, case-insensitive mode, a trash), `MemServer` (file ids kept across moves, ETags that bubble up to the root, permissions, a trash bin) and `MemJournal`. `World` ties them together. It scans, plans in two passes (`hash_candidates`, then with checksums) and applies plans with strict precondition checks. With `skip_unchanged` it lists the server as discovery does: a folder whose ETag and file id match the journal isn't listed (except folders missing locally, as the engine lists those), and `trim` fills in its contents from the journal. It is a model of the executor, not the executor. The real executor (`engine::exec`) runs against the `Remote` trait, which `testkit::MemRemote` implements over the same `MemServer`, and `crates/engine/tests/executor.rs` checks it on a real disk, with faults at every server call.
