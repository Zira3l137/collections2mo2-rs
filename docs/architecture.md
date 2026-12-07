# Architecture and technical notes

Technical reference for contributors: what the tool is, how the pipeline fits together, and
the non-obvious facts about Nexus collections and MO2 that the code relies on.

## What this is

A standalone Rust CLI (`c2mo2`) and Iced GUI wizard (`c2mo2-gui`) that turn a Nexus Mods collection (the Vortex manifest) into a
Mod Organizer 2 portable instance, with an optional Wabbajack compile at the end. It replaces
the earlier attempt to do this as an MO2 Python plugin; MO2's plugin API cannot do file-level
installs or write profiles. Pipeline: `fetch` -> `download` -> `inspect` -> `install` -> `profile`
-> `build` (-> `tools` when `--tools`/the GUI Tools page asks for catalogue tools; it runs last
because `tools install` writes the ledger itself); `create` runs all of them into one instance dir (`<out>/c2mo2/` holds the stage JSON,
`<out>/downloads/` the archives by default) and writes the ledger `c2mo2-instance.json` (`ledger.rs`).
An instance can hold several collections as layers: `create` = init + `add` the first layer +
`build`, and `c2mo2 add` / `c2mo2 remove` (`layers.rs`) put further collections on and off, sharing
`mods/` and `downloads/` while each keeps its own `c2mo2/<slug>-<rev>.*.json` (manifest,
downloads, inspect, install, and `categories.json` from `categories::prepare_layer`). The profile is
rendered from every layer at once by `profile::render_instance`. `c2mo2 update` (`update.rs`) moves
one layer to a newer revision by diffing the two manifests and applying only the delta;
`c2mo2 status` is its read-only companion.
Stage commands used standalone read/write `work/<slug>/<revision>/`. `tools` installs optional
modding tools from `crates/c2mo2-core/data/tools_catalog.json` (compiled in). Progress goes
through the `reporter::Reporter` trait so the GUI can hook in. Tests: `cargo test --workspace`.

## Workspace layout

```
crates/c2mo2-core/    the engine: every pipeline stage, the ledger, layers, update, tools,
                      Wabbajack export, and `api` (the GUI-facing facade)
crates/c2mo2-cli/     the `c2mo2` binary (clap); thin wrappers over core
crates/c2mo2-gui/     the `c2mo2-gui` binary (Iced 0.14)
```

## Concurrency

- Every per-mod stage runs on a rayon pool sized by `--jobs` (`util::pool`): download,
  MD5 verification, archive inspection, extraction/installation, FOMOD evaluation. Folder
  sizing, Stock Game copying, plugin scans, latest-revision lookups for `status` and the
  Manage page, and the Wabbajack pre-compile checklist are parallel too.
- Shared state is behind `parking_lot` locks. The 7-Zip bootstrap is serialised
  process-wide so parallel workers reuse one installation.
- Cancellation is cooperative: `Reporter::cancelled()` defaults to `false`, and the
  download, inspect and install loops check it per item (`try_for_each`) and stop with
  "... cancelled". Release builds use `panic = "abort"`, so unwinding is never used as a
  control path; items already in flight finish first.
- The GUI never blocks its event loop. Lookups run on a worker thread through
  `bridge::blocking` (a oneshot future handed to `Task::perform`); long operations also
  stream `Event`s through `bridge::GuiReporter`, which coalesces progress updates and is
  drained by a 10 Hz `time::every` tick while a job runs.

## Logging

- `logging::init` (called first by both binaries) installs a `tracing` subscriber that
  writes to `<exe stem>.log` beside the executable, rotating the last four. The writer is
  a blocking `Mutex<File>`, not a background appender: release builds abort on panic, and
  the panic hook's own event (with a forced backtrace) must reach the disk first.
- Every `Reporter` implementation mirrors stage/log/warn/done to the log through
  `reporter::trace`, so the file holds what the console or GUI showed, plus the detail
  they do not: per-archive failures with ids and reasons (`downloader::log_entry`),
  refused Nexus requests with status and body (`nexus::refused`), 7-Zip stderr, and
  install errors with their whole `anyhow` chain.
