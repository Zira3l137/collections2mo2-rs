# Development

For architecture notes, module ownership, and non-obvious facts verified against the
live Nexus API, see [`architecture.md`](architecture.md) - that's the canonical technical
reference this file doesn't try to duplicate.

## Setup

```
cargo build --workspace              # Rust >= 1.90 (rustup.rs)
cargo run -p c2mo2-cli -- --help     # the `c2mo2` CLI
cargo run -p c2mo2-gui               # the wizard
```

The workspace has three crates: `crates/c2mo2-core` (the engine and the GUI-facing
`api` module), `crates/c2mo2-cli` (binary `c2mo2`) and `crates/c2mo2-gui` (binary
`c2mo2-gui`, Iced 0.14). Debug builds compile dependencies at `opt-level = 2` because
hashing and decompression dominate run time; use `--release` for real collections.

On Linux the GUI needs the usual windowing libraries (`libxkbcommon-x11`, Wayland or X11),
its folder pickers and confirmation boxes go through `xdg-desktop-portal` and `zenity`
(without them those dialogs cannot open), and the engine looks for a
`7zz`/`7z`/`7za` on `PATH`. Windows needs nothing extra.

Sign in once with `cargo run -p c2mo2-cli -- login` (opens your browser to
nexusmods.com; same token store as the GUI). `c2mo2 logout` signs out, `c2mo2 whoami`
prints who you're signed in as. Testing uses the same OAuth sign-in; there is no
personal-key override. The pre-commit secret check (`scripts/check_secrets.py`) still
refuses to commit a real key or an `.env` file.

### Nexus application registration

