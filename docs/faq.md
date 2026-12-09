# FAQ

## Windows says the download is a virus

Windows Defender (or SmartScreen) may quarantine `c2mo2-gui.exe` from the releases page,
usually under a generic, machine-learning name such as `Trojan:Win32/Wacatac`,
`Program:Win32/Wacapew.C!ml` or `Trojan:Win32/Bearfoos.A!ml`. It is a false positive, and a
well-known one:

- **Older releases were packaged Python programs.** Releases before 0.1.3 were built with
  PyInstaller, whose shared "bootloader" stub antivirus vendors distrust on sight; 0.1.3
  to 0.2.x were compiled with Nuitka. Since 0.3 the tool is written in Rust and ships as
  native executables with a proper version resource (publisher, product, version), which
  Defender's heuristics also weigh. Pick the newest release if an older one is being
  quarantined.
- **It isn't code-signed** and has no download history with Microsoft, so it gets no
  "reputation" credit. Signing is being looked into.
- **What it does looks suspicious** to a behaviour scanner: it downloads 7-Zip and Mod
  Organizer 2, unpacks hundreds of archives and writes thousands of files.
- **The verdict can arrive hours later.** The `!ml` suffix means a cloud classifier, not a
  signature, and Defender re-checks files it already knows against fresh cloud verdicts on
  its scheduled scans. An exe that ran fine at lunch can be quarantined mid-afternoon while
  it is still running; that is the same file getting a new verdict, not a reaction to
  something the app did. Restoring it without adding an exclusion (step 2 below) means the
  next scheduled scan takes it again.

What to do:

