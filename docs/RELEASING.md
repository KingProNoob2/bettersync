# Releasing BetterSync

How the installers are built and published, and how updates reach installed
apps. User-facing install notes are in [INSTALL.md](INSTALL.md).

## What gets built

[cargo-packager](https://github.com/crabnebula-dev/cargo-packager) (0.11.8,
configured in `[package.metadata.packager]` of `apps/desktop/Cargo.toml`)
builds:

| System | Files | Built on |
|---|---|---|
| macOS 11+ | `BetterSync.app` (universal: arm64 + x86_64), `BetterSync_<v>_universal.dmg` | `macos-latest` |
| Windows | `bettersync_<v>_x64-setup.exe` (NSIS, per-user, no admin) | `windows-latest` |
| Linux | `bettersync_<v>_x86_64.AppImage`, `bettersync_<v>_amd64.deb` | `ubuntu-22.04` (older glibc, so the AppImage runs on more systems) |

**No `.rpm`:** cargo-packager doesn't make one, and the AppImage covers
Fedora and openSUSE for the beta. Options for later: `cargo-generate-rpm`
in the release workflow, or a Flatpak.

The app is a background app (`LSUIElement` on macOS): no Dock icon.

## Updates

The desktop app updates itself with cargo-packager's updater
(`apps/desktop/src/update.rs`):

- It reads
  `https://github.com/KingProNoob2/bettersync/releases/latest/download/latest.json`,
  a minute after start and then daily, and when asked from the tray menu.
  The daily check goes on after an update is found, so a newer release
  replaces the one offered.
- `latest.json` (written by `scripts/latest_json.py`) names the version and,
  per platform (`macos-aarch64`, `macos-x86_64`, `windows-x86_64`,
  `linux-x86_64`), the update file and its signature: the `.app.tar.gz`
  (both macOS entries point at the universal app), the setup `.exe`, and the
  `.AppImage`. The `.deb` isn't updated in place.
- The updater refuses a file whose minisign signature doesn't match the
  public key built into the app, `apps/desktop/updater-key.pub`. **While
  that file is empty, updates are off** (no menu item), as they are in debug
  builds and when the app doesn't run from an installed package: a `.app`
  outside the disk image (macOS), the AppImage (Linux), the installer's
  folder (Windows). The updater replaces the executable's whole folder, so
  a bare `target/release` or `~/.cargo/bin` build must never update.
- Nothing is installed until the user chooses "Install BetterSync … and
  restart". The app is replaced while syncing goes on (a failed install
  changes nothing), then it quits and starts again with `--hidden` once the
  old process has exited (only one may run). On Windows syncing stops first,
  and the installer replaces and restarts the app; if the install fails
  there, the app starts again (`--update-failed`), so syncing goes on, and
  the tray menu shows "Update failed".

**While the repository is private, updates can't work:** the updater fetches
anonymously, and a private repository's releases answer 404. The background
check fails quietly; "Check for updates" shows "Update failed". It works once
the repository is public.

### The update key (once)

The private key signs every update; whoever has it can push code to every
installed copy. Keep it out of the repository and back it up: if it's lost,
installed apps can't be updated any more and users have to install the next
version by hand.

1. Generate it outside the repository, with a password:

   ```bash
   cargo packager signer generate --path ~/.bettersync-keys/updater
   ```

   This writes `updater` (private) and `updater.pub` (public).
2. Copy the public key into the app and commit it:

   ```bash
   cp ~/.bettersync-keys/updater.pub apps/desktop/updater-key.pub
   ```

3. In the GitHub repository's **Settings → Secrets and variables →
   Actions**, add:
   - `CARGO_PACKAGER_SIGN_PRIVATE_KEY`: the contents of `updater`
   - `CARGO_PACKAGER_SIGN_PRIVATE_KEY_PASSWORD`: its password

Changing the key later means one release signed with the old key that
carries the new public key; releases after it are signed with the new one.

## Making a release

1. Set the version in the workspace `Cargo.toml` (`[workspace.package]
   version`), run `cargo check` so `Cargo.lock` follows, run
   `scripts/third_party_licenses.py` (the binaries carry its
   `THIRD_PARTY_LICENSES.txt`, which their MIT, BSD and Apache-2.0
   dependencies require), and commit.
2. Tag and push the tag:

   ```bash
   git tag v0.1.0
   ```

   ```bash
   git push origin v0.1.0
   ```

