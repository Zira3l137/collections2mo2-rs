//! collections2mo2 core: Nexus Mods collections -> portable Mod Organizer 2 instances.
//!
//! Pipeline: `fetch` -> `download` -> `inspect` -> `install` -> `profile` -> `build`.
//! Every stage reports through [`reporter::Reporter`] and is resumable: a stage whose
//! output is already on disk and consistent with the stage before it is skipped.

pub mod api;
pub mod archive_inspect;
pub mod auth;
pub mod build;
pub mod categories;
pub mod create;
pub mod downloader;
pub mod fomod;
pub mod game_version;
pub mod installer;
pub mod layers;
pub mod layout;
pub mod ledger;
pub mod logging;
pub mod manifest;
pub mod manual_downloads;
pub mod mo2ini;
pub mod naming;
pub mod nexus;
pub mod optional_mods;
pub mod profile;
pub mod reporter;
pub mod sevenzip;
pub mod tools;
pub mod update;
pub mod util;
pub mod wabbajack;

pub use reporter::{ConsoleReporter, NullReporter, Reporter};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
