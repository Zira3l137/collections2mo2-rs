# collections2mo2-rs

`collections2mo2-rs` is **Zira3l137’s Rust rewrite** of the original Python
[collections2mo2 by spooknik](https://github.com/spooknik/collections2mo2). Spooknik
created the original tool and its workflow for converting Nexus Mods collections into
portable Mod Organizer 2 instances. This repository maintains the Rust CLI (`c2mo2`)
and the Iced desktop wizard (`c2mo2-gui`), with their own releases.

The tool fetches a collection revision from Nexus Mods, installs the required mods and
the optional mods you choose, replays the curator’s recorded FOMOD choices, and sets
up MO2’s mod order, plugins, and INI tweaks. It can copy the game into a local
`Stock Game` folder, add other collections as layers, update layers by revision,
and export a completed instance to Wabbajack.

## Screenshots

| Home | Collection |
| --- | --- |
| ![Home page](docs/images/gui_home.png) | ![Collection page](docs/images/gui_collection.png) |

| Review | Manage |
| --- | --- |
| ![Review page](docs/images/gui_review.png) | ![Manage page](docs/images/gui_manage.png) |

## Install

Download the Windows zip from the
[Rust releases page](https://github.com/Zira3l137/collections2mo2-rs/releases)
and extract it. Run `c2mo2-gui.exe` for the wizard or `c2mo2.exe` from a terminal.
To build both binaries from source with a stable [Rust toolchain](https://rustup.rs/):

```sh
cargo build --release --locked
```

Building and playing a portable MO2 instance is intended for Windows. You’ll need a
local installation of the target game and enough space for both the archives and the
extracted mods, plus a game copy if you choose **Stock Game**. Use a short install
path such as `D:/GTS`.

## Connect to Nexus Mods

Browser sign-in requires an OAuth client ID issued to **collections2mo2-rs** by Nexus
Mods. With that ID configured, use **Sign in with Nexus Mods** in the wizard or run
`c2mo2 login`. See [registration and build setup](docs/development.md#nexus-application-registration).

For personal use or testing before registration, open the wizard and click
**Open Nexus Mods API Access**. Copy your **Personal API Key**, paste it into
the wizard, and click **Connect**. The wizard verifies the key with Nexus and
saves it in your system credential store. The CLI can use the saved key or a
`NEXUS_API_KEY` environment variable. `c2mo2 whoami` checks the account and
its Premium status.

**Nexus Premium is required for automatic mod downloads.**

## Build an instance

In the wizard, paste a collection URL, choose a revision and install location,
pick any tools and display settings, and start the build. After fetching the
manifest, the wizard shows a checklist if it finds optional mods. The same
checklist appears when adding a collection layer or updating a layer to a
different revision. Required mods are always included. A new layer starts with
every optional box unchecked. An update preselects the matching mods from your
previous revision.

```sh
c2mo2 create https://www.nexusmods.com/games/skyrimspecialedition/collections/h2uqa3 \
    --out "D:/GTS" --game-path "D:/SteamLibrary/steamapps/common/Skyrim Special Edition" \
    --stock-game

c2mo2 add https://www.nexusmods.com/games/skyrimspecialedition/collections/xk05aw \
    --instance "D:/GTS" --optional none

c2mo2 update --instance "D:/GTS" --layer h2uqa3 --yes
```

The CLI prompts for mod numbers when you run it interactively. Pass
`--optional all` or `--optional none` to choose in advance. Without a terminal, a
new layer skips optional mods by default and an update keeps the matching
choices from the previous revision. Re-running the same revision after an
interruption reuses its saved selection and any matching archives.

Use `--downloads-dir` to put archives on a separate drive or `--reuse-downloads`
to seed a build from an existing archive store. The wizard’s **Manage** tab supports
adding, updating, and removing layers, installing tools, and exporting to Wabbajack.

See the [CLI reference](docs/cli.md), [FAQ](docs/faq.md), and
[development guide](docs/development.md) for more.

## Licence and credits

[GPL-3.0-or-later](LICENSE). The original project credits
[Furglitch’s MO2 collection plugin](https://github.com/Furglitch/modorganizer2-nxm-collection-dl)
as an early reference.

This project uses [Mod Organizer 2](https://www.modorganizer.org/),
[Root Builder](https://www.nexusmods.com/skyrimspecialedition/mods/62435),
[7-Zip](https://www.7-zip.org/), and [Wabbajack](https://www.wabbajack.org/).
See [NOTICES.md](NOTICES.md) for third-party software details. Get the curator’s
permission before publishing a Wabbajack export of their collection.