- Secrets stay out: the API key travels in a header and is never formatted; signed CDN
  URLs go through `logging::redact_url`, and `reqwest` errors are logged `without_url`.

## Commands

```
cargo build --workspace
cargo run -p c2mo2-cli -- --help
cargo clippy --workspace --all-targets -- -D warnings
```

Tests: `cargo test --workspace`; end-to-end verification is running the pipeline against
the development collection `h2uqa3` (see README) and spot-checking `work/`. `work/`, `tools/` and `.env` are
gitignored. Never print `.env` contents or the API key.

## Non-obvious facts (verified against the live API, Sept 2026)

- Collection metadata is readable anonymously via GraphQL, but the manifest archive needs a
  Nexus Mods API key. GraphQL
  `collectionRevision.downloadLink` returns a path like
  `/v2/collections/<id>/revisions/<id>/download_link`; GET on it returns
  `{"download_links": [{"name","short_name","URI"}]}`. The archive is 7z with `collection.json`.
- Mod file downloads use the v1 REST API and require Nexus Premium. Every manifest mod carries a
  pinned `fileId` + `md5`; we always download the pinned file even for `updatePolicy: latest`.
  Many pinned files sit in Nexus's "old version"/"archived" categories; that is normal.
- Manifest install modes: `hashes` present = Vortex "Replicate" (exact file list + optional
  `patches`); `choices` present = FOMOD with recorded answers; neither = fresh install.
- **FOMOD choice replay is positional.** Vortex records one `options[]` entry per `installStep` in
  XML order, including steps that were never visible (empty `choices`). Match by index, verify names,
  evaluate `visible` yourself so hidden steps set no flags.
