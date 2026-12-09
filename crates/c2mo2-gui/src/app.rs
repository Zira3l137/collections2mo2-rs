//! The wizard: state, messages, update and view.
//!
//! Pages run in a fixed order (Sign in, Home, Collection, Location, Tools, Display,
//! Review, Progress), with Manage reachable from Home. Engine work never runs on the UI
//! thread: one-shot lookups go through [`blocking`], and long operations (a `create`
//! run, a Manage action) also stream their [`Event`]s through a [`GuiReporter`] that a
//! 10 Hz tick drains into a [`ProgressPanel`].

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::widget::{
    button, checkbox, column, container, image, pick_list, radio, row, rule, scrollable, space, text, text_input, Button, Column, Container, Text, TextInput,
};
use iced::{time, window, Center, Element, Fill, Length, Subscription, Task, Theme};
use rfd::{AsyncFileDialog, AsyncMessageDialog, MessageButtons, MessageDialogResult, MessageLevel};

use c2mo2_core::api::{self, ApiError, CollectionSummary, InstanceSummary, SignInResult, ToolChoice};
use c2mo2_core::auth;
use c2mo2_core::build::{DEFAULT_MO2_VERSION, DEFAULT_ROOTBUILDER_VERSION};
use c2mo2_core::create::{run_create, CreateOptions, LayerOptions};
use c2mo2_core::game_version::VersionStatus;
use c2mo2_core::layers::{run_add, run_remove, AddOptions, RemoveOptions};
use c2mo2_core::ledger::{Ledger, SkippedMod};
use c2mo2_core::manual_downloads::ManualAnswer;
use c2mo2_core::profile;
use c2mo2_core::update::{run_update, UpdateOptions};
use c2mo2_core::wabbajack::{run_wabbajack, WabbajackOptions};
use c2mo2_core::Reporter;

use crate::bridge::{blocking, GuiReporter, ManualPrompt, OptionalPrompt};
use crate::progress::{Level, ProgressPanel};
use crate::recents::{self, RecentInstance};
use crate::style::{self, StepState};

const APP_NAME: &str = concat!("collections2mo2-rs ", env!("CARGO_PKG_VERSION"));
const MO2_FIRST_START: Duration = Duration::from_secs(60);
const MAX_SKIPPED_LINES: usize = 25;
const NOT_PREMIUM_NOTE: &str = " Automatic mod downloads need Nexus Premium; you can still browse collections, but the download step will fail.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    SignIn,
    Home,
    Collection,
    Location,
    Tools,
    Display,
    Review,
    Progress,
    Manage,
}

impl Page {
    const LINEAR: [Page; 8] = [
        Page::SignIn,
        Page::Home,
        Page::Collection,
        Page::Location,
        Page::Tools,
        Page::Display,
        Page::Review,
        Page::Progress,
    ];

    fn title(self) -> &'static str {
        match self {
            Page::SignIn => "Sign in",
            Page::Home => "What would you like to do?",
            Page::Collection => "Collection",
            Page::Location => "Install location and game",
            Page::Tools => "Tools",
            Page::Display => "Display settings",
            Page::Review => "Review & run",
            Page::Progress => "Running",
            Page::Manage => "Manage instance",
        }
    }

    fn has_next(self) -> bool {
        !matches!(self, Page::Home | Page::Review | Page::Progress | Page::Manage)
    }

    fn next(self) -> Option<Page> {
        let i = Self::LINEAR.iter().position(|p| *p == self)?;
        Self::LINEAR.get(i + 1).copied()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Keep,
    Auto,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Keep,
    On,
    Off,
    Fullscreen,
    Borderless,
    Windowed,
}

impl Choice {
    const VSYNC: [Choice; 3] = [Choice::Keep, Choice::On, Choice::Off];
    const WINDOW: [Choice; 4] = [Choice::Keep, Choice::Fullscreen, Choice::Borderless, Choice::Windowed];

    fn value(self) -> &'static str {
        match self {
            Choice::Keep => "keep",
            Choice::On => "on",
            Choice::Off => "off",
            Choice::Fullscreen => "fullscreen",
            Choice::Borderless => "borderless",
            Choice::Windowed => "windowed",
        }
    }
}

impl std::fmt::Display for Choice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let v = self.value();
        let mut c = v.chars();
        let first = c.next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default();
        write!(f, "{first}{}", c.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevisionOption(i64);

impl std::fmt::Display for RevisionOption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "revision {}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickTarget {
    Instance,
    Downloads,
    Game,
    Manage,
}

/// A Manage-tab operation; at most one runs at a time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Add,
    Remove,
    Update,
    Tools,
    Wabbajack,
    Group,
    UndoGroup,
    Delete(PathBuf),
}

impl Action {
    fn title(&self) -> &'static str {
        match self {
            Action::Add => "Add collection",
            Action::Remove => "Remove layer",
            Action::Update => "Update layer",
            Action::Tools => "Install tools",
            Action::Wabbajack => "Export to Wabbajack",
            Action::Group => "Group mods",
            Action::UndoGroup => "Undo grouping",
            Action::Delete(_) => "Remove instance",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

/// Keep the pasted credential out of debug output for Iced messages.
#[derive(Clone)]
pub struct PersonalKeyInput(String);

impl fmt::Debug for PersonalKeyInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PersonalKeyInput([redacted])")
    }
}

#[derive(Debug, Clone)]
pub enum Message {
    Tick,
    Back,
    Next,
    Goto(Page),
    ResetHome,
    CloseRequested(window::Id),
    CloseConfirmed(window::Id, bool),
    Nothing,
    // sign-in
    SigninChecked(Result<SignInResult, ApiError>),
    CheckConfiguredKey,
    PersonalKeyChanged(PersonalKeyInput),
    ConnectPersonalKey,
    PersonalSignInDone(Result<(SignInResult, bool), ApiError>),
    SignOut,
    OpenApiAccess,
    // collection
    UrlChanged(String),
    Fetch,
    Fetched(Result<CollectionSummary, ApiError>),
    RevisionPicked(RevisionOption),
    // location
    InstanceChanged(String),
    DownloadsChanged(String),
    GameChanged(String),
    Browse(PickTarget),
    Picked(PickTarget, Option<PathBuf>),
    StockToggled(bool),
    GameSized(PathBuf, u64),
    // tools
    ToolToggled(String, bool),
    // display
    ResolutionPicked(Resolution),
    WidthChanged(String),
    HeightChanged(String),
    VsyncPicked(Choice),
    WindowPicked(Choice),
    // review / progress
    SkipErrors(bool),
    Start,
    RunFinished(i32),
    CancelOperation,
    OptionalModToggled(usize, bool),
    SetAllOptionalMods(bool),
    ConfirmOptionalMods,
    /// Manual-download prompt: open the curator's link, pick the file, look again, skip.
    ManualOpenPage,
    ManualPickFile,
    ManualPicked(Option<PathBuf>),
    ManualRescan,
    ManualSkip,
    /// Use the file shown as found but unverified.
    ManualUseAnyway,
    /// Run a layer again at its installed revision, to pick up mods it went without.
    RetryLayer(usize),
    LaunchMo2,
    OpenFolder,
    /// Open the folder that holds the log file.
    OpenLogFolder,
    // manage
    OpenManage(String),
    ManagePath(String),
    ManageRecent(RecentInstance),
    ManageLoad,
    ManageLoaded(Result<InstanceSummary, ApiError>),
    SelectLayer(usize),
    ShowAdd(bool),
    AddUrl(String),
    AddConfirm,
    RemoveLayer,
    UpdateLayer,
    ShowTools(bool),
    ManageTool(String, bool),
    ToolsConfirm,
    ExportWabbajack,
    GroupMods,
    UndoGrouping,
    RemoveInstance,
    InstanceSized(PathBuf, u64),
    Confirmed(Action, bool),
    SetupHere,
    ActionFinished(Action, Result<(), String>),
}

/// Choices made for one `create` run; replaced wholesale by "Back to start".
#[derive(Debug)]
struct Wizard {
    // collection
    url: String,
    fetching: bool,
    fetch_status: String,
    summary: Option<CollectionSummary>,
    revisions: Vec<RevisionOption>,
    revision: Option<RevisionOption>,
    // location
    preset_instance_dir: Option<PathBuf>,
    defaulted: bool,
    instance: String,
    downloads: String,
    downloads_locked: Option<String>,
    game: String,
    stock_game: bool,
    game_size: Option<(PathBuf, u64)>,
    free_space: Option<u64>,
    version_check: Option<(VersionStatus, String)>,
    installed_version: Option<String>,
    // tools
    tools: BTreeMap<String, bool>,
    // display
    resolution: Resolution,
    width: String,
    height: String,
    vsync: Choice,
    window: Choice,
    // review / run
    skip_errors: bool,
    outcome: Option<RunOutcome>,
    panel: ProgressPanel,
    skipped: Vec<(String, SkippedMod)>,
    launch_settles: Option<Instant>,
}

impl Wizard {
    fn new(tool_groups: &[(String, Vec<ToolChoice>)]) -> Self {
        let tools = tool_groups
            .iter()
            .flat_map(|(_, v)| v)
            .filter(|t| !t.disabled)
            .map(|t| (t.id.clone(), t.default))
            .collect();
        Self {
            url: String::new(),
            fetching: false,
            fetch_status: String::new(),
            summary: None,
            revisions: vec![],
            revision: None,
            preset_instance_dir: None,
            defaulted: false,
            instance: String::new(),
            downloads: String::new(),
            downloads_locked: None,
            game: String::new(),
            stock_game: true,
            game_size: None,
            free_space: None,
            version_check: None,
            installed_version: None,
            tools,
            resolution: Resolution::Keep,
            width: "1920".into(),
            height: "1080".into(),
            vsync: Choice::Keep,
            window: Choice::Keep,
            skip_errors: false,
            outcome: None,
            panel: ProgressPanel::default(),
            skipped: vec![],
            launch_settles: None,
        }
    }

    fn game_path(&self) -> Option<PathBuf> {
        let t = self.game.trim();
        (!t.is_empty()).then(|| PathBuf::from(t))
    }

    fn instance_path(&self) -> Option<PathBuf> {
        let t = self.instance.trim();
        (!t.is_empty()).then(|| PathBuf::from(t))
    }

    fn downloads_path(&self) -> Option<PathBuf> {
        let t = self.downloads.trim();
        (!t.is_empty()).then(|| PathBuf::from(t))
    }

    fn custom_size(&self) -> Option<(u32, u32)> {
        let w: u32 = self.width.trim().parse().ok().filter(|w| (640..=7680).contains(w))?;
        let h: u32 = self.height.trim().parse().ok().filter(|h| (480..=4320).contains(h))?;
        Some((w, h))
    }

    fn resolution_value(&self) -> String {
        match self.resolution {
            Resolution::Keep => "keep".into(),
            Resolution::Auto => "auto".into(),
            Resolution::Custom => self.custom_size().map(|(w, h)| format!("{w}x{h}")).unwrap_or_else(|| "keep".into()),
        }
    }

    fn tool_ids(&self) -> Vec<String> {
        self.tools.iter().filter(|(_, on)| **on).map(|(id, _)| id.clone()).collect()
    }
}

