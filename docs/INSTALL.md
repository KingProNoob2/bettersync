# Installing BetterSync

BetterSync is in beta. Download the installer for your system from the
[latest release](https://github.com/KingProNoob2/bettersync/releases/latest).

| System | File | Needs |
|---|---|---|
| macOS 11 or later (Apple silicon and Intel) | `BetterSync_<version>_universal.dmg` | |
| Windows 10 or 11 (64-bit) | `bettersync_<version>_x64-setup.exe` | |
| Linux (x86-64), any distribution | `bettersync_<version>_x86_64.AppImage` | Vulkan; on GNOME, the AppIndicator extension |
| Debian, Ubuntu and derivatives | `bettersync_<version>_amd64.deb` | the same |

There's no `.rpm` yet (the packaging tool doesn't make one). On Fedora,
openSUSE and others, use the AppImage.

BetterSync lives in the menu bar (macOS) or the notification area (Windows,
Linux). It has no Dock or taskbar icon. Its window opens from the icon's menu.

## macOS

1. Open the `.dmg` and drag BetterSync to Applications.
2. Open BetterSync from Applications.

Beta builds aren't signed with an Apple Developer ID yet, so the first time
macOS says it can't check BetterSync for malicious software and won't open
it. To open it anyway:

1. Choose **Done** (not "Move to Trash").
2. Open **System Settings → Privacy & Security**, scroll down to the message
   about BetterSync, and choose **Open Anyway**. Confirm with your password.

You only do this once per installed version. The release notes say when
builds are signed and notarized.

## Windows

Run the setup `.exe`. It installs for your user only and doesn't ask for
administrator rights.

Beta builds aren't code-signed yet, so Microsoft Defender SmartScreen may
say "Windows protected your PC". Choose **More info**, then **Run anyway**.

## Linux

**AppImage:** make it executable and run it.

```bash
chmod +x bettersync_*_x86_64.AppImage
```

```bash
./bettersync_*_x86_64.AppImage
```

Keep it where it is: "Start BetterSync when you log in" and updates use the
AppImage's path. Older systems may need FUSE 2 to run AppImages (on Ubuntu
22.04 and later, the `libfuse2` package, or `libfuse2t64` on 24.04).

**Debian and Ubuntu:**

```bash
sudo apt install ./bettersync_*_amd64.deb
```

Then start BetterSync from the applications menu.

**Two things the tray and the window need:**

- **GNOME doesn't show tray icons on its own.** Install the
  [AppIndicator and KStatusNotifierItem Support](https://extensions.gnome.org/extension/615/appindicator-support/)
  extension (on Ubuntu it's already there, as "Ubuntu AppIndicators").
  KDE Plasma, Cinnamon, XFCE and most other desktops show the icon as is.
- **The window is drawn with Vulkan.** Most graphics drivers have it
  (Mesa's for AMD and Intel, NVIDIA's own). Virtual machines and very old
  GPUs may not; see [Troubleshooting](TROUBLESHOOTING.md#the-window-doesnt-open-on-linux).

## Updates

BetterSync checks for a new version a minute after it starts and then once a
day. When there is one, the tray menu shows **Install BetterSync … and
restart**: nothing is installed until you choose it. You can also check
yourself with **Check for updates** in the same menu.

Updates are signed: BetterSync refuses a download whose signature doesn't
match the key it was built with. On Linux this works for the AppImage; with
the `.deb`, install the new `.deb` yourself.

## Uninstalling

- **macOS:** quit BetterSync from its menu and move it from Applications to
  the Trash.
- **Windows:** Settings → Apps → Installed apps → BetterSync → Uninstall.
- **Linux:** delete the AppImage, or `sudo apt remove bettersync`.

Your synced files stay where they are. BetterSync's settings, sync journals
and logs stay too, in case you install it again:

| System | Settings | Journals and logs |
|---|---|---|
| macOS | `~/Library/Application Support/dev.bettersync.BetterSync` | the same |
| Windows | `%APPDATA%\bettersync\BetterSync\config` | `%LOCALAPPDATA%\bettersync\BetterSync\data` |
| Linux | `~/.config/bettersync` | `~/.local/share/bettersync` |

Delete those folders to remove everything. The app password is in the
system's keychain (Keychain Access, Credential Manager, or the Secret
Service), under "BetterSync". Revoke it on the server under **Settings →
Security → Devices & sessions**.

Moving from the official Nextcloud client? See [Migrating](MIGRATING.md).
