# Third-party software

This project compiles in some third-party Rust crates and, at run time, downloads other
third-party tools it does not redistribute. This file lists both, and is the single
visible place where the versions those runtime downloads are pinned to are recorded.

## Compiled in: Rust crate dependencies

`c2mo2` and `c2mo2-gui` are statically linked from this repository's source and the crates
in `Cargo.lock`. The direct dependencies:

| Crate | Licence | Used for |
| --- | --- | --- |
| iced | MIT | the GUI |
| rfd | MIT | native file and message dialogs |
| clap | MIT OR Apache-2.0 | command-line parsing |
| rayon | MIT OR Apache-2.0 | data parallelism |
| reqwest (rustls, webpki-roots) | MIT OR Apache-2.0 (webpki-roots: CDLA-Permissive-2.0) | HTTPS |
| tiny_http | MIT OR Apache-2.0 | the OAuth loopback callback |
| keyring | MIT OR Apache-2.0 | the sign-in token store |
| zip, flate2 | MIT; MIT OR Apache-2.0 | in-process zip handling |
| roxmltree | MIT OR Apache-2.0 | FOMOD `ModuleConfig.xml` |
| serde, serde_json, indexmap | MIT OR Apache-2.0 | JSON |
| md-5, sha1, sha2, crc32fast | MIT OR Apache-2.0 | hashing |
| regex, chrono, walkdir, dirs, open, winreg, windows-sys | MIT and/or Apache-2.0, Unlicense/MIT | utilities |

Every crate in the full dependency graph is under a permissive licence (MIT, Apache-2.0,
BSD, ISC, Zlib, Unicode-3.0, BSL-1.0, CC0, CDLA-Permissive-2.0) or offers one as an
option, with one exception: `option-ext` (pulled in by `dirs`) is MPL-2.0, a file-level
copyleft whose source is unmodified and available from crates.io. Licence identifiers were
read from `cargo metadata` for the locked dependency graph, not from memory; run
`cargo metadata --format-version 1` (or a tool such as `cargo about`) to list them all.

## Downloaded at runtime, not redistributed

`collections2mo2` does not ship these tools in its own package or installer. It downloads
them from their official sources the first time they're needed and runs them as separate
processes; nothing from them is compiled into or copied out of this project's own code.

- **Mod Organizer 2** - downloaded from the official
  [ModOrganizer2/modorganizer](https://github.com/ModOrganizer2/modorganizer) GitHub
  releases by `c2mo2 build`. Pinned version: `2.5.2` (`DEFAULT_MO2_VERSION` in
  `crates/c2mo2-core/src/build.rs`). GPL-3.0.
- **Root Builder** - the Root Builder MO2 plugin, downloaded from its GitHub releases by
  `c2mo2 build` and installed into the instance's `plugins/` folder. Pinned version:
  `5.1.1` (`DEFAULT_ROOTBUILDER_VERSION` in `crates/c2mo2-core/src/build.rs`), by Kezyma.
- **7-Zip 26.02** - a standalone 7-Zip console binary, bootstrapped into `tools/` (never
  installed system-wide) from the official
  [ip7z/7zip](https://github.com/ip7z/7zip) GitHub release assets, and used as a
  subprocess to list and extract mod archives (see `crates/c2mo2-core/src/sevenzip.rs` for
  why three separate downloads are needed to assemble a RAR-capable build). 7-Zip's own
  code is LGPL-2.1-or-later; the RAR/RAR5 decoder it includes carries the separate unRAR
  licence restriction (it may be used to unpack RAR archives, but not to reverse-engineer
  or reimplement the RAR compression algorithm).
- **Wabbajack CLI** (`wabbajack-cli.exe`) - located via an existing Wabbajack install (the
  `wabbajack:` protocol handler) or, failing that, downloaded from the latest release of
  [wabbajack-tools/wabbajack](https://github.com/wabbajack-tools/wabbajack) on GitHub by
  `c2mo2 wabbajack` (see `crates/c2mo2-core/src/wabbajack.rs`). Not version-pinned by this
  project - it always resolves to whatever GitHub currently serves as that repository's
  latest release. GPL-3.0.
- **Optional modding tools** (`c2mo2 tools`) - installed only if you choose to, from the
  catalogue in `src/collections2mo2/tools_catalog.json`. Each entry's `verified` date is
  when its source and layout were last checked against the catalogue:
  - `xedit` - xEdit (SSEEdit), from
    [TES5Edit/TES5Edit](https://github.com/TES5Edit/TES5Edit) (GitHub releases).
    Verified 2026-09-02.
  - `bethini-pie` - BethINI Pie, from its author's Nexus Mods "site" page (mod 631).
    Verified 2026-09-02.
  - `loot` - LOOT, from [loot/loot](https://github.com/loot/loot) (GitHub releases).
    Verified 2026-09-02.
  - `nifskope` - NifSkope, from
    [niftools/nifskope](https://github.com/niftools/nifskope) (GitHub releases).
    Verified 2026-09-02.
  - `synthesis` - Synthesis, from
    [Mutagen-Modding/Synthesis](https://github.com/Mutagen-Modding/Synthesis) (GitHub
    releases). Verified 2026-09-02.
  - `cao` - Cathedral Assets Optimizer, from Nexus Mods (Skyrim Special Edition, mod
    23316). Verified 2026-09-02.
  - `pandora` - Pandora Behaviour Engine+, from
    [Monitor221hz/Pandora-Behaviour-Engine-Plus](https://github.com/Monitor221hz/Pandora-Behaviour-Engine-Plus)
    (GitHub releases). Verified 2026-09-02.
  - `dyndolod` - DynDOLOD, from Nexus Mods (Skyrim Special Edition, mod 68518), by
    sheson. Verified 2026-09-02.
  - `dyndolod-resources` (companion mod) - DynDOLOD Resources SE, from Nexus Mods
    (Skyrim Special Edition, mod 52897). Verified 2026-09-02.
  - `dyndolod-dll-ng` (companion mod) - DynDOLOD DLL NG and Scripts, from Nexus Mods
    (Skyrim Special Edition, mod 97720). Verified 2026-09-02.

  Each tool's own licence note is recorded next to it in `tools_catalog.json`
  (`license_note`); several are GPL-3.0, others are author-distributed freeware with no
  redistribution permitted, which is exactly what "downloaded, not redistributed" means
  here - `collections2mo2` fetches them from their own official sources on your machine,
  it never mirrors or repackages them itself.