1. **Verify the file.** GitHub shows a SHA-256 digest next to every release asset; compare it
   with `Get-FileHash .\c2mo2-gui-<tag>-windows-x64.zip` in PowerShell. A matching digest
   means the zip is exactly what the release workflow built from the tagged source (the
   build log is public under the repository's Actions tab).
2. **Restore it.** Windows Security -> Virus & threat protection -> Protection history ->
   pick the item -> Actions -> Restore (or Allow). Then add the folder you unzipped it into
   under Virus & threat protection settings -> Exclusions, or Defender will take it again on
   the next scan.
3. **Or build it yourself.** `cargo build --release` in a checkout produces the same
   executables from source (see Install in the README).
4. **Report it.** Microsoft clears specific false positives at
   <https://www.microsoft.com/en-us/wdsi/filesubmission>; more reports get a hash cleared
   faster. Opening an issue with the detection name helps too, so the maintainer can submit
   the same build.

## The run stopped part way. Do I have to download everything again?

No. Run the same create again on the same folder and it picks up where it stopped. Every
stage is skipped when its output is already there and matches the stage before it, and
the download stage verifies each archive on disk against the manifest's MD5, re-fetching
only the ones that are missing or don't match. A repeat run of a finished instance is a
no-op. In the GUI, choose the same instance folder (or "Set up a collection here" on the
Manage tab); on the CLI, repeat the `c2mo2 create` command. To start a second instance
of the same collection without downloading twice, pass `--reuse-downloads` pointing at
the first instance's `downloads` folder.

## Can I keep downloads on another drive?

Yes. Pass `--downloads-dir <folder>` to `c2mo2 create` (or fill in the "Downloads folder"
field on the wizard's install location page) and archives go there instead of
`<out>/downloads` - useful when mods live on a fast drive and archives sit on a bigger,
slower one. The choice is recorded in the instance ledger, so `add`, `update`, `remove`,
`tools install`, `build`, and the Wabbajack compile all read it back automatically; none
of them take the flag. Re-running `create` on the same instance without `--downloads-dir`
keeps the folder you picked originally; passing a different one switches to it (with a
warning) and re-fetches whatever archives the new folder doesn't already have. There's no
command to move an existing instance's downloads folder after the fact - pick it at
create time.

Deleting an instance ("Remove instance..." in the GUI) only removes the instance folder
itself, so a `--downloads-dir` kept outside it survives the deletion. Point a new
`c2mo2 create` at that same `--downloads-dir` and it reuses whatever archives are still
there (matched by MD5), so building the same collection again doesn't re-download it.

## I deleted my downloads folder (or some archives). Does update still work?

Mostly, yes. `c2mo2 update` diffs the old and new manifests and only re-downloads,
re-inspects, and reinstalls the mods whose file, FOMOD choices, or replicate hashes
actually changed - for those it re-fetches whatever archive is missing (one already
present with a matching MD5 is left alone). Archives belonging to mods that didn't
change are never touched by `update`, so deleting them doesn't break it. The same goes
for `add` (only downloads what the new layer needs), `remove` (never needs archives),
and `tools install` (only cares whether the tool's own folder exists).

What *does* need the archives: `c2mo2 install --force` reinstalls straight from them, and
a missing one fails just that mod while the run carries on with the rest. The Wabbajack
compile (`c2mo2 wabbajack`, or the checklist it prints) can only reference a mod against
an archive it can trace; a mod whose archive is gone gets inlined into the `.wabbajack`
file instead, which is usually not what you want for a large mod. To get missing
archives back without reinstalling anything, run `c2mo2 create` again with the same URL
and `--out` - it re-downloads whatever is missing from the recorded downloads folder and
leaves already-installed mods alone.

## My resolution/vsync/window setting was ignored

Some collections ship **SSE Display Tweaks**, which overrides `SkyrimPrefs.ini`'s
display settings entirely - so a plain INI edit gets silently overwritten by the
collection's own copy every time.

Set your choice in the wizard's Display page, or from the CLI:

```
c2mo2 profile-instance --instance <instance-dir> --resolution 2560x1440 --window borderless --vsync off
```

Whenever you choose anything other than "keep", `c2mo2` also writes a small,
top-priority override mod ("c2mo2 Display Settings") on top of SSE Display Tweaks, so
your choice always wins regardless of what the collection itself ships. The choice is
remembered in the instance's ledger and re-applied (refreshing that override mod)
every time you `add`, `remove`, or `update` a layer - you don't have to set it again
each time. `c2mo2 profile-instance --forget-display` clears the memory and removes the
generated mod, reverting to whatever the collection's own settings are.

## MO2 shows `SkyrimRuntimeSwapper.exe` when I launch through SKSE on Gate to Sovngarde

This is by design, not a bug. Some large collections need a specific game executable
version and ship a Runtime Swapper that downgrades the game at launch and reverts it
on exit. Seeing it run is expected.

## The first Mod Organizer start after a build takes a minute or more

MO2 indexes every mod folder on its first start. For a 2,000-mod collection that can
take well over a minute; the GUI's Progress page shows a note about this after
`create` finishes, and the "Launch Mod Organizer" button gives MO2 that time before
declaring itself done.

## The game says DynDOLOD's scripts (or DynDOLOD.DLL) are the wrong version

This happens when the collection ships its own DynDOLOD Resources SE and DynDOLOD DLL NG
and Scripts (Gate to Sovngarde does, pinned at the versions its curator generated LOD
with) *and* the DynDOLOD tool was installed from the Tools page or `c2mo2 tools install
dyndolod`. Up to 0.1.2 the tool install also put the newest Nexus versions of those two
mods into the instance as "companion mods", placed above the collection in MO2's mod
list, so they overrode the collection's copies; the DLL then refuses to run against
scripts and LOD plugins built with a different version.

Now a companion mod that any collection layer already pins is not installed, and
`c2mo2 tools list` shows it as `provided by <collection>`. To repair an instance built
before that: install DynDOLOD again (Tools page, or
`c2mo2 tools install dyndolod --mo2-dir <instance>`); it removes its own two mod folders
and re-renders the profile. Doing it by hand works too: in MO2, delete the
`DynDOLOD Resources SE` and `DynDOLOD DLL NG and Scripts` entries that sit *above* the
collection's separators, and keep the ones inside them.

If you later generate LOD yourself with the DynDOLOD build the tool installed, DynDOLOD
tells you at startup when it needs newer Resources or a newer DLL than the collection
pins; update those two mods in MO2 as it asks, not through c2mo2.

## xEdit/DynDOLOD only see vanilla plugins, not the collection's

xEdit-family tools (xEdit, TexGen, DynDOLOD) read the game's Data folder from the
Windows registry by default, which points at your real Steam install rather than
MO2's virtual filesystem - so with `--stock-game`, they'd only see the vanilla game,
not your mods. Current catalogue entries pass `-D:"<Stock Game>\Data"` to fix this.
If you built your instance before this was added, run:

```
c2mo2 tools refresh --mo2-dir <instance-dir>
```

This only rewrites the `[customExecutables]` arguments for tools already installed -
no re-download, no re-extraction, and every other executable entry is left alone.

## Why do my mods have no categories in MO2?

They do now. Every installed mod's `meta.ini` carries its real Nexus category, so MO2's
category list and filter show the same categories Nexus does instead of "None" for
everything. Categories come from two requests per collection revision (the game's
category list, and every mod's category from the collection manifest), not a per-mod
lookup, so it doesn't cost extra API budget.

An instance built before this feature gets categorised on its next profile render -
`add`, `remove`, `update`, or `c2mo2 profile-instance` - which tops up each mod's
`meta.ini` without touching anything else; the log line is
`categories: N meta.ini updated`. If you already recategorised mods by hand in MO2
("import Nexus categories" or your own edits), that numbering is read back from
`nexuscatmap.dat` and kept - `c2mo2` never overwrites an existing category mapping. The
whole thing is cosmetic and never fails a run: if the category fetch errors, it's one
warning and mods are simply left uncategorised.

## "Path too long" / file system errors during install or build

Windows has a 260-character path limit, and a 2,000-mod instance with deeply nested
archive layouts can bump into it. Mod folder names are already capped and
deduplicated, but the instance's own path still counts against the budget. Install to
something short, like `D:\GTS`, not a long nested path under `Documents`.

## Where should I put the instance?

On a drive with room to spare, in a short folder of its own - `D:\GTS`, `C:\Modding\GTS`.
The wizard and `c2mo2 create` warn (they never refuse) when the folder you picked is one
of these:

- **Long paths.** Windows caps a full path at 260 characters and mod files nest deeply
  inside the instance; 40 characters or fewer leaves room for the deepest file.
- **Program Files / Program Files (x86).** Windows protects those folders, and MO2, its
  plugins and the mods themselves write there constantly - UAC and file virtualisation
  break that.
- **The Windows folder.** Windows' own directory: permission-restricted and serviced by
  Windows Update. Never put an instance there.
- **Documents, the Desktop, or OneDrive.** Backup, sync and antivirus tools scan every
  one of the tens of thousands of files a collection installs, OneDrive can sync or lock
  a file mid-install, and both start the path a long way from the drive root.
- **Inside a Steam library (`steamapps`).** Steam verifies and updates the files under
  its library and can overwrite or delete the instance.
- **Inside the game folder.** With "Copy the game into the instance" (`--stock-game`)
  that would copy the game into itself. Keep the instance in its own folder.

## How does this tool handle different versions of Skyrim?

It never changes your game version. It does check it, and warns if it does not match what
the collection expects - a warning only, never a reason to stop. What it does:

- **It works on a copy.** With "Copy the game into the instance" (`--stock-game`), the
  game folder your `--game-path` points at is copied into `<instance>\Stock Game`, and MO2
  is pointed at the copy. Every DLL patch, SKSE build and downgrade then touches the copy;
  Steam's install stays exactly as Steam left it, and a later Steam update does not touch
  the instance.
- **The collection says which version it wants.** Every collection manifest records the
  game version the curator built against (for example `1.6.1170.0`), and the curator
  usually states it on the collection's Nexus page. Skyrim SE and AE are the same Steam
  app and the same Nexus game; "AE" means the 1.6.x runtime, with or without the
  Creation Club content.
- **Match it before you build.** SKSE and every DLL plugin are compiled for an exact
  executable version; on the wrong one SKSE refuses to start or plugins fail to load.
  If your Steam install is not the version the collection names, either use Steam's
  depot/branch tools to get there first, or build anyway and run a downgrader patcher
  against `<instance>\Stock Game` afterwards. Because it is a copy, that is safe.
- **Some collections handle it themselves.** Gate to Sovngarde and others ship a
  Runtime Swapper that swaps the executable to the required version at launch and
  reverts it on exit (see the entry above). Those still expect the `Stock Game` copy to
  be the version they say.
- **You get told before you build.** The wizard's "Install location and game" page and
  `c2mo2 create` read your game executable's version and compare it with the one the
  collection records. A match is a one-line confirmation; a difference is a warning that
  names both versions. Neither ever blocks the run - the whole point of the `Stock Game`
  copy is that you can fix the version afterwards.

`c2mo2 update` follows *collection* revisions, not game updates. If Steam updates the
game under you, the instance keeps running on its own copy.

## The Runtime Swapper says "A required patch is missing"

Your `Stock Game` copy isn't the exact game version the collection was built against
(for example, Gate to Sovngarde V117 expects Skyrim SE 1.7.104). Re-copy the game from
a Steam install at the right version, or use Steam's downgrade/branch tools to get
there before building.

## I'm not a Nexus Premium member - what happens?

A personal API key from any Nexus Mods account can fetch the collection manifest.
**Automatic mod downloads require Nexus Premium** - the
Nexus API only issues direct download links to Premium accounts, so `create`/`download`
will fail at the download step without it. Manual-download support (falling back to a
browser download when a link isn't available) is not implemented yet. `c2mo2 whoami`
prints whether the signed-in account is Premium.

## Can I add my own mods to a converted instance?

Yes. Drop them into `mods/` (or install them through MO2 itself) - `c2mo2` only tracks
ownership of the mods it installed, so anything else is treated as yours and keeps its
position in `modlist.txt` across `add`, `remove`, and `update`.

The collections' own mods are different: `add`, `remove` and `update` rebuild their
order from the collections every time, so moving one of them by hand in MO2 does not
last. Put your own changes in your own mods instead.

## My mod order or separators got messed up. How do I get the curated order back?

Close Mod Organizer, then click **Group mods** on the Manage tab (or run
`c2mo2 group --instance <instance>`). It puts every collection mod back under its
separator in the curated order and restores the curated plugin load order. Your own mods
stay beside their neighbours, nothing you enabled or disabled changes, and INIs are not
touched. The previous order is backed up first: **Undo grouping** (`c2mo2 group --undo`)
brings it back.

## Mods sat under the wrong separator, or above the DLC rows

Before 0.2.4 each separator was written *below* its group in Mod Organizer's list. Every
group therefore seemed to belong to the separator above it, and the first group had
none. The rows MO2 adds for DLC and Creation Club content were also put back beside
their old neighbours, which could land them between mods once the order changed. Now
every separator heads its own group, an added collection's mods sit under that
collection's separator, and MO2's DLC, Creation Club and Unmanaged rows always stay at
the top of the list. Existing instances are fixed the next time `add`, `remove`,
`update` or `profile-instance` renders the profile.

## A FOMOD mod installed with settings I didn't choose

For mods where Vortex recorded no FOMOD answers ("fresh install" mode - the curator
never touched that installer, or it was added after the collection's answers were
recorded), `c2mo2` takes the installer's own defaults. This is listed explicitly in
the run's log/output so you can review and reinstall with `--choices-overrides` if you
want something different.

## Where is my Nexus sign-in stored, and how do I sign out?

The GUI saves your key in the system credential store under `collections2mo2-rs`.
**Sign out** or `c2mo2 logout` removes it. If the credential store is unavailable,
the GUI keeps the verified key for the current session. If you set `NEXUS_API_KEY`
in your environment or `.env`, remove that setting and restart to stop using it.

## What happens if a collection pins a file that's since been deleted from Nexus?

Nexus answers 404 for it. After the other downloads, `c2mo2` asks for that file the
same way it asks for a mod from outside Nexus Mods (see
[below](#the-collection-has-a-mod-from-outside-nexus-mods)). The prompt
links the mod's files tab and shows what Nexus answered. If you already downloaded the
file into the instance's `downloads` folder or your Downloads folder, it is found there.
A file whose md5 matches the collection's is used without asking.

A file that looks right but cannot be verified is shown with the reason, and you choose
**Use it anyway** or **Skip this mod**. It looks right when it has the collection's
file name, the Nexus `<name>-<mod id>-<version>` naming, or the right size. It cannot be
verified when it is a newer or older release with a different md5, or when the
collection gives no md5 to check against. A file you used anyway is remembered, so the
next run does not ask again unless the file changes. The mod may not install as the
curator intended, because FOMOD choices are recorded for the original file.

Without a terminal or window nobody can be asked, so the run stops unless you pass
`--allow-missing`. Those mods are then listed in the summary. A mod you skip at the
prompt never needs a flag. An MD5 mismatch on a file Nexus did serve still stops the
run either way; that is a different, more serious kind of problem.

## A tool such as BethINI Pie failed with "No Mod Found"

Version 0.2.2 and earlier asked Nexus for every mod under the collection's game. Tools such
as BethINI Pie live in Nexus's non-game section (`nexusmods.com/site/mods/631`), so
Nexus answered `404 No Mod Found: 631`. Each mod's own section is used now, and these
download like any other mod.

## The collection has a mod from outside Nexus Mods

Some collections link to a file on another site instead of Nexus Mods - for example
"Modern Vanilla Combat (MVC) for GTS" gets *Modern Stagger Lock AE* from a GitHub
release page. Nothing can download those for you, so `c2mo2` asks:

- **Before the build**, the GUI's Review page lists them under *Manual downloads*.
- **At the start of the download step**, before the long Nexus downloads, the GUI shows
  *Download a mod by hand* for each one: **Open download page** opens the curator's link,
  and as soon as the file lands in your Downloads folder (or the instance's `downloads`
  folder) it is picked up by itself. **Choose file...** takes a file from anywhere else,
  **Skip this mod** goes on without it. On the command line the same prompt asks for a
  path (Enter looks again, `s` skips, `q` cancels); pass `--manual-dir <folder>` to point
  at a folder you already downloaded into.
- The file must be **the exact file the collection was built with**: when the manifest
  records an md5 (or a size), anything else is refused with the reason, so a newer or
  older release cannot slip in. The accepted file is linked into the downloads folder
  and installed at the curator's place in the load order like any other mod.

A mod you skip is listed at the end and on the Manage page, with a **Try again** button
that runs the layer again at its installed revision (`c2mo2 add <url> --instance ...
--revision <n>` does the same). Without a terminal nobody can be asked, so a missing
manual download stops the run unless you pass `--allow-missing` or `--skip-errors`; a
mod you chose to skip at the prompt never needs a flag.

## A mod in the collection can't be downloaded or installed - can I build the rest?

Yes. Pass `--skip-errors` to `create`, `add`, or `update` (the wizard's Review page has
it as a "Continue when a mod cannot be downloaded or installed" checkbox) and the run
carries on past any mod that can't be downloaded (Nexus no longer serves the file, a
network error, an md5 mismatch), listed by 7-Zip, or installed, instead of stopping
there. It implies `--allow-missing`, which only ever forgives a file Nexus no longer
serves and still stops on an md5 mismatch.

The instance is built without those mods - a mismatched download is quarantined and
never installed - and the run exits 0 with the affected stage shown as `warned`. Every
skipped mod is printed at the end as `<name>  [download|inspect|install] <reason>`, and
the list is saved on the layer so `c2mo2 status` shows
`NOT installed (skipped by the last run): N` and the GUI's Progress and Manage pages
show it too. On `update`, a mod whose new file failed keeps the previous revision's
copy on disk; a new mod that failed is simply absent.

To retry: run `create`/`add`/`update` again later (Nexus may be serving the file again,
or the network blip is gone), or reinstall just that mod with
`c2mo2 install --only <mod name> --force`.

## Does `c2mo2` support Vortex "replicate" mode patches?

Not yet. `hashes`-mode mods (Vortex's "Replicate" - an exact file list, optionally
with binary `patches` against an existing file) are supported for the exact-file-list
part; the `patches` field itself isn't implemented and produces a warning rather than
being applied. This is uncommon in practice - most collections use FOMOD or fresh
installs.

## Can I convert a collection for a game other than Skyrim Special Edition?

The game-domain mapping covers Skyrim, Skyrim VR, Fallout 4, Fallout New Vegas,
Fallout 3, and Oblivion in addition to Skyrim SE, but only Skyrim SE has been verified
end to end. Other games may work but haven't been tested.

## I removed the base collection from an instance. How do I get it back?

The folder still has MO2, the Stock Game copy, your downloads and any installed tools -
only the collection is gone. Either open the folder in the GUI's **Manage** tab and use
**Set up a collection here**, which runs the normal create wizard pinned to that folder,
or run `c2mo2 create <collection url> --out <folder>` against it. Either way the existing
`downloads/` are reused, so nothing is re-downloaded.

Note that the GUI no longer lets you remove the base collection in the first place:
removing it is CLI-only (`c2mo2 remove <slug> --force`).

## I have an instance built by the old `c2wj` name. Does it still work?

Yes. The first time any `c2mo2` command or the GUI opens it, the `c2wj-instance.json`
ledger, the `c2wj/` folder, `c2wj-build.json`, and the generated display-settings mod
are renamed to their `c2mo2` names automatically. The app also looks for
already-downloaded tools under the old per-user folder.

## Something failed. Where is the log file?

Beside the program: `c2mo2-gui.log` next to `c2mo2-gui.exe`, `c2mo2.log` next to
`c2mo2.exe`. When a run fails or is cancelled, the GUI shows the path and an **Open log
folder** button, and the CLI prints the path as its last line. If the program's folder
is read-only, the log goes to `logs` in the data folder (`%LOCALAPPDATA%\collections2mo2` on
Windows) or, failing that, the system temp folder.

Each failed download or install is logged with the mod's name, its Nexus mod and file
ids, the HTTP status or 7-Zip error, and the time. The previous four runs are kept as
`.1.log` to `.4.log`. The log never contains your API key, so you can attach it to a bug
report. See [the CLI reference](cli.md#log-file) to record more or move the file.

## Where do I get my Nexus Mods personal API key?

Click **Open Nexus Mods API Access** on the GUI’s sign-in page. Generate or copy
the **Personal API Key** shown there, then paste it into the wizard and click
**Connect**. See the [README sign-in steps](../README.md#personal-api-key-in-the-gui).
