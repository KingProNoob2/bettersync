# Troubleshooting

## First: the status and the logs

The tray icon's menu says what BetterSync is doing. For a folder that
"needs your attention", open **Settings**: each folder says what's wrong, and
the **Sync problems** window lists every file that failed or can't be synced,
with the reason.

**Logs** are daily files, `bettersync.YYYY-MM-DD.log` (**Settings → Open
the logs folder**), in:

| System | Folder |
|---|---|
| macOS | `~/Library/Application Support/dev.bettersync.BetterSync/logs` |
| Windows | `%LOCALAPPDATA%\bettersync\BetterSync\data\logs` |
| Linux | `~/.local/share/bettersync/logs` |

For more detail, start BetterSync with the environment variable
`BETTERSYNC_LOG=debug` (or `info,nc_api=debug` for just the server
conversation).

**Reporting a bug:** **Settings → Create a debug bundle** puts a folder on
your desktop with the settings (no passwords), the current status and the
recent logs. The logs contain file and folder names: look through it before
you share it.

## Installing and starting

### macOS won't open BetterSync

Beta builds aren't notarized by Apple yet. See
[Installing → macOS](INSTALL.md#macos) for **Open Anyway**.

### macOS doesn't show BetterSync's notifications

macOS only shows notifications from signed apps, and beta builds are only
ad-hoc signed. The tray icon still shows the status. Notifications will work
once releases are signed with a Developer ID.

### Windows says "Windows protected your PC"

Beta builds aren't code-signed yet. Choose **More info**, then **Run
anyway**.

### There's no tray icon on Linux

GNOME needs the
[AppIndicator and KStatusNotifierItem Support](https://extensions.gnome.org/extension/615/appindicator-support/)
extension to show tray icons. Ubuntu has it built in. After installing it,
log out and in again.

### The window doesn't open on Linux

BetterSync draws its window with Vulkan. Check that Vulkan works:

```bash
vulkaninfo --summary
```

(`vulkaninfo` is in the `vulkan-tools` package.) If it lists no device:

- **AMD and Intel GPUs:** install Mesa's Vulkan drivers
  (`mesa-vulkan-drivers` on Debian and Ubuntu, `mesa-vulkan-drivers` or
  `vulkan-radeon` / `vulkan-intel` elsewhere).
- **NVIDIA:** use NVIDIA's own driver; nouveau's Vulkan support depends on the
  GPU and the Mesa version.
- **Virtual machines and GPUs without Vulkan:** Mesa's software renderer
  (lavapipe, part of `mesa-vulkan-drivers`) works, more slowly.

Syncing doesn't need the window: the tray menu shows the status, and
`bsync` does everything from the command line.

### Nothing seems to happen when I start it

BetterSync has no Dock or taskbar icon: look for its icon in the menu bar or
the notification area (on Windows, it may be in the overflow behind the ^
arrow). Only one copy runs at a time; starting it again opens the running
copy's window.

### "The server's certificate isn't trusted"

Your server uses a certificate this computer doesn't trust: a self-signed
one, one from your own certificate authority, or one that changed. The setup
window (or, for an account already set up, **Settings → Accounts**) shows
its SHA-256 fingerprint and offers **Trust this certificate**. Compare the
fingerprint with the server's own certificate first; on the server:

```bash
openssl x509 -in CERTIFICATE.pem -noout -fingerprint -sha256
```

If they differ, don't trust it: someone may be listening in. Only that
exact certificate is trusted; when the server gets a new one, you're asked
again. From the command line: `bsync login SERVER --trust-certificate
FINGERPRINT`.

A certificate from your own certificate authority can also be trusted for
the whole computer instead (Keychain Access on macOS, the certificate store
on Windows, `update-ca-certificates` on Linux); BetterSync then trusts it
like your browser does.

### Logging in fails to save on Linux

The app password goes into the Secret Service (GNOME Keyring or KWallet).
On a desktop without one (some minimal window managers), install and start
`gnome-keyring`.

## Syncing

### "Log in again"

The app password was revoked on the server (under **Settings → Security →
Devices & sessions**) or has expired. Choose **Log in…** next to the
account in the settings; syncing goes on where it stopped.

### "Can't reach the server" or "The server is in maintenance mode"

BetterSync tries again by itself, waiting a little longer each time. Check
that the server opens in a browser. Nothing is lost while it waits: changes
on both sides are synced when the server is back.

Behind a proxy, BetterSync uses the system's proxy settings, and the
`HTTPS_PROXY` and `NO_PROXY` environment variables if they are set.

### Syncing is paused

**Pause** in the menu bar window pauses every folder until you choose
**Resume**. **Pause for 1 hour** in the menu resumes by itself after an hour.

### "Waiting to sync: …"

On battery below 20 %, or in Low Power Mode (macOS), syncing waits until the
computer is charging or Low Power Mode is off. **Sync now** in the tray menu
syncs once anyway.

### "Stopped by a safety check"

A sync would have deleted most of a folder, or everything in it. That
usually means a drive isn't connected or the folder was moved. The settings
say what would happen. If it's what you meant, choose **Sync anyway…**;
otherwise put the files back (or connect the drive) and the sync goes on by
itself.

### Files listed under "Not synced"

Some names can't exist on one side: too long for this disk, names Windows
reserves (`CON`, `COM1`, …), names the server refuses (such as
`.htaccess`), or two names that differ only in upper and lower case on a
disk that doesn't tell them apart. They are listed with the reason, and
nothing is deleted. Rename them on either side and they sync.

Symbolic links (symlinks) aren't synced or followed either, and a folder
holding one isn't deleted. To stop listing them, click **Ignore symlinks**
in the menu bar window or the Errors window, or turn off **List symbolic
links as not synced** in Settings → Advanced. They're still left alone.

### A file says it's locked

Someone has it open in Nextcloud Office or another app that locks files, and
the list says who. It's synced when they close it.

### "Your server storage is full" or "The disk is full"

Free some space (or ask the server's admin for more). Files that didn't fit
are tried again within 30 minutes, or at once with **Sync now**.

### A new folder on the server isn't downloaded

New server folders larger than 500 MB wait for you, so a big share doesn't
fill your disk. BetterSync tells you with a notification, and the menu bar
window says how many wait and how large they are. To download them, choose
**Download** in the notification or the menu bar window, or in the settings,
where each one is listed next to its folder with **Download** and **Don't
sync**. **Choose what syncs** next to the folder shows them in the tree too.
The limit is under **Large new folders** in the settings.

This only applies to folders that appear later. When you add a folder, its
first sync downloads everything you chose in the setup, however large.

### An unchecked folder is still on this computer

Unchecking a folder in **Choose what syncs** moves its local copy to the
trash, unless something in it isn't on the server: a file added or changed
since the last sync, or one the ignore rules leave out (those are never on
the server). Then the copy stays where it is, no longer synced, and the
settings name what kept it. **Show in Finder** opens it; **Move to trash
anyway** removes it once you've checked you don't need those files.

### A project's build folder isn't synced

Build output is left out, so a build doesn't upload thousands of files:
Swift's `.build`, Gradle's `.gradle`, `.kotlin`, `.cxx` and
`.externalNativeBuild`, a Rust project's `target` (next to its
`Cargo.toml`), and a Gradle or Android `build` folder (next to its
`build.gradle` or `build.gradle.kts`). A folder named `target` or `build`
anywhere else syncs as usual. Build output already on the server stays
there; delete it in the browser if you don't need it.

### Conflicts

When a file changed both here and on the server, BetterSync doesn't pick
one. The **Conflicts** window (from the tray menu) shows both and lets you
keep yours, the server's, or both.

## Updates

### "Update failed: try again"

The download or the installation failed; the log says why. Common causes:
no connection, or a download whose signature doesn't match (BetterSync
refuses it; please report it). You can always install the new version by
hand from the [releases](https://github.com/KingProNoob2/bettersync/releases).

### No "Check for updates" in the menu

Updates are off in builds made from source, and with the `.deb` package
(install the new `.deb` instead).