/// The Manage page.
#[derive(Debug, Default)]
struct Manage {
    path: String,
    recents: Vec<RecentInstance>,
    status: String,
    loading: bool,
    instance: Option<PathBuf>,
    summary: Option<InstanceSummary>,
    selected: Option<usize>,
    add_open: bool,
    add_url: String,
    tools_open: bool,
    tool_groups: Vec<(String, Vec<ToolChoice>)>,
    tools_checked: BTreeMap<String, bool>,
    panel: ProgressPanel,
    action: Option<Action>,
    /// Whether an action has run since the page was opened; the panel shows from then on.
    ran: bool,
    /// Whether the last action failed; the page then points at the log file.
    failed: bool,
    auto_loaded: bool,
}

pub struct App {
    page: Page,
    history: Vec<Page>,
    signin: Option<SignInResult>,
    checking_signin: bool,
    signin_status: String,
    personal_key: String,
    home_recents: Vec<RecentInstance>,
    tool_groups: Vec<(String, Vec<ToolChoice>)>,
    detected: Option<(u32, u32)>,
    w: Wizard,
    m: Manage,
    /// The reporter of the running `create` or Manage action, if any.
    job: Option<Arc<GuiReporter>>,
    optional_prompt: Option<OptionalPrompt>,
    manual_prompt: Option<ManualPrompt>,
    theme: Theme,
    logo: image::Handle,
}

const MO2_RUNNING: &str =
    "Mod Organizer is running from this instance. Close it first: it writes its own order back to the profile when it exits, which would undo the change.";

fn confirm(title: &str, description: String, level: MessageLevel, then: impl FnOnce(bool) -> Message + Send + 'static) -> Task<Message> {
    let dialog = AsyncMessageDialog::new()
        .set_title(title)
        .set_description(description)
        .set_level(level)
        .set_buttons(MessageButtons::YesNo);
    Task::perform(dialog.show(), move |r| then(r == MessageDialogResult::Yes))
}

fn inform(title: &str, description: String) -> Task<Message> {
    let dialog = AsyncMessageDialog::new()
        .set_title(title)
        .set_description(description)
        .set_level(MessageLevel::Info)
        .set_buttons(MessageButtons::Ok);
    Task::perform(dialog.show(), |_| Message::Nothing)
}

fn pick_folder(target: PickTarget, title: &str, start: &str) -> Task<Message> {
    let mut dialog = AsyncFileDialog::new().set_title(title);
    let start = Path::new(start.trim());
    if start.is_dir() {
        dialog = dialog.set_directory(start);
    } else if let Some(home) = dirs::home_dir() {
        dialog = dialog.set_directory(home);
    }
    Task::perform(dialog.pick_folder(), move |h| Message::Picked(target, h.map(|h| h.path().to_path_buf())))
}

impl App {
    pub fn new() -> (Self, Task<Message>) {
        let tool_groups = api::list_tool_groups(None);
        let mut app = Self {
            page: Page::SignIn,
            history: vec![],
            signin: None,
            checking_signin: false,
            signin_status: String::new(),
            personal_key: String::new(),
            home_recents: vec![],
            detected: profile::detect_resolution(),
            w: Wizard::new(&tool_groups),
            m: Manage::default(),
            tool_groups,
            job: None,
            optional_prompt: None,
            manual_prompt: None,
            theme: style::theme(),
            logo: image::Handle::from_bytes(crate::ICON),
        };
        let mut task = Task::none();
        if api::has_saved_signin() {
            app.checking_signin = true;
            app.page = Page::Home;
            task = Task::perform(blocking(api::check_signin), Message::SigninChecked);
        }
        let enter = app.enter(app.page);
        (app, Task::batch([task, enter]))
    }

    pub fn title(&self) -> String {
        format!("{APP_NAME} -- {}", self.page.title())
    }

    fn busy(&self) -> bool {
        self.job.is_some()
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![window::close_requests().map(Message::CloseRequested)];
        let animating = self.job.is_some() || self.w.launch_settles.is_some() || self.w.panel.is_running() || self.m.panel.is_running();
        if animating {
            subs.push(time::every(Duration::from_millis(100)).map(|_| Message::Tick));
        }
        Subscription::batch(subs)
    }

    fn ready(&self) -> bool {
        match self.page {
            Page::SignIn => self.signin.is_some(),
            Page::Collection => self.w.summary.is_some() && !self.w.fetching,
            Page::Location => self.w.instance_path().is_some() && self.w.game_path().is_some_and(|p| p.is_dir()),
            Page::Display => self.w.resolution != Resolution::Custom || self.w.custom_size().is_some(),
            Page::Tools => true,
            _ => false,
        }
    }

    fn navigate(&mut self, page: Page) -> Task<Message> {
        self.history.push(self.page);
        self.page = page;
        self.enter(page)
    }

    /// What a page does every time it becomes current.
    fn enter(&mut self, page: Page) -> Task<Message> {
        match page {
            Page::Home => {
                self.home_recents = recents::load();
                Task::none()
            }
            Page::Location => self.enter_location(),
            Page::Manage => {
                self.m.recents = recents::load();
                if !self.m.auto_loaded && self.m.instance.is_none() && self.m.path.trim().is_empty() {
                    self.m.auto_loaded = true;
                    if let Some(r) = self.m.recents.first() {
                        self.m.path = r.path.clone();
                        return self.manage_load();
                    }
                }
                Task::none()
            }
            _ => Task::none(),
        }
    }

    fn enter_location(&mut self) -> Task<Message> {
        let w = &mut self.w;
        if !w.defaulted {
            if let Some(preset) = w.preset_instance_dir.clone() {
                w.defaulted = true;
                w.instance = preset.display().to_string();
                if let Some(existing) = api::instance_downloads_dir(&preset) {
                    w.downloads = existing.display().to_string();
                    w.downloads_locked = Some(format!("This instance already keeps its downloads in {}", existing.display()));
                }
            } else if let Some(s) = &w.summary {
                w.defaulted = true;
                w.instance = api::default_instance_dir(&s.name).display().to_string();
            }
        }
        let mut task = Task::none();
        if w.game.trim().is_empty() {
            if let Some(found) = api::detect_skyrim_se_path() {
                w.game = found.display().to_string();
                task = self.game_changed();
            }
        }
        self.refresh_space();
        self.refresh_game_version();
        task
    }

    fn refresh_space(&mut self) {
        self.w.free_space = self.w.instance_path().and_then(|p| api::disk_free_bytes(&p));
    }

    fn refresh_game_version(&mut self) {
        let w = &mut self.w;
        w.version_check = None;
        w.installed_version = None;
        let (Some(path), Some(summary)) = (w.game_path(), w.summary.as_ref()) else {
            return;
        };
        if !path.is_dir() || summary.game_versions.is_empty() {
            return;
        }
        let domain = Some(summary.game_domain.as_str()).filter(|d| !d.is_empty());
        w.installed_version = api::installed_game_version(Some(&path), domain);
        w.version_check = api::game_version_check(&summary.game_versions, Some(&path), domain);
    }

    fn game_changed(&mut self) -> Task<Message> {
        self.refresh_game_version();
        match self.w.game_path().filter(|p| p.is_dir()) {
            Some(p) if self.w.game_size.as_ref().map(|(q, _)| q) != Some(&p) => {
                let q = p.clone();
                Task::perform(blocking(move || api::dir_size_bytes(&q)), move |n| Message::GameSized(p.clone(), n))
            }
            _ => Task::none(),
        }
    }

    fn reset_wizard(&mut self) -> Task<Message> {
        self.w = Wizard::new(&self.tool_groups);
        self.history.clear();
        self.page = Page::Home;
        self.enter(Page::Home)
    }

    /// Drain the running job's events into the panel that shows them.
    fn pump(&mut self) {
        let Some(job) = &self.job else { return };
        if !job.cancelled() {
            if let Some(prompt) = job.take_optional_prompt() {
                self.optional_prompt = Some(prompt);
            }
            if let Some(prompt) = job.take_manual_prompt() {
                self.manual_prompt = Some(prompt);
            } else if self.manual_prompt.is_some() && !job.manual_waiting() {
                // The engine found the file by itself.
                self.manual_prompt = None;
            }
        }
        let events = job.drain();
        let panel = if self.m.action.is_some() { &mut self.m.panel } else { &mut self.w.panel };
        for e in events {
            panel.apply(e);
        }
    }

