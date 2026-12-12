# Packaging

Releases ship two native executables built from this repository: `c2mo2-gui.exe` (the
Iced wizard) and `c2mo2.exe` (the CLI). They are statically linked Rust binaries with no
runtime or DLLs beside them:

```
cargo build --release --locked -p c2mo2-gui -p c2mo2-cli
# -> target/release/c2mo2-gui(.exe), target/release/c2mo2(.exe)
```

The release profile (workspace `Cargo.toml`) uses fat LTO, one codegen unit,
`panic = "abort"` and stripped symbols. On Windows each crate's `build.rs` embeds the icon
(`crates/c2mo2-gui/assets/icon.ico`) and a version resource (company, product,
description, file/product version taken from the workspace version, so it never needs
editing by hand) through the `winresource` crate; an exe without one scores worse with
Defender's heuristics. Check it with `(Get-Item c2mo2-gui.exe).VersionInfo` in
PowerShell (the release workflow prints it too). Release builds of the GUI use the
Windows subsystem, so no console window opens behind it.

The tools catalogue (`crates/c2mo2-core/data/tools_catalog.json`) is compiled into the
binaries; nothing needs to sit next to them.

The icon is drawn by `scripts/make_icon.py`, a PySide6 painter script kept from the Python
version (`uv run --with pyside6 --with pillow python scripts/make_icon.py`); it writes the
PNG and ICO into `crates/c2mo2-gui/assets/`. Commit both.

## `C2MO2_DATA_DIR`

7-Zip, the cached MO2/Root Builder downloads and the tool archives live in a `tools/`
folder. `api::init_data_dir`, called once at start-up by both binaries, picks it:

1. `C2MO2_TOOLS_DIR`, if set, names the tools folder itself.
2. `C2MO2_DATA_DIR` (or the legacy `C2WJ_DATA_DIR`, from this project's previous
   `collections2wabbajack` name) names a base folder; `tools/` goes under it.
3. A `tools/` folder next to the executable is used if it already exists (a portable
   install).
