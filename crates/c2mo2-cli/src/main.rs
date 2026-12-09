//! `c2mo2`: Nexus Mods collections to Mod Organizer 2 instances, from the command line.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::Value;

use c2mo2_core::api;
use c2mo2_core::archive_inspect::run_inspect;
use c2mo2_core::auth;
use c2mo2_core::build::{run_build, BuildOptions, DEFAULT_MO2_VERSION, DEFAULT_ROOTBUILDER_VERSION};
use c2mo2_core::create::{migrate_legacy_instance, run_create, CreateOptions, LayerOptions, Paths};
use c2mo2_core::downloader::{run_download, DownloadOptions};
use c2mo2_core::installer::{run_install, InstallOptions};
use c2mo2_core::layers::{run_add, run_remove, AddOptions, RemoveOptions};
use c2mo2_core::ledger::Ledger;
use c2mo2_core::manifest::{fetch_manifest, load_manifest, non_nexus_sources, summarise};
use c2mo2_core::nexus::{CollectionRef, NexusClient, NexusError, NOT_SIGNED_IN};
use c2mo2_core::optional_mods::OptionalPolicy;
use c2mo2_core::profile::{self, parse_resolution_arg, ProfileOptions, RenderOptions};
use c2mo2_core::reporter::{ConsoleReporter, Reporter};
use c2mo2_core::tools;
use c2mo2_core::update::{self, Confirm, UpdateOptions};
use c2mo2_core::wabbajack::{self, Metadata, WabbajackOptions};

#[derive(Parser)]
#[command(name = "c2mo2", version, about = "Nexus Mods collections -> Mod Organizer 2 instances")]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum Vsync {
    On,
    Off,
    Keep,
}

#[derive(Clone, Copy, ValueEnum)]
enum Window {
    Fullscreen,
    Borderless,
    Windowed,
    Keep,
}

fn vsync_str(v: Vsync) -> String {
    match v {
        Vsync::On => "on",
        Vsync::Off => "off",
        Vsync::Keep => "keep",
    }
    .into()
}

fn window_str(w: Window) -> String {
    match w {
        Window::Fullscreen => "fullscreen",
        Window::Borderless => "borderless",
        Window::Windowed => "windowed",
        Window::Keep => "keep",
    }
    .into()
}

/// Display options shared by `profile`, `profile-instance` and `create`.
#[derive(Args, Clone)]
struct DisplayArgs {
    /// Profile display resolution: 'auto' (detect the primary monitor on Windows), 'keep', or WxH
    #[arg(long, default_value = "keep", value_parser = parse_resolution_arg)]
    resolution: String,
    /// Profile display vsync (iVSyncPresentInterval)
    #[arg(long, value_enum, default_value = "keep")]
    vsync: Vsync,
    /// Profile window mode (bFull Screen/bBorderless)
    #[arg(long, value_enum, default_value = "keep")]
    window: Window,
}

#[derive(Clone, Copy, ValueEnum)]
enum OptionalMods {
    Ask,
    All,
    None,
}

impl From<OptionalMods> for OptionalPolicy {
    fn from(value: OptionalMods) -> Self {
        match value {
            OptionalMods::Ask => Self::Ask,
            OptionalMods::All => Self::All,
            OptionalMods::None => Self::None,
        }
    }
}

/// Options shared by every command that installs a collection layer.
#[derive(Args, Clone)]
struct LayerArgs {
    /// Revision number (default: latest)
    #[arg(long)]
    revision: Option<i64>,
    /// Parallel workers per stage
    #[arg(long, default_value_t = 4)]
    jobs: usize,
    /// JSON file of {"<tag>": <Vortex choices object>} for fresh-mode FOMODs
    #[arg(long)]
    choices_overrides: Option<PathBuf>,
    /// Carry on when Nexus no longer serves a file the collection pinned
    #[arg(long)]
    allow_missing: bool,
    /// Carry on past any mod that cannot be downloaded, listed or installed (implies
    /// --allow-missing); the mods left out are listed at the end and in the ledger
    #[arg(long)]
    skip_errors: bool,
    /// An existing download store to hardlink/copy archives + .meta from first
    #[arg(long)]
    reuse_downloads: Option<PathBuf>,
    /// Optional mods for a new layer (ask interactively; otherwise skip)
    #[arg(long, value_enum, default_value = "ask")]
    optional: OptionalMods,
    /// Also look in this folder for mods the collection links to on other sites (they
    /// are always looked for in the downloads folder and your Downloads folder)
    #[arg(long)]
    manual_dir: Option<PathBuf>,
}