    fn start_job(&mut self) -> Arc<GuiReporter> {
        let rep = GuiReporter::new();
        self.job = Some(rep.clone());
        rep
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Nothing => Task::none(),
            Message::Tick => {
                self.pump();
                if self.w.launch_settles.is_some_and(|t| Instant::now() >= t) {
                    self.w.launch_settles = None;
                    self.w.panel.set_complete(true);
                    self.w.panel.stage_line = "Done.".into();
                }
                Task::none()
            }
            Message::Back => {
                if self.busy() {
                    return Task::none();
                }
                match self.history.pop() {
                    Some(prev) => {
                        self.page = prev;
                        self.enter(prev)
                    }
                    None => Task::none(),
                }
            }
            Message::Next => {
                if !self.ready() || self.busy() {
                    return Task::none();
                }
                match self.page.next() {
                    Some(next) => self.navigate(next),
                    None => Task::none(),
                }
            }
            Message::Goto(page) => {
                if self.busy() {
                    return inform(
                        "Operation in progress",
                        "An operation is already running. Wait for it to finish, or cancel it, first.".into(),
                    );
                }
                self.navigate(page)
            }
            Message::ResetHome => {
                if self.busy() {
                    return Task::none();
                }
                self.reset_wizard()
            }
            Message::CloseRequested(id) => {
                if !self.busy() {
                    return window::close(id);
                }
                confirm(
                    "Operation in progress",
                    "An operation is still running. Cancel it and quit?".into(),
                    MessageLevel::Warning,
                    move |yes| Message::CloseConfirmed(id, yes),
                )
            }
            Message::CloseConfirmed(id, yes) => {
                if !yes {
                    return Task::none();
                }
                if let Some(job) = &self.job {
                    job.cancel();
                }
                window::close(id)
            }

            // -- sign-in
            Message::SigninChecked(result) => {
                self.checking_signin = false;
                match result {
                    Ok(r) => {
                        self.signin = Some(r);
                        Task::none()
                    }
                    Err(e) => {
                        tracing::warn!("sign-in check failed: {e}");
                        self.signin = None;
                        self.signin_status = e.to_string();
                        if self.page != Page::SignIn {
                            self.navigate(Page::SignIn)
                        } else {
                            Task::none()
                        }
                    }
                }
            }
            Message::CheckConfiguredKey => {
                if self.checking_signin {
                    return Task::none();
                }
                self.checking_signin = true;
                self.signin_status = "Checking your personal Nexus Mods API key...".into();
                Task::perform(blocking(api::check_signin), Message::SigninChecked)
            }
            Message::PersonalKeyChanged(PersonalKeyInput(key)) => {
                self.personal_key = key;
                Task::none()
            }
            Message::ConnectPersonalKey => {
                if self.checking_signin || self.signin.is_some() || self.personal_key.trim().is_empty() {
                    return Task::none();
                }
                let key = std::mem::take(&mut self.personal_key);
                self.checking_signin = true;
                self.signin_status = "Checking your personal Nexus Mods API key...".into();
                Task::perform(blocking(move || api::sign_in_with_personal_key(&key)), Message::PersonalSignInDone)
            }
            Message::PersonalSignInDone(result) => {
                self.checking_signin = false;
                match result {
                    Ok((account, stored)) => {
                        self.signin_status = signed_in_text(&account);
                        if !stored {
                            self.signin_status
                                .push_str(" The system credential store is unavailable. This sign-in lasts until you close the app.");
                        }
                        self.signin = Some(account);
                    }
                    Err(error) => {
                        tracing::warn!("sign-in with a personal API key failed: {error}");
                        self.signin_status = error.to_string();
                    }
                }
                Task::none()
            }
            Message::SignOut => {
                self.signin = None;
                self.personal_key.clear();
                self.signin_status = match api::sign_out() {
                    Err(error) => error.to_string(),
                    Ok(()) if auth::api_key_override_configured() => "Remove NEXUS_API_KEY from the environment or .env and restart to stop using it.".into(),
                    Ok(()) => "Signed out.".into(),
                };
                Task::none()
            }
            Message::OpenApiAccess => {
                if open::that_detached("https://www.nexusmods.com/users/myaccount?tab=api%20access").is_err() {
                    self.signin_status = "Could not open the browser. Go to Nexus Mods → Site Preferences → API Access.".into();
                }
                Task::none()
            }

            // -- collection
            Message::UrlChanged(url) => {
                self.w.url = url;
                Task::none()
            }
            Message::Fetch => {
                let url = self.w.url.trim().to_string();
                if url.is_empty() {
                    self.w.fetch_status = "Paste a collection URL first.".into();
                    return Task::none();
                }
                self.w.fetching = true;
                self.w.summary = None;
                self.w.fetch_status = "Fetching collection metadata...".into();
                Task::perform(blocking(move || api::fetch_collection_summary(&url, None)), Message::Fetched)
            }
            Message::Fetched(result) => {
                self.w.fetching = false;
                match result {
                    Ok(s) => {
                        self.w.fetch_status.clear();
                        self.w.revisions = s.published_revisions().iter().map(|r| RevisionOption(r.revision_number)).collect();
                        self.w.revision = Some(RevisionOption(s.revision_number));
                        if !self.w.revisions.contains(&RevisionOption(s.revision_number)) {
                            self.w.revisions.insert(0, RevisionOption(s.revision_number));
                        }
                        // A different collection invalidates the defaulted location.
                        if self.w.summary.as_ref().map(|o| &o.slug) != Some(&s.slug) {
                            self.w.defaulted = self.w.preset_instance_dir.is_some() && self.w.defaulted;
                        }
                        self.w.summary = Some(s);
                    }
                    Err(e) => {
                        tracing::error!(url = %self.w.url, "could not fetch the collection: {e}");
                        self.w.fetch_status = e.to_string();
                        self.w.summary = None;
                    }
                }
                Task::none()
            }
            Message::RevisionPicked(r) => {
                self.w.revision = Some(r);
                Task::none()
            }

            // -- location
            Message::InstanceChanged(v) => {
                self.w.instance = v;
                self.refresh_space();
                Task::none()
            }
            Message::DownloadsChanged(v) => {
                if self.w.downloads_locked.is_none() {
                    self.w.downloads = v;
                }
                Task::none()
            }
            Message::GameChanged(v) => {
                self.w.game = v;
                self.game_changed()
            }
            Message::Browse(target) => match target {
                PickTarget::Instance => pick_folder(target, "Choose instance folder", &self.w.instance),
                PickTarget::Downloads => {
                    let start = if self.w.downloads.is_empty() { &self.w.instance } else { &self.w.downloads };
                    pick_folder(target, "Choose downloads folder", start)
                }
                PickTarget::Game => pick_folder(target, "Choose Skyrim Special Edition folder", &self.w.game),
                PickTarget::Manage => pick_folder(target, "Choose instance folder", &self.m.path),
            },
            Message::Picked(target, path) => {
                let Some(p) = path.map(|p| p.display().to_string()) else {
                    return Task::none();
                };
                match target {
                    PickTarget::Instance => self.update(Message::InstanceChanged(p)),
                    PickTarget::Downloads => self.update(Message::DownloadsChanged(p)),
                    PickTarget::Game => self.update(Message::GameChanged(p)),
                    PickTarget::Manage => {
                        self.m.path = p;
                        Task::none()
                    }
                }
            }
            Message::StockToggled(on) => {
                self.w.stock_game = on;
                Task::none()
            }
            Message::GameSized(path, size) => {
                self.w.game_size = Some((path, size));
                Task::none()
            }

            // -- tools / display / review
            Message::ToolToggled(id, on) => {
                self.w.tools.insert(id, on);
                Task::none()
            }
            Message::ResolutionPicked(r) => {
                self.w.resolution = r;
                Task::none()
            }
            Message::WidthChanged(v) => {
                self.w.width = v.chars().filter(char::is_ascii_digit).take(5).collect();
                Task::none()
            }
            Message::HeightChanged(v) => {
                self.w.height = v.chars().filter(char::is_ascii_digit).take(5).collect();
                Task::none()
            }
            Message::VsyncPicked(c) => {
                self.w.vsync = c;
                Task::none()
            }
            Message::WindowPicked(c) => {
                self.w.window = c;
                Task::none()
            }
            Message::SkipErrors(on) => {
                self.w.skip_errors = on;
                Task::none()
            }
            Message::Start => self.start_run(),
            Message::RunFinished(code) => {
                self.pump();
                let cancelled = self.job.as_ref().is_some_and(|j| j.cancelled());
                self.job = None;
                self.optional_prompt = None;
                self.manual_prompt = None;
                let w = &mut self.w;
                w.panel.finish();
                if code == 0 {
                    tracing::info!("create run finished");
                    w.outcome = Some(RunOutcome::Succeeded);
                    w.panel.set_complete(true);
                    if let Some(inst) = w.instance_path() {
                        w.skipped = api::skipped_mods(&inst);
                        let name = w.summary.as_ref().map(|s| s.name.clone()).unwrap_or_default();
                        recents::remember(&std::path::absolute(&inst).unwrap_or(inst), &name);
                    }
                    w.panel.stage_line = if w.skipped.is_empty() {
                        "Done.".into()
                    } else {
                        format!("Done, but {} mod(s) were skipped -- see below.", w.skipped.len())
                    };
                } else if cancelled {
                    tracing::warn!(code, "create run cancelled");
                    w.outcome = Some(RunOutcome::Cancelled);
                    w.panel.set_complete(false);
                    w.panel.stage_line = "Cancelled.".into();
                    w.panel.log_line(Level::Info, "cancelled by user");
                } else {
                    tracing::error!(code, "create run failed");
                    w.outcome = Some(RunOutcome::Failed);
                    w.panel.set_complete(false);
                    w.panel.stage_line = "Did not finish -- see the log above.".into();
                }
                Task::none()
            }
            Message::OptionalModToggled(index, selected) => {
                if let Some(choice) = self.optional_prompt.as_mut().and_then(|prompt| prompt.choices.get_mut(index)) {
                    choice.selected = selected;
                }
                Task::none()
            }
            Message::SetAllOptionalMods(selected) => {
                if let Some(prompt) = &mut self.optional_prompt {
                    for choice in &mut prompt.choices {
                        choice.selected = selected;
                    }
                }
                Task::none()
            }
            Message::ConfirmOptionalMods => {
                if let Some(prompt) = self.optional_prompt.take() {
                    prompt.submit();
                }
                Task::none()
            }
            Message::ManualOpenPage => {
                let url = self.manual_prompt.as_ref().and_then(|p| p.request.url.clone());
                match url {
                    Some(url) if open::that_detached(&url).is_err() => {
                        inform("Open the download page", format!("Could not open a browser. Open this link yourself:\n\n{url}"))
                    }
                    _ => Task::none(),
                }
            }
            Message::ManualPickFile => {
                let mut dialog = AsyncFileDialog::new()
                    .set_title("Choose the downloaded file")
                    .add_filter("Mod archives", &["7z", "zip", "rar", "fomod"])
                    .add_filter("All files", &["*"]);
                if let Some(dir) = dirs::download_dir().or_else(dirs::home_dir) {
                    dialog = dialog.set_directory(dir);
                }
                Task::perform(dialog.pick_file(), |h| Message::ManualPicked(h.map(|h| h.path().to_path_buf())))
            }
            Message::ManualPicked(path) => {
                // The prompt may have closed meanwhile (the file was found without help).
                if let (Some(path), Some(prompt)) = (path, self.manual_prompt.take()) {
                    prompt.answer(ManualAnswer::File(path));
                }
                Task::none()
            }
            Message::ManualRescan => {
                if let Some(prompt) = self.manual_prompt.take() {
                    prompt.answer(ManualAnswer::Rescan);
                }
                Task::none()
            }
            Message::ManualSkip => {
                if let Some(prompt) = self.manual_prompt.take() {
                    prompt.answer(ManualAnswer::Skip);
                }
                Task::none()
            }
            Message::ManualUseAnyway => {
                if let Some(prompt) = self.manual_prompt.take() {
                    match prompt.request.unverified.as_ref().map(|u| u.path.clone()) {
                        Some(path) => prompt.answer(ManualAnswer::UseAnyway(path)),
                        None => self.manual_prompt = Some(prompt),
                    }
                }
                Task::none()
            }
            Message::CancelOperation => {
                self.optional_prompt = None;
                self.manual_prompt = None;
                if let Some(job) = &self.job {
                    job.cancel();
                    let panel = if self.m.action.is_some() { &mut self.m.panel } else { &mut self.w.panel };
                    panel.stage_line = "Cancelling (stops after the current item)...".into();
                    panel.log_line(Level::Info, "cancelling...");
                }
                Task::none()
            }
            Message::LaunchMo2 => {
                let Some(inst) = self.w.instance_path() else { return Task::none() };
                if let Err(e) = api::launch_mod_organizer(&inst) {
                    self.w.panel.log_line(Level::Error, e.to_string());
                    return Task::none();
                }
                let mods = Ledger::load(&inst).data.mods.len();
                self.w.panel.set_indeterminate();
                self.w.panel.stage_line = format!("Mod Organizer is starting and indexing {mods} mods (first start can take a minute or more)");
                self.w.launch_settles = Some(Instant::now() + MO2_FIRST_START);
                Task::none()
            }
            Message::OpenFolder => {
                if let Some(inst) = self.w.instance_path() {
                    if let Err(e) = api::open_folder(&inst) {
                        self.w.panel.log_line(Level::Error, e.to_string());
                    }
                }
                Task::none()
            }
            Message::OpenLogFolder => {
                if let Some(dir) = c2mo2_core::logging::path().and_then(Path::parent) {
                    if let Err(e) = api::open_folder(dir) {
                        let panel = if self.page == Page::Manage { &mut self.m.panel } else { &mut self.w.panel };
                        panel.log_line(Level::Error, e.to_string());
                    }
                }
                Task::none()
            }

            // -- manage
            Message::OpenManage(path) => {
                if self.busy() {
                    return Task::none();
                }
                self.m.path = path;
                self.m.auto_loaded = true;
                let load = self.manage_load();
                let nav = self.navigate(Page::Manage);
                Task::batch([nav, load])
            }
            Message::ManagePath(p) => {
                self.m.path = p;
                Task::none()
            }
            Message::ManageRecent(r) => {
                self.m.path = r.path;
                self.manage_load()
            }
            Message::ManageLoad => self.manage_load(),
            Message::ManageLoaded(result) => {
                self.m.loading = false;
                match result {
                    Ok(s) => {
                        let base = s
                            .layers
                            .first()
                            .map(|l| l.name.clone())
                            .unwrap_or_else(|| s.out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
                        recents::remember(&s.out, &base);
                        self.m.recents = recents::load();
                        self.m.status.clear();
                        self.m.instance = Some(s.out.clone());
                        self.m.selected = self.m.selected.filter(|i| *i < s.layers.len());
                        self.m.summary = Some(s);
                    }
                    Err(e) => {
                        tracing::error!("could not load the instance: {e}");
                        self.m.status = e.to_string();
                        self.m.summary = None;
                    }
                }
                Task::none()
            }
            Message::RetryLayer(i) => {
                let Some(inst) = self.m.instance.clone() else { return Task::none() };
                let Some(s) = &self.m.summary else { return Task::none() };
                let Some(l) = s.layers.get(i) else { return Task::none() };
                let url = format!("https://www.nexusmods.com/games/{}/collections/{}", s.game_domain, l.slug);
                let revision = l.revision;
                self.run_action(Action::Add, move |rep| {
                    let layer = LayerOptions {
                        revision: Some(revision),
                        ..LayerOptions::new(url)
                    };
                    let code = run_add(
                        &AddOptions {
                            layer,
                            instance: inst,
                            game_path: None,
                        },
                        rep,
                    )
                    .code;
                    if code == 0 {
                        Ok(())
                    } else {
                        Err("the layer did not finish, see the log above".into())
                    }
                })
            }
            Message::SelectLayer(i) => {
                self.m.selected = Some(i);
                Task::none()
            }
            Message::ShowAdd(open) => {
                self.m.add_open = open;
                self.m.tools_open = false;
                Task::none()
            }
            Message::AddUrl(u) => {
                self.m.add_url = u;
                Task::none()
            }
            Message::AddConfirm => {
                let url = self.m.add_url.trim().to_string();
                let Some(inst) = self.m.instance.clone() else { return Task::none() };
                if url.is_empty() {
                    return Task::none();
                }
                self.m.add_open = false;
                self.m.add_url.clear();
                self.run_action(Action::Add, move |rep| {
                    let code = run_add(
                        &AddOptions {
                            layer: LayerOptions::new(url),
                            instance: inst,
                            game_path: None,
                        },
                        rep,
                    )
                    .code;
                    if code == 0 {
                        Ok(())
                    } else {
                        Err("add failed, see the log above".into())
                    }
                })
            }
            Message::RemoveLayer => {
                let Some((slug, is_base)) = self.selected_layer() else {
                    self.m.status = "Select a layer to remove first.".into();
                    return Task::none();
                };
                if is_base {
                    return inform(
                        "Base collection",
                        format!("{slug} is the base collection of this instance and cannot be removed here.\n\nTo start over, use \"Remove instance...\" to delete the whole instance folder. To make another collection the one you play, add it on top first with \"Add collection...\"."),
                    );
                }
                confirm(
                    "Remove layer",
                    format!("Remove layer {slug}? Mod folders it alone owns will be deleted."),
                    MessageLevel::Warning,
                    |yes| Message::Confirmed(Action::Remove, yes),
                )
            }
            Message::UpdateLayer => {
                let Some((slug, _)) = self.selected_layer() else {
                    self.m.status = "Select a layer to update first.".into();
                    return Task::none();
                };
                confirm(
                    "Update layer",
                    format!("Update {slug} to its latest published revision? Only the delta is re-downloaded/installed; mods you changed by hand are flagged, not silently overwritten."),
                    MessageLevel::Info,
                    |yes| Message::Confirmed(Action::Update, yes),
                )
            }
            Message::ShowTools(open) => {
                self.m.tools_open = open;
                self.m.add_open = false;
                if open {
                    self.m.tool_groups = api::list_tool_groups(self.m.instance.as_deref());
                    self.m.tools_checked = BTreeMap::new();
                }
                Task::none()
            }
            Message::ManageTool(id, on) => {
                self.m.tools_checked.insert(id, on);
                Task::none()
            }
            Message::ToolsConfirm => {
                let ids: Vec<String> = self.m.tools_checked.iter().filter(|(_, on)| **on).map(|(id, _)| id.clone()).collect();
                let Some(inst) = self.m.instance.clone() else { return Task::none() };
                self.m.tools_open = false;
                if ids.is_empty() {
                    return Task::none();
                }
                self.run_action(Action::Tools, move |rep| {
                    if api::install_tools(&inst, &ids, false, rep) {
                        Ok(())
                    } else {
                        Err("one or more tools failed".into())
                    }
                })
            }
            Message::ExportWabbajack => {
                let Some(inst) = self.m.instance.clone() else { return Task::none() };
                self.run_action(Action::Wabbajack, move |rep| {
                    let code = run_wabbajack(
                        &WabbajackOptions {
                            instance: inst,
                            ..Default::default()
                        },
                        rep,
                    );
                    if code == 0 {
                        Ok(())
                    } else {
                        Err("export failed, see the log above".into())
                    }
                })
            }
            Message::GroupMods => {
                let Some(inst) = self.m.instance.clone() else { return Task::none() };
                if api::mod_organizer_running(&inst) {
                    return inform("Group mods", MO2_RUNNING.into());
                }
                confirm(
                    "Group mods",
                    "Put every collection mod back under its separator in the curated order, and restore the curated plugin load order?\n\nMods you added yourself stay beside their neighbours, and anything you enabled or disabled stays that way. INI files are not touched.\n\nThe current order is backed up first; \"Undo grouping\" brings it back.".into(),
                    MessageLevel::Info,
                    |yes| Message::Confirmed(Action::Group, yes),
                )
            }
            Message::UndoGrouping => {
                let Some(inst) = self.m.instance.clone() else { return Task::none() };
                if api::mod_organizer_running(&inst) {
                    return inform("Undo grouping", MO2_RUNNING.into());
                }
                let Some((profile, taken)) = api::last_order_backup(&inst) else {
                    return inform(
                        "Undo grouping",
                        "There is nothing to undo. \"Group mods\" saves the current order each time it runs.".into(),
                    );
                };
                confirm(
                    "Undo grouping",
                    format!("Restore the mod and plugin order of profile \"{profile}\" as it was before \"Group mods\" ran at {taken}?"),
                    MessageLevel::Info,
                    |yes| Message::Confirmed(Action::UndoGroup, yes),
                )
            }
            Message::RemoveInstance => {
                let Some(inst) = self.m.instance.clone() else {
                    self.m.status = "Load an instance first.".into();
                    return Task::none();
                };
                self.m.status = "calculating folder size...".into();
                let p = inst.clone();
                Task::perform(blocking(move || api::dir_size_bytes(&p)), move |n| Message::InstanceSized(inst.clone(), n))
            }
            Message::InstanceSized(target, size) => {
                self.m.status.clear();
                let mut detail = format!(
                    "Delete the entire instance folder?\n\n{}  ({})\n\nEverything inside it is deleted: Mod Organizer 2, the Stock Game copy of your game, every installed mod, the downloaded archives and any tools installed into it.\n\nYour real Steam install is not touched. This cannot be undone.",
                    target.display(),
                    api::format_bytes(size)
                );
                if let Some(s) = self.m.summary.as_ref().filter(|s| s.downloads_dir != s.out.join("downloads")) {
                    detail.push_str(&format!(
                        "\n\nYour downloads folder {} is outside the instance and is kept.",
                        s.downloads_dir.display()
                    ));
                }
                confirm("Remove instance", detail, MessageLevel::Warning, move |yes| {
                    Message::Confirmed(Action::Delete(target.clone()), yes)
                })
            }
            Message::Confirmed(action, yes) => {
                if !yes {
                    return Task::none();
                }
                let Some(inst) = self.m.instance.clone() else { return Task::none() };
                match action {
                    Action::Group => self.run_action(Action::Group, move |rep| {
                        c2mo2_core::profile::regroup_instance(&inst, rep).map(|_| ()).map_err(|e| format!("{e:#}"))
                    }),
                    Action::UndoGroup => self.run_action(Action::UndoGroup, move |rep| {
                        c2mo2_core::profile::restore_order_backup(&inst, rep).map(|_| ()).map_err(|e| format!("{e:#}"))
                    }),
                    Action::Remove => {
                        let Some((slug, _)) = self.selected_layer() else { return Task::none() };
                        self.run_action(Action::Remove, move |rep| {
                            let (code, _) = run_remove(
                                &RemoveOptions {
                                    instance: inst,
                                    slug,
                                    purge_downloads: false,
                                    force: false,
                                },
                                rep,
                            );
                            if code == 0 {
                                Ok(())
                            } else {
                                Err("remove failed, see the log above".into())
                            }
                        })
                    }
                    Action::Update => {
                        let Some((slug, _)) = self.selected_layer() else { return Task::none() };
                        self.run_action(Action::Update, move |rep| {
                            let opts = UpdateOptions {
                                layer: Some(slug),
                                yes: true,
                                ..UpdateOptions::new(inst)
                            };
                            if run_update(&opts, rep).code == 0 {
                                Ok(())
                            } else {
                                Err("update failed, see the log above".into())
                            }
                        })
                    }
                    Action::Delete(target) => {
                        let t = target.clone();
                        self.run_action(Action::Delete(target), move |rep| api::delete_instance(&t, rep).map_err(|e| e.to_string()))
                    }
                    _ => Task::none(),
                }
            }
            Message::SetupHere => {
                let Some(inst) = self.m.instance.clone() else { return Task::none() };
                if self.busy() {
                    return Task::none();
                }
                let reset = self.reset_wizard();
                self.w.preset_instance_dir = Some(inst);
                Task::batch([reset, self.navigate(Page::Collection)])
            }
            Message::ActionFinished(action, result) => {
                self.pump();
                let cancelled = self.job.as_ref().is_some_and(|j| j.cancelled());
                self.job = None;
                self.optional_prompt = None;
                self.manual_prompt = None;
                self.m.action = None;
                self.m.panel.finish();
                self.m.panel.set_complete(result.is_ok());
                let title = action.title();
                self.m.failed = result.is_err() && !cancelled;
                match (&result, cancelled) {
                    (_, true) => tracing::warn!("{title}: cancelled by user"),
                    (Ok(()), _) => tracing::info!("{title}: ok"),
                    (Err(e), _) => tracing::error!("{title} failed: {e}"),
                }
                match (&result, cancelled) {
                    (_, true) => self.m.panel.log_line(Level::Info, format!("{title}: cancelled by user")),
                    (Ok(()), _) => self.m.panel.log_line(Level::Info, format!("{title}: ok")),
                    (Err(e), _) => self.m.panel.log_line(Level::Error, format!("{title}: {e}")),
                }
                self.m.panel.stage_line = format!(
                    "{title}: {}",
                    if cancelled {
                        "cancelled"
                    } else if result.is_ok() {
                        "done"
                    } else {
                        "failed"
                    }
                );
                match action {
                    Action::Delete(target) if result.is_ok() => {
                        recents::forget(&target);
                        self.m = Manage {
                            recents: recents::load(),
                            status: format!("Deleted {}.", target.display()),
                            auto_loaded: true,
                            ..Default::default()
                        };
                        self.reset_wizard()
                    }
                    Action::Add | Action::Remove | Action::Update | Action::Tools => self.manage_load(),
                    _ => Task::none(),
                }
            }
        }
    }

