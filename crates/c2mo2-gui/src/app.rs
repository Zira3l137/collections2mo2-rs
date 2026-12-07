//! The wizard: state, messages, update and view.
//!
//! Pages run in a fixed order (Sign in, Home, Collection, Location, Tools, Display,
//! Review, Progress), with Manage reachable from Home. Engine work never runs on the UI
//! thread: one-shot lookups go through [`blocking`], and long operations (a `create`
//! run, a Manage action) also stream their [`Event`]s through a [`GuiReporter`] that a
//! 10 Hz tick drains into a [`ProgressPanel`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::widget::{button, checkbox, column, container, pick_list, radio, row, rule, scrollable, space, text, text_input, Column};
use iced::{time, window, Element, Fill, Subscription, Task};
use rfd::{AsyncFileDialog, AsyncMessageDialog, MessageButtons, MessageDialogResult, MessageLevel};

use c2mo2_core::api::{self, ApiError, CollectionSummary, InstanceSummary, SignInResult, ToolChoice};
use c2mo2_core::build::{DEFAULT_MO2_VERSION, DEFAULT_ROOTBUILDER_VERSION};
use c2mo2_core::create::{run_create, CreateOptions, LayerOptions};
use c2mo2_core::game_version::VersionStatus;
use c2mo2_core::layers::{run_add, run_remove, AddOptions, RemoveOptions};
use c2mo2_core::ledger::{Ledger, SkippedMod};
use c2mo2_core::profile;
use c2mo2_core::update::{run_update, UpdateOptions};
use c2mo2_core::wabbajack::{run_wabbajack, WabbajackOptions};
use c2mo2_core::Reporter;

use crate::bridge::{blocking, GuiReporter};
use crate::progress::{Level, ProgressPanel};
use crate::recents::{self, RecentInstance};

const APP_NAME: &str = concat!("collections2mo2 ", env!("CARGO_PKG_VERSION"));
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
    SignInStart,
    SignInCancel,
    SignInDone(Result<SignInResult, ApiError>),
    SignOut,
    OpenAuthorizedApps,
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
    LaunchMo2,
    OpenFolder,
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
    auto_loaded: bool,
}