- Only rules whose both endpoints resolve (by `fileMD5` to a mod's `source.md5`) matter; most
  `modRules` reference mods the curator has but did not include. Ordering = phase, manifest order,
  then those rules.
- `details.type == "dinput"` marks game-root mods (SKSE, Engine Fixes part 2, DLL shims). We map
  them to Root Builder's `Root/` folder. Some archives ship `vortex_override_instructions.json`
  with an explicit copy list; honour it when present.
- Layout normalisation mirrors MO2's simple installer. A single top-level folder is only unwrapped
  when descending actually ends on Data-like content; otherwise the root is installed as-is
  (`Nemesis_Engine`, `MapMarkers`, `Shaders` are Data content, not wrappers). `__MACOSX` and `._*`
  are junk. For `dinput` mods only plugins/BSAs count as Data evidence; loose DLL/EXE/INI/JSON files
  go under `Root/` (Runtime Swapper, SKSE loader, preloaders).
- FOMOD `fileDependency` checks are answered from the manifest `plugins` list, the game's Data
  folder (`--game-path`) and mods already installed in the run; recorded curator picks are always
  installed regardless of how a plugin's type resolves. Verified on GTS: every plugin in the
  curator's load order is produced by the install (2,170 of 2,170).
- Mod folder names are capped at 80 characters with a hash suffix (Windows MAX_PATH; the instance
  path, folder and nested mod files share the 260 budget) and deduplicated across the manifest
  (`naming::assign_folder_names`). Install the instance to a short path (e.g. `D:\GTS`).
- **Vortex re-issues `source.tag` on every revision.** h2uqa3 66 -> 68 shares not one tag out of
  287/292, so `update` pairs mods by `(modId, fileId)`, then `md5`, then `modId` alone; `tag` is
  tried first only in case a curator's tooling keeps it. `profile.rs` already matches install
  entries to manifest mods by md5/`(modId, fileId)` for the same reason.
- `CollectionRevision.collectionChangelog` (`{revisionNumber, description, createdAt}`) is the
  curator's per-revision note; `Collection.revisions` lists every revision with its
  `revisionStatus`. Both are anonymous-readable like the rest of the GraphQL surface.
- `c2mo2 update` only reinstalls a mod when its file, `choices` or `hashes` changed; a `phase` or
  `optional` flip is a profile re-render and a pure rename is a folder rename. A removed mod whose
  folder has *more* files than `install.json` recorded, or files newer than the install, is kept
  and reported rather than deleted (`update::looks_user_modified`) -- extraction restores archive
  mtimes, so an untouched mod folder is always older than its install.
- `c2mo2 install --only X --force` reinstalls a subset and merges into the existing `install.json`;
  a full `--force` run takes ~15 minutes for GTS. Close MO2 on that instance first.
- 7-Zip is bootstrapped into `tools/` from the official GitHub release assets because py7zr cannot
  decode BCJ2 and the "extra" package lacks the RAR codec (see the `sevenzip.rs` module docs).
- `sevenzip::extract` tolerates 7-Zip exit 2 when every `ERROR:` line is about reapplying a
  reparse point or symbolic link *and* every file in the listing is present in the output at
  its recorded size; the lines come back as warnings the installer stores on the entry.
  Zips made from a OneDrive/Dropbox folder carry `FILE_ATTRIBUTE_REPARSE_POINT` (attribute
  `L` in `7za l -slt`) on ordinary files -- the cloud placeholder -- and 7-Zip writes the
  bytes, then fails with "Incorrect reparse stream"; no `-snl` variant avoids it. Seen on
  Race-Based Textures (xa2h3u rev 33, 2026-09-08). CRC/data errors still raise.
- MO2's executables dropdown has a hidden `<Edit...>` item at index 0, so
  `[Widgets] MainWindow_executablesListBox_index=1` in ModOrganizer.ini selects the *first*
  `[customExecutables]` entry, and MO2 falls back to 1 when the key is missing. We write the
  script extender first and pin the key (`profile::render_mo2_ini`); an INI MO2 has touched is
  only topped up, never rewritten, so the user's own choice survives re-renders.
- The game version a collection targets is in the manifest as `info.gameVersions`
  (`["1.6.1170.0"]`) and on GraphQL as `collectionRevision { gameVersions { reference } }`
  (verified live, both anonymous-readable). `game_version.rs` compares it with the main exe's
  Windows version resource (`GetFileVersionInfoSizeW`/`VerQueryValueW` on the root block, via
  `ctypes`), treating the first three numeric components as significant -- Steam and Nexus
  disagree on the fourth routinely. The check is advisory everywhere: `create` warns and
  carries on, the wizard never disables Continue, because a `Stock Game` copy can be
  downgraded or patched after the build.
- Instance-location warnings live in `create::instance_path_warnings` and `api::path_warnings`
  delegates to it (api imports create, not the other way round), so `create` and the wizard
  show the same text.
- Releases ship native executables (`release.yml`: `c2mo2-gui.exe` and `c2mo2.exe` in
  `c2mo2-gui-<tag>-windows-x64.zip`, plus a Linux tarball). Earlier Python releases were
  frozen with PyInstaller and then Nuitka; Windows Defender flagged PyInstaller's prebuilt
  bootloader stub. See packaging/README.md.
- `sevenzip::ensure_7za` is called from parallel workers; its bootstrap is serialised with a
  process-wide lock and `archive_inspect` calls it once before its pool (the first frozen GTS run lost the
  first 18 archives to four concurrent bootstraps). All child processes pass
  `util::command` (`CREATE_NO_WINDOW`) because the windowed exe otherwise flashes consoles.
- A `--resolution`/`--vsync`/`--window` choice is remembered in the ledger's `display` key and
  re-applied whenever a render is given `keep` for that field (`profile::resolve_effective_display`),
  so `add`/`remove`/`update` -- which never pass these flags -- keep refreshing the generated SSE
  Display Tweaks override mod instead of silently reverting to the collection's own settings;
  `profile-instance --forget-display` clears it.

- `tools install` skips a companion mod (DynDOLOD Resources SE / DLL NG) when any layer's
  manifest pins the same Nexus `modId` (`tools::collection_nexus_mods`), and removes a copy an
  earlier run installed. Companion mods render *above* every collection block, so the
  catalogue's newest-main copies overrode GTS's pinned ones and DynDOLOD's DLL rejected the
  scripts at game start (2026-09-03). Re-running the tool install repairs such an instance.

- The downloads folder is configurable at create time only (`create --downloads-dir`, or the
  GUI wizard's field). `ledger::downloads_dir(instance)` / `Ledger::downloads_dir` is the single
  place the `downloads` name is joined onto an instance path, and `create::Paths.for_instance`
  reads it for every command that opens an existing instance, so nothing past `create` takes
  the flag. Stage JSON stores absolute archive paths, which is why there is no relocation
  command yet -- moving the folder on disk would orphan every recorded path. MO2 needs
  `download_directory` set in `ModOrganizer.ini` when the folder is non-default
  (`profile::mo2_download_directory`), topped up onto an existing ini by
  `profile::update_mo2_ini` the same way the script-extender key is.
- Nexus categories cost two requests per collection revision, not one per mod: the game's
  category list (`nexus::NexusClient.game_info`, v1 `GET /v1/games/<domain>.json`,
  `categories`) and every mod's category from the collection revision's GraphQL
  (`modFiles { file { mod { modCategory { id } } } }`, an id like `"24,1704"` -- Nexus
  category id, then game id). The manifest's `details.category` name is the
  case-insensitive fallback when GraphQL has nothing (some names Vortex records are
  stale). `categories.rs` resolves and stores this per layer as
  `c2mo2/<slug>-<rev>.categories.json` (`create::LayerPaths.categories_json`);
  `installer::write_meta_ini` writes `category`/`nexusCategory` into each mod's
  `meta.ini`, and `profile::apply_layer_categories` tops up an already-installed instance.
  MO2 maps the two ids through `categories.dat` and `nexuscatmap.dat` in the instance
  root, numbering categories in ascending Nexus id order the way MO2's own "import Nexus
  categories" does -- but only when *neither* file exists yet; if the instance already has
  a `nexuscatmap.dat` (MO2's or the user's own edits), that numbering is read back and
  used instead, and never overwritten. The fetch is wrapped in a broad catch: this feature
  is purely cosmetic, so any error is one warning and mods are just left uncategorised
  rather than failing the run.
- `--skip-errors` (`create`/`add`/`update`; the GUI's Review page has it as a checkbox)
  carries a run past three failure gates -- download, `inspect`'s 7-Zip listing, and
  `install` -- instead of stopping at the first one; it implies the older, narrower
  `--allow-missing` (file gone from Nexus only; an md5 mismatch still stops that flag
  alone). Each skipped mod becomes a `ledger::SkippedMod { name, stage, reason }` collected on
  `create::Run.skipped` / `create::RunReport.skipped`, printed at the end, and written to the
  layer's ledger record (`ledger.rs`, read back by `Ledger::layer_skipped`) so `c2mo2
  status` prints `NOT installed (skipped by the last run): N` and the GUI's Manage page
  shows it. A failed `install` entry is kept in `install.json` as `strategy: "failed"`
  (`installer.rs`) so `c2mo2 install --only <mod> --force` can retry it later;
  `profile.rs` filters `strategy == "failed"` entries out of `modlist.txt`. On `update`
  specifically (`update.rs`), a mod whose new revision's file fails to download or install
  keeps the previous revision's copy on disk (noted in `install.json`) instead of losing
  the mod entirely; a brand-new mod that fails is simply absent.

- A `source.type` of `browse` or `manual` is a file the curator links to on another site
  (`source.url`, sometimes `source.instructions`). `downloader::run_download` splits these
  off and hands them to `manual_downloads::obtain` one at a time, before the parallel
  Nexus downloads, so the user is asked up front. `manual_downloads::Finder` looks in the
  downloads folder, `--manual-dir` and the user's Downloads folder (top level only):
  with an md5 it hashes only files whose size (or name) matches, except in `--manual-dir`
  where any archive is a candidate; without one it needs the curator's file name. Hashes
  are cached by path, size and mtime. Nothing found asks `Reporter::manual_download`,
  whose answer is a file, a rescan, skip, cancel or `NotAsked` (no terminal/window); the
  GUI's `GuiReporter` also probes every 1.5 s while the dialog is open and answers by
  itself when the file appears. A picked file must match the md5 (or size), is linked or
  copied into the downloads folder (renamed with the md5 if another archive has its
  name) and gets a `.meta`. One nobody provided is `DownloadStatus::Manual`
  (`user_skipped` when the user chose to skip); `create::download_failures` counts the
  former as unavailable (needs `--allow-missing`/`--skip-errors`) and the latter as
  `declined` (always allowed), and `downloads_are_current` treats either as not current,
  so a re-run looks and asks again. `api::fetch_collection_summary` reads the revision's
  `externalResources` so the GUI can list them before the build.

- Every mod carries its own `domainName`, which is not always the collection's game:
  tools such as BethINI Pie live in Nexus's non-game section, `site`
  (`nexusmods.com/site/mods/631`). `downloader::mod_domain` picks the mod's own domain
  for the v1 file-info and download-link calls; asking under the collection's game
  answers 404 "No Mod Found". The archive's `.meta` gets `gameName=site` (or the other
  game's MO2 name) so Mod Organizer and Wabbajack resolve it.

- A Nexus file the API will not serve (`NexusError::is_not_found`: 404 or 410 from file
  info or the download link) is set aside during the parallel downloads
  (`DownloadEntry::fetch_by_hand`) and then goes through `manual_downloads::obtain` like
  a `browse` mod, one at a time, with `ManualDownload::nexus` set: the prompt links the
  mod's files tab and shows what Nexus answered, and the `.meta` keeps the Nexus ids.
  Auth, Premium and rate-limit failures never prompt: they would prompt for every mod.
  Unattended, the entry stays `error` with a hint. `Finder::find_unverified` also offers
  files that look right but cannot be verified: the curator's file name, the Nexus
  `-<mod id>-` naming, or the right size, with a different md5 or none to compare. The
  user may answer `ManualAnswer::UseAnyway`; the entry then records why in
  `unverified`, and the next run reuses that file without asking while its md5 is
  unchanged.

- A `source.type == "bundle"` mod is one the curator packed into the collection archive
  itself: the manifest gives it a `fileExpression`, a `logicalFilename` and a `tag`, but
  no `modId`, no `fileId` and no `md5`. `fetch` already unpacks the whole archive, so
  `downloader::download_bundle` needs no network -- it looks under
  `<manifest dir>/bundled/<fileExpression>` (then `logicalFilename`, then a
  case-insensitive stem match). **That entry is usually a folder despite its name ending
  in `.7z`** (`Bundled - khajiit overhaul MR patch.7z (v)/textures/...`), so a folder is
  zipped, contents-rooted, into the downloads folder as `Bundled - <stem>.zip` and a real
  file is copied; downstream stages only ever see an ordinary archive path. The entry
  records the *produced* archive's md5 (there is none in the manifest) and a `.meta` with
  `repository=` empty and no ids. Because a bundle mod has neither md5 nor Nexus ids,
  `profile::EntryIndex::find` falls back to `tag` after md5 and `(modId, fileId)`, or
  its `modRules` would be dropped; `update::match_old_mods` already tries `tag` first, but
  a bundle mod whose tag Vortex re-issued reads as removed + added, i.e. a reinstall.

- `auth.rs` reads the user's Nexus Mods personal API key from the OS credential
  store or an explicit `NEXUS_API_KEY` override. The GUI verifies pasted keys
  before saving them. The client sends the key only to the HTTPS Nexus API origin.
  Archive downloads use a separate client without the key.
- `create` and `add` record chosen optional mods by manifest position in the
  layer’s `optional-mods.json` before archive downloads. `update` carries matching
  choices forward as defaults and diffs only the selected mods in each revision.

## Shared contracts

- `naming::mod_folder_name(mod)` is the single source of truth for MO2 mod folder names; the
  installer and profile writer must agree.
- `downloads.json` -> `inspect.json` -> `install.json` schemas are documented in the module
  docs of `downloader.rs`, `archive_inspect.rs`, `installer.rs`.