    fn selected_layer(&self) -> Option<(String, bool)> {
        let s = self.m.summary.as_ref()?;
        let l = s.layers.get(self.m.selected?)?;
        Some((l.slug.clone(), l.is_base))
    }

    fn manage_load(&mut self) -> Task<Message> {
        if self.busy() {
            return Task::none();
        }
        let path = self.m.path.trim().to_string();
        if path.is_empty() {
            self.m.status = "Choose an instance folder first.".into();
            return Task::none();
        }
        self.m.loading = true;
        self.m.status = "Loading...".into();
        Task::perform(blocking(move || api::load_instance(Path::new(&path))), Message::ManageLoaded)
    }

    fn run_action(&mut self, action: Action, f: impl FnOnce(&GuiReporter) -> Result<(), String> + Send + 'static) -> Task<Message> {
        if self.busy() {
            return inform(
                "Operation in progress",
                "An operation is already running. Wait for it to finish, or cancel it, first.".into(),
            );
        }
        self.m.panel.reset(Some(action.title()));
        self.m.ran = true;
        self.m.failed = false;
        self.m.action = Some(action.clone());
        let rep = self.start_job();
        Task::perform(blocking(move || f(&rep)), move |r| Message::ActionFinished(action.clone(), r))
    }

    fn start_run(&mut self) -> Task<Message> {
        if self.busy() {
            return Task::none();
        }
        let w = &self.w;
        let (Some(out), Some(game_path), Some(summary)) = (w.instance_path(), w.game_path(), w.summary.as_ref()) else {
            return Task::none();
        };
        let opts = CreateOptions {
            layer: LayerOptions {
                url: w.url.trim().to_string(),
                revision: w.revision.as_ref().map(|r| r.0).or(Some(summary.revision_number)),
                jobs: 4,
                reuse_downloads: None,
                choices_overrides: None,
                allow_missing: false,
                skip_errors: w.skip_errors,
                optional: Default::default(),
                manual_dir: None,
            },
            out,
            game_path,
            stock_game: w.stock_game,
            downloads_dir: w.downloads_path(),
            resolution: w.resolution_value(),
            vsync: w.vsync.value().into(),
            window: w.window.value().into(),
            mo2_version: DEFAULT_MO2_VERSION.into(),
            rootbuilder_version: DEFAULT_ROOTBUILDER_VERSION.into(),
            tools: w.tool_ids(),
        };
        self.w.panel.reset(None);
        self.w.outcome = Some(RunOutcome::Running);
        self.w.skipped.clear();
        self.w.launch_settles = None;
        let rep = self.start_job();
        let nav = self.navigate(Page::Progress);
        let run = Task::perform(blocking(move || run_create(&opts, &*rep).code), Message::RunFinished);
        Task::batch([nav, run])
    }

