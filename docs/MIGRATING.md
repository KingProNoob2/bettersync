# Moving from the official Nextcloud client

BetterSync can take over a folder the official client syncs **without
downloading it again**. It reads the official client's record of what was
synced (the `.sync_*.db` file in the folder), so only files changed since
then are transferred.

## Before you start

- **Let the official client finish syncing**, so nothing is half-done.
- **Quit the official client** (its menu → Quit). BetterSync refuses to
  take over a folder while it's running: two clients syncing one folder undo
  each other's work.
- **Virtual files:** BetterSync doesn't do virtual files (files that are
  only downloaded when opened) yet. If the official client uses them for
  this folder, either make the folder "Always available locally" there first
  and let it download, or expect BetterSync to download the files that were
  only placeholders. The official client's placeholder files
  (`report.pdf.nextcloud`) are never synced; once the real file is
  downloaded, the placeholder can be deleted.

## Taking over

1. Start BetterSync. The setup window opens.
2. **Server:** it suggests the server the official client uses. Choose
   **Log in…**: your browser opens your server's login page, where you grant
   access. BetterSync gets its own app password; it doesn't reuse the
   official client's.
3. **Folder:** BetterSync shows "The official Nextcloud client syncs …
   here". Choose **Use it**, which fills in the folder and the server folder.
   Leave **Take over the files already in this folder** checked.
4. **What to sync:** the folders you had excluded in the official client
   are taken over with the folder and stay excluded; you can leave out more
   here.
5. Finish. The first sync compares the folder with the server and transfers
   only what changed since the official client last synced.

From the command line, `bsync adopt LOCAL REMOTE` does the same, and
`bsync official` lists what the official client syncs.

## Afterwards

- **Remove the folder from the official client** (its settings, the
  folder's "…" menu → Remove folder sync connection), or uninstall it. If
  both are started later on the same folder, they fight over it. Removing
  the connection doesn't delete any files.
- **Turn off the official client's start at login.** BetterSync's is offered
  at the end of its setup, and can be changed in its settings ("Start
  BetterSync when you log in").
- The `.sync_*.db` file can stay. BetterSync doesn't use it after the
  takeover. Delete it once you're sure you won't go back.
- **Ignored files:** BetterSync doesn't import the official client's ignore
  list. It ignores the usual temporary files and build output (a Rust
  project's `target`, Gradle and Android `build` folders, Swift's `.build`)
  by itself; add your own patterns in **Settings → Ignored files → Edit the
  patterns…**.

## What's different

- **Conflicts aren't resolved for you.** When a file changed both here and
  on the server, BetterSync waits for you to choose: keep yours, the
  server's, or both. The tray menu and the window list them.
- **Deletions go to the trash**, and BetterSync stops and asks before a sync
  would delete most of a folder, or everything in it (a drive that isn't
  connected, for example).
- **It may wait on battery.** Below 20 % on battery, or in Low Power Mode (macOS),
  syncing waits until the computer is charging (or Low Power Mode is off);
  the status says why.
- **Folders that are new on the server and larger than 500 MB** wait for you
  to download them (one click, from the notification or the menu bar window),
  so a big share doesn't fill your disk unasked. A folder's first sync isn't
  held up: it downloads everything you chose.
- **One account for now.** Several accounts are planned.

## Going back

Quit BetterSync, turn off its start at login, and add the folder in the
official client again. It compares the folder with the server and downloads
nothing that's already the same.