3. `.github/workflows/release.yml` checks that the tag matches the version,
   builds the three platforms, and creates a **draft** release with the
   installers, the update files, their `.sig` signatures and `latest.json`.
   (It can also be started by hand for an existing tag: Actions → Release →
   Run workflow.)
4. Install the draft's files on each system and try them. Write the notes.
5. Publish the release. Don't mark it as a pre-release: the updater only sees
   the repository's *latest* release, and pre-releases never are.

Without the update key secrets the workflow still builds everything, unsigned
for updates, and warns that there's no `latest.json`. (GitHub passes a secret
that isn't set as an empty variable; `scripts/package.sh` drops those, since
cargo-packager would take them as set.)

## Building locally

```bash
cargo install cargo-packager --locked --version 0.11.8
```

```bash
scripts/package.sh
```

The files land in `target/packages/` (in Cargo's build folder, if it is set
to another place with `build.target-dir` or `CARGO_TARGET_DIR`). Options: `--formats app,dmg` (or
`nsis`, `deb`, `appimage`), and on macOS `--universal`. The environment
variables of the next section apply here too. With
`CARGO_PACKAGER_SIGN_PRIVATE_KEY[_PASSWORD]` set, each file gets a `.sig`, and
`scripts/latest_json.py target/packages --version … --base-url …` writes a
`latest.json` for them.

- **macOS universal builds** need rustup's toolchain with both targets
  (`rustup target add aarch64-apple-darwin x86_64-apple-darwin`). Homebrew's
  `rust` only has the standard library for the machine it runs on; if it
  comes first on the `PATH`, put rustup's first.
- **Linux** needs the libraries listed in the workflow, plus `libfuse2` and
  `file` for the AppImage tools (which cargo-packager downloads).
- **Windows:** run the script from Git Bash.

## Code signing

Beta builds are unsigned: on macOS ad-hoc signed (with the hardened
runtime), on Windows not signed at all. [INSTALL.md](INSTALL.md) tells users
how to open them anyway. Both can be turned on without changing code.

### macOS: Developer ID and notarization

Needs an Apple Developer Program membership.

1. Create a **Developer ID Application** certificate, export it with its key
   as a `.p12`, and base64-encode it (`base64 -i cert.p12`).
2. Create an app-specific password for the Apple ID
   (account.apple.com → Sign-In and Security).
3. Add these repository secrets:
   - `APPLE_SIGNING_IDENTITY`: `Developer ID Application: Name (TEAMID)`
   - `APPLE_CERTIFICATE`: the base64 `.p12`
   - `APPLE_CERTIFICATE_PASSWORD`: its export password
   - `APPLE_ID`, `APPLE_PASSWORD` (the app-specific one), `APPLE_TEAM_ID`

`scripts/package.sh` puts the identity into the manifest for the run, and
cargo-packager imports the certificate into a temporary keychain, signs,
notarizes and staples. Locally, with the certificate in your login keychain,
`APPLE_SIGNING_IDENTITY` and the three notarization variables are enough.

Afterwards: remove the "Open Anyway" steps from INSTALL.md and
TROUBLESHOOTING.md. macOS notifications start working too (it refuses them
for unsigned apps).

### Windows: Azure Trusted Signing

cargo-packager signs the app and the installer with a command of your choice
(`%1` stands for the file). With [Azure Trusted Signing](https://learn.microsoft.com/azure/trusted-signing/):

1. Set up a Trusted Signing account and a certificate profile, and an app
   registration (service principal) allowed to sign with it.
2. In `release.yml`, at the marked place before "Package", add the steps that
   install the signing tool and log in to Azure, for example
   `cargo install trusted-signing-cli` and the `azure/login` action (or the
   `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET` and `AZURE_TENANT_ID`
   environment variables).
3. Add the secret `WINDOWS_SIGN_COMMAND`, for example
   `trusted-signing-cli -e https://weu.codesigning.azure.net -a ACCOUNT -c PROFILE -d BetterSync %1`.

The update signature is made after code signing, so it covers the signed
installer. This setup hasn't been tried yet; check the first signed build's
signature (`Get-AuthenticodeSignature`) before publishing it.

Afterwards: remove the SmartScreen note from INSTALL.md and
TROUBLESHOOTING.md (a new certificate needs some downloads before
SmartScreen trusts it).