    // ------------------------------------------------------------------------ view

    pub fn theme(&self) -> Theme {
        self.theme.clone()
    }

    pub fn view(&self) -> Element<'_, Message> {
        if let Some(prompt) = &self.manual_prompt {
            return column![
                self.view_header(),
                container(container(self.view_manual_download(prompt)).max_width(CONTENT_WIDTH).width(Fill).height(Fill))
                    .center_x(Fill)
                    .height(Fill)
                    .padding([20, 24]),
            ]
            .into();
        }
        if let Some(prompt) = &self.optional_prompt {
            return column![
                self.view_header(),
                container(container(self.view_optional_mods(prompt)).max_width(CONTENT_WIDTH).width(Fill).height(Fill))
                    .center_x(Fill)
                    .height(Fill)
                    .padding([20, 24]),
            ]
            .into();
        }
        let body = match self.page {
            Page::SignIn => self.view_signin(),
            Page::Home => self.view_home(),
            Page::Collection => self.view_collection(),
            Page::Location => self.view_location(),
            Page::Tools => self.view_tools(),
            Page::Display => self.view_display(),
            Page::Review => self.view_review(),
            Page::Progress => self.view_progress(),
            Page::Manage => self.view_manage(),
        };
        let mut layout = Column::new().push(self.view_header());
        if let Some(steps) = self.view_stepper() {
            layout = layout.push(steps);
        }
        layout = layout.push(
            container(container(body).max_width(CONTENT_WIDTH).width(Fill).height(Fill))
                .center_x(Fill)
                .height(Fill)
                .padding([20, 24]),
        );
        if let Some(footer) = self.view_footer() {
            layout = layout.push(footer);
        }
        layout.into()
    }

    fn view_header(&self) -> Element<'_, Message> {
        let brand = row![
            image(self.logo.clone()).width(28).height(28),
            text("collections2mo2").size(17).font(style::BOLD),
            text(concat!("v", env!("CARGO_PKG_VERSION"))).size(12).style(style::muted),
        ]
        .spacing(10)
        .align_y(Center);
        let mut right = row![].spacing(10).align_y(Center);
        if self.page != Page::SignIn {
            let account: Element<'_, Message> = if self.checking_signin {
                text("checking sign-in...").size(13).style(style::muted).into()
            } else {
                match &self.signin {
                    Some(s) => {
                        let tier = if s.is_premium { "Premium" } else { "Free" };
                        container(
                            row![
                                text(s.name.as_str()).size(13),
                                text(tier).size(12).style(if s.is_premium { style::accent } else { style::warning }),
                            ]
                            .spacing(8),
                        )
                        .padding([4, 12])
                        .style(style::chip)
                        .into()
                    }
                    None => text("Not signed in").size(13).style(style::warning).into(),
                }
            };
            let label = if self.signin.is_some() { "Account" } else { "Sign in" };
            right = right.push(account).push(
                button(text(label).size(13))
                    .padding([5, 12])
                    .style(style::button_ghost)
                    .on_press_maybe((!self.busy()).then_some(Message::Goto(Page::SignIn))),
            );
        }
        container(row![brand, space().width(Fill), right].align_y(Center))
            .padding([12, 20])
            .width(Fill)
            .style(style::header)
            .into()
    }

    /// The five wizard steps between Home and Progress.
    fn view_stepper(&self) -> Option<Element<'_, Message>> {
        const STEPS: [Page; 5] = [Page::Collection, Page::Location, Page::Tools, Page::Display, Page::Review];
        let current = STEPS.iter().position(|p| *p == self.page)?;
        let names = ["Collection", "Location", "Tools", "Display", "Review"];
        let mut r = row![].spacing(8).align_y(Center);
        for (i, name) in names.iter().enumerate() {
            let state = match i.cmp(&current) {
                std::cmp::Ordering::Less => StepState::Done,
                std::cmp::Ordering::Equal => StepState::Current,
                std::cmp::Ordering::Greater => StepState::Todo,
            };
            if i > 0 {
                r = r.push(container(rule::horizontal(1)).width(24));
            }
            let dot = container(text((i + 1).to_string()).size(12).font(style::BOLD))
                .center(22)
                .style(style::step_dot(state));
            let label = text(*name).size(13);
            let label = if state == StepState::Todo { label.style(style::muted) } else { label };
            r = r.push(row![dot, label].spacing(8).align_y(Center));
        }
        Some(
            container(container(r).max_width(CONTENT_WIDTH).width(Fill))
                .center_x(Fill)
                .padding(iced::Padding {
                    top: 14.0,
                    right: 24.0,
                    bottom: 0.0,
                    left: 24.0,
                })
                .into(),
        )
    }

    fn view_footer(&self) -> Option<Element<'_, Message>> {
        if self.page == Page::Progress {
            return None;
        }
        let can_back = !self.history.is_empty() && !self.busy();
        let review = self.page == Page::Review;
        if !can_back && !self.page.has_next() && !review {
            return None;
        }
        let mut nav = row![].align_y(Center);
        if can_back {
            nav = nav.push(ghost("Back").on_press(Message::Back));
        }
        nav = nav.push(space().width(Fill));
        if self.page.has_next() {
            nav = nav.push(primary("Continue").on_press_maybe((self.ready() && !self.busy()).then_some(Message::Next)));
        } else if review {
            nav = nav.push(primary("Start building").on_press_maybe((!self.busy()).then_some(Message::Start)));
        }
        Some(
            container(container(nav).max_width(CONTENT_WIDTH).width(Fill))
                .center_x(Fill)
                .padding([12, 24])
                .style(style::footer)
                .into(),
        )
    }

    fn view_optional_mods(&self, prompt: &OptionalPrompt) -> Element<'_, Message> {
        let choices = prompt.choices.iter().enumerate().fold(Column::new().spacing(8), |list, (i, choice)| {
            list.push(
                checkbox(choice.selected)
                    .label(choice.label.clone())
                    .on_toggle(move |checked| Message::OptionalModToggled(i, checked)),
            )
        });
        let selected = prompt.choices.iter().filter(|choice| choice.selected).count();
        column![
            text("Optional mods").size(26).font(style::BOLD),
            text("Choose which optional mods to install with this collection revision.").style(style::muted),
            row![
                secondary("Select all").on_press(Message::SetAllOptionalMods(true)),
                secondary("Clear selection").on_press(Message::SetAllOptionalMods(false)),
            ]
            .spacing(8),
            scroll(choices).width(Fill),
            row![
                secondary("Cancel installation").on_press(Message::CancelOperation),
                space().width(Fill),
                text(format!("{selected} selected")).size(13).style(style::muted),
                primary("Continue").on_press(Message::ConfirmOptionalMods),
            ]
            .spacing(8),
        ]
        .spacing(14)
        .height(Fill)
        .into()
    }

    fn view_manual_download<'a>(&'a self, prompt: &'a ManualPrompt) -> Element<'a, Message> {
        let r = &prompt.request;
        let mut steps = column![
            text("Download it in your browser. c2mo2 looks for it in the folders below and carries on by itself once it is there.").size(14),
            row![
                primary("Open download page").on_press_maybe(r.url.as_ref().map(|_| Message::ManualOpenPage)),
                text(r.source_hint()).size(13).style(style::accent).width(Fill),
            ]
            .spacing(12)
            .align_y(Center),
        ]
        .spacing(12);
        if !r.instructions.is_empty() {
            steps = steps.push(notice(format!("Curator's note: {}", r.instructions), style::ACCENT));
        }
        let mut file = Column::new().spacing(6);
        if let Some(name) = &r.file_name {
            file = file.push(row![text("File").size(13).style(style::muted).width(90), text(name.as_str()).size(13)]);
        }
        if let Some(size) = r.size {
            file = file.push(row![
                text("Size").size(13).style(style::muted).width(90),
                text(api::format_bytes(size)).size(13)
            ]);
        }
        if let Some(md5) = &r.md5 {
            file = file.push(row![text("MD5").size(13).style(style::muted).width(90), text(md5.as_str()).size(13)]);
        }
        let watched: Vec<String> = r.searched.iter().map(|d| d.display().to_string()).collect();
        file = file.push(row![text("Watching").size(13).style(style::muted).width(90), text(watched.join("\n")).size(13)]);
        let (title, why) = match &r.nexus {
            Some(_) => (
                "Nexus Mods would not serve a file",
                format!(
                    "{} of {} -- Nexus Mods refused to hand out {} for automatic download. Its page may still offer it in a browser.",
                    r.position,
                    r.count,
                    r.label()
                ),
            ),
            None => (
                "Download a mod by hand",
                format!(
                    "{} of {} -- {} is not hosted on Nexus Mods, so it cannot be downloaded for you.",
                    r.position,
                    r.count,
                    r.label()
                ),
            ),
        };
        let mut col = column![column![text(title).size(26).font(style::BOLD), text(why).size(14).style(style::muted)].spacing(4)].spacing(16);
        if let Some(u) = &r.unverified {
            col = col.push(
                container(
                    row![
                        column![
                            text("Found a file that could not be verified").size(14).font(style::BOLD),
                            text(u.path.display().to_string()).size(13),
                            text(format!(
                                "{}. The mod may not install or work as the curator intended. Use it only if you are sure it is the right mod.",
                                capitalize(u.why.trim_end_matches('.'))
                            ))
                            .size(13)
                            .style(style::muted),
                        ]
                        .spacing(4)
                        .width(Fill),
                        secondary("Use it anyway").on_press(Message::ManualUseAnyway),
                    ]
                    .spacing(12)
                    .align_y(Center),
                )
                .padding([10, 14])
                .width(Fill)
                .style(style::notice(style::WARNING)),
            );
        }
        if let Some(problem) = &r.problem {
            col = col.push(notice(problem.clone(), style::DANGER));
        }
        col = col.push(card(steps));
        if let Some(n) = &r.nexus {
            col = col.push(notice(format!("Nexus Mods answered: {}", n.error), style::WARNING));
        }
        col = col.push(section("The file the collection expects", file));
        column![
            scroll(col),
            row![
                ghost("Cancel installation").on_press(Message::CancelOperation),
                space().width(Fill),
                secondary("Skip this mod").on_press(Message::ManualSkip),
                secondary("Look again").on_press(Message::ManualRescan),
                primary("Choose file...").on_press(Message::ManualPickFile),
            ]
            .spacing(8)
            .align_y(Center),
            hint(
                "Skipping leaves the mod out and the collection may not work as its curator intended. You can run the layer again from Manage later to add it."
            ),
        ]
        .spacing(12)
        .height(Fill)
        .into()
    }

    fn view_signin(&self) -> Element<'_, Message> {
        let from_env = auth::api_key_override_configured();
        let waiting = self.checking_signin;
        let status = match (&self.signin, self.signin_status.is_empty()) {
            (Some(account), true) => signed_in_text(account),
            _ => self.signin_status.clone(),
        };
        let mut content = column![
            image(self.logo.clone()).width(56).height(56),
            text("Sign in to Nexus Mods").size(26).font(style::BOLD),
        ]
        .spacing(16);

        if self.signin.is_some() {
            content = content.push(secondary("Sign out").on_press(Message::SignOut));
        } else if from_env {
            content = content
                .push(text("Using the personal key from NEXUS_API_KEY.").style(style::muted))
                .push(primary("Check personal API key").on_press_maybe((!waiting).then_some(Message::CheckConfiguredKey)));
        } else {
            let submit = (!waiting && !self.personal_key.trim().is_empty()).then_some(Message::ConnectPersonalKey);
            let key_input = input("Personal API key", &self.personal_key)
                .secure(true)
                .on_input_maybe((!waiting).then_some(|key| Message::PersonalKeyChanged(PersonalKeyInput(key))))
                .on_submit_maybe(submit.clone());
            content = content
                .push(text("Copy your Personal API Key from Nexus Mods, then paste it below.").style(style::muted))
                .push(secondary("Open Nexus Mods API Access").on_press(Message::OpenApiAccess))
                .push(key_input)
                .push(primary("Connect").on_press_maybe(submit));
        }
        if !status.is_empty() {
            content = content.push(text(status).size(13).style(if self.signin.is_some() { style::success } else { style::muted }));
        }
        content = content.push(text("Automatic mod downloads require Nexus Premium.").size(13).style(style::muted));

        card(content).padding(28).into()
    }

    fn view_home(&self) -> Element<'_, Message> {
        let choice = |title: &'static str, body: &'static str, msg: Message| {
            button(column![text(title).size(18).font(style::BOLD), text(body).size(13).style(style::muted)].spacing(6))
                .padding(22)
                .width(Fill)
                .style(style::button_card)
                .on_press(msg)
        };
        let mut col = column![
            page_title(
                "What would you like to do?",
                "Build a portable Mod Organizer 2 instance, or look after one you already have."
            ),
            row![
                choice(
                    "Create a new instance",
                    "Turn a Nexus Mods collection into a self-contained MO2 instance.",
                    Message::Goto(Page::Collection)
                ),
                choice(
                    "Manage an existing instance",
                    "Add or update collections, install tools, or export to Wabbajack.",
                    Message::Goto(Page::Manage)
                ),
            ]
            .spacing(14),
        ]
        .spacing(18);
        if !self.home_recents.is_empty() {
            let mut recent = Column::new().spacing(8);
            for r in &self.home_recents {
                let name = if r.collection_name.is_empty() {
                    r.path.as_str()
                } else {
                    r.collection_name.as_str()
                };
                recent = recent.push(
                    button(
                        row![
                            column![text(name).size(15).font(style::BOLD), text(r.path.as_str()).size(12).style(style::muted)]
                                .spacing(3)
                                .width(Fill),
                            text("Open").size(13).style(style::accent),
                        ]
                        .align_y(Center),
                    )
                    .padding([12, 16])
                    .width(Fill)
                    .style(style::button_card)
                    .on_press(Message::OpenManage(r.path.clone())),
                );
            }
            col = col.push(label("RECENT INSTANCES")).push(recent);
        }
        scroll(col).into()
    }

    fn view_collection(&self) -> Element<'_, Message> {
        let w = &self.w;
        let mut fetch_row = column![
            label("COLLECTION URL"),
            row![
                input("https://www.nexusmods.com/games/skyrimspecialedition/collections/xxxxxx", &w.url)
                    .on_input(Message::UrlChanged)
                    .on_submit(Message::Fetch),
                primary(if w.fetching { "Fetching..." } else { "Fetch" }).on_press_maybe((!w.fetching).then_some(Message::Fetch)),
            ]
            .spacing(10)
            .align_y(Center),
        ]
        .spacing(8);
        if !w.fetch_status.is_empty() {
            let t = text(w.fetch_status.as_str()).size(13);
            fetch_row = fetch_row.push(if w.fetching { t.style(style::muted) } else { t.style(style::danger) });
        }
        let mut col = column![
            page_title("Pick a collection", "Paste the link of a Nexus Mods collection and fetch its details."),
            card(fetch_row),
        ]
        .spacing(16);
        if let Some(s) = &w.summary {
            let stat = |v: String| container(text(v).size(12)).padding([4, 10]).style(style::chip);
            let mut c = column![
                column![
                    text(s.name.as_str()).size(21).font(style::BOLD),
                    text(format!("by {}", s.author)).size(13).style(style::muted)
                ]
                .spacing(2),
                row![
                    stat(format!("{} mods", s.mod_count)),
                    stat(api::format_bytes(s.total_size.max(0) as u64)),
                    stat(format!("latest revision {}", s.latest_revision_number)),
                ]
                .spacing(8),
            ]
            .spacing(14);
            if !s.summary.is_empty() {
                c = c.push(text(s.summary.as_str()).size(13).style(style::muted));
            }
            c = c.push(
                row![
                    text("Revision").size(13).style(style::muted),
                    pick_list(w.revisions.as_slice(), w.revision.clone(), Message::RevisionPicked)
                        .text_size(14)
                        .padding([7, 12])
                        .style(style::pick),
                ]
                .spacing(12)
                .align_y(Center),
            );
            col = col.push(card(c));
        }
        scroll(col).into()
    }

    fn view_location(&self) -> Element<'_, Message> {
        let w = &self.w;
        let game = w.game_path();
        let inst_warnings = w.instance_path().map(|p| api::path_warnings(&p, game.as_deref())).unwrap_or_default();
        let dl_warnings = w
            .downloads_path()
            .map(|p| api::downloads_path_warnings(&p, w.instance_path().as_deref(), game.as_deref()))
            .unwrap_or_default();

        let mut inst = column![row![
            input("instance folder", &w.instance).on_input(Message::InstanceChanged),
            secondary("Browse...").on_press(Message::Browse(PickTarget::Instance)),
        ]
        .spacing(10)]
        .spacing(10);
        if !inst_warnings.is_empty() {
            inst = inst.push(notice(inst_warnings.join("\n"), style::WARNING));
        }
        if w.preset_instance_dir.is_some() {
            inst = inst.push(hint("Reusing the existing instance folder and its downloads."));
        }

        let locked = w.downloads_locked.is_some();
        let mut dl = column![row![
            input("(inside the instance)", &w.downloads).on_input_maybe((!locked).then_some(Message::DownloadsChanged)),
            secondary("Browse...").on_press_maybe((!locked).then_some(Message::Browse(PickTarget::Downloads))),
        ]
        .spacing(10)]
        .spacing(10);
        let note = w
            .downloads_locked
            .clone()
            .unwrap_or_else(|| "Leave empty to keep archives in <instance>\\downloads. Pick another drive if mods and downloads should not share one.".into());
        dl = dl.push(hint(note));
        if !dl_warnings.is_empty() {
            dl = dl.push(notice(dl_warnings.join("\n"), style::WARNING));
        }

        let mut g = column![row![
            input("game folder", &w.game).on_input(Message::GameChanged),
            secondary("Browse...").on_press(Message::Browse(PickTarget::Game)),
        ]
        .spacing(10)]
        .spacing(10);
        match &game {
            Some(p) if p.is_dir() => g = g.push(text(format!("Found {}", p.display())).size(13).style(style::success)),
            Some(_) => g = g.push(text("That folder does not exist.").size(13).style(style::danger)),
            None => {}
        }
        if let Some((status, msg)) = &w.version_check {
            match status {
                VersionStatus::Unknown => {}
                VersionStatus::Match => g = g.push(hint(msg.clone())),
                VersionStatus::Mismatch => g = g.push(notice(msg.clone(), style::WARNING)),
            }
        }
        g = g.push(
            column![
                checkbox(w.stock_game)
                    .label("Copy the game into the instance (recommended)")
                    .text_size(14)
                    .on_toggle(Message::StockToggled),
                container(hint(
                    "Keeps every patcher (LOD generation, Nemesis/Pandora, xEdit patches) off your real Steam install -- nothing about the collection can ever corrupt it."
                ))
                .padding(INDENT),
            ]
            .spacing(4),
        );
        if let Some(free) = w.free_space {
            let size = w.game_size.as_ref().filter(|(p, _)| Some(p) == game.as_ref()).map(|(_, s)| *s);
            let needed = size.filter(|_| w.stock_game);
            let mut stats = row![stat_block("Free at target", api::format_bytes(free))].spacing(28);
            if let Some(n) = needed {
                stats = stats.push(stat_block("Game copy needs", format!("~{}", api::format_bytes(n))));
            }
            g = g.push(stats);
            if needed.is_some_and(|n| n > free) {
                g = g.push(notice("Not enough free space for the game copy.".into(), style::DANGER));
            }
        }

        scroll(
            column![
                page_title(
                    "Where should it go?",
                    "Choose the instance folder and point at your Skyrim Special Edition install."
                ),
                section("Instance folder", inst),
                section("Downloads folder (optional)", dl),
                section("Game folder", g),
            ]
            .spacing(16),
        )
        .into()
    }

    fn view_tools(&self) -> Element<'_, Message> {
        let mut col = column![page_title(
            "Modding tools",
            "Installed into Tools\\ in the instance and registered as MO2 executables. Defaults are pre-ticked."
        )]
        .spacing(16);
        for (group, entries) in &self.tool_groups {
            let mut g = Column::new().spacing(12);
            for t in entries {
                let checked = self.w.tools.get(&t.id).copied().unwrap_or(false);
                let id = t.id.clone();
                let cb = checkbox(checked && !t.disabled).label(t.name.clone()).text_size(14);
                let cb = if t.disabled {
                    cb
                } else {
                    cb.on_toggle(move |on| Message::ToolToggled(id.clone(), on))
                };
                let mut line = row![cb, space().width(Fill)].align_y(Center);
                if let Some(mb) = t.size_hint_mb {
                    line = line.push(text(format!("~{mb} MB")).size(12).style(style::muted));
                }
                let mut item = column![line].spacing(3);
                if t.disabled {
                    let why = if t.note.is_empty() { "not yet installable" } else { t.note.as_str() };
                    item = item.push(container(hint(why.to_string())).padding(INDENT));
                } else if !t.requires.is_empty() {
                    item = item.push(container(hint(format!("Requires {}", t.requires))).padding(INDENT));
                }
                g = g.push(item);
            }
            col = col.push(section_owned(capitalize(group), g));
        }
        scroll(col).into()
    }

    fn view_display(&self) -> Element<'_, Message> {
        let w = &self.w;
        let auto = match self.detected {
            Some((x, y)) => format!("Auto-detect ({x}x{y})"),
            None => "Auto-detect from this PC's primary monitor".into(),
        };
        let sel = Some(w.resolution);
        let custom_ok = w.custom_size().is_some();
        let mut res = column![
            radio("Keep (recommended)", Resolution::Keep, sel, Message::ResolutionPicked).text_size(14),
            radio(auto, Resolution::Auto, sel, Message::ResolutionPicked).text_size(14),
            row![
                radio("Custom", Resolution::Custom, sel, Message::ResolutionPicked).text_size(14),
                input("1920", &w.width).on_input(Message::WidthChanged).width(90),
                text("x").style(style::muted),
                input("1080", &w.height).on_input(Message::HeightChanged).width(90),
            ]
            .spacing(10)
            .align_y(Center),
        ]
        .spacing(12);
        if w.resolution == Resolution::Custom && !custom_ok {
            res = res.push(notice("Width must be 640-7680 and height 480-4320.".into(), style::WARNING));
        }
        let pick = |title: &'static str, list: Element<'static, Message>| column![label(title), list].spacing(8).width(Fill);
        scroll(
            column![
                page_title(
                    "Display settings",
                    "Keep uses your own My Games INIs, or the collection's SSE Display Tweaks settings when it ships them."
                ),
                section("Resolution", res),
                card(
                    row![
                        pick(
                            "VSYNC",
                            pick_list(Choice::VSYNC, Some(w.vsync), Message::VsyncPicked)
                                .text_size(14).padding([7, 12])
                                .width(Fill)
                                .style(style::pick)
                                .into()
                        ),
                        pick(
                            "WINDOW MODE",
                            pick_list(Choice::WINDOW, Some(w.window), Message::WindowPicked)
                                .text_size(14).padding([7, 12])
                                .width(Fill)
                                .style(style::pick)
                                .into()
                        ),
                    ]
                    .spacing(20)
                ),
                hint(
                    "If a collection ships SSE Display Tweaks, it overrides SkyrimPrefs.ini's display settings entirely -- so when you choose anything other than Keep here, c2mo2 also writes a small override mod on top of it, so your choice still applies."
                ),
            ]
            .spacing(16),
        )
        .into()
    }

    fn view_review(&self) -> Element<'_, Message> {
        let w = &self.w;
        let mut lines: Vec<(&'static str, String)> = Vec::new();
        if let Some(s) = &self.signin {
            lines.push(("Signed in as", format!("{} ({})", s.name, if s.is_premium { "Premium" } else { "not Premium" })));
        }
        if let Some(s) = &w.summary {
            let rev = w.revision.as_ref().map_or(s.revision_number, |r| r.0);
            lines.push((
                "Collection",
                format!(
                    "{} by {} -- revision {rev} ({} mods, {})",
                    s.name,
                    s.author,
                    s.mod_count,
                    api::format_bytes(s.total_size.max(0) as u64)
                ),
            ));
        }
        let reused = if w.preset_instance_dir.is_some() {
            " (existing folder, downloads reused)"
        } else {
            ""
        };
        lines.push(("Instance folder", format!("{}{reused}", w.instance.trim())));
        lines.push((
            "Downloads folder",
            w.downloads_path().map_or("(inside the instance)".into(), |p| p.display().to_string()),
        ));
        lines.push(("Game folder", w.game.trim().to_string()));
        if let Some((status, msg)) = &w.version_check {
            let line = if *status == VersionStatus::Match {
                let targets: Vec<String> = w
                    .summary
                    .as_ref()
                    .map(|s| s.game_versions.iter().map(|v| api::short_game_version(v)).collect())
                    .unwrap_or_default();
                format!(
                    "{} (collection targets {})",
                    api::short_game_version(w.installed_version.as_deref().unwrap_or("")),
                    targets.join(", ")
                )
            } else {
                msg.clone()
            };
            lines.push(("Game version", line));
        }
        lines.push(("Copy game into instance", if w.stock_game { "yes" } else { "no" }.into()));
        let tools = w.tool_ids();
        lines.push(("Tools", if tools.is_empty() { "(none)".into() } else { tools.join(", ") }));
        lines.push((
            "Display",
            format!("resolution={}, vsync={}, window={}", w.resolution_value(), w.vsync.value(), w.window.value()),
        ));
        let mut grid = Column::new().spacing(12);
        for (i, (k, v)) in lines.into_iter().enumerate() {
            if i > 0 {
                grid = grid.push(rule::horizontal(1));
            }
            grid = grid.push(row![text(k).size(13).style(style::muted).width(200), text(v).size(14)].spacing(12));
        }
        let manual: Vec<&api::ExternalResource> = w.summary.as_ref().map(|s| s.manual_downloads().collect()).unwrap_or_default();
        let manual_card = (!manual.is_empty()).then(|| {
            let mut list = column![text(format!(
                "{} mod(s) are not on Nexus Mods. During the download you will be asked to fetch them in your browser; c2mo2 picks the file up from your Downloads folder.",
                manual.len()
            ))
            .size(13)]
            .spacing(8);
            for r in manual {
                let name = if r.optional { format!("{} (optional)", r.name) } else { r.name.clone() };
                list = list.push(row![text(name).size(14).width(Length::FillPortion(2)), text(r.url.clone()).size(12).style(style::accent).width(Length::FillPortion(3))].spacing(12));
            }
            section("Manual downloads", list)
        });
        let mut col = column![
            page_title("Ready to build", "Check the plan, then start. Every stage is resumable if it stops part way."),
            card(grid),
        ]
        .spacing(16);
        if let Some(manual_card) = manual_card {
            col = col.push(manual_card);
        }
        col = col.push(card(
            checkbox(w.skip_errors)
                .label("Continue when a mod cannot be downloaded or installed (skipped mods are listed at the end)")
                .text_size(14)
                .on_toggle(Message::SkipErrors),
        ));
        scroll(col).into()
    }

    fn view_progress(&self) -> Element<'_, Message> {
        let w = &self.w;
        let running = w.outcome == Some(RunOutcome::Running);
        let mut col = column![w.panel.view()].spacing(12).height(Fill);
        if !w.skipped.is_empty() {
            let mut lines: Vec<String> = w
                .skipped
                .iter()
                .take(MAX_SKIPPED_LINES)
                .map(|(_, s)| format!("{} -- {}: {}", s.name, s.stage, s.reason))
                .collect();
            if w.skipped.len() > MAX_SKIPPED_LINES {
                lines.push(format!("... +{} more", w.skipped.len() - MAX_SKIPPED_LINES));
            }
            col = col.push(notice(
                format!(
                    "{} mod(s) were skipped and are not in the instance. Install them by hand, or re-run once Nexus serves them.\n{}",
                    w.skipped.len(),
                    lines.join("\n")
                ),
                style::WARNING,
            ));
        }
        if matches!(w.outcome, Some(RunOutcome::Failed | RunOutcome::Cancelled)) {
            if let Some(hint) = log_hint() {
                col = col.push(hint);
            }
        }
        let mut buttons = row![].spacing(10).align_y(Center);
        if running {
            let cancelling = self.job.as_ref().is_some_and(|j| j.cancelled());
            buttons = buttons
                .push(space().width(Fill))
                .push(danger(if cancelling { "Cancelling..." } else { "Cancel" }).on_press_maybe((!cancelling).then_some(Message::CancelOperation)));
        } else {
            buttons = buttons.push(ghost("Back to start").on_press(Message::ResetHome)).push(space().width(Fill));
            if w.outcome == Some(RunOutcome::Succeeded) {
                buttons = buttons
                    .push(secondary("Open folder").on_press(Message::OpenFolder))
                    .push(primary("Launch Mod Organizer").on_press_maybe(w.launch_settles.is_none().then_some(Message::LaunchMo2)));
            }
        }
        col.push(buttons).into()
    }

    fn view_manage(&self) -> Element<'_, Message> {
        let m = &self.m;
        let busy = self.busy();
        let idle = |msg: Message| (!busy).then_some(msg);
        let selected_recent = m.recents.iter().find(|r| Some(Path::new(&r.path)) == m.instance.as_deref()).cloned();
        let mut open = column![row![
            input("path to an existing c2mo2 instance", &m.path)
                .on_input(Message::ManagePath)
                .on_submit(Message::ManageLoad),
            secondary("Browse...").on_press_maybe(idle(Message::Browse(PickTarget::Manage))),
            primary(if m.loading { "Loading..." } else { "Load" }).on_press_maybe((!busy && !m.loading).then_some(Message::ManageLoad)),
        ]
        .spacing(10),]
        .spacing(10);
        if !m.recents.is_empty() {
            open = open.push(
                pick_list(m.recents.as_slice(), selected_recent, Message::ManageRecent)
                    .placeholder("Recent instances")
                    .text_size(14)
                    .padding([7, 12])
                    .width(Fill)
                    .style(style::pick),
            );
        }
        if !m.status.is_empty() {
            open = open.push(text(m.status.as_str()).size(13).style(style::muted));
        }
        let mut col = column![
            page_title("Manage an instance", "Layer collections, update them, add tools or export to Wabbajack."),
            card(open),
        ]
        .spacing(16);
        let Some(s) = &m.summary else {
            if m.ran {
                col = col.push(m.panel.view());
            }
            if m.failed {
                if let Some(hint) = log_hint() {
                    col = col.push(hint);
                }
            }
            return col.height(Fill).into();
        };

        if !s.layers.iter().any(|l| l.is_base) {
            col = col.push(card(
                row![
                    column![
                        text("No collection in this instance").size(15).font(style::BOLD),
                        hint("Set one up here to reuse its downloads."),
                    ]
                    .spacing(4)
                    .width(Fill),
                    primary("Set up a collection here...").on_press_maybe(idle(Message::SetupHere)),
                ]
                .align_y(Center),
            ));
        }

        let chip = |v: String| container(text(v).size(12)).padding([4, 10]).style(style::chip);
        let remove = if busy {
            danger("Cancel").on_press(Message::CancelOperation)
        } else {
            danger("Remove instance...").on_press(Message::RemoveInstance)
        };
        let mut info = column![
            row![text(s.out.display().to_string()).size(15).font(style::BOLD).width(Fill), remove].align_y(Center),
            row![
                chip(if s.game_name.is_empty() { s.game_domain.clone() } else { s.game_name.clone() }),
                chip(format!("MO2 {}", if s.mo2_version.is_empty() { "?" } else { &s.mo2_version })),
                chip(format!("{} user mod(s)", s.user_mod_count)),
            ]
            .spacing(8),
        ]
        .spacing(10);
        if s.downloads_dir != s.out.join("downloads") {
            info = info.push(hint(format!("Downloads: {}", s.downloads_dir.display())));
        }
        for (i, l) in s.layers.iter().enumerate().filter(|(_, l)| !l.skipped.is_empty()) {
            let mut lines = vec![format!("{}: {} mod(s) skipped by the last run", l.name, l.skipped.len())];
            for m in l.skipped.iter().filter(|m| m.reason.starts_with("manual download")) {
                lines.push(format!("{} -- {}", m.name, m.reason));
            }
            info = info.push(
                container(
                    row![
                        text(lines.join("\n")).size(13).width(Fill),
                        secondary("Try again").on_press_maybe(idle(Message::RetryLayer(i))),
                    ]
                    .spacing(12)
                    .align_y(Center),
                )
                .padding([10, 14])
                .width(Fill)
                .style(style::notice(style::WARNING)),
            );
        }

        let head = |t: &'static str| text(t).size(11).font(style::BOLD).style(style::muted);
        let mut table = Column::new().spacing(4).push(
            row![
                head("LAYER").width(Fill),
                head("INSTALLED").width(100),
                head("LATEST").width(70),
                head("MODS").width(60),
                head("STATUS").width(130),
            ]
            .spacing(8)
            .padding([0, 12]),
        );
        for (i, l) in s.layers.iter().enumerate() {
            let mut name = row![column![text(l.name.as_str()).size(14), text(l.slug.as_str()).size(11).style(style::muted)].spacing(1)]
                .spacing(8)
                .align_y(Center);
            if l.is_base {
                name = name.push(container(text("base").size(11)).padding([2, 8]).style(style::chip));
            }
            let latest = l.latest_revision_number.map_or("?".into(), |v| v.to_string());
            let status: Element<'_, Message> = if l.update_available {
                text("Update available").size(13).style(style::accent).into()
            } else if l.latest_revision_number.is_some() {
                text("Up to date").size(13).style(style::muted).into()
            } else {
                text("").into()
            };
            let cells = row![
                name.width(Fill),
                text(l.revision.to_string()).size(14).width(100),
                text(latest).size(14).width(70),
                text(l.mod_count.to_string()).size(14).width(60),
                container(status).width(130),
            ]
            .spacing(8)
            .align_y(Center);
            table = table.push(
                button(cells)
                    .padding([8, 12])
                    .style(style::button_row(m.selected == Some(i)))
                    .width(Fill)
                    .on_press(Message::SelectLayer(i)),
            );
        }

        let actions = row![
            primary("Add collection...").on_press_maybe(idle(Message::ShowAdd(!m.add_open))),
            secondary("Update to latest").on_press_maybe(idle(Message::UpdateLayer)),
            secondary("Remove layer").on_press_maybe(idle(Message::RemoveLayer)),
            secondary("Install tools...").on_press_maybe(idle(Message::ShowTools(!m.tools_open))),
            secondary("Export to Wabbajack").on_press_maybe(idle(Message::ExportWabbajack)),
            secondary("Group mods").on_press_maybe(idle(Message::GroupMods)),
            ghost("Undo grouping").on_press_maybe(idle(Message::UndoGrouping)),
        ]
        .spacing(8)
        .align_y(Center);

        col = col.push(card(column![info, rule::horizontal(1), table, actions.wrap()].spacing(16)));
        if m.add_open {
            col = col.push(section(
                "Add a collection",
                column![
                    hint("An add-on collection that assumes the base is installed."),
                    row![
                        input("https://www.nexusmods.com/games/.../collections/...", &m.add_url)
                            .on_input(Message::AddUrl)
                            .on_submit(Message::AddConfirm),
                        primary("Add").on_press_maybe((!m.add_url.trim().is_empty() && !busy).then_some(Message::AddConfirm)),
                        ghost("Cancel").on_press(Message::ShowAdd(false)),
                    ]
                    .spacing(10)
                    .align_y(Center),
                ]
                .spacing(10),
            ));
        }
        if m.tools_open {
            let mut list = Column::new().spacing(10);
            for (group, entries) in &m.tool_groups {
                list = list.push(label_owned(capitalize(group).to_uppercase()));
                for t in entries {
                    let checked = m.tools_checked.get(&t.id).copied().unwrap_or(false);
                    let cb = checkbox(checked).label(t.name.clone()).text_size(14);
                    let id = t.id.clone();
                    let cb = if t.disabled || t.status == "installed" {
                        cb
                    } else {
                        cb.on_toggle(move |on| Message::ManageTool(id.clone(), on))
                    };
                    let st = text(t.status.clone()).size(12);
                    let st = if t.status == "installed" {
                        st.style(style::success)
                    } else {
                        st.style(style::muted)
                    };
                    list = list.push(row![cb, space().width(Fill), st].align_y(Center));
                }
            }
            col = col.push(section(
                "Install more tools",
                column![
                    scrollable(list).height(220).direction(style::scrollbar(8.0)).style(style::scroll),
                    row![
                        space().width(Fill),
                        ghost("Cancel").on_press(Message::ShowTools(false)),
                        primary("Install").on_press_maybe((!busy).then_some(Message::ToolsConfirm)),
                    ]
                    .spacing(10),
                ]
                .spacing(12),
            ));
        }
        if m.ran {
            col = col.push(container(m.panel.view()).height(Length::Fixed(380.0)));
            if m.failed {
                if let Some(hint) = log_hint() {
                    col = col.push(hint);
                }
            }
        }
        scroll(col).into()
    }
}