Sign-in uses OAuth 2.0 for registered applications
(https://modding.wiki/en/api/oauth2-guide), not a personal API key. The client id is
issued by Nexus Mods staff - email community@nexusmods.com with the app name, a short
description, a logo suitable for a dark background, a link to this repository, and the
callback URI `http://127.0.0.1:43119/callback`. Until Nexus issues a real id,
`oauth::CLIENT_ID` is the placeholder `collections2mo2` and Nexus will reject sign-in
attempts - registration has to land before OAuth sign-in works end to end.

Two env vars help test a differently registered client without touching code:
`C2MO2_NEXUS_CLIENT_ID` overrides the OAuth client id, and `C2MO2_OAUTH_PORT` overrides
the loopback callback port (default `43119`). Every request to api.nexusmods.com also
carries `Application-Name: collections2mo2` and `Application-Version: <version>`
headers, as the policy requires, alongside the existing User-Agent.

## Tests

```
cargo test --workspace
```

Unit tests sit beside the code (`#[cfg(test)]` modules); fixture-driven integration tests
live in `crates/c2mo2-core/tests/` (FOMOD installers under `tests/fixtures/fomod/`, the
layout-normalisation cases). Nothing in the suite needs the network or 7-Zip.

End-to-end verification beyond the unit tests is running the pipeline against a real
collection and spot-checking the output instance in `work/` or an instance directory -
see the development collection below.

## Linting and pre-commit

```
cargo fmt --all                                        # rustfmt.toml: max_width 160
cargo clippy --workspace --all-targets -- -D warnings  # CI runs exactly this
pre-commit install                                     # one-time: installs the git hook
```

`.pre-commit-config.yaml` runs `cargo fmt`, the standard `pre-commit-hooks` set
(`detect-private-key`, `end-of-file-fixer`, `trailing-whitespace`,
`check-added-large-files`), and a local `nexus-secret-check` hook
(`scripts/check_secrets.py`, standard-library Python) that refuses to commit a real API
key or an `.env` file.

To check the Windows build from Linux: `rustup target add x86_64-pc-windows-gnu`, install
mingw-w64, then `cargo clippy --workspace --target x86_64-pc-windows-gnu`.

## Stage-by-stage (what `create` composes)

`create` is `fetch` -> `download` -> `inspect` -> `install` -> `profile` -> `build`,
run in-process against one instance directory, resumable, with a ledger
(`c2mo2-instance.json`) written at the end. Each stage is also a standalone CLI command
(`docs/cli.md` has every option); useful for debugging one stage in isolation or
inspecting the intermediate JSON.

```
c2mo2 fetch https://www.nexusmods.com/games/skyrimspecialedition/collections/h2uqa3 --report
c2mo2 download work/h2uqa3/68/archive/collection.json
c2mo2 inspect work/h2uqa3/68/downloads/downloads.json
c2mo2 install work/h2uqa3/68/downloads/inspect.json
c2mo2 profile work/h2uqa3/68/mo2/install.json --game-path "D:/Games/Skyrim Special Edition"
c2mo2 build work/h2uqa3/68/mo2 --game-path "D:/Games/Skyrim Special Edition"
```

- `fetch` downloads the collection archive for a revision into
  `work/<slug>/<revision>/archive/` and extracts it. `report` summarises a manifest
  (mods, install modes, sources, phases, mod rules).
- `download` fetches every Nexus-hosted archive into
  `work/<slug>/<revision>/downloads/`, verifies MD5s against the manifest, writes MO2
  `.meta` sidecars, and records `downloads.json`.
- `inspect` opens each archive (zips in-process, everything else via a bootstrapped 7-Zip
  console binary in `tools/`) and
  records FOMOD presence and layout in `inspect.json`.
- `install` builds `work/<slug>/<revision>/mo2/mods/<Mod Name>/` for every mod and
  records what it did in `install.json`. FOMODs replay the curator's recorded choices;
  fresh-mode FOMODs take installer defaults unless `--choices-overrides` is given.
- `profile` writes `profiles/<name>/modlist.txt`, `plugins.txt`, `loadorder.txt`, the
  profile-local game INIs (seeded from your `My Games` INIs, with the collection's
  `INI Tweaks` merged in) and a portable `ModOrganizer.ini` into the same `mo2/`
  folder.
- `build` downloads a pinned Mod Organizer 2 release and the Root Builder plugin into
  that folder and points `ModOrganizer.ini` at your game. After this,
  `mo2/ModOrganizer.exe` is a working portable instance.

Development/verification collection:
[SKSE and Behaviours Essentials (h2uqa3)](https://www.nexusmods.com/games/skyrimspecialedition/collections/h2uqa3),
292 mods, with FOMOD choices, optionals, phases and rules - small enough to iterate on
quickly. `docs/faq.md` and the acceptance notes referenced from `architecture.md` also cover
a full-scale run (Gate to Sovngarde, ~2,000 mods) for the layering/update/tools/
Wabbajack-export paths.

## `work/` layout

```
work/<slug>/<revision>/archive/collection.json         # fetched manifest (+ INI Tweaks/, patches/)
work/<slug>/<revision>/downloads/downloads.json         # downloader output + .meta sidecars
work/<slug>/<revision>/downloads/inspect.json            # archive_inspect output
work/<slug>/<revision>/mo2/install.json                  # installer output
work/<slug>/<revision>/mo2/mods/                          # the mod folders themselves
work/<slug>/<revision>/mo2/profiles/                      # the rendered MO2 profile
work/<slug>/<revision>/mo2/ModOrganizer.exe               # after `build`
```

A `create`d instance lays these out differently (everything under one `<out>/`, with
per-layer stage JSON under `<out>/c2mo2/` and the ledger at `<out>/c2mo2-instance.json`)
- see `architecture.md` for that layout.

`work/`, `tools/`, and `.env` are gitignored. **Never print `.env` contents or a real
API key** - the pre-commit hook and `scripts/check_secrets.py` exist specifically to
catch that before it reaches a commit.

## Release builds

```
cargo build --release -p c2mo2-gui -p c2mo2-cli
```

`target/release/c2mo2-gui.exe` and `target/release/c2mo2.exe` are self-contained; each
crate's `build.rs` embeds the icon and the version resource on Windows. The release
workflow (`.github/workflows/release.yml`) zips both with the licence texts and, when
configured, signs them through SignPath. See `packaging/README.md` for the
`C2MO2_DATA_DIR` override (where 7-Zip and MO2/Root Builder downloads are cached) and the
signing setup.