impl LayerArgs {
    fn options(&self, url: &str) -> LayerOptions {
        LayerOptions {
            url: url.to_string(),
            revision: self.revision,
            jobs: self.jobs.max(1),
            reuse_downloads: self.reuse_downloads.clone(),
            choices_overrides: self.choices_overrides.clone(),
            allow_missing: self.allow_missing,
            skip_errors: self.skip_errors,
            optional: self.optional.into(),
            manual_dir: self.manual_dir.clone(),
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Download a collection revision's manifest
    Fetch {
        /// Collection URL
        url: String,
        /// Revision number (default: latest)
        #[arg(long)]
        revision: Option<i64>,
        /// Work directory
        #[arg(long, default_value = "work")]
        work: PathBuf,
        /// Print a summary after fetching
        #[arg(long)]
        report: bool,
        /// Summary as JSON
        #[arg(long)]
        json: bool,
    },
    /// Summarise an already-fetched collection.json
    Report {
        /// Path to collection.json
        manifest: PathBuf,
        /// Summary as JSON
        #[arg(long)]
        json: bool,
    },
    /// Verify the saved or configured Nexus Mods personal API key
    Login,
    /// Remove the saved Nexus Mods personal API key
    Logout,
    /// Show which Nexus Mods account is signed in
    Whoami,
    /// Download the Nexus-hosted mods referenced by a collection.json
    Download {
        /// Path to collection.json
        manifest: PathBuf,
        /// Output directory (default: <manifest dir>/../downloads)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Parallel download workers
        #[arg(long, default_value_t = 4)]
        jobs: usize,
        /// Only download the first N mods
        #[arg(long)]
        limit: Option<usize>,
        /// Include optional mods (default)
        #[arg(long, overrides_with = "no_optional")]
        include_optional: bool,
        /// Skip mods marked optional
        #[arg(long)]
        no_optional: bool,
        /// Also look in this folder for mods the collection links to on other sites (they
        /// are always looked for in the downloads folder and your Downloads folder)
        #[arg(long)]
        manual_dir: Option<PathBuf>,
    },
    /// Inspect downloaded archives (layout, FOMOD, plugins)
    Inspect {
        /// Path to downloads.json
        downloads_json: PathBuf,
        /// Output path (default: <same dir>/inspect.json)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Parallel archive listings
        #[arg(long, default_value_t = 4)]
        jobs: usize,
    },
    /// Build mods/ from the downloaded archives
    Install {
        /// Path to inspect.json
        inspect_json: PathBuf,
        /// collection.json (default: from downloads.json)
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Output mods dir (default: <rev>/mo2/mods)
        #[arg(long)]
        mods_dir: Option<PathBuf>,
        /// Install only mods whose name contains this
        #[arg(long)]
        only: Option<String>,
        /// Game install dir (its Data folder answers FOMOD fileDependency checks)
        #[arg(long)]
        game_path: Option<PathBuf>,
        /// Parallel installs
        #[arg(long, default_value_t = 4)]
        jobs: usize,
        /// Reinstall mods that already exist
        #[arg(long)]
        force: bool,
        /// Where to write install.json (default: <mods-dir>/../install.json)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Who these mods belong to, e.g. "collection:<slug>@<rev>"; stamped into meta.ini
        #[arg(long)]
        owner: Option<String>,
        /// <slug>-<rev>.categories.json; adds Nexus categories to meta.ini
        #[arg(long)]
        categories: Option<PathBuf>,
        /// JSON file of {"<tag>": <Vortex choices object>} for fresh-mode FOMODs
        #[arg(long)]
        choices_overrides: Option<PathBuf>,
    },
    /// Write the MO2 profile (mod order, plugins, ModOrganizer.ini) from install.json
    Profile {
        /// Path to install.json written by the installer
        install_json: PathBuf,
        /// Portable MO2 instance directory (default: the install.json's directory)
        #[arg(long)]
        mo2_dir: Option<PathBuf>,
        /// Profile name (default: collection info.name, sanitised)
        #[arg(long)]
        profile_name: Option<String>,
        /// Game install written to ModOrganizer.ini gamePath (default: empty)
        #[arg(long)]
        game_path: Option<String>,
        /// Insert phase separators into modlist.txt (default)
        #[arg(long, overrides_with = "no_separators")]
        separators: bool,
        /// Do not insert phase separators
        #[arg(long)]
        no_separators: bool,
        /// MO2 version string written to ModOrganizer.ini
        #[arg(long, default_value = DEFAULT_MO2_VERSION)]
        mo2_version: String,
        /// Write optional mods as disabled in modlist.txt (default: enabled)
        #[arg(long)]
        disable_optional: bool,
        #[command(flatten)]
        display: DisplayArgs,
        /// Where to write profile-report.json (default: <mo2-dir>/profile-report.json)
        #[arg(long)]
        report_out: Option<PathBuf>,
        /// Who this profile belongs to, e.g. "collection:<slug>@<rev>"
        #[arg(long)]
        owner: Option<String>,
        /// Do not touch existing profile INIs at all
        #[arg(long)]
        keep_inis: bool,
    },
    /// Re-render an existing instance's profile from its ledger (e.g. to change display settings)
    ProfileInstance {
        /// Instance directory (has c2mo2-instance.json)
        #[arg(long)]
        instance: PathBuf,
        #[command(flatten)]
        display: DisplayArgs,
        /// Do not touch existing profile INIs at all
        #[arg(long)]
        keep_inis: bool,
        /// Clear the remembered --resolution/--vsync/--window choice and remove the
        /// generated display override mod before re-rendering
        #[arg(long)]
        forget_display: bool,
    },
    /// Lay down MO2 program files and Root Builder into a generated portable instance
    Build {
        /// Portable MO2 instance directory (already has mods/, profiles/, ModOrganizer.ini)
        mo2_dir: PathBuf,
        /// The game install; rewrites gamePath (and related paths) in ModOrganizer.ini
        #[arg(long)]
        game_path: Option<PathBuf>,
        /// Mod Organizer 2 release to install
        #[arg(long, default_value = DEFAULT_MO2_VERSION)]
        mo2_version: String,
        /// Root Builder plugin release to install
        #[arg(long, default_value = DEFAULT_ROOTBUILDER_VERSION)]
        rootbuilder_version: String,
        /// Re-extract MO2/Root Builder even if already present
        #[arg(long)]
        force: bool,
        /// Copy the game into the instance and point MO2 at the copy
        #[arg(long)]
        stock_game: bool,
        /// Where to copy the game to (default: <mo2_dir>/Stock Game)
        #[arg(long)]
        stock_game_dir: Option<PathBuf>,
        /// Re-copy the stock game even if the destination already looks populated
        #[arg(long)]
        force_stock: bool,
    },
    /// One command: collection URL -> a runnable, self-contained MO2 instance
    Create {
        /// Collection URL
        url: String,
        /// Instance directory to create (keep it short)
        #[arg(long)]
        out: PathBuf,
        /// The game install to build against
        #[arg(long)]
        game_path: PathBuf,
        /// Copy the game into the instance and point MO2 at the copy (Wabbajack's Stock Game)
        #[arg(long)]
        stock_game: bool,
        /// Keep the archives here instead of <out>/downloads (e.g. on a bigger drive)
        #[arg(long)]
        downloads_dir: Option<PathBuf>,
        #[command(flatten)]
        layer: LayerArgs,
        #[command(flatten)]
        display: DisplayArgs,
        /// Mod Organizer 2 release to install
        #[arg(long, default_value = DEFAULT_MO2_VERSION)]
        mo2_version: String,
        /// Root Builder release to install
        #[arg(long, default_value = DEFAULT_ROOTBUILDER_VERSION)]
        rootbuilder_version: String,
        /// Catalogue tools to install once the instance is built (ids from `c2mo2 tools list`)
        #[arg(long, num_args = 1..)]
        tools: Vec<String>,
    },
    /// Layer another collection on top of an existing c2mo2 instance
    Add {
        /// Collection URL of the add-on collection
        url: String,
        /// The instance directory to add it to
        #[arg(long)]
        instance: PathBuf,
        /// The game install to install against (default: the instance ledger's)
        #[arg(long)]
        game_path: Option<PathBuf>,
        #[command(flatten)]
        layer: LayerArgs,
    },
    /// Remove a collection layer from an instance (keeping shared and user mods)
    Remove {
        /// The collection slug to remove, e.g. xk05aw
        slug: String,
        /// The instance directory
        #[arg(long)]
        instance: PathBuf,
        /// Also delete the layer's archives from downloads/ (kept by default)
        #[arg(long)]
        purge_downloads: bool,
        /// Allow removing the base layer the instance was created from
        #[arg(long)]
        force: bool,
    },
    /// Move a collection layer to a newer revision, applying only the delta
    Update {
        /// The instance directory
        #[arg(long)]
        instance: PathBuf,
        /// The collection slug to update (default: the only layer, if there is one)
        #[arg(long)]
        layer: Option<String>,
        /// Target revision number, or 'latest' (default: latest published)
        #[arg(long)]
        to: Option<String>,
        /// Print the plan and exit without touching anything
        #[arg(long)]
        dry_run: bool,
        /// Apply the plan without asking (required when there is no terminal)
        #[arg(long)]
        yes: bool,
        /// Parallel workers per stage
        #[arg(long, default_value_t = 4)]
        jobs: usize,
        /// Carry on when Nexus no longer serves a file the new revision pins
        #[arg(long)]
        allow_missing: bool,
        /// Carry on past any mod that cannot be downloaded, listed or installed
        #[arg(long)]
        skip_errors: bool,
        /// Delete the old revision's manifest folder too (kept by default)
        #[arg(long)]
        purge_old: bool,
        /// JSON file of {"<tag>": <Vortex choices object>} for fresh-mode FOMODs
        #[arg(long)]
        choices_overrides: Option<PathBuf>,
        /// Optional mods for the new revision (ask interactively; otherwise keep previous choices)
        #[arg(long, value_enum, default_value = "ask")]
        optional: OptionalMods,
        /// Also look in this folder for mods the collection links to on other sites (they
        /// are always looked for in the downloads folder and your Downloads folder)
        #[arg(long)]
        manual_dir: Option<PathBuf>,
    },
    /// What an instance is made of, and whether a newer revision is published
    Status {
        /// The instance directory
        #[arg(long)]
        instance: PathBuf,
        /// Skip the Nexus lookups (no 'latest revision' column)
        #[arg(long)]
        offline: bool,
    },
    /// Restore the collections' curated mod grouping and plugin load order
    ///
    /// Rebuilds modlist.txt (separators and mod order), plugins.txt and loadorder.txt
    /// from the instance's layers. Mods you added stay beside their neighbours, and
    /// whatever you enabled or disabled stays that way. INIs are not touched. The old
    /// order is backed up first; `--undo` puts the newest backup back.
    Group {
        /// The instance directory
        #[arg(long)]
        instance: PathBuf,
        /// Restore the order saved by the last `group` run instead
        #[arg(long)]
        undo: bool,
    },
    /// Install optional modding tools into an MO2 instance
    Tools {
        #[command(subcommand)]
        cmd: ToolsCommand,
    },
    /// Compile an instance into a .wabbajack modlist with wabbajack-cli
    Wabbajack {
        /// The MO2 instance directory to compile
        #[arg(long)]
        instance: PathBuf,
        /// Modlist name (default: the base collection's)
        #[arg(long)]
        name: Option<String>,
        /// Modlist version, .NET style (default: <collection revision>.0.0)
        #[arg(long = "version")]
        list_version: Option<String>,
        /// Modlist author (default: the curator)
        #[arg(long)]
        author: Option<String>,
        /// Modlist description
        #[arg(long)]
        description: Option<String>,
        /// Modlist website (default: the collection URL)
        #[arg(long)]
        website: Option<String>,
        /// Modlist readme URL (default: the collection URL)
        #[arg(long)]
        readme: Option<String>,
        /// Modlist image; a placeholder is generated if omitted
        #[arg(long)]
        image: Option<PathBuf>,
        /// Output file (default: <instance>/wabbajack/<name>.wabbajack)
        #[arg(long)]
        output: Option<PathBuf>,
        /// Path to wabbajack-cli.exe (default: auto-detect, else download the release)
        #[arg(long)]
        wabbajack_cli: Option<PathBuf>,
        /// Write the settings file and print the checklist, but do not compile
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum ToolsCommand {
    /// List the modding tools catalogue
    List {
        /// Portable MO2 instance directory (shown installed/not installed against it)
        #[arg(long)]
        mo2_dir: Option<PathBuf>,
    },
    /// Download and register modding tools
    Install {
        /// Tool ids to install (see `c2mo2 tools list`)
        ids: Vec<String>,
        /// Portable MO2 instance directory
        #[arg(long)]
        mo2_dir: PathBuf,
        /// Also install every catalogue entry with default=true
        #[arg(long)]
        all_default: bool,
        /// Reinstall even if the same version is already recorded as installed
        #[arg(long)]
        force: bool,
    },
    /// Remove installed modding tools and their companion mods
    Remove {
        /// Tool ids to remove
        #[arg(required = true)]
        ids: Vec<String>,
        /// Portable MO2 instance directory
        #[arg(long)]
        mo2_dir: PathBuf,
    },
    /// Rewrite installed tools' [customExecutables] entries from the current catalogue
    Refresh {
        /// Tool ids to refresh (default: every installed tool)
        ids: Vec<String>,
        /// Portable MO2 instance directory
        #[arg(long)]
        mo2_dir: PathBuf,
    },
}

fn client() -> NexusClient {
    NexusClient::new(auth::default_api_key())
}

fn fail(msg: impl std::fmt::Display, code: i32) -> i32 {
    tracing::error!(code, "{msg}");
    eprintln!("error: {msg}");
    code
}

fn nexus_code(e: &NexusError) -> i32 {
    if e.is_auth() {
        tracing::error!("{e}");
        eprintln!("error: {e}");
        eprintln!("{NOT_SIGNED_IN}");
        2
    } else {
        fail(e, 1)
    }
}

fn compact(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

fn print_report(path: &Path, as_json: bool) -> anyhow::Result<()> {
    let manifest = load_manifest(path)?;
    let s = summarise(&manifest);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&s)?);
        return Ok(());
    }
    let g = |k: &str| match &s[k] {
        Value::String(v) => v.clone(),
        other => compact(other),
    };
    println!("\n== {} by {} ({})", g("name"), g("author"), g("game"));
    let versions: Vec<&str> = s["game_versions"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    println!(
        "target game version: {}",
        if versions.is_empty() { "(not recorded)".into() } else { versions.join(", ") }
    );
    println!("mods: {}  (optional: {})", g("mods"), g("optional"));
    println!("sources:        {}", g("by_source"));
    println!("install modes:  {}", g("by_install_mode"));
    println!("update policy:  {}", g("by_update_policy"));
    println!("replicate file entries: {}", g("replicate_file_entries"));
    println!(
        "patches: {} files across {} mods; fileOverrides on {} mods; instructions on {} mods",
        g("patch_files"),
        g("mods_with_patches"),
        g("mods_with_file_overrides"),
        g("mods_with_instructions")
    );
    println!("mod types (details.type): {}", g("mod_types"));
    println!("phases: {}", g("phases"));
    println!("mod rules: {} {}", g("mod_rules"), g("mod_rule_types"));
    println!("other top-level keys: {}", g("other_top_level_keys"));
    let extra = non_nexus_sources(&manifest);
    if !extra.is_empty() {
        println!("\nnon-Nexus sources ({}):", extra.len());
        let f = |e: &Value, k: &str| e.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        for e in &extra {
            println!("  - [{}] {}  {}  {}", f(e, "type"), f(e, "name"), f(e, "url"), f(e, "instructions"));
        }
    }
    Ok(())
}

fn print_signin(r: &api::SignInResult) {
    println!("Signed in as {} ({}).", r.name, if r.is_premium { "Premium" } else { "not Premium" });
}

/// Ask "apply this update?" on the terminal.
fn confirm_on_terminal() -> Confirm {
    if !std::io::stdin().is_terminal() {
        eprintln!("warning: not running on a terminal: pass --yes to apply this plan (or --dry-run)");
        return Confirm::NoTty;
    }
    print!("apply this update? [y/N] ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(0) | Err(_) => Confirm::No,
        Ok(_) => match line.trim().to_lowercase().as_str() {
            "y" | "yes" => Confirm::Yes,
            _ => Confirm::No,
        },
    }
}

fn run(cli: Cli, rep: &ConsoleReporter) -> i32 {
    match cli.cmd {
        Command::Fetch {
            url,
            revision,
            work,
            report,
            json,
        } => {
            let cref = match CollectionRef::parse(&url) {
                Ok(c) => c,
                Err(e) => return fail(e, 2),
            };
            match fetch_manifest(&client(), &cref, revision, &work, None) {
                Ok((info, path)) => {
                    println!("{} [{}] revision {}", info.name, info.game, info.revision_number);
                    println!("  mods: {}  total size: {:.2} GB", info.mod_count, info.total_size as f64 / 1e9);
                    println!("  manifest: {}", path.display());
                    if report {
                        if let Err(e) = print_report(&path, json) {
                            return fail(format!("{e:#}"), 1);
                        }
                    }
                    0
                }
                Err(e) => match e.downcast_ref::<NexusError>() {
                    Some(n) => nexus_code(n),
                    None => fail(format!("{e:#}"), 1),
                },
            }
        }
        Command::Report { manifest, json } => match print_report(&manifest, json) {
            Ok(()) => 0,
            Err(e) => fail(format!("{e:#}"), 1),
        },
        Command::Login => match api::check_signin() {
            Ok(account) => {
                print_signin(&account);
                if !account.is_premium {
                    println!("Automatic mod downloads need a Nexus Mods Premium account.");
                }
                0
            }
            Err(error) => fail(error, 1),
        },
        Command::Logout => {
            if let Err(error) = api::sign_out() {
                return fail(error, 1);
            }
            println!("Signed out.");
            if auth::api_key_override_configured() {
                println!("Remove NEXUS_API_KEY from your environment or .env to stop using it.");
            }
            0
        }
        Command::Whoami => match api::check_signin() {
            Ok(r) => {
                print_signin(&r);
                0
            }
            Err(e) => fail(e, 1),
        },
        Command::Download {
            manifest,
            out,
            jobs,
            limit,
            include_optional: _,
            no_optional,
            manual_dir,
        } => {
            let Some(auth) = auth::default_api_key() else { return fail(NOT_SIGNED_IN, 2) };
            let out_dir = out.unwrap_or_else(|| {
                let abs = std::path::absolute(&manifest).unwrap_or_else(|_| manifest.clone());
                abs.parent().and_then(Path::parent).unwrap_or(Path::new(".")).join("downloads")
            });
            let opts = DownloadOptions {
                manifest_path: &manifest,
                out_dir: &out_dir,
                jobs: jobs.max(1),
                limit,
                include_optional: !no_optional,
                selected_optional: None,
                json_path: None,
                only_tags: None,
                manual_dir: manual_dir.as_deref(),
            };
            match run_download(&NexusClient::new(Some(auth)), &opts, rep) {
                Ok((_, true)) => 0,
                Ok((_, false)) => 1,
                Err(e) => match e.downcast_ref::<NexusError>() {
                    Some(n) => nexus_code(n),
                    None => fail(format!("{e:#}"), 1),
                },
            }
        }
        Command::Inspect { downloads_json, out, jobs } => match run_inspect(&downloads_json, out.as_deref(), jobs.max(1), rep) {
            Ok((_, 0)) => 0,
            Ok(_) => 1,
            Err(e) => fail(format!("{e:#}"), 1),
        },
        Command::Install {
            inspect_json,
            manifest,
            mods_dir,
            only,
            game_path,
            jobs,
            force,
            out,
            owner,
            categories,
            choices_overrides,
        } => {
            let opts = InstallOptions {
                inspect_json,
                manifest,
                mods_dir,
                only,
                game_path,
                jobs: jobs.max(1),
                force,
                out,
                owner,
                categories_json: categories,
                choices_overrides,
                ..Default::default()
            };
            match run_install(&opts, rep) {
                Ok((_, _, 0)) => 0,
                Ok(_) => 1,
                Err(e) => fail(format!("{e:#}"), 2),
            }
        }
        Command::Profile {
            install_json,
            mo2_dir,
            profile_name,
            game_path,
            separators: _,
            no_separators,
            mo2_version,
            disable_optional,
            display,
            report_out,
            owner,
            keep_inis,
        } => {
            let opts = ProfileOptions {
                mo2_dir,
                profile_name,
                game_path,
                separators: !no_separators,
                mo2_version,
                disable_optional,
                resolution: display.resolution,
                vsync: vsync_str(display.vsync),
                window: window_str(display.window),
                report_out,
                owner,
                keep_inis,
                ..ProfileOptions::new(install_json)
            };
            match profile::run_profile(&opts, rep) {
                Ok(_) => 0,
                Err(e) => fail(format!("{e:#}"), 1),
            }
        }
        Command::ProfileInstance {
            instance,
            display,
            keep_inis,
            forget_display,
        } => {
            let dir = std::path::absolute(&instance).unwrap_or(instance);
            migrate_legacy_instance(&Paths::new(&dir), rep);
            let mut led = Ledger::load(&dir);
            if forget_display {
                for note in profile::forget_display_choice(&dir, &mut led) {
                    rep.log(&note);
                }
                if let Err(e) = led.save() {
                    return fail(format!("{e:#}"), 1);
                }
            }
            let opts = RenderOptions {
                resolution: display.resolution,
                vsync: vsync_str(display.vsync),
                window: window_str(display.window),
                keep_inis,
                ..Default::default()
            };
            match profile::render_instance(&dir, &mut led, &opts, rep).and_then(|_| led.save().map(|_| ())) {
                Ok(()) => 0,
                Err(e) => fail(format!("{e:#}"), 1),
            }
        }
        Command::Build {
            mo2_dir,
            game_path,
            mo2_version,
            rootbuilder_version,
            force,
            stock_game,
            stock_game_dir,
            force_stock,
        } => {
            if stock_game && game_path.is_none() {
                return fail("--stock-game requires --game-path", 1);
            }
            let opts = BuildOptions {
                game_path,
                mo2_version,
                rootbuilder_version,
                force,
                stock_game,
                stock_game_dir,
                force_stock,
                ..BuildOptions::new(mo2_dir)
            };
            match run_build(&opts, rep) {
                Ok(_) => 0,
                Err(e) => fail(format!("{e:#}"), 1),
            }
        }
        Command::Create {
            url,
            out,
            game_path,
            stock_game,
            downloads_dir,
            layer,
            display,
            mo2_version,
            rootbuilder_version,
            tools,
        } => {
            let opts = CreateOptions {
                layer: layer.options(&url),
                out,
                game_path,
                stock_game,
                downloads_dir,
                resolution: display.resolution,
                vsync: vsync_str(display.vsync),
                window: window_str(display.window),
                mo2_version,
                rootbuilder_version,
                tools,
            };
            run_create(&opts, rep).code
        }
        Command::Add {
            url,
            instance,
            game_path,
            layer,
        } => {
            run_add(
                &AddOptions {
                    layer: layer.options(&url),
                    instance,
                    game_path,
                },
                rep,
            )
            .code
        }
        Command::Remove {
            slug,
            instance,
            purge_downloads,
            force,
        } => {
            run_remove(
                &RemoveOptions {
                    instance,
                    slug,
                    purge_downloads,
                    force,
                },
                rep,
            )
            .0
        }
        Command::Update {
            instance,
            layer,
            to,
            dry_run,
            yes,
            jobs,
            allow_missing,
            skip_errors,
            purge_old,
            choices_overrides,
            optional,
            manual_dir,
        } => {
            let to = match update::parse_to(to.as_deref()) {
                Ok(t) => t,
                Err(e) => return fail(e, 2),
            };
            let ask = confirm_on_terminal;
            let opts = UpdateOptions {
                layer,
                to,
                dry_run,
                yes,
                jobs: jobs.max(1),
                allow_missing,
                skip_errors,
                purge_old,
                choices_overrides,
                optional: optional.into(),
                manual_dir,
                confirm: Some(&ask),
                ..UpdateOptions::new(instance)
            };
            update::run_update(&opts, rep).code
        }
        Command::Status { instance, offline } => update::run_status(&instance, offline, rep),
        Command::Group { instance, undo } => {
            let dir = std::path::absolute(&instance).unwrap_or(instance);
            let result = if undo {
                profile::restore_order_backup(&dir, rep).map(|_| ())
            } else {
                migrate_legacy_instance(&Paths::new(&dir), rep);
                profile::regroup_instance(&dir, rep).map(|_| ())
            };
            match result {
                Ok(()) => 0,
                Err(e) => fail(format!("{e:#}"), 1),
            }
        }
        Command::Tools { cmd } => run_tools(cmd, rep),
        Command::Wabbajack {
            instance,
            name,
            list_version,
            author,
            description,
            website,
            readme,
            image,
            output,
            wabbajack_cli,
            dry_run,
        } => {
            let opts = WabbajackOptions {
                instance,
                meta: Metadata {
                    name,
                    author,
                    description,
                    version: list_version,
                    website,
                    readme,
                    image,
                    output,
                },
                wabbajack_cli,
                dry_run,
            };
            wabbajack::run_wabbajack(&opts, rep)
        }
    }
}

fn run_tools(cmd: ToolsCommand, rep: &ConsoleReporter) -> i32 {
    match cmd {
        ToolsCommand::List { mo2_dir } => {
            print!("{}", tools::render_list(mo2_dir.as_deref(), rep));
            0
        }
        ToolsCommand::Install {
            mut ids,
            mo2_dir,
            all_default,
            force,
        } => {
            if all_default {
                ids.extend(tools::default_tool_ids());
            }
            match tools::install_tools(&mo2_dir, &ids, force, rep) {
                Ok(true) => 0,
                Ok(false) => 1,
                Err(e) => fail(format!("{e:#}"), 2),
            }
        }
        ToolsCommand::Remove { ids, mo2_dir } => match tools::remove_tools(&mo2_dir, &ids, rep) {
            Ok(()) => 0,
            Err(e) => fail(format!("{e:#}"), 1),
        },
        ToolsCommand::Refresh { ids, mo2_dir } => match tools::refresh_tools(&mo2_dir, &ids, rep) {
            Ok(()) => 0,
            Err(e) => fail(format!("{e:#}"), 2),
        },
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    api::init_data_dir();
    let log = c2mo2_core::logging::init("c2mo2");
    let rep = ConsoleReporter::new();
    let code = run(cli, &rep);
    if code == 0 {
        tracing::info!("finished");
    } else {
        tracing::error!(code, "finished with errors");
        if let Some(log) = log {
            eprintln!("details: {}", log.display());
        }
    }
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