// ------------------------------------------------------------------ view helpers

/// The widest the page content grows; wider windows get margins instead.
const CONTENT_WIDTH: f32 = 920.0;

/// Lines a note up under a checkbox label.
const INDENT: iced::Padding = iced::Padding {
    top: 0.0,
    right: 0.0,
    bottom: 0.0,
    left: 28.0,
};

/// A page body that scrolls, with its scrollbar in the margin beside the cards.
fn scroll<'a>(content: impl Into<Element<'a, Message>>) -> iced::widget::Scrollable<'a, Message> {
    scrollable(content).direction(style::scrollbar(10.0)).style(style::scroll).height(Fill)
}

fn page_title<'a>(title: &'a str, subtitle: &'a str) -> Column<'a, Message> {
    column![text(title).size(26).font(style::BOLD), text(subtitle).size(14).style(style::muted)]
        .spacing(4)
        .width(Fill)
}

fn card<'a>(content: impl Into<Element<'a, Message>>) -> Container<'a, Message> {
    container(content).padding(20).width(Fill).style(style::card)
}

fn section<'a>(title: &'static str, body: Column<'a, Message>) -> Container<'a, Message> {
    card(column![text(title).size(15).font(style::BOLD), body].spacing(14))
}

fn section_owned<'a>(title: String, body: Column<'a, Message>) -> Container<'a, Message> {
    card(column![text(title).size(15).font(style::BOLD), body].spacing(14))
}