pub struct App {
    page: Page,
    history: Vec<Page>,
    signin: Option<SignInResult>,
    checking_signin: bool,
    signin_status: String,
    signin_cancel: Option<Arc<AtomicBool>>,
    home_recents: Vec<RecentInstance>,
    tool_groups: Vec<(String, Vec<ToolChoice>)>,
    detected: Option<(u32, u32)>,
    w: Wizard,
    m: Manage,
    /// The reporter of the running `create` or Manage action, if any.
    job: Option<Arc<GuiReporter>>,
}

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
            signin_cancel: None,
            home_recents: vec![],
            detected: profile::detect_resolution(),
            w: Wizard::new(&tool_groups),
            m: Manage::default(),
            tool_groups,
            job: None,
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
                if !self.busy() && self.signin_cancel.is_none() {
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
                if let Some(c) = &self.signin_cancel {
                    c.store(true, Ordering::Relaxed);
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
            Message::SignInStart => {
                if self.signin_cancel.is_some() {
                    return Task::none();
                }
                let cancel = Arc::new(AtomicBool::new(false));
                self.signin_cancel = Some(cancel.clone());
                self.signin_status = "Waiting for you to approve collections2mo2 in your browser...".into();
                Task::perform(blocking(move || api::sign_in(None, Some(&cancel))), Message::SignInDone)
            }
            Message::SignInCancel => {
                if let Some(c) = &self.signin_cancel {
                    c.store(true, Ordering::Relaxed);
                }
                Task::none()
            }
            Message::SignInDone(result) => {
                self.signin_cancel = None;
                match result {
                    Ok(r) => {
                        self.signin_status = signed_in_text(&r);
                        self.signin = Some(r);
                    }
                    Err(ApiError::Cancelled(_)) => self.signin_status = "Sign-in cancelled.".into(),
                    Err(e) => {
                        self.signin = None;
                        self.signin_status = e.to_string();
                    }
                }
                Task::none()
            }
            Message::SignOut => {
                api::sign_out();
                self.signin = None;
                self.signin_status = "Signed out.".into();
                Task::none()
            }
            Message::OpenAuthorizedApps => {
                let _ = open::that_detached(api::nexus_authorized_apps_url());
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
                let w = &mut self.w;
                w.panel.finish();
                if code == 0 {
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
                    w.outcome = Some(RunOutcome::Cancelled);
                    w.panel.set_complete(false);
                    w.panel.stage_line = "Cancelled.".into();
                    w.panel.log_line(Level::Info, "cancelled by user");
                } else {
                    w.outcome = Some(RunOutcome::Failed);
                    w.panel.set_complete(false);
                    w.panel.stage_line = "Did not finish -- see the log above.".into();
                }
                Task::none()
            }
            Message::CancelOperation => {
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
                        self.m.status = e.to_string();
                        self.m.summary = None;
                    }
                }
                Task::none()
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
                self.m.action = None;
                self.m.panel.finish();
                self.m.panel.set_complete(result.is_ok());
                let title = action.title();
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

    pub fn view(&self) -> Element<'_, Message> {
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
        let mut layout = Column::new().spacing(10).padding(14);
        if self.page != Page::SignIn {
            let account = if self.checking_signin {
                "checking...".to_string()
            } else {
                match &self.signin {
                    Some(s) => format!("Signed in as {} ({})", s.name, if s.is_premium { "Premium" } else { "not Premium" }),
                    None => "Not signed in".into(),
                }
            };
            let label = if self.signin.is_some() { "Account" } else { "Sign in" };
            layout = layout.push(
                row![
                    text(account).size(13).style(text::secondary),
                    space().width(Fill),
                    button(text(label).size(13))
                        .style(button::secondary)
                        .on_press_maybe((!self.busy()).then_some(Message::Goto(Page::SignIn))),
                ]
                .align_y(iced::Center),
            );
            layout = layout.push(rule::horizontal(1));
        }
        layout = layout.push(container(body).height(Fill).width(Fill));
        if self.page != Page::Progress {
            let back = button("Back")
                .style(button::secondary)
                .on_press_maybe((!self.history.is_empty() && !self.busy()).then_some(Message::Back));
            let mut nav = row![back, space().width(Fill)];
            if self.page.has_next() {
                nav = nav.push(button("Next").on_press_maybe((self.ready() && !self.busy()).then_some(Message::Next)));
            }
            layout = layout.push(nav);
        }
        layout.into()
    }

    fn view_signin(&self) -> Element<'_, Message> {
        let waiting = self.signin_cancel.is_some();
        let mut buttons = row![button("Sign in with Nexus Mods").on_press_maybe((!waiting).then_some(Message::SignInStart))].spacing(8);
        if waiting {
            buttons = buttons.push(button("Cancel").style(button::secondary).on_press(Message::SignInCancel));
        } else if self.signin.is_some() {
            buttons = buttons.push(button("Sign out").style(button::secondary).on_press(Message::SignOut));
        }
        let status = match (&self.signin, self.signin_status.is_empty()) {
            (Some(s), true) => signed_in_text(s),
            _ => self.signin_status.clone(),
        };
        column![
            text("Sign in").size(24),
            text("collections2mo2 downloads mod files straight from Nexus Mods on your behalf. It connects through Nexus's official sign-in (OAuth) in your browser, so this app never sees your password."),
            text("Automatic downloads require a Nexus Premium membership -- without Premium, Nexus will not issue the direct download links this tool needs."),
            text("The sign-in token Nexus hands back is stored only on this PC (in the system credential store), never sent anywhere except to Nexus Mods itself."),
            buttons,
            text(status),
            space().height(Fill),
            button(text("Manage access on nexusmods.com").size(13)).style(button::text).on_press(Message::OpenAuthorizedApps),
        ]
        .spacing(12)
        .into()
    }

    fn view_home(&self) -> Element<'_, Message> {
        let big = |label: &'static str, msg: Message| button(text(label).size(16)).padding(14).width(Fill).on_press(msg);
        let mut col = column![
            text("What would you like to do?").size(24),
            big("Create a new instance from a Nexus collection", Message::Goto(Page::Collection)),
            big("Manage an existing instance", Message::Goto(Page::Manage)),
        ]
        .spacing(12);
        if !self.home_recents.is_empty() {
            let mut recent = Column::new().spacing(6);
            for r in &self.home_recents {
                let name = if r.collection_name.is_empty() {
                    r.path.clone()
                } else {
                    r.collection_name.clone()
                };
                recent = recent.push(
                    button(text(format!("Open {name} at {}", r.path)))
                        .style(button::secondary)
                        .width(Fill)
                        .on_press(Message::OpenManage(r.path.clone())),
                );
            }
            col = col.push(text("Recent instances").size(16)).push(recent);
        }
        scrollable(col).into()
    }

    fn view_collection(&self) -> Element<'_, Message> {
        let w = &self.w;
        let mut col = column![
            text("Nexus Mods collection URL:"),
            row![
                text_input("https://www.nexusmods.com/games/skyrimspecialedition/collections/xxxxxx", &w.url)
                    .on_input(Message::UrlChanged)
                    .on_submit(Message::Fetch),
                button("Fetch").on_press_maybe((!w.fetching).then_some(Message::Fetch)),
            ]
            .spacing(8),
            text(w.fetch_status.as_str()),
        ]
        .spacing(10);
        if let Some(s) = &w.summary {
            col = col.push(
                container(
                    column![
                        text(format!("{} by {}", s.name, s.author)).size(18),
                        text(format!(
                            "{} mods, {}, latest revision {}",
                            s.mod_count,
                            api::format_bytes(s.total_size.max(0) as u64),
                            s.latest_revision_number
                        )),
                        row![
                            text("Revision:"),
                            pick_list(w.revisions.as_slice(), w.revision.clone(), Message::RevisionPicked)
                        ]
                        .spacing(8)
                        .align_y(iced::Center),
                    ]
                    .spacing(8),
                )
                .padding(12)
                .width(Fill)
                .style(container::bordered_box),
            );
            if !s.summary.is_empty() {
                col = col.push(text(s.summary.as_str()).size(13).style(text::secondary));
            }
        }
        col.into()
    }

    fn view_location(&self) -> Element<'_, Message> {
        let w = &self.w;
        let game = w.game_path();
        let inst_warnings = w.instance_path().map(|p| api::path_warnings(&p, game.as_deref())).unwrap_or_default();
        let dl_warnings = w
            .downloads_path()
            .map(|p| api::downloads_path_warnings(&p, w.instance_path().as_deref(), game.as_deref()))
            .unwrap_or_default();
        let warn = |lines: Vec<String>| text(lines.join("\n")).style(text::warning);

        let mut inst = column![row![
            text_input("instance folder", &w.instance).on_input(Message::InstanceChanged),
            button("Browse...").style(button::secondary).on_press(Message::Browse(PickTarget::Instance)),
        ]
        .spacing(8)]
        .spacing(6);
        if !inst_warnings.is_empty() {
            inst = inst.push(warn(inst_warnings));
        }
        if w.preset_instance_dir.is_some() {
            inst = inst.push(text("Reusing the existing instance folder and its downloads.").size(13).style(text::secondary));
        }

        let locked = w.downloads_locked.is_some();
        let mut dl = column![row![
            text_input("(inside the instance)", &w.downloads).on_input_maybe((!locked).then_some(Message::DownloadsChanged)),
            button("Browse...")
                .style(button::secondary)
                .on_press_maybe((!locked).then_some(Message::Browse(PickTarget::Downloads))),
        ]
        .spacing(8)]
        .spacing(6);
        let note = w
            .downloads_locked
            .clone()
            .unwrap_or_else(|| "Leave empty to keep archives in <instance>\\downloads. Pick another drive if mods and downloads should not share one.".into());
        dl = dl.push(text(note).size(13).style(text::secondary));
        if !dl_warnings.is_empty() {
            dl = dl.push(warn(dl_warnings));
        }

        let mut g = column![row![
            text_input("game folder", &w.game).on_input(Message::GameChanged),
            button("Browse...").style(button::secondary).on_press(Message::Browse(PickTarget::Game)),
        ]
        .spacing(8)]
        .spacing(6);
        match &game {
            Some(p) if p.is_dir() => g = g.push(text(format!("found: {}", p.display())).size(13)),
            Some(_) => g = g.push(text("that folder does not exist").size(13).style(text::danger)),
            None => {}
        }
        if let Some((status, msg)) = &w.version_check {
            if *status != VersionStatus::Unknown {
                let t = text(msg.as_str()).size(13);
                g = g.push(if *status == VersionStatus::Match {
                    t.style(text::secondary)
                } else {
                    t.style(text::warning)
                });
            }
        }
        g = g.push(
            checkbox(w.stock_game)
                .label("Copy the game into the instance (recommended)")
                .on_toggle(Message::StockToggled),
        );
        g = g.push(
            text("Keeps every patcher (LOD generation, Nemesis/Pandora, xEdit patches) off your real Steam install -- nothing about the collection can ever corrupt it.")
                .size(13)
                .style(text::secondary),
        );
        if let Some(free) = w.free_space {
            let mut line = format!("free space at target: {}", api::format_bytes(free));
            let size = w.game_size.as_ref().filter(|(p, _)| Some(p) == game.as_ref()).map(|(_, s)| *s);
            let mut short = false;
            if let (true, Some(size)) = (w.stock_game, size) {
                line.push_str(&format!("  |  game copy needed: ~{}", api::format_bytes(size)));
                short = size > free;
            }
            g = g.push(if short {
                text(format!("WARNING: not enough free space. {line}")).style(text::danger)
            } else {
                text(line).size(13)
            });
        }

        scrollable(
            column![
                section("Instance folder", inst),
                section("Downloads folder (optional)", dl),
                section("Game folder (Skyrim Special Edition)", g)
            ]
            .spacing(12),
        )
        .into()
    }

    fn view_tools(&self) -> Element<'_, Message> {
        let mut col = column![text(
            "Optional modding tools, installed into Tools\\ in the instance and registered as MO2 executables. Defaults are pre-ticked."
        )]
        .spacing(10);
        for (group, entries) in &self.tool_groups {
            let mut g = Column::new().spacing(4).push(text(capitalize(group)).size(16));
            for t in entries {
                let label = match t.size_hint_mb {
                    Some(mb) => format!("{}  (~{mb} MB)", t.name),
                    None => t.name.clone(),
                };
                let checked = self.w.tools.get(&t.id).copied().unwrap_or(false);
                let id = t.id.clone();
                let cb = checkbox(checked && !t.disabled).label(label);
                if t.disabled {
                    g = g.push(cb);
                    g = g.push(
                        text(format!("    {}", if t.note.is_empty() { "not yet installable" } else { &t.note }))
                            .size(13)
                            .style(text::secondary),
                    );
                } else {
                    g = g.push(cb.on_toggle(move |on| Message::ToolToggled(id.clone(), on)));
                    if !t.requires.is_empty() {
                        g = g.push(text(format!("    requires: {}", t.requires)).size(13).style(text::secondary));
                    }
                }
            }
            col = col.push(container(g).padding(10).width(Fill).style(container::bordered_box));
        }
        scrollable(col).into()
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
            text("Resolution").size(16),
            radio("Keep (recommended)", Resolution::Keep, sel, Message::ResolutionPicked),
            radio(auto, Resolution::Auto, sel, Message::ResolutionPicked),
            radio("Custom:", Resolution::Custom, sel, Message::ResolutionPicked),
            row![
                space().width(20),
                text_input("1920", &w.width).on_input(Message::WidthChanged).width(90),
                text("x"),
                text_input("1080", &w.height).on_input(Message::HeightChanged).width(90),
            ]
            .spacing(6)
            .align_y(iced::Center),
        ]
        .spacing(6);
        if w.resolution == Resolution::Custom && !custom_ok {
            res = res.push(text("Width must be 640-7680 and height 480-4320.").size(13).style(text::warning));
        }
        column![
            text("Keep uses your own My Games INIs as-is -- or, if the collection ships its own display settings (SSE Display Tweaks), those. Auto-detect reads this PC's primary monitor. Anything else is applied as an explicit override."),
            text("If a collection ships SSE Display Tweaks, it overrides SkyrimPrefs.ini's display settings entirely -- so when you choose anything other than Keep here, c2mo2 also writes a small override mod on top of it, so your choice still applies.").size(13).style(text::secondary),
            container(res).padding(10).width(Fill).style(container::bordered_box),
            row![
                text("VSync:"),
                pick_list(Choice::VSYNC, Some(w.vsync), Message::VsyncPicked),
                space().width(20),
                text("Window mode:"),
                pick_list(Choice::WINDOW, Some(w.window), Message::WindowPicked),
            ]
            .spacing(8)
            .align_y(iced::Center),
        ]
        .spacing(12)
        .into()
    }

    fn view_review(&self) -> Element<'_, Message> {
        let w = &self.w;
        let mut lines: Vec<(String, String)> = Vec::new();
        if let Some(s) = &self.signin {
            lines.push((
                "Signed in as".into(),
                format!("{} ({})", s.name, if s.is_premium { "Premium" } else { "not Premium" }),
            ));
        }
        if let Some(s) = &w.summary {
            let rev = w.revision.as_ref().map_or(s.revision_number, |r| r.0);
            lines.push((
                "Collection".into(),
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
        lines.push(("Instance folder".into(), format!("{}{reused}", w.instance.trim())));
        lines.push((
            "Downloads folder".into(),
            w.downloads_path().map_or("(inside the instance)".into(), |p| p.display().to_string()),
        ));
        lines.push(("Game folder".into(), w.game.trim().to_string()));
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
            lines.push(("Game version".into(), line));
        }
        lines.push(("Copy game into instance".into(), if w.stock_game { "yes" } else { "no" }.into()));
        let tools = w.tool_ids();
        lines.push(("Tools".into(), if tools.is_empty() { "(none)".into() } else { tools.join(", ") }));
        lines.push((
            "Display".into(),
            format!("resolution={}, vsync={}, window={}", w.resolution_value(), w.vsync.value(), w.window.value()),
        ));
        let mut grid = Column::new().spacing(6);
        for (k, v) in lines {
            grid = grid.push(row![text(format!("{k}:")).width(190), text(v)].spacing(8));
        }
        column![
            text("Review").size(24),
            container(grid).padding(12).width(Fill).style(container::bordered_box),
            checkbox(w.skip_errors)
                .label("Continue when a mod cannot be downloaded or installed (skipped mods are listed at the end)")
                .on_toggle(Message::SkipErrors),
            button(text("Start").size(16))
                .padding(12)
                .on_press_maybe((!self.busy()).then_some(Message::Start)),
        ]
        .spacing(14)
        .into()
    }

    fn view_progress(&self) -> Element<'_, Message> {
        let w = &self.w;
        let running = w.outcome == Some(RunOutcome::Running);
        let mut col = column![w.panel.view()].spacing(10).height(Fill);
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
            col = col.push(text(format!("Skipped mods:\n{}", lines.join("\n"))).style(text::warning));
            col = col.push(text("They are not in the instance. Install them by hand, or re-run once Nexus serves them.").size(13));
        }
        let mut buttons = row![].spacing(8);
        if running {
            let cancelling = self.job.as_ref().is_some_and(|j| j.cancelled());
            buttons = buttons.push(
                button("Cancel")
                    .style(button::danger)
                    .on_press_maybe((!cancelling).then_some(Message::CancelOperation)),
            );
        } else {
            if w.outcome == Some(RunOutcome::Succeeded) {
                buttons = buttons
                    .push(button("Launch Mod Organizer").on_press_maybe(w.launch_settles.is_none().then_some(Message::LaunchMo2)))
                    .push(button("Open folder").style(button::secondary).on_press(Message::OpenFolder));
            }
            buttons = buttons.push(button("Back to start").style(button::secondary).on_press(Message::ResetHome));
        }
        col.push(buttons).into()
    }

    fn view_manage(&self) -> Element<'_, Message> {
        let m = &self.m;
        let busy = self.busy();
        let idle = |msg: Message| (!busy).then_some(msg);
        let selected_recent = m.recents.iter().find(|r| Some(Path::new(&r.path)) == m.instance.as_deref()).cloned();
        let mut col = column![
            button("<- Back to start").style(button::secondary).on_press_maybe(idle(Message::ResetHome)),
            row![
                text("Recent:"),
                pick_list(m.recents.as_slice(), selected_recent, Message::ManageRecent)
                    .placeholder("(choose a recent instance)")
                    .width(Fill),
            ]
            .spacing(8)
            .align_y(iced::Center),
            row![
                text_input("path to an existing c2mo2 instance", &m.path)
                    .on_input(Message::ManagePath)
                    .on_submit(Message::ManageLoad),
                button("Browse...")
                    .style(button::secondary)
                    .on_press_maybe(idle(Message::Browse(PickTarget::Manage))),
                button("Load").on_press_maybe((!busy && !m.loading).then_some(Message::ManageLoad)),
            ]
            .spacing(8),
        ]
        .spacing(8);
        if !m.status.is_empty() {
            col = col.push(text(m.status.as_str()));
        }
        let Some(s) = &m.summary else {
            if m.ran {
                col = col.push(m.panel.view());
            }
            return col.into();
        };

        if !s.layers.iter().any(|l| l.is_base) {
            col = col.push(
                container(
                    column![
                        text("No collection in this instance").size(16),
                        text("This instance has no collection. Set one up here to reuse its downloads."),
                        button("Set up a collection here...").on_press_maybe(idle(Message::SetupHere)),
                    ]
                    .spacing(6),
                )
                .padding(10)
                .width(Fill)
                .style(container::bordered_box),
            );
        }

        let mut info = format!(
            "{} -- {}, MO2 {}, {} user mod(s)",
            s.out.display(),
            if s.game_name.is_empty() { &s.game_domain } else { &s.game_name },
            if s.mo2_version.is_empty() { "?" } else { &s.mo2_version },
            s.user_mod_count
        );
        if s.downloads_dir != s.out.join("downloads") {
            info.push_str(&format!("\nDownloads: {}", s.downloads_dir.display()));
        }
        for l in s.layers.iter().filter(|l| !l.skipped.is_empty()) {
            info.push_str(&format!("\n{}: {} mod(s) skipped by the last run", l.name, l.skipped.len()));
        }

        let header = row![
            text("Layer").width(Fill),
            text("Installed").width(110),
            text("Latest").width(70),
            text("Mods").width(60),
            text("Update?").width(70),
        ]
        .spacing(8)
        .padding([0, 10]);
        let mut table = Column::new().spacing(2).push(header).push(rule::horizontal(1));
        for (i, l) in s.layers.iter().enumerate() {
            let installed = format!("{}{}", l.revision, if l.is_base { " (base)" } else { "" });
            let latest = l.latest_revision_number.map_or("?".into(), |v| v.to_string());
            let cells = row![
                text(format!("{} ({})", l.name, l.slug)).width(Fill),
                text(installed).width(110),
                text(latest).width(70),
                text(l.mod_count.to_string()).width(60),
                text(if l.update_available { "yes" } else { "" }).width(70),
            ]
            .spacing(8);
            let style = if m.selected == Some(i) { button::primary } else { button::text };
            table = table.push(button(cells).style(style).width(Fill).on_press(Message::SelectLayer(i)));
        }

        let actions = row![
            button("Add collection...").on_press_maybe(idle(Message::ShowAdd(!m.add_open))),
            button("Remove selected layer")
                .style(button::secondary)
                .on_press_maybe(idle(Message::RemoveLayer)),
            button("Update selected layer to latest")
                .style(button::secondary)
                .on_press_maybe(idle(Message::UpdateLayer)),
            button("Install more tools...")
                .style(button::secondary)
                .on_press_maybe(idle(Message::ShowTools(!m.tools_open))),
            button("Export to Wabbajack")
                .style(button::secondary)
                .on_press_maybe(idle(Message::ExportWabbajack)),
            button("Remove instance...").style(button::danger).on_press_maybe(idle(Message::RemoveInstance)),
            button("Cancel")
                .style(button::secondary)
                .on_press_maybe(busy.then_some(Message::CancelOperation)),
        ]
        .spacing(6)
        .wrap();

        let mut inner = column![text(info), table, actions].spacing(8);
        if m.add_open {
            inner = inner.push(
                container(
                    column![
                        text("Collection URL (an add-on that assumes the base is installed):"),
                        row![
                            text_input("https://www.nexusmods.com/games/.../collections/...", &m.add_url)
                                .on_input(Message::AddUrl)
                                .on_submit(Message::AddConfirm),
                            button("Add").on_press_maybe((!m.add_url.trim().is_empty() && !busy).then_some(Message::AddConfirm)),
                            button("Cancel").style(button::secondary).on_press(Message::ShowAdd(false)),
                        ]
                        .spacing(8),
                    ]
                    .spacing(6),
                )
                .padding(10)
                .style(container::bordered_box),
            );
        }
        if m.tools_open {
            let mut list = Column::new().spacing(4);
            for (group, entries) in &m.tool_groups {
                list = list.push(text(capitalize(group)).size(15));
                for t in entries {
                    let checked = m.tools_checked.get(&t.id).copied().unwrap_or(false);
                    let cb = checkbox(checked).label(format!("{} ({})", t.name, t.status));
                    let id = t.id.clone();
                    list = list.push(if t.disabled || t.status == "installed" {
                        cb
                    } else {
                        cb.on_toggle(move |on| Message::ManageTool(id.clone(), on))
                    });
                }
            }
            inner = inner.push(
                container(
                    column![
                        scrollable(list).height(220),
                        row![
                            button("Install").on_press_maybe((!busy).then_some(Message::ToolsConfirm)),
                            button("Cancel").style(button::secondary).on_press(Message::ShowTools(false)),
                        ]
                        .spacing(8),
                    ]
                    .spacing(8),
                )
                .padding(10)
                .style(container::bordered_box),
            );
        }
        if m.ran {
            inner = inner.push(container(m.panel.view()).height(Fill));
        }
        col.push(inner.height(Fill)).height(Fill).into()
    }
}

fn section<'a>(title: &'static str, body: Column<'a, Message>) -> iced::widget::Container<'a, Message> {
    container(column![text(title).size(16), body].spacing(6))
        .padding(10)
        .width(Fill)
        .style(container::bordered_box)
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