4. Otherwise `%LOCALAPPDATA%\collections2mo2\tools\` (the platform's local data folder
   elsewhere), so the several hundred MB of caches survive wherever the binary runs from.
   An install that bootstrapped under the old `collections2wabbajack` name keeps that
   folder.

## Releases

Pushing a tag matching `v*` (e.g. `v0.1.0`) triggers `.github/workflows/release.yml`. A
Linux job runs the tests and packs `c2mo2-<tag>-linux-x64.tar.gz`; the Windows job runs
`cargo fmt --check`, clippy with `-D warnings`, the test suite and the secrets sweep,
builds both executables, copies them with `LICENSE` and `NOTICES.md` into
`dist/c2mo2-gui/`, optionally signs them (below), zips the folder as
`c2mo2-gui-<tag>-windows-x64.zip`, and publishes a GitHub release with both archives. A tag
containing a hyphen (e.g. `v0.1.0-rc1`) is published as a prerelease.

Until signing is switched on the executables are unsigned; Windows SmartScreen will warn
on first launch ("Windows protected your PC"). Click "More info" -> "Run anyway" to
proceed.

### Nexus Mods

Upload the first Windows ZIP manually. In GitHub Settings → Secrets and variables →
Actions, add the repository secret `NEXUSMODS_API_KEY` and set the repository variable
`NEXUSMODS_FILE_ID` to the existing file's ID from the Nexus Files tab (Advanced).
Optionally set `NEXUSMODS_MOD_ID` to copy GitHub release notes into the Nexus changelog.

Stable tags such as `v0.2.5` publish the same ZIP as a manual download named
`C2MO2 GUI V0.2.5 Windows x64`, archive the previous version and update the page
version. The page title stays unchanged. Unset `NEXUSMODS_FILE_ID` to disable uploads.

## Antivirus false positives

Windows Defender flagged the Python-era PyInstaller builds (`Wacatac`/`Wacapew`-style
generic detections); the Nuitka builds from 0.1.3 were not flagged, and the native Rust
executables carry no packer stub at all. The user-facing explanation is in
`docs/faq.md`. Individual detections can be reported at
<https://www.microsoft.com/en-us/wdsi/filesubmission>; for the `!ml` (cloud classifier)
names that is the step that actually clears a build, so do it for every release that gets
flagged, with the zip's SHA-256 from the release page. Code signing (below) is the only
thing that also removes the SmartScreen prompt.

## Code signing (SignPath)

`release.yml` is wired for [SignPath.io](https://signpath.io), which signs open-source
Windows binaries for free with a certificate issued by the
[SignPath Foundation](https://signpath.org). The signing step is skipped while the
repository variable `SIGNPATH_ORGANIZATION_ID` is unset, so releases keep shipping
unsigned until the application below is approved; nothing else in the workflow changes.

What the workflow does once it is on: uploads `dist/c2mo2-gui/` as a GitHub artifact
(`actions/upload-artifact` wraps it in a zip), submits that artifact to SignPath with
`signpath/github-action-submit-signing-request@v2`, waits for the request to be signed,
verifies the returned `c2mo2-gui.exe` carries a valid Authenticode signature, and zips the
signed folder as the release asset. Both executables in the folder (`c2mo2-gui.exe` and
`c2mo2.exe`) are signed; `signpath-artifact-configuration.xml` (next to this file) lists
them. Artifact configurations created before 0.3 named only `c2mo2-gui.exe`: paste the
current XML into SignPath again.

One-time setup, in order (the Foundation's terms are at <https://signpath.org/terms.html>):

1. **Turn on two-factor authentication on the GitHub account.** The terms require MFA for
   every team member on both GitHub and SignPath.
2. **Add the "Code signing policy" section below to README.md** (the terms require it on
   the project page: attribution line, team roles, privacy statement). Do this before
   applying; it is part of what they look at.
3. **Apply** at <https://signpath.org/apply> with the repository URL, licence
   (GPL-3.0-or-later), the releases page and a one-paragraph description. The project
   must already have released the binary it wants signed (it has). Reports put turnaround
   at about a week.
4. **Install the SignPath GitHub App** (<https://github.com/apps/signpath>) on
   `Zira3l137/collections2mo2-rs`; it is how SignPath verifies that a signing request really
   came from a workflow run in this repository. **Then, in the SignPath organisation you
   are given:** add the predefined GitHub.com trusted build system and link it to the
   project; create a project with slug
   `collections2mo2`; add an artifact configuration with slug `c2mo2-gui` and the XML from
   `signpath-artifact-configuration.xml`; create a signing policy with slug
   `release-signing` that uses the Foundation certificate, requires origin verification
   against this repository, and has "Use approval process" on (the terms require a manual
   approval per release). The origin check must accept the tag refs the release workflow
   runs on (`v*`); check how the policy's allowed-ref pattern treats tags when you set it
   up. A second `test-signing` policy is optional and unused here.
5. **Create an API token** in SignPath for a user with submitter rights on that policy and
   store it in the GitHub repository as the secret `SIGNPATH_API_TOKEN`; store the
   organisation id (from the SignPath URL) as the repository *variable*
   `SIGNPATH_ORGANIZATION_ID` (Settings -> Secrets and variables -> Actions). The variable
   is what switches the signing step on.
6. **Push the next release tag.** The job pauses at the signing step until you approve the
   request in SignPath's web UI (it waits up to an hour); then it verifies the signature
   and publishes. If the signed artifact does not come back as `c2mo2-gui.exe` at the root
   of `dist/c2mo2-gui-signed/`, adjust the "Use the signed build" step; that layout has
   not been exercised against a real signing run yet.

Section to add to README.md (wording of the first line and the privacy sentence is
prescribed by the terms; update the roster if the team grows):

```markdown
## Code signing policy

Free code signing provided by [SignPath.io](https://signpath.io), certificate by
[SignPath Foundation](https://signpath.org).

- Committers and reviewers: [Zira3l137](https://github.com/Zira3l137)
- Approvers: [Zira3l137](https://github.com/Zira3l137)

This program will not transfer any information to other networked systems unless
specifically requested by the user or the person installing or operating it. It talks to
Nexus Mods (with the account you sign in with) and to GitHub (to fetch 7-Zip, Mod Organizer 2
and modding tools) only when you run a build.
```

After the first signed release, drop the "not code-signed" sentences from README.md
(Requirements, Status and limitations), `docs/faq.md` and the Releases section above, and
expect SmartScreen to keep warning for a while: a new certificate has no reputation yet
and earns it from downloads.