/// A small upper-case field label.
fn label<'a>(t: &'static str) -> Text<'a> {
    text(t).size(11).font(style::BOLD).style(style::muted)
}

fn label_owned<'a>(t: String) -> Text<'a> {
    text(t).size(11).font(style::BOLD).style(style::muted)
}

fn hint<'a>(t: impl text::IntoFragment<'a>) -> Text<'a> {
    text(t).size(13).style(style::muted)
}

/// Where the log file is, with a button that opens its folder; `None` when logging is off.
fn log_hint<'a>() -> Option<Element<'a, Message>> {
    let path = c2mo2_core::logging::path()?;
    Some(
        container(
            row![
                text(format!("The full error details are in the log file:\n{}", path.display()))
                    .size(13)
                    .width(Fill),
                secondary("Open log folder").on_press(Message::OpenLogFolder),
            ]
            .spacing(12)
            .align_y(Center),
        )
        .padding([10, 14])
        .width(Fill)
        .style(style::notice(style::DANGER))
        .into(),
    )
}

fn notice<'a>(t: String, tone: iced::Color) -> Container<'a, Message> {
    container(text(t).size(13)).padding([10, 14]).width(Fill).style(style::notice(tone))
}

fn stat_block<'a>(name: &'static str, value: String) -> Column<'a, Message> {
    column![label(name), text(value).size(16).font(style::BOLD)].spacing(4)
}

fn input<'a>(placeholder: &str, value: &str) -> TextInput<'a, Message> {
    text_input(placeholder, value).size(14).padding([9, 12]).style(style::input)
}

fn primary<'a>(t: &'a str) -> Button<'a, Message> {
    button(text(t).size(14)).padding([9, 18]).style(style::button_primary)
}

fn secondary<'a>(t: &'a str) -> Button<'a, Message> {
    button(text(t).size(14)).padding([9, 16]).style(style::button_secondary)
}

fn ghost<'a>(t: &'a str) -> Button<'a, Message> {
    button(text(t).size(14)).padding([9, 14]).style(style::button_ghost)
}

fn danger<'a>(t: &'a str) -> Button<'a, Message> {
    button(text(t).size(14)).padding([9, 16]).style(style::button_danger)
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

fn signed_in_text(r: &SignInResult) -> String {
    let mut t = format!("Signed in as {} ({}).", r.name, if r.is_premium { "Premium" } else { "not Premium" });
    if !r.is_premium {
        t.push_str(NOT_PREMIUM_NOTE);
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personal_key_is_redacted_in_gui_messages() {
        let message = Message::PersonalKeyChanged(PersonalKeyInput("test-token".into()));
        let rendered = format!("{message:?}");
        assert!(rendered.contains("[redacted]"));
        assert!(!rendered.contains("test-token"));
    }
}
