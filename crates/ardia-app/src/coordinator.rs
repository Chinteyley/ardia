use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};

use ardia_engine::{
    AutofillPromptAction, BrowserEngine, CastRoute, DownloadCommand, EngineBackend,
    EngineProfileId, EngineTabId, EngineWindowId, NativeView, NativeWindow, PasswordPromptAction,
    PermissionResult, Rect, Services,
};
use ardia_state::actions::{Action, ActionError, Outcome, PageUpdate};
use ardia_state::tabs::FindState;
use ardia_state::windows::WindowKind;
use ardia_state::{BrowserStore, Interest, ProfileId, TabId, Topics, Update, WindowId};
use ardia_theme::IconTheme;
use ardia_ui::host_data::{
    CastPanel, ExtensionItem, ExtensionList, ExtensionPopupView, HostSignal, ImportProgress,
    SyncStatus,
};
use ardia_ui::{HostTabView, UiHost, UtilityWindowKind};
use gpui::AnyWindowHandle;
use parking_lot::Mutex;

use crate::events_pump::EngineFeed;
use crate::links::{
    AppLinkAction, Batch, LinkPlan, admit_incoming_url, app_link_action, plan_link,
};
use crate::main_thread::MainThread;
use crate::maps::{BiMap, ProfileMap, ProfileOwner};
use crate::prompts::{PromptBook, RequestKind};

pub type LocalTask = Pin<Box<dyn Future<Output = ()>>>;
pub type Spawner = Box<dyn Fn(LocalTask)>;
pub type Waker = Arc<dyn Fn() + Send + Sync>;
pub type Job = Box<dyn FnOnce(&AppCoordinator) + Send>;

const MAX_PUMP_ROUNDS: usize = 16;

pub const PAGE_DRAW_STATE_SCRIPT: &str = r#"post("result", JSON.stringify([innerWidth * devicePixelRatio, innerHeight * devicePixelRatio, !!document.fullscreenElement]))"#;

#[derive(Clone, Debug, PartialEq)]
pub struct CoordinatorConfig {
    pub hosts_native_windows: bool,
    pub background: bool,
    pub onboarding: bool,
    pub default_frame: Rect,
    pub data_dir: Option<std::path::PathBuf>,
    pub scratch: bool,
    pub favicon_dir: Option<PathBuf>,
    pub delays_new_tab_pages: bool,
    pub reads_config_at_launch: bool,
    pub dev_build: bool,
    pub force_release_notes: bool,
    pub release_notes_launch: Option<ardia_state::ntp_extras::InspectedReleaseNotes>,
    pub release_notes_page: Option<String>,
    pub app_version: Option<String>,
}

impl Default for CoordinatorConfig {
    fn default() -> Self {
        Self {
            hosts_native_windows: false,
            background: false,
            onboarding: false,
            default_frame: Rect::new(0.0, 0.0, 1360.0, 860.0),
            data_dir: None,
            scratch: false,
            favicon_dir: None,
            delays_new_tab_pages: false,
            reads_config_at_launch: false,
            dev_build: crate::cli::is_dev_build(),
            force_release_notes: false,
            release_notes_launch: None,
            release_notes_page: None,
            app_version: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct QuitAttempt {
    pub id: u64,
    pub from_system: bool,
    pub downloads_confirmed: bool,
    pub handed_to_engine: bool,
    pub update_hold_until: Option<std::time::Instant>,
}

#[derive(Clone, Debug)]
struct DownloadQuitHold {
    chosen: bool,
    asked: Option<ardia_engine::EngineEvent>,
    until: std::time::Instant,
}

static QUIT_ATTEMPTS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostedWindow {
    pub window: usize,
    pub view: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ShellEffect {
    OpenBrowserWindow {
        window: WindowId,
        kind: WindowKind,
        host: Option<HostedWindow>,
    },
    CloseWindow {
        window: WindowId,
    },
    FocusWindow {
        window: WindowId,
    },
    OpenUtility(UtilityWindowKind),
    UtilityCommand {
        kind: UtilityWindowKind,
        command: String,
    },
    OpenSettings(Option<ardia_ui::settings::SettingsDestination>),
    OpenPluginSettings(String),
    ConfirmCloseWithDownloads {
        window: Option<WindowId>,
        request: u64,
        count: u32,
        quitting: bool,
    },
    ConfirmQuitWithDownloads {
        count: u32,
        attempt: u64,
    },
    InstallMenu,
    Copy(String),
    Quit,
    SyntheticInput {
        window: WindowId,
        steps: Vec<crate::synthetic_input::Step>,
    },
    RunCommand {
        window: WindowId,
        window_number: Option<isize>,
        command: String,
        mouse_flags: Option<u64>,
    },
    AskControlPeer {
        question: crate::control_doorbell::Question,
        window: Option<WindowId>,
    },
    DismissControlPeer {
        ask: u64,
    },
    Confirm(crate::webkit::tabs::ConfirmRequest),
    SystemContrast(bool),
    ScreenLocked,
    ToggleKeepOnTop {
        window: WindowId,
    },
    ShowAbout,
    MinimizeAll,
    ArrangeInFront,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presentation {
    Activate,
    ShowInactive,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PumpReport {
    pub events: usize,
    pub jobs: usize,
    pub rounds: usize,
    pub refresh: Vec<WindowId>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Applied {
    pub muted: bool,
    pub zoom: f64,
    pub pinned: bool,
    pub asleep: bool,
    pub contents_background: Option<ardia_engine::Rgba>,
}

impl Default for Applied {
    fn default() -> Self {
        Self {
            muted: false,
            zoom: 1.0,
            pinned: false,
            asleep: false,
            contents_background: None,
        }
    }
}

#[derive(Default)]
pub struct Bridge {
    pub windows: BiMap<WindowId, EngineWindowId>,
    pub tabs: BiMap<TabId, EngineTabId>,
    pub tab_homes: HashMap<TabId, WindowId>,
    pub tab_profiles: HashMap<TabId, EngineProfileId>,
    pub tab_engine_profiles: HashMap<TabId, (EngineProfileId, Option<u64>)>,
    pub profiles: ProfileMap,
    pub profile_keys: HashMap<ProfileId, String>,
    pub profile_paths: HashMap<ProfileId, String>,
    pub profile_waits: HashMap<ProfileId, u64>,
    pub next_profile_wait: u64,
    pub profile_generations: HashMap<ProfileId, u64>,
    pub stale_profile_recoveries: HashMap<ProfileId, u32>,
    pub recovering_stale_folders: HashSet<String>,
    pub profile_failures: HashMap<ProfileId, u32>,
    pub pending_restores: HashMap<TabId, u64>,
    pub next_restore: u64,
    pub hard_reload_on_bind: HashSet<TabId>,
    pub launch_cards: HashSet<TabId>,
    pub placeholders: HashMap<WindowId, TabId>,
    pub(crate) pending_links:
        HashMap<EngineTabId, crate::counted::Counted<crate::events_pump::PendingLink>>,
    pub(crate) stray_rewrites: HashMap<EngineTabId, crate::new_tab_links::StrayRewrite>,
    pub(crate) link_notes: HashMap<EngineTabId, crate::link_clicks::LinkNotes>,
    pub(crate) link_clicks: HashMap<EngineTabId, bool>,
    pub(crate) link_waits: HashSet<EngineTabId>,
    pub(crate) link_peeks: HashMap<TabId, std::time::Instant>,
    pub(crate) unbound_commits: crate::control_events::UnboundCommits,
    pub(crate) page_notes: crate::page_notifications::Book,
    pub shown: HashMap<WindowId, Vec<TabId>>,
    pub offscreen: crate::control_ops::offscreen::Offscreen,
    pub hidden: crate::hidden_windows::HiddenWindows,
    pub confirm_hold: Option<Vec<futures::channel::oneshot::Sender<bool>>>,
    pub control_wait_cap: Option<std::time::Duration>,
    pub engine_active: HashMap<WindowId, EngineTabId>,
    pub strip_follow: crate::strip_follow::StripFollow,
    pub window_profiles: HashMap<WindowId, ProfileId>,
    pub applied: HashMap<TabId, Applied>,
    pub icon_themes: HashMap<TabId, IconTheme>,
    pub icon_urls: HashMap<TabId, String>,
    pub favicon_pages: HashMap<TabId, String>,
    pub icons: crate::favicons::IconCache,
    pub backdrops: crate::backdrop::BackdropCache,
    pub readers: crate::reader::ReaderBook,
    pub open_when_done: HashSet<String>,
    pub history_loaded: HashSet<ProfileId>,
    pub downloads_watched: HashSet<String>,
    pub(crate) downloads_relist_pending: HashMap<String, crate::counted::Counted<()>>,
    pub bookmark_sync: crate::bookmark_engine::BookmarkSync,
    pub sync_engine: Option<Arc<crate::sync_engine::SyncEngine>>,
    pub sync_init: crate::sync_engine::ui_bridge::SyncInit,
    pub shared_folders: Option<Arc<crate::shared_folders::SharedFolders>>,
    pub(crate) page_icons: HashMap<String, Option<crate::page_icons::PageIcon>>,
    pub page_icon_queue: HashMap<ProfileId, Vec<String>>,
    pub file_icons: crate::library_actions::FileIcons,
    pub page_overlays: crate::page_overlays::PageOverlayBook,
    pub settings_data: crate::settings_data::SettingsData,
    pub settings_services: crate::settings_services::SettingsServices,
    pub program_control: crate::program_control::ProgramControlBook,
    pub control_gate: Arc<crate::control_doorbell::ControlGate>,
    pub prompts: PromptBook,
    pub site: crate::site::SiteBook,
    pub translate: crate::translate::TranslateBook,
    pub blocker: crate::content_blocker::BlockerBook,
    pub devtools_open: HashSet<TabId>,
    pub closing_windows: HashMap<EngineWindowId, crate::counted::Token>,
    pub closing_tabs: HashSet<EngineTabId>,
    pub leave_confirmed: HashSet<EngineTabId>,
    pub asking_to_leave: HashSet<EngineTabId>,
    pub closing_rows: HashSet<TabId>,
    pub strays: HashMap<WindowId, EngineTabId>,
    pub gpui: HashMap<WindowId, AnyWindowHandle>,
    pub gpui_requested: HashSet<WindowId>,
    pub cast_routes: Vec<CastRoute>,
    pub extension_lists: HashMap<ProfileId, Vec<(ExtensionItem, bool)>>,
    pub password_app_asks: crate::password_app_pairing::Asks,
    pub(crate) extension_loads: HashMap<ProfileId, crate::extensions::ExtensionLoad>,
    pub extension_watched: HashSet<ProfileId>,
    pub(crate) extension_install_notices: crate::extensions::ExtensionInstallNotices,
    pub(crate) crx_installs: Arc<AtomicUsize>,
    pub action_states: HashMap<TabId, ardia_engine::ExtensionActionStates>,
    pub action_refresh_at: Option<std::time::Instant>,
    pub action_refresh_pending: bool,
    pub action_refresh_gen: u64,
    pub toolbar_snapshots: HashMap<WindowId, (Option<TabId>, ExtensionList)>,
    pub snapshots_pending: HashSet<WindowId>,
    pub popups: HashMap<WindowId, crate::extensions::PopupEntry>,
    pub popup_tabs: HashMap<EngineTabId, WindowId>,
    pub engine_made_unshown: HashSet<WindowId>,
    pub side_panels: HashMap<WindowId, crate::extensions::SidePanelEntry>,
    pub pin_dialogs: HashSet<WindowId>,
    pub media_access: HashMap<TabId, ardia_engine::MediaAccess>,
    pub media: crate::media::MediaState,
    pub share: crate::screen_share::ShareState,
    pub unlocked: crate::import_run::UnlockedKeys,
    pub scrolled_down: HashSet<TabId>,
    pub back_to_new_tab: HashSet<TabId>,
    pub new_tab_shown: HashMap<TabId, (String, String, Option<String>)>,
    pub new_tab_pages: crate::new_tab_pages::NewTabPages,
    pub import: Option<ImportProgress>,
    pub import_runs: u64,
    pub import_groups_made: usize,
    pub import_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    pub import_browsers: Option<Vec<ardia_ui::host_data::ImportBrowser>>,
    pub sync_status: SyncStatus,
    pub sync_refreshing: bool,
    pub sync_refresh_queued: bool,
    pub sync_folder_probe: crate::sync_status::FolderProbe,
    pub cast_screens: HashSet<i32>,
    pub imported_folders: Option<crate::bookmark_merge::ImportedFolders>,
    pub window_failures: HashMap<WindowId, u32>,
    pub unattached: HashMap<WindowId, (u64, ardia_engine::Rect)>,
    pub menu_signature: Option<u64>,
    pub replace_notes: HashMap<TabId, ardia_ui::host::ReplaceNote>,
    pub pin_handoffs: crate::pin_handoff::Handoffs,
    pub tab_pictures: crate::tab_pictures::TabPictures,
    pub webkit: crate::webkit::tabs::WebKitBook,
    pub lifecycle: crate::tab_lifecycle::LifecycleBook,
    pub typed_redirects: crate::typed_redirects::TypedRedirectWatch,
}

pub(crate) struct EngineSide {
    pub(crate) engine: Arc<dyn BrowserEngine>,
    pub(crate) hosted: HashMap<EngineWindowId, (NativeWindow, NativeView)>,
    pub(crate) views: HashMap<EngineTabId, NativeView>,
    pub(crate) devtools: HashMap<EngineTabId, NativeView>,
    spawner: Option<Spawner>,
    parked: Vec<LocalTask>,
}

#[cfg(target_os = "macos")]
impl Drop for EngineSide {
    fn drop(&mut self) {
        for (_, view) in self.hosted.values() {
            crate::hidden_pages::mac::forget_host(view.handle().as_ptr());
        }
    }
}

pub const PLUGIN_START_MS: &str = "plugin_start_ms";

const UPDATE_HOLD_CHECK: std::time::Duration = std::time::Duration::from_millis(100);

pub const QUITS_HELD_FOR_REJECTED_UPDATE: &str = "quits_held_for_rejected_update";
pub const QUIT_HOLDS_FOR_UPDATES_TIMED_OUT: &str = "quit_holds_for_rejected_update_timed_out";

pub struct AppCoordinator {
    me: Weak<AppCoordinator>,
    pub(crate) store: Arc<BrowserStore>,
    backend: EngineBackend,
    pub(crate) config: CoordinatorConfig,
    side: MainThread<RefCell<EngineSide>>,
    pub(crate) bridge: ardia_profile::strict::Mutex<Bridge>,
    effects: Mutex<Vec<ShellEffect>>,
    jobs: Mutex<VecDeque<Job>>,
    pub(crate) feed: Arc<EngineFeed>,
    waker: Mutex<Option<Waker>>,
    touched: Mutex<HashSet<WindowId>>,
    dirty: AtomicBool,
    pub(crate) windows_waiting_to_show: AtomicBool,
    launch_tail: Mutex<Vec<crate::counted::Counted<Job>>>,
    pub(crate) shows_windows_before_tabs: AtomicBool,
    pub(crate) first_window_tabs_shown: AtomicBool,
    pub(crate) shutting_down: Arc<AtomicBool>,
    pub(crate) quit_attempt: Mutex<Option<QuitAttempt>>,
    download_quit_holds: Mutex<HashMap<u64, DownloadQuitHold>>,
    pub(crate) system_quit: Mutex<crate::system_quit::SystemQuit>,
    quit_cancels_applied: AtomicU64,
    pub(crate) events_ahead: Mutex<VecDeque<ardia_engine::EngineEvent>>,
    pub(crate) started: AtomicBool,
    pub(crate) launch_actions_ran: AtomicBool,
    pub(crate) launch_window_up: AtomicBool,
    pub(crate) launch_config_pending: AtomicBool,
    release_notes_launch:
        Mutex<Option<crate::counted::Counted<ardia_state::ntp_extras::InspectedReleaseNotes>>>,
    release_notes_rollback: Mutex<Option<crate::app_commands::PendingReleaseNotesRollback>>,
    release_notes_io_pending: std::sync::atomic::AtomicUsize,
    standalone_release_notes_rollback: AtomicBool,
    pending_urls: Mutex<Vec<crate::counted::Counted<(String, Batch)>>>,
    link_batches: Mutex<crate::links::LinkBatches>,
    next_link_batch: std::sync::atomic::AtomicU64,
    platform_focus: Mutex<Option<WindowId>>,
    key_utility: Mutex<Option<UtilityWindowKind>>,
    #[cfg(target_os = "macos")]
    settings_window: Mutex<Option<(gpui::WindowId, isize)>>,
    store_subscription: Mutex<Option<ardia_state::Subscription>>,
    pub(crate) signal: HostSignal,
    pub(crate) icon_disk: Option<crate::favicons::DiskCache>,
    pub(crate) plugins: Mutex<Option<Arc<crate::plugins::PluginService>>>,
    pub(crate) file_arms: Arc<crate::file_arms::FileArms>,
}

impl std::fmt::Debug for AppCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bridge = self.bridge.lock();
        f.debug_struct("AppCoordinator")
            .field("backend", &self.backend)
            .field("windows", &bridge.windows.len())
            .field("tabs", &bridge.tabs.len())
            .finish()
    }
}

fn noop_poll(task: &mut LocalTask) -> Poll<()> {
    let waker = futures::task::noop_waker();
    let mut context = Context::from_waker(&waker);
    task.as_mut().poll(&mut context)
}

fn launch_cards(state: &ardia_state::BrowserState) -> HashSet<TabId> {
    state
        .window_order
        .iter()
        .filter_map(|window| state.active_tab(window.as_str()))
        .map(|tab| tab.id.clone())
        .collect()
}

impl AppCoordinator {
    pub fn new(
        store: Arc<BrowserStore>,
        engine: Arc<dyn BrowserEngine>,
        config: CoordinatorConfig,
    ) -> Arc<Self> {
        crate::counted::carry_consent_with_updates(&store);
        let shutting_down = Arc::new(AtomicBool::new(false));
        let feed = EngineFeed::attach(engine.as_ref(), store.clone(), shutting_down.clone());
        let backend = engine.backend();
        let reads_config_at_launch = config.reads_config_at_launch;
        let release_notes_launch = config
            .release_notes_launch
            .clone()
            .map(crate::counted::Counted::new);
        let coordinator = Arc::new_cyclic(|me: &Weak<AppCoordinator>| AppCoordinator {
            icon_disk: config.favicon_dir.clone().and_then(|dir| {
                let me = me.clone();
                crate::favicons::DiskCache::start(dir, move |result| {
                    if let Some(coordinator) = me.upgrade() {
                        coordinator.post(move |coordinator| coordinator.disk_icon_result(result));
                    }
                })
            }),
            me: me.clone(),
            store,
            backend,
            config,
            side: MainThread::new(RefCell::new(EngineSide {
                engine,
                hosted: HashMap::new(),
                views: HashMap::new(),
                devtools: HashMap::new(),
                spawner: None,
                parked: Vec::new(),
            })),
            bridge: ardia_profile::strict::Mutex::new(Bridge::default()),
            effects: Mutex::new(Vec::new()),
            jobs: Mutex::new(VecDeque::new()),
            feed,
            waker: Mutex::new(None),
            touched: Mutex::new(HashSet::new()),
            dirty: AtomicBool::new(true),
            windows_waiting_to_show: AtomicBool::new(false),
            launch_tail: Mutex::new(Vec::new()),
            shows_windows_before_tabs: AtomicBool::new(false),
            first_window_tabs_shown: AtomicBool::new(false),
            shutting_down,
            quit_attempt: Mutex::new(None),
            download_quit_holds: Mutex::new(HashMap::new()),
            system_quit: Mutex::new(crate::system_quit::SystemQuit::default()),
            quit_cancels_applied: AtomicU64::new(0),
            events_ahead: Mutex::new(VecDeque::new()),
            started: AtomicBool::new(false),
            launch_actions_ran: AtomicBool::new(false),
            launch_window_up: AtomicBool::new(false),
            launch_config_pending: AtomicBool::new(reads_config_at_launch),
            release_notes_launch: Mutex::new(release_notes_launch),
            release_notes_rollback: Mutex::new(None),
            release_notes_io_pending: std::sync::atomic::AtomicUsize::new(0),
            standalone_release_notes_rollback: AtomicBool::new(false),
            pending_urls: Mutex::new(Vec::new()),
            link_batches: Mutex::new(crate::links::LinkBatches::default()),
            next_link_batch: std::sync::atomic::AtomicU64::new(1),
            platform_focus: Mutex::new(None),
            key_utility: Mutex::new(None),
            #[cfg(target_os = "macos")]
            settings_window: Mutex::new(None),
            store_subscription: Mutex::new(None),
            signal: HostSignal::new(),
            plugins: Mutex::new(None),
            file_arms: Arc::default(),
        });
        coordinator.bridge.lock().launch_cards = launch_cards(&coordinator.store.snapshot());
        coordinator.watch_control_writes();
        let weak = Arc::downgrade(&coordinator);
        let subscription =
            coordinator
                .store
                .subscribe(Interest::Topics(Topics::ALL), move |update| {
                    if let Some(coordinator) = weak.upgrade() {
                        coordinator.note_store_update(update);
                    }
                });
        *coordinator.store_subscription.lock() = Some(subscription);
        let weak = Arc::downgrade(&coordinator);
        coordinator.feed.on_ready(move || {
            if let Some(coordinator) = weak.upgrade() {
                coordinator.wake();
            }
        });
        coordinator
    }

    pub fn weak(&self) -> Weak<AppCoordinator> {
        self.me.clone()
    }

    pub fn store(&self) -> &Arc<BrowserStore> {
        &self.store
    }

    pub fn backend(&self) -> EngineBackend {
        self.backend
    }

    pub fn hands_out_page_views(&self) -> bool {
        matches!(
            self.backend,
            EngineBackend::Mac | EngineBackend::Windows | EngineBackend::Linux
        )
    }

    pub fn config(&self) -> &CoordinatorConfig {
        &self.config
    }

    pub(crate) fn note_release_notes_launch(
        &self,
        plan: ardia_state::ntp_extras::InspectedReleaseNotes,
    ) {
        *self.release_notes_launch.lock() = Some(crate::counted::Counted::new(plan));
    }

    pub(crate) fn take_release_notes_launch(
        &self,
    ) -> Option<crate::counted::Counted<ardia_state::ntp_extras::InspectedReleaseNotes>> {
        self.release_notes_launch.lock().take()
    }

    pub(crate) fn arm_release_notes_rollback(
        &self,
        entry: crate::app_commands::PendingReleaseNotesRollback,
    ) {
        *self.release_notes_rollback.lock() = Some(entry);
    }

    pub(crate) fn arm_release_notes_rollback_if_empty(
        &self,
        entry: crate::app_commands::PendingReleaseNotesRollback,
    ) {
        let mut slot = self.release_notes_rollback.lock();
        if slot.is_none() {
            *slot = Some(entry);
        }
    }

    pub(crate) fn has_release_notes_rollback(&self) -> bool {
        self.release_notes_rollback.lock().is_some()
    }

    fn peek_release_notes_rollback(
        &self,
    ) -> Option<(
        ardia_state::ntp_extras::ReleaseNotesDoc,
        Option<ardia_state::ntp_extras::ReleaseNotesDoc>,
    )> {
        self.release_notes_rollback
            .lock()
            .as_ref()
            .map(|entry| (entry.written.clone(), entry.previous.clone()))
    }

    pub(crate) fn clear_release_notes_rollback(&self) {
        *self.release_notes_rollback.lock() = None;
    }

    pub fn rollback_pending_release_notes(&self) -> bool {
        let Some(dir) = self.config.data_dir.as_deref() else {
            return true;
        };
        ardia_state::ntp_extras::rollback_release_notes_with(
            &ardia_state::DataDir::new(dir),
            || self.peek_release_notes_rollback(),
            || self.clear_release_notes_rollback(),
        )
    }

    pub(crate) fn claim_standalone_release_notes_rollback(&self) -> bool {
        !self
            .standalone_release_notes_rollback
            .swap(true, Ordering::AcqRel)
    }

    pub(crate) fn release_standalone_release_notes_rollback(&self) {
        self.standalone_release_notes_rollback
            .store(false, Ordering::Release);
    }

    pub(crate) fn begin_release_notes_io(&self) {
        self.release_notes_io_pending.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn end_release_notes_io(&self) {
        self.release_notes_io_pending.fetch_sub(1, Ordering::AcqRel);
    }

    #[cfg(test)]
    pub(crate) fn release_notes_io_pending(&self) -> usize {
        self.release_notes_io_pending.load(Ordering::Acquire)
    }

    pub fn engine(&self) -> Option<Arc<dyn BrowserEngine>> {
        self.side.get().map(|side| side.borrow().engine.clone())
    }

    pub(crate) fn side(&self) -> Option<&RefCell<EngineSide>> {
        self.side.get()
    }

    pub fn on_main_thread(&self) -> bool {
        self.side.is_owner()
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    pub fn set_clock(&self, reading: impl Fn() -> std::time::Instant + Send + Sync + 'static) {
        self.feed.clock.set(reading);
    }

    pub(crate) fn clock(&self) -> crate::clock::Clock {
        self.feed.clock.clone()
    }

    pub(crate) fn clock_now(&self) -> std::time::Instant {
        self.feed.clock.now()
    }

    fn flush_frames_of(&self, tabs: &[TabId]) {
        if tabs.is_empty() {
            return;
        }
        let state = self.store.snapshot();
        let mut windows: Vec<&WindowId> = tabs
            .iter()
            .filter_map(|tab| state.tab(tab.as_str()).map(|t| &t.window_id))
            .collect();
        windows.sort_unstable();
        windows.dedup();
        for window in windows {
            if crate::window_frames::flush(window) {
                ardia_telemetry::counts::count("window_frames_flushed_on_tab_close");
            }
        }
    }

    pub fn hold_for_quit(&self) {
        crate::window_frames::flush_all();
        if !self.shutting_down.swap(true, Ordering::AcqRel) {
            crate::control_events::emit_quitting();
        }
        crate::webkit::page::capture_history();
    }

    pub fn begin_shutdown(&self) -> bool {
        self.begin_shutdown_within(crate::sync_engine::QUIT_WAIT)
    }

    pub fn begin_shutdown_within(&self, sync_wait: std::time::Duration) -> bool {
        self.hold_for_quit();
        self.finish_shutdown_by(std::time::Instant::now() + sync_wait)
    }

    pub fn finish_shutdown_by(&self, deadline: std::time::Instant) -> bool {
        let sync_settled = self.stop_sync_by(deadline);
        self.stop_extras();
        sync_settled.succeeded
    }

    pub fn stop_sync_by(&self, deadline: std::time::Instant) -> ardia_state::settled::Settled {
        crate::sync_engine::ui_bridge::shutdown_by(self, deadline)
    }

    pub fn stop_extras(&self) {
        crate::config_theme::stop();
        let plugins = self.plugins.lock().take();
        if let Some(plugins) = plugins {
            plugins.stop_all();
        }
    }

    pub fn start_plugins(self: &Arc<Self>, data_dir: &std::path::Path, scratch: bool) {
        let started = std::time::Instant::now();
        let service = crate::plugins::start(self, data_dir, scratch);
        ardia_telemetry::counts::add(
            PLUGIN_START_MS,
            started.elapsed().as_millis().min(u128::from(u32::MAX)) as u64,
        );
        let config_dir = service.folders().config_dir.clone();
        *self.plugins.lock() = Some(service);
        crate::config_problems::start(self);
        crate::config_theme::start(self, config_dir);
    }

    pub fn start_plugins_async(self: &Arc<Self>, data_dir: &std::path::Path, scratch: bool) {
        let started = std::time::Instant::now();
        let service = crate::plugins::create(self, data_dir, scratch);
        service.begin_async_start();
        let config_dir = service.folders().config_dir.clone();
        *self.plugins.lock() = Some(service.clone());
        crate::config_problems::start(self);
        crate::config_theme::start(self, config_dir);
        let bg_service = service.clone();
        let bg_dir = data_dir.to_path_buf();
        if crate::counted::thread_under("plugins-start", crate::counted::token(), move || {
            crate::plugins::finish_start(&bg_service, &bg_dir);
            ardia_telemetry::counts::add(
                PLUGIN_START_MS,
                started.elapsed().as_millis().min(u128::from(u32::MAX)) as u64,
            );
        })
        .is_err()
        {
            log::warn!("couldn't start plugins in the background; starting synchronously");
            crate::plugins::finish_start(&service, data_dir);
            ardia_telemetry::counts::add(
                PLUGIN_START_MS,
                started.elapsed().as_millis().min(u128::from(u32::MAX)) as u64,
            );
        }
    }

    pub fn plugin_service(&self) -> Option<Arc<crate::plugins::PluginService>> {
        self.plugins.lock().clone()
    }

    pub(crate) fn plugins_discovering(&self) -> bool {
        self.plugin_service()
            .is_some_and(|service| service.is_discovering())
    }

    pub fn set_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        *self.waker.lock() = Some(Arc::new(waker));
        self.wake();
    }

    pub fn wake(&self) {
        let waker = self.waker.lock().clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    pub fn attach_spawner(&self, spawner: impl Fn(LocalTask) + 'static) {
        let Some(side) = self.side.get() else {
            log::error!("the spawner must be attached on the main thread");
            return;
        };
        let parked = {
            let mut side = side.borrow_mut();
            side.spawner = Some(Box::new(spawner));
            std::mem::take(&mut side.parked)
        };
        let side = side.borrow();
        if let Some(spawner) = side.spawner.as_ref() {
            for task in parked {
                spawner(task);
            }
        }
    }

    pub(crate) fn has_spawner(&self) -> bool {
        self.side
            .get()
            .is_some_and(|side| side.borrow().spawner.is_some())
    }

    pub(crate) fn spawn(&self, task: impl Future<Output = ()> + 'static) {
        self.spawn_under(crate::counted::token(), task);
    }

    pub(crate) fn spawn_uncounted(&self, task: impl Future<Output = ()> + 'static) {
        let Some(side) = self.side.get() else {
            log::error!("async engine work was started off the main thread and dropped");
            return;
        };
        let mut task: LocalTask = Box::pin(task);
        {
            let side = side.borrow();
            if let Some(spawner) = side.spawner.as_ref() {
                spawner(task);
                return;
            }
        }
        if noop_poll(&mut task).is_pending() {
            side.borrow_mut().parked.push(task);
        }
    }

    pub fn poll_parked(&self) -> usize {
        let Some(side) = self.side.get() else {
            return 0;
        };
        let parked = std::mem::take(&mut side.borrow_mut().parked);
        let mut still = Vec::new();
        for mut task in parked {
            if noop_poll(&mut task).is_pending() {
                still.push(task);
            }
        }
        let left = still.len();
        side.borrow_mut().parked.extend(still);
        left
    }

    pub fn post(&self, job: impl FnOnce(&AppCoordinator) + Send + 'static) {
        self.post_under(crate::counted::token(), job);
    }

    pub fn queued_jobs(&self) -> usize {
        self.jobs.lock().len()
    }

    pub(crate) fn post_uncounted(&self, job: impl FnOnce(&AppCoordinator) + Send + 'static) {
        self.jobs.lock().push_back(Box::new(job));
        self.wake();
    }

    pub(crate) fn effect(&self, effect: ShellEffect) {
        self.effects.lock().push(effect);
        self.wake();
    }

    pub fn take_effects(&self) -> Vec<ShellEffect> {
        std::mem::take(&mut *self.effects.lock())
    }

    pub(crate) fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
        self.wake();
    }

    pub(crate) fn touch(&self, window: WindowId) {
        self.touched.lock().insert(window);
    }

    fn note_store_update(&self, update: &Update) {
        for &id in &update.changes.closed_cast_dialogs {
            if self.side.is_owner() {
                self.close_cast_dialog(id);
            } else {
                self.post(move |coordinator| coordinator.close_cast_dialog(id));
            }
        }
        {
            let mut touched = self.touched.lock();
            touched.extend(update.changes.windows.iter().cloned());
            for tab in &update.changes.tabs {
                if let Some(tab) = update.state.tab(tab.as_str()) {
                    touched.insert(tab.window_id.clone());
                }
            }
        }
        let structural = update.changes.topics.intersects(
            Topics::WINDOWS
                | Topics::TABS
                | Topics::SPLITS
                | Topics::PROFILES
                | Topics::FOCUS
                | Topics::CLOSED,
        );
        let page_details = update.changes.page_details_only
            && (Topics::TABS | Topics::LIVE).contains(update.changes.topics);
        if structural && !page_details {
            self.dirty.store(true, Ordering::Release);
        }
        if update.changes.topics.intersects(Topics::SETTINGS) {
            self.post(|coordinator| coordinator.sync_control_server());
            self.post(|coordinator| coordinator.note_lifecycle_settings());
        }
        if update.changes.topics.intersects(Topics::BOOKMARKS)
            && self.bookmarks_need_push(&update.state)
        {
            self.post(|coordinator| coordinator.push_engine_bookmarks());
        }
        if update.changes.topics.intersects(Topics::TABS) {
            self.note_tabs_for_file_arms(&update.state);
        }
        self.wake();
    }

    pub fn queue_urls(&self, urls: impl IntoIterator<Item = String>) {
        let urls: Vec<String> = urls.into_iter().collect();
        let len = urls.len();
        let id = self.new_link_batch();
        self.pending_urls.lock().extend(
            urls.into_iter()
                .enumerate()
                .map(|(index, url)| crate::counted::Counted::new((url, Batch { index, len, id }))),
        );
        self.wake();
    }

    pub(crate) fn new_link_batch(&self) -> u64 {
        self.next_link_batch.fetch_add(1, Ordering::Relaxed)
    }

    fn settle_link(&self, batch: Batch, link: Option<crate::links::SettledLink>) {
        let (due, opened) = self.link_batches.lock().settle(batch, link);
        for link in due {
            link(self, &opened);
        }
    }

    pub fn start(&self) {
        if let Some(engine) = self.engine()
            && engine.is_started()
            && !self.started.swap(true, Ordering::AcqRel)
        {
            if let Err(problem) = engine.ask_before_terminating() {
                ardia_telemetry::counts::count("quit_asks_not_installed");
                log::error!("a quit from the system won't ask first: {problem}");
            }
            self.boot_session();
        }
        self.pump();
    }

    pub(crate) fn boot_session(&self) {
        self.sync_control_server();
        self.prewarm_automation_rules();
        self.recover_download_moves_at_launch();
        self.reclaim_dropped_crx_at_launch();
        self.after_first_windows(|_| crate::app_icon_choice::restore());
        crate::system_probe::prewarm_login_item();
        let launch_consent = crate::counted::token();
        crate::system_probe::prewarm_default_browser_then(move |is_default| {
            if is_default {
                ardia_telemetry::counts::add_for(
                    launch_consent.as_ref(),
                    "launches_as_default_browser",
                    1,
                );
            }
        });
        crate::webkit::content_rules::start(self.config.data_dir.as_deref(), None);
        self.install_webkit_services();
        crate::mouse_shortcuts::install(self.weak());
        crate::scroll_phase::install();
        crate::scroll_zoom::install(self.weak());
        crate::page_window_drag::install(self.weak());
        crate::peek_links::watch_mouse();
        crate::content_blocker::menu_pick::watch_menu_picks(self.weak());
        self.install_page_swipes();
        let state = self.store.snapshot();
        let has_browser = state.windows.values().any(|w| w.kind.has_tabs());
        if !has_browser {
            self.open_last_window_or_new(crate::last_window::LastWindowSource::Launch);
        }
        self.effect(ShellEffect::InstallMenu);
        self.start_live();
        self.start_tab_lifecycle();
        if self.config.onboarding && !self.config.background {
            let fresh = self
                .config
                .data_dir
                .as_deref()
                .and_then(crate::onboarding_doc::read)
                .is_none_or(|record| {
                    !record.completed && record.step.as_deref().is_none_or(|step| step == "intro")
                });
            self.effect(ShellEffect::OpenUtility(if fresh {
                UtilityWindowKind::Intro
            } else {
                UtilityWindowKind::Onboarding
            }));
        }
        self.schedule_release_notes_after_update();
        self.mark_dirty();
    }

    pub(crate) fn after_first_windows(&self, job: impl FnOnce(&AppCoordinator) + Send + 'static) {
        self.launch_tail
            .lock()
            .push(crate::counted::Counted::new(Box::new(job)));
    }

    fn run_launch_tail(&self) {
        let jobs = std::mem::take(&mut *self.launch_tail.lock());
        for job in jobs {
            job.run(|job| job(self));
        }
    }

    pub fn show_windows_before_tabs(&self) {
        self.shows_windows_before_tabs
            .store(true, Ordering::Release);
    }

    pub fn is_started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }

    pub fn pump(&self) -> PumpReport {
        let mut report = PumpReport::default();
        if !self.side.is_owner() {
            return report;
        }
        let mut showing_windows = false;
        for _ in 0..MAX_PUMP_ROUNDS {
            let events = self.feed.take_counted();
            let jobs: Vec<Job> = self.jobs.lock().drain(..).collect();
            let urls: Vec<crate::counted::Counted<(String, Batch)>> =
                if self.is_started() && !self.plugins_discovering() {
                    std::mem::take(&mut *self.pending_urls.lock())
                } else {
                    Vec::new()
                };
            let dirty = self.dirty.swap(false, Ordering::AcqRel);
            if events.is_empty() && jobs.is_empty() && urls.is_empty() && !dirty {
                break;
            }
            report.rounds += 1;
            report.events += events.len();
            report.jobs += jobs.len();
            self.apply_counted_events(events);
            for job in jobs {
                job(self);
            }
            for url in urls {
                url.run(|(url, batch)| self.open_url_at(&url, batch));
            }
            if self.is_started() {
                self.reconcile_showing_windows_first();
            }
            if self.windows_waiting_to_show.swap(false, Ordering::AcqRel) {
                showing_windows = true;
                break;
            }
        }
        if self.is_started() && !showing_windows {
            self.run_launch_tail();
            self.tend_readers();
            self.load_engine_history();
            self.watch_engine_downloads();
            self.load_engine_bookmarks();
            crate::sync_engine::ui_bridge::engine(self);
        }
        let busy = !self.feed.is_idle()
            || !self.jobs.lock().is_empty()
            || self.dirty.load(Ordering::Acquire);
        if busy {
            self.wake();
        }
        report.refresh = self.touched.lock().drain().collect();
        report
    }

    pub(crate) fn dispatch_quietly(&self, action: Action) -> Option<Outcome> {
        let name = action_name(&action);
        let closing = self.pages_closed_by(&action);
        let intent = match &action {
            Action::DeleteProfile { .. } | Action::ShareProfileData { .. } => {
                Intent::of(&action, self)
            }
            _ => Intent::None,
        };
        match self.store.dispatch(action) {
            Ok(outcome) => {
                self.prune_hard_reloads();
                self.cancel_ended_downloads(&outcome);
                self.retire_unloaded(&closing.unloaded);
                self.follow_through(intent, &outcome);
                Some(outcome)
            }
            Err(problem) => {
                log::debug!("{name} changed nothing: {problem}");
                None
            }
        }
    }

    fn cancel_ended_downloads(&self, outcome: &Outcome) {
        for ended in &outcome.ended_downloads {
            self.command_download(
                ended.id.to_string(),
                ended.profile.clone().unwrap_or_default(),
                DownloadCommand::Cancel,
            );
        }
    }

    fn command_download(&self, download_id: String, profile_dir: String, command: DownloadCommand) {
        if crate::webkit::downloads::handles(&download_id) {
            crate::webkit::downloads::command(command.as_str(), &download_id);
            return;
        }
        let Some(engine) = self.engine() else {
            return;
        };
        let reply = Services::new(engine.as_ref(), &profile_dir)
            .downloads()
            .command(&download_id, command);
        self.spawn(async move {
            if let Err(problem) = reply.await {
                log::warn!("the download command didn't run: {problem}");
            }
        });
    }

    pub fn dispatch_action(&self, action: Action) -> Result<Outcome, ActionError> {
        if let Action::ActivateTab { tab } = &action
            && self.hands_off_pin(tab)
        {
            return Ok(Outcome::default());
        }
        let action = match action {
            Action::ReturnToPinnedUrl { tab } => self.return_to_pinned(tab)?,
            other => other,
        };
        let action = match self.gate_opening_action(action) {
            crate::control_decide::Gated::Proceed(action) => action,
            crate::control_decide::Gated::Done(outcome) => return Ok(outcome),
            crate::control_decide::Gated::Fail(err) => return Err(err),
        };
        if self.guard_shared_removal(&action) {
            return Ok(Outcome::default());
        }
        if self.side.is_owner() && self.warn_before(&action) {
            return Ok(Outcome::default());
        }
        if let Action::Navigate { tab, .. } = &action {
            self.note_leaving_new_tab(tab);
        }
        match &action {
            Action::RemoveHistory { profile, url } => {
                self.forget_history_in_engine(profile, std::slice::from_ref(url))
            }
            Action::RemoveHistoryPages { profile, urls } => {
                self.forget_history_in_engine(profile, urls)
            }
            Action::UpdateSettings {
                patch,
                from_sync: false,
            } => ardia_ui::settings::panes::note_settings_picks(patch),
            Action::ClearRecentlyClosed { window } => {
                let gone = ardia_state::closed::recently_closed_to_clear(
                    &self.store.snapshot(),
                    window.as_ref(),
                )
                .len() as u64;
                if gone > 0 {
                    ardia_telemetry::counts::count("recently_closed_clears");
                    ardia_telemetry::counts::add("recently_closed_entries_cleared", gone);
                }
            }
            _ => {}
        }
        if let Action::CloseWindow { window } = &action {
            crate::window_frames::flush(window);
            if self.is_shutting_down() {
                log::debug!("{window} stays in the session while Ardia quits");
                return Ok(Outcome::default());
            }
            crate::little_handoff::close_asked(self, window);
            if self.close_through_engine(window) {
                return Ok(Outcome::default());
            }
        }
        let closing = self.pages_closed_by(&action);
        if !matches!(action, Action::CloseWindow { .. }) {
            self.flush_frames_of(&closing.all());
        }
        if self.side.is_owner() && self.ask_before_closing(&action, &closing) {
            return Ok(Outcome::default());
        }
        let intent = Intent::of(&action, self);
        let retry_hint = self.profile_retried_by(&action);
        let counted = dispatched_counts(&action);
        let outcome = self.store.dispatch(action)?;
        self.prune_hard_reloads();
        let retry_profile = self.resolved_retry_profile(retry_hint, &outcome);
        if let Some(profile) = retry_profile {
            self.clear_profile_failures(&profile);
        }
        self.cancel_ended_downloads(&outcome);
        for (field, by) in counted.into_iter().chain(outcome.counts.iter().copied()) {
            ardia_telemetry::counts::add(field, by);
        }
        self.follow_through(intent, &outcome);
        self.retire_unloaded(&closing.unloaded);
        if self.side.is_owner() && self.is_started() {
            self.reconcile();
        } else {
            self.mark_dirty();
        }
        Ok(outcome)
    }

    fn follow_through(&self, intent: Intent, outcome: &Outcome) {
        match intent {
            Intent::None => {}
            Intent::Navigate(tab) => self.load_navigation(&tab),
            Intent::NavigateIfMoved => {
                if let Some(tab) = &outcome.tab {
                    self.load_navigation(tab);
                }
            }
            Intent::Duplicate(source) => {
                if let Some(copy) = outcome.tab.clone() {
                    self.duplicate_in_engine(&source, &copy);
                }
            }
            Intent::DeleteProfile {
                profile,
                webkit_store,
                folder,
                engine_profile,
                shared_engine,
            } => {
                self.advance_webkit_profile_binding_epoch(&profile);
                self.forget_webkit_cookie_profile(&webkit_store);
                self.forget_profile_binding(&profile);
                if let Some(engine_profile) = engine_profile {
                    self.bridge
                        .lock()
                        .lifecycle
                        .profiles
                        .orphaned
                        .retain(|_, current| *current != engine_profile);
                    self.delete_engine_profile(engine_profile);
                    self.release_hidden_of_profile(engine_profile);
                } else if let Some(shared_engine) = shared_engine
                    && crate::idle_profiles::unloadable(&folder)
                {
                    let mut bridge = self.bridge.lock();
                    if !bridge.profiles.iter().any(|(_, id)| id == shared_engine) {
                        bridge
                            .lifecycle
                            .profiles
                            .orphaned
                            .insert(folder.clone(), shared_engine);
                        bridge.lifecycle.profiles.had_pages.insert(folder);
                    }
                }
            }
            Intent::ShareProfileData {
                profile,
                previous_key,
                previous_folder,
                previous_engine,
            } => {
                let state = self.store.snapshot();
                if state.engine_profile(&profile) != previous_key {
                    self.advance_webkit_profile_binding_epoch(&profile);
                    self.forget_webkit_cookie_profile(&previous_key);
                }
                if crate::reconcile::canonical_profile_folder(&state, &profile) != previous_folder {
                    self.forget_profile_binding(&profile);
                    self.signal
                        .emit(ardia_ui::host_data::HostTopics::EXTENSIONS);
                    self.signal.emit(ardia_ui::host_data::HostTopics::SYNC);
                    let moved_tabs: Vec<(TabId, EngineTabId)> = {
                        let bridge = self.bridge.lock();
                        bridge
                            .tabs
                            .iter()
                            .filter(|(tab, _)| {
                                state.tab(tab.as_str()).is_some_and(|listed| {
                                    listed.profile_id == profile
                                        || (listed.profile_id.is_incognito()
                                            && listed.profile_id.incognito_original() == profile)
                                })
                            })
                            .map(|(tab, engine_tab)| (tab.clone(), *engine_tab))
                            .collect()
                    };
                    let engine = self.engine().filter(|engine| engine.is_started());
                    if let Some(engine) = &engine {
                        for (tab, engine_tab) in moved_tabs {
                            self.retire_engine_tab(&tab, engine_tab, engine);
                        }
                    }
                    let still_used = state.profiles.keys().any(|other| {
                        crate::idle_profiles::same_profile_folder(
                            &state,
                            other,
                            &previous_folder,
                            engine.as_deref(),
                        )
                    });
                    if let Some(old_engine) = previous_engine {
                        let bound_elsewhere = self
                            .bridge
                            .lock()
                            .profiles
                            .iter()
                            .any(|(_, id)| id == old_engine);
                        if !still_used && !bound_elsewhere {
                            self.release_abandoned_engine_profile(
                                &previous_folder,
                                old_engine,
                                engine.as_deref(),
                            );
                        } else if !bound_elsewhere
                            && crate::idle_profiles::unloadable(&previous_folder)
                        {
                            let mut bridge = self.bridge.lock();
                            bridge
                                .lifecycle
                                .profiles
                                .orphaned
                                .insert(previous_folder.clone(), old_engine);
                            bridge.lifecycle.profiles.had_pages.insert(previous_folder);
                        }
                    }
                } else {
                    let current_key = state.engine_profile(&profile);
                    if previous_key != current_key {
                        {
                            let mut bridge = self.bridge.lock();
                            if bridge.profile_keys.contains_key(&profile) {
                                bridge
                                    .profile_keys
                                    .insert(profile.clone(), current_key.clone());
                            }
                            bridge.history_loaded.remove(&profile);
                        }
                        if let Some(previous_history) = state.history.get(&previous_key) {
                            let existing: Vec<ardia_state::history::HistoryEntry> = state
                                .history
                                .get(&current_key)
                                .map(|history| history.entries().cloned().collect())
                                .unwrap_or_default();
                            let carried: Vec<ardia_state::history::HistoryEntry> =
                                previous_history.entries().cloned().collect();
                            if !carried.is_empty() {
                                self.dispatch_quietly(Action::ReplaceHistory {
                                    entries: crate::history_sync::merged_history(
                                        carried, &existing,
                                    ),
                                    profile,
                                });
                            }
                        }
                        self.signal.emit(ardia_ui::host_data::HostTopics::SYNC);
                    }
                }
            }
        }
    }

    fn profile_retried_by(&self, action: &Action) -> Option<ProfileId> {
        match action {
            Action::SwitchProfile { profile, .. }
            | Action::ShareProfileData { profile, .. }
            | Action::OpenWindow {
                profile: Some(profile),
                ..
            } => Some(profile.clone()),
            Action::ActivateTab { tab } | Action::Navigate { tab, .. } => self
                .store
                .snapshot()
                .tab(tab.as_str())
                .map(|listed| listed.profile_id.clone()),
            _ => None,
        }
    }

    fn resolved_retry_profile(
        &self,
        hint: Option<ProfileId>,
        outcome: &Outcome,
    ) -> Option<ProfileId> {
        let state = self.store.snapshot();
        if let Some(tab) = outcome.tab.as_ref().and_then(|id| state.tab(id.as_str())) {
            return Some(tab.profile_id.clone());
        }
        if let Some(window) = outcome
            .window
            .as_ref()
            .and_then(|id| state.window(id.as_str()))
        {
            return Some(window.profile_id.clone());
        }
        hint
    }

    pub(crate) fn pages_closed_by(&self, action: &Action) -> ClosingPages {
        if let Action::ShareProfileData { profile, with } = action {
            let state = self.store.snapshot();
            if state.profiles.contains_key(profile)
                && state.profiles.contains_key(with)
                && crate::reconcile::canonical_profile_folder(&state, profile)
                    != crate::reconcile::canonical_profile_folder(&state, with)
            {
                let mut unloaded: Vec<TabId> = state
                    .tabs
                    .values()
                    .filter(|tab| {
                        &tab.profile_id == profile
                            || (tab.profile_id.is_incognito()
                                && &tab.profile_id.incognito_original() == profile)
                    })
                    .map(|tab| tab.id.clone())
                    .collect();
                unloaded.sort();
                return ClosingPages {
                    unloaded,
                    ..ClosingPages::default()
                };
            }
            return ClosingPages::default();
        }
        let closes = match action {
            Action::CloseTabs { .. }
            | Action::UnloadTopApp { .. }
            | Action::CloseSyncedTabs { .. }
            | Action::ClearUnpinned { .. }
            | Action::CloseDuplicateTabs { .. }
            | Action::CloseGroup { .. }
            | Action::DeleteGroup { .. } => true,
            Action::SwitchProfile { window, .. } => self.store.read(|s| {
                s.window(window.as_str())
                    .is_some_and(|w| w.kind == WindowKind::LittleArdia)
            }),
            _ => false,
        };
        if !closes {
            return ClosingPages::default();
        }
        let state = self.store.snapshot();
        let Ok((next, _)) = state.reduce(
            action.clone(),
            ardia_state::store::now_ms(),
            self.store.ids(),
        ) else {
            return ClosingPages::default();
        };
        let mut pages = ClosingPages::default();
        for (id, before) in state.tabs.iter() {
            match next.tabs.get(id) {
                None => pages.removed.push(id.clone()),
                Some(after) if !before.is_unloaded() && after.is_unloaded() => {
                    pages.unloaded.push(id.clone())
                }
                Some(_) => {}
            }
        }
        pages.removed.sort();
        pages.unloaded.sort();
        pages
    }

    fn ask_before_closing(&self, action: &Action, closing: &ClosingPages) -> bool {
        let all = closing.all();
        if all.is_empty() {
            return false;
        }
        let Some(engine) = self.engine().filter(|engine| engine.is_started()) else {
            return false;
        };
        let live: Vec<(TabId, EngineTabId)> = {
            let bridge = self.bridge.lock();
            all.iter()
                .filter_map(|tab| {
                    bridge
                        .tabs
                        .by_left(tab)
                        .map(|engine_tab| (tab.clone(), *engine_tab))
                })
                .filter(|(_, engine_tab)| !bridge.leave_confirmed.contains(engine_tab))
                .collect()
        };
        let still_asking = {
            let bridge = self.bridge.lock();
            live.iter()
                .find(|(_, engine_tab)| bridge.asking_to_leave.contains(engine_tab))
                .map(|(tab, _)| tab.clone())
        };
        if let Some(tab) = still_asking {
            log::info!("{tab} is still asking before it closes, so it comes forward");
            self.dispatch_quietly(Action::ActivateTab { tab });
            self.mark_dirty();
            return true;
        }
        let asking: Vec<(TabId, EngineTabId)> = live
            .into_iter()
            .filter(|(_, engine_tab)| {
                engine
                    .tab_info(*engine_tab)
                    .is_ok_and(|info| info.asks_before_leaving)
            })
            .collect();
        if asking.is_empty() {
            return false;
        }
        let fronts = match action {
            Action::SwitchProfile { window, .. } => self.store.read(|s| {
                s.active_tab(window.as_str())
                    .map(|shown| vec![shown.id.clone()])
                    .unwrap_or_default()
            }),
            _ => self.front_tabs(&all),
        };
        {
            let mut bridge = self.bridge.lock();
            bridge
                .asking_to_leave
                .extend(asking.iter().map(|(_, engine_tab)| *engine_tab));
            bridge.closing_rows.extend(all.iter().cloned());
        }
        let me = self.weak();
        let action = action.clone();
        let consent = ardia_telemetry::counts::consent_in_scope();
        let all_or_nothing = matches!(
            action,
            Action::SwitchProfile { .. } | Action::ShareProfileData { .. }
        );
        self.spawn(ardia_telemetry::counts::counting_in(consent, async move {
            let mut staying = Vec::new();
            let mut leaving = Vec::new();
            let mut asking = asking.into_iter();
            for (tab, engine_tab) in asking.by_ref() {
                let Some(coordinator) = me.upgrade() else {
                    return;
                };
                coordinator.dispatch_quietly(Action::ActivateTab { tab: tab.clone() });
                if coordinator.is_started() {
                    coordinator.reconcile();
                }
                log::info!("{tab} asks before it closes");
                let reply = engine.ask_before_leaving(engine_tab);
                drop(coordinator);
                let answer = reply.await;
                log::info!("{tab} answered {answer:?}");
                let leave = answer.unwrap_or(true);
                let Some(coordinator) = me.upgrade() else {
                    return;
                };
                {
                    let mut bridge = coordinator.bridge.lock();
                    bridge.asking_to_leave.remove(&engine_tab);
                    if leave {
                        bridge.leave_confirmed.insert(engine_tab);
                    } else {
                        bridge.closing_rows.remove(&tab);
                    }
                }
                if leave {
                    leaving.push((tab, engine_tab));
                    if !all_or_nothing {
                        coordinator.retire_left(&mut leaving, &engine);
                    }
                } else {
                    staying.push(tab);
                    if all_or_nothing {
                        break;
                    }
                }
            }
            let Some(coordinator) = me.upgrade() else {
                return;
            };
            if all_or_nothing {
                coordinator.bring_forward(&fronts);
            }
            let goes_ahead = staying.is_empty()
                && (!all_or_nothing || coordinator.still_closes_the_same_pages(&action, &all));
            if goes_ahead {
                coordinator.retire_left(&mut leaving, &engine);
            } else {
                let mut bridge = coordinator.bridge.lock();
                for (_, engine_tab) in asking.chain(leaving.drain(..)) {
                    bridge.asking_to_leave.remove(&engine_tab);
                    bridge.leave_confirmed.remove(&engine_tab);
                }
            }
            coordinator.finish_closing(action, all, &staying, fronts);
        }));
        true
    }

    fn bring_forward(&self, fronts: &[TabId]) {
        let state = self.store.snapshot();
        for front in fronts
            .iter()
            .filter(|front| state.tab(front.as_str()).is_some())
        {
            self.dispatch_quietly(Action::ActivateTab { tab: front.clone() });
        }
    }

    fn still_closes_the_same_pages(&self, action: &Action, asked_about: &[TabId]) -> bool {
        let state = self.store.snapshot();
        let still_listed: Vec<TabId> = asked_about
            .iter()
            .filter(|tab| state.tab(tab.as_str()).is_some())
            .cloned()
            .collect();
        same_tabs(&self.pages_closed_by(action).all(), &still_listed)
    }

    fn retire_left(&self, left: &mut Vec<(TabId, EngineTabId)>, engine: &Arc<dyn BrowserEngine>) {
        for (tab, engine_tab) in left.drain(..) {
            self.retire_engine_tab(&tab, engine_tab, engine);
        }
        self.mark_dirty();
    }

    fn front_tabs(&self, closing: &[TabId]) -> Vec<TabId> {
        let state = self.store.snapshot();
        let mut fronts: Vec<TabId> = Vec::new();
        for tab in closing {
            let front = state
                .tab(tab.as_str())
                .and_then(|listed| state.active_tab(listed.window_id.as_str()))
                .map(|front| front.id.clone());
            if let Some(front) = front
                && !closing.contains(&front)
                && !fronts.contains(&front)
            {
                fronts.push(front);
            }
        }
        fronts
    }

    fn finish_closing(
        &self,
        action: Action,
        all: Vec<TabId>,
        staying: &[TabId],
        fronts: Vec<TabId>,
    ) {
        let state = self.store.snapshot();
        let expected: Vec<TabId> = all
            .iter()
            .filter(|tab| !staying.contains(tab) && state.tab(tab.as_str()).is_some())
            .cloned()
            .collect();
        if !expected.is_empty() {
            if staying.is_empty() {
                self.bring_forward(&fronts);
            }
            let last_closes_window = matches!(
                action,
                Action::CloseTabs {
                    last_closes_window: true,
                    ..
                }
            );
            let action = self.closing_after_asking(action, &expected, staying, last_closes_window);
            if let Some(action) = action {
                let name = action_name(&action);
                if let Err(problem) =
                    crate::close_warnings::without_warnings(|| self.dispatch_action(action))
                {
                    log::debug!("{name} changed nothing after asking: {problem}");
                }
            }
        }
        {
            let mut bridge = self.bridge.lock();
            for tab in &all {
                bridge.closing_rows.remove(tab);
            }
        }
        self.mark_dirty();
    }

    fn closing_after_asking(
        &self,
        action: Action,
        expected: &[TabId],
        staying: &[TabId],
        last_closes_window: bool,
    ) -> Option<Action> {
        let keeps_stayers = |candidate: &Action| -> bool {
            self.pages_closed_by(candidate)
                .all()
                .iter()
                .all(|tab| !staying.contains(tab))
        };
        let matches_expected =
            |candidate: &Action| same_tabs(&self.pages_closed_by(candidate).all(), expected);
        if matches!(
            action,
            Action::SwitchProfile { .. } | Action::ShareProfileData { .. }
        ) {
            return (staying.is_empty() && matches_expected(&action)).then_some(action);
        }
        let replay = match &action {
            Action::CloseGroup { group } if !staying.is_empty() => {
                self.dispatch_quietly(Action::RemoveFromGroups {
                    tabs: staying.to_vec(),
                });
                Some(Action::CloseGroup {
                    group: group.clone(),
                })
            }
            _ if staying.is_empty() => Some(action),
            _ => None,
        };
        if let Some(replay) =
            replay.filter(|candidate| matches_expected(candidate) && keeps_stayers(candidate))
        {
            return Some(replay);
        }
        let close = |tabs: Vec<TabId>| Action::CloseTabs {
            tabs,
            last_closes_window,
        };
        let everything = close(expected.to_vec());
        if keeps_stayers(&everything) {
            return Some(everything);
        }
        let safe: Vec<TabId> = expected
            .iter()
            .filter(|tab| keeps_stayers(&close(vec![(*tab).clone()])))
            .cloned()
            .collect();
        let safe = close(safe);
        if keeps_stayers(&safe) {
            return Some(safe);
        }
        log::info!(
            "closing the rest would take a page that stayed with it, so nothing more closes"
        );
        None
    }

    fn prune_hard_reloads(&self) {
        if self.bridge.lock().hard_reload_on_bind.is_empty() {
            return;
        }
        let state = self.store.snapshot();
        self.bridge.lock().hard_reload_on_bind.retain(|tab| {
            state.tab(tab.as_str()).is_some_and(|listed| {
                !listed.page.is_asleep()
                    && !matches!(
                        listed.page.kind,
                        ardia_state::model::PageKind::Frozen { .. }
                    )
            })
        });
    }

    fn retire_unloaded(&self, tabs: &[TabId]) {
        if tabs.is_empty() {
            return;
        }
        let engine = self.engine();
        let state = self.store.snapshot();
        for tab in tabs
            .iter()
            .filter(|tab| state.tab(tab.as_str()).is_some_and(|t| t.is_unloaded()))
        {
            {
                let mut bridge = self.bridge.lock();
                bridge.pending_restores.remove(tab);
                bridge.hard_reload_on_bind.remove(tab);
            }
            let chromium = engine.as_ref().zip(self.engine_tab(tab));
            let webkit = self.is_webkit_page(tab);
            if let Some((engine, engine_tab)) = chromium {
                self.retire_engine_tab(tab, engine_tab, engine);
            }
            if webkit {
                self.close_webkit_page(tab);
            }
            if chromium.is_none() && !webkit {
                self.clear_page_media(tab);
            }
        }
    }

    pub fn follow_platform_focus(&self, window: Option<&WindowId>) {
        let changed = {
            let mut last = self.platform_focus.lock();
            let changed = last.as_ref() != window;
            *last = window.cloned();
            changed
        };
        if changed {
            self.focus_browser_window(window);
            self.check_occlusion_after_focus(window);
            if let (Some(_), Some(hub)) = (window, crate::live::hub()) {
                hub.note_focus();
            }
        }
    }

    pub fn follow_key_utility(&self, kind: Option<UtilityWindowKind>) {
        *self.key_utility.lock() = kind;
    }

    pub fn settings_is_key(&self) -> bool {
        #[cfg(target_os = "macos")]
        if self.backend() == EngineBackend::Mac {
            use objc2::runtime::AnyObject;
            use objc2::{class, msg_send};
            if objc2_foundation::MainThreadMarker::new().is_some() {
                let Some((_, number)) = *self.settings_window.lock() else {
                    return false;
                };
                return unsafe {
                    let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
                    let key: *mut AnyObject = msg_send![app, keyWindow];
                    if key.is_null() {
                        return false;
                    }
                    let key_number: isize = msg_send![key, windowNumber];
                    key_number == number
                };
            }
        }
        *self.key_utility.lock() == Some(UtilityWindowKind::Settings)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn register_settings_window(
        &self,
        id: gpui::WindowId,
        handle: ardia_engine::NativeWindowHandle,
    ) {
        let native = handle.0.cast::<objc2::runtime::AnyObject>();
        let number: isize = unsafe { objc2::msg_send![native, windowNumber] };
        *self.settings_window.lock() = Some((id, number));
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn unregister_settings_window(&self, id: gpui::WindowId) {
        let mut settings = self.settings_window.lock();
        if settings.is_some_and(|(window, _)| window == id) {
            *settings = None;
            self.follow_key_utility(None);
        }
    }

    pub(crate) fn platform_focus_window(&self) -> Option<WindowId> {
        self.platform_focus.lock().clone()
    }

    pub fn platform_window(&self) -> Option<WindowId> {
        #[cfg(target_os = "macos")]
        if self.config.hosts_native_windows {
            return self.app_main_window();
        }
        self.platform_focus.lock().clone()
    }

    pub fn focus_platform_window(&self) {
        let window = self.platform_window();
        self.focus_browser_window(window.as_ref());
    }

    pub fn command_window(&self, state: &ardia_state::BrowserState) -> Option<WindowId> {
        self.platform_window()
            .filter(|window| {
                state
                    .window(window.as_str())
                    .is_some_and(|w| w.kind.has_tabs())
            })
            .or_else(|| crate::menu_bridge::focused_window(state))
    }

    #[cfg(target_os = "macos")]
    fn app_main_window(&self) -> Option<WindowId> {
        let engine_window = self.hosted_engine_window(crate::hosted_input::main_window()?)?;
        self.bridge.lock().windows.by_right(&engine_window).cloned()
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn window_of_native(&self, native: usize) -> Option<WindowId> {
        let engine_window = self.hosted_engine_window(native)?;
        self.bridge
            .try_lock()?
            .windows
            .by_right(&engine_window)
            .cloned()
    }

    #[cfg(target_os = "macos")]
    fn hosted_engine_window(&self, native: usize) -> Option<EngineWindowId> {
        let side = self.side.get()?.try_borrow().ok()?;
        side.hosted
            .iter()
            .find(|(_, (window, _))| window.handle().as_ptr() as usize == native)
            .map(|(engine_window, _)| *engine_window)
    }

    fn focus_browser_window(&self, window: Option<&WindowId>) {
        let Some(window) = window else {
            return;
        };
        let state = self.store.snapshot();
        let browser = state
            .window(window.as_str())
            .is_some_and(|w| w.kind.has_tabs());
        if browser && state.focus_order.first() != Some(window) {
            self.dispatch_quietly(Action::FocusWindow {
                window: window.clone(),
            });
        }
    }

    fn close_through_engine(&self, window: &WindowId) -> bool {
        if self.is_shutting_down() || !self.side.is_owner() {
            return false;
        }
        let Some(engine_window) = self.bridge.lock().windows.by_left(window).copied() else {
            return false;
        };
        let Some(engine) = self.engine().filter(|engine| engine.is_started()) else {
            return false;
        };
        self.bridge
            .lock()
            .closing_windows
            .insert(engine_window, crate::counted::token());
        match engine.close_window(engine_window) {
            Ok(()) => true,
            Err(problem) => {
                log::warn!("the engine couldn't close {window}: {problem}");
                self.bridge.lock().closing_windows.remove(&engine_window);
                self.bridge.lock().windows.remove_left(window);
                false
            }
        }
    }

    fn load_navigation(&self, tab: &TabId) {
        let state = self.store.snapshot();
        let Some(url) = state
            .tab(tab.as_str())
            .and_then(|t| t.live.navigation.clone().or_else(|| Some(t.url.clone())))
            .filter(|url| !url.is_empty())
        else {
            return;
        };
        self.load_into_tab(tab, &url);
    }

    fn return_to_pinned(&self, tab: TabId) -> Result<Action, ActionError> {
        let state = self.store.snapshot();
        let listed = state
            .tab(tab.as_str())
            .ok_or_else(|| ActionError::NoTab(tab.to_string()))?;
        let home = listed
            .pinned_url
            .clone()
            .filter(|home| !home.is_empty())
            .ok_or(ActionError::Invalid("this tab has no pinned address"))?;
        if ardia_state::omnibox::url::same_page(&listed.url, &home) {
            return Err(ActionError::Invalid(
                "the tab is already at its pinned address",
            ));
        }
        Ok(Action::Navigate { tab, input: home })
    }

    fn load_into_tab(&self, tab: &TabId, url: &str) {
        if url.is_empty() {
            return;
        }
        if let Some(page) = ardia_ui::InternalPage::of(url) {
            self.show_internal_page(tab, &page);
            return;
        }
        if let Some(title) = self.plugin_page_title(url) {
            self.show_plugin_page(tab, url, title);
            return;
        }
        if self.leaves_internal_page_in_place(tab, url) {
            return;
        }
        if self.webkit_load(tab, url) {
            return;
        }
        let engine_tab = self.bridge.lock().tabs.by_left(tab).copied();
        if let (Some(engine_tab), Some(engine)) = (engine_tab, self.engine()) {
            let target = ardia_state::omnibox::url::to_engine_url(url);
            if let Err(problem) = engine.load_url(engine_tab, &target, true) {
                log::warn!("{tab} couldn't load {url}: {problem}");
            }
        }
    }

    pub fn open_url(&self, url: &str) -> bool {
        self.open_url_at(url, Batch::SINGLE)
    }

    pub fn open_url_at(&self, url: &str, batch: Batch) -> bool {
        let state = self.store.snapshot();
        let scripted =
            state.settings.allow_javascript_from_apple_events && crate::links::runs_javascript(url);
        let Some(url) = scripted
            .then(|| url.to_owned())
            .or_else(|| admit_incoming_url(url))
        else {
            ardia_telemetry::counts::count("incoming_links_refused");
            log::info!("refused a link from another app that Ardia doesn't open");
            self.settle_link(batch, None);
            return false;
        };
        let source = crate::link_sources::take(&url);
        if let Some(dir) = self.config.data_dir.as_deref() {
            crate::link_sources::note(dir, &source);
        }
        let return_to = crate::little_handoff::app_for_link(source.bundle_id.as_deref());
        drop(state);
        let ask = crate::control_decide::OpeningAsk {
            url: url.clone(),
            via: "external",
            window: None,
            tab: None,
            profile: None,
        };
        self.decide_opening_then(ask, move |me, verdict| {
            let url = match verdict {
                Some(crate::control_decide::Opening::Cancel) => return me.settle_link(batch, None),
                Some(crate::control_decide::Opening::Url(target)) if target != url => {
                    match admit_incoming_url(&target) {
                        Some(target) => target,
                        None => {
                            ardia_telemetry::counts::count("incoming_links_refused");
                            log::info!("refused a rewritten link Ardia doesn't open");
                            return me.settle_link(batch, None);
                        }
                    }
                }
                Some(crate::control_decide::Opening::Url(_)) | None => url,
            };
            if let Some(AppLinkAction::Settings(destination)) = app_link_action(&url) {
                return me.settle_link(
                    batch,
                    Some(Box::new(move |me: &AppCoordinator, _| {
                        ardia_telemetry::counts::count("incoming_links_settings");
                        me.effect(ShellEffect::OpenSettings(destination));
                    })),
                );
            }
            me.route_external_link(url, source, batch, return_to);
        });
        true
    }

    fn route_external_link(
        &self,
        url: String,
        source: ardia_state::air_traffic::LinkSource,
        batch: Batch,
        return_to: Option<crate::little_handoff::LinkReturn>,
    ) {
        let state = self.store.snapshot();
        if matches!(
            state.route_link(&url, &source).by,
            Some(ardia_state::air_traffic::RoutedBy::Rule(_))
        ) {
            let plan = plan_link(&state, &url, &source, batch);
            return self.settle_planned_link(url, plan, batch, return_to);
        }
        let routed_source = source.clone();
        let link = url.clone();
        self.decide_link_then(link, routed_source, move |me, verdict| {
            let state = me.store.snapshot();
            let plan = match verdict {
                Some(crate::control_decide::LinkVerdict::Drop) => {
                    return me.settle_link(batch, None);
                }
                Some(crate::control_decide::LinkVerdict::Route {
                    profile,
                    open,
                    window,
                }) => {
                    crate::control_decide::plan_routed(&state, profile, open, window, &url, batch)
                }
                None => plan_link(&state, &url, &source, batch),
            };
            me.settle_planned_link(url, plan, batch, return_to);
        });
    }

    fn settle_planned_link(
        &self,
        url: String,
        plan: LinkPlan,
        batch: Batch,
        return_to: Option<crate::little_handoff::LinkReturn>,
    ) {
        self.settle_link(
            batch,
            Some(Box::new(
                move |me: &AppCoordinator, opened: &crate::links::BatchOpened| {
                    me.open_planned_link(url, plan, batch.index, return_to, opened)
                },
            )),
        );
    }

    fn open_planned_link(
        &self,
        url: String,
        plan: LinkPlan,
        batch_index: usize,
        return_to: Option<crate::little_handoff::LinkReturn>,
        opened: &crate::links::BatchOpened,
    ) {
        let state = self.store.snapshot();
        let plan = crate::links::revalidated(&state, plan);
        match plan {
            LinkPlan::NewTab {
                window,
                profile,
                group,
            } => {
                let index = group
                    .is_none()
                    .then(|| crate::links::app_link_index(&state, &window, &profile, batch_index))
                    .flatten();
                let after = (group.is_none() && index.is_none())
                    .then(|| opened.last(&window, &profile))
                    .flatten();
                let outcome = self.dispatch_quietly(Action::NewTab {
                    window: window.clone(),
                    tab: ardia_state::NewTab {
                        url: Some(url),
                        profile: Some(profile.clone()),
                        index,
                        after,
                        ..ardia_state::NewTab::default()
                    },
                });
                let tab = outcome.and_then(|o| o.tab);
                if let Some(tab) = tab.as_ref()
                    && group.is_none()
                    && !self.store.snapshot().in_pinned_container(tab.as_str())
                {
                    opened.remember(window.clone(), profile, tab.clone());
                }
                if let (Some(group), Some(tab)) = (group, tab)
                    && self
                        .dispatch_quietly(Action::AddToGroup {
                            group,
                            tabs: vec![tab],
                        })
                        .is_some()
                {
                    ardia_telemetry::counts::count("air_traffic_group_links");
                }
                self.dispatch_quietly(Action::FocusWindow {
                    window: window.clone(),
                });
                self.effect(ShellEffect::FocusWindow { window });
            }
            LinkPlan::NewWindow { kind, profile } => {
                let outcome = self.dispatch_quietly(Action::OpenWindow {
                    kind,
                    profile: Some(profile.clone()),
                    url: Some(url),
                    frame: None,
                });
                if let Some(outcome) = outcome {
                    if kind == WindowKind::Main
                        && let Some(window) = outcome.window.as_ref()
                        && let Some(tab) = outcome.tab.as_ref()
                    {
                        opened.remember(window.clone(), profile, tab.clone());
                    }
                    if kind == WindowKind::LittleArdia
                        && let Some(window) = outcome.window
                    {
                        crate::little_handoff::link_opened(&window, return_to);
                    }
                }
            }
        }
        self.mark_dirty();
    }

    pub fn engine_tab(&self, tab: &TabId) -> Option<EngineTabId> {
        self.bridge.lock().tabs.by_left(tab).copied()
    }

    pub fn engine_is_quitting(&self) -> bool {
        let Some(engine) = self.engine() else {
            return true;
        };
        if !engine.is_started() {
            return true;
        }
        match engine.query(ardia_engine::EngineQuery::KeepAliveState) {
            Ok(state) => state
                .as_str()
                .is_some_and(|state| state.contains("trying_to_quit=1")),
            Err(_) => self.backend == EngineBackend::Mac,
        }
    }

    pub fn engine_window(&self, window: &WindowId) -> Option<EngineWindowId> {
        self.bridge.lock().windows.by_left(window).copied()
    }

    pub fn engine_profile(&self, profile: &ProfileId) -> Option<EngineProfileId> {
        self.bridge.lock().profiles.engine_of(profile)
    }

    pub(crate) fn profile_owner(&self, engine_profile: EngineProfileId) -> Option<Owner> {
        if let Some(owner) = self.bridge.lock().profiles.owner(engine_profile).cloned() {
            return Some(Owner {
                owner,
                certain: true,
            });
        }
        let info = self.engine()?.profile_info(engine_profile).ok()?;
        if !info.off_the_record {
            return None;
        }
        let state = self.store.snapshot();
        let Some(original) = self.private_original(&state, &info.path) else {
            log::info!("{engine_profile} is private, but its own profile isn't known yet");
            return Some(Owner {
                owner: ProfileOwner::Private(state.last_active_profile()),
                certain: false,
            });
        };
        let owner = ProfileOwner::Private(original);
        self.bridge
            .lock()
            .profiles
            .note_owner(engine_profile, owner.clone());
        Some(Owner {
            owner,
            certain: true,
        })
    }

    fn private_original(&self, state: &ardia_state::BrowserState, path: &str) -> Option<ProfileId> {
        if path.is_empty() {
            return None;
        }
        let private = std::path::Path::new(path);
        let by_path = state
            .profile_order
            .iter()
            .filter(|profile| !profile.is_incognito() && self.engine_profile(profile).is_some())
            .filter_map(|profile| {
                let own = self.service_profile_dir(profile)?;
                (!own.is_empty() && private.starts_with(&own)).then(|| (own.len(), profile.clone()))
            })
            .max_by_key(|(length, _)| *length)
            .map(|(_, profile)| profile);
        by_path.or_else(|| {
            let names: Vec<&std::ffi::OsStr> = [
                private.file_name(),
                private.parent().and_then(std::path::Path::file_name),
            ]
            .into_iter()
            .flatten()
            .collect();
            state
                .profile_order
                .iter()
                .filter(|profile| !profile.is_incognito())
                .find(|profile| {
                    let folder = state.engine_profile(profile);
                    let chromium = crate::reconcile::chromium_profile_folder(&folder);
                    names.iter().any(|name| {
                        *name == std::ffi::OsStr::new(&folder)
                            || *name == std::ffi::OsStr::new(&chromium)
                    })
                })
                .cloned()
        })
    }

    pub(crate) fn engine_profile_of(&self, tab: &TabId) -> Option<EngineProfileId> {
        let profile = self
            .store
            .snapshot()
            .tab(tab.as_str())
            .map(|t| t.profile_id.clone())?;
        self.engine_profile(&profile)
    }

    pub fn gpui_window(&self, window: &WindowId) -> Option<AnyWindowHandle> {
        self.bridge.lock().gpui.get(window).copied()
    }

    pub fn cast_routes(&self) -> Vec<CastRoute> {
        self.bridge.lock().cast_routes.clone()
    }

    pub fn held_prompts(&self) -> Vec<ardia_engine::EngineEvent> {
        self.bridge.lock().prompts.held()
    }

    pub fn blocked_popups(&self, tab: &TabId) -> Vec<ardia_engine::BlockedPopup> {
        self.bridge.lock().prompts.blocked_popups(tab).to_vec()
    }

    pub fn open_blocked_popup(&self, tab: &TabId, popup_id: &str, always: bool) -> bool {
        if crate::webkit::page::has(tab) {
            return self.open_webkit_blocked_popup(tab, popup_id, always);
        }
        let popup = self.bridge.lock().prompts.take_popup(tab, popup_id);
        match (popup, self.engine_tab(tab), self.engine()) {
            (Some(popup), Some(engine_tab), Some(engine)) => engine
                .open_blocked_popup(engine_tab, &popup.id, always)
                .is_ok(),
            _ => false,
        }
    }

    pub fn devtools_open(&self, tab: &TabId) -> bool {
        self.bridge.lock().devtools_open.contains(tab)
    }

    fn with_engine_tab(
        &self,
        tab: &TabId,
        what: &str,
        run: impl FnOnce(&dyn BrowserEngine, EngineTabId) -> ardia_engine::EngineResult<()>,
    ) {
        self.engine_tab_refuses(tab, what, run);
    }

    fn engine_tab_refuses(
        &self,
        tab: &TabId,
        what: &str,
        run: impl FnOnce(&dyn BrowserEngine, EngineTabId) -> ardia_engine::EngineResult<()>,
    ) -> bool {
        let (Some(engine_tab), Some(engine)) = (self.engine_tab(tab), self.engine()) else {
            log::debug!("{tab} has no page yet to {what}");
            return false;
        };
        match run(engine.as_ref(), engine_tab) {
            Ok(()) => false,
            Err(problem) => {
                log::warn!("{tab} couldn't {what}: {problem}");
                true
            }
        }
    }

    pub(crate) fn forget_devtools_view(&self, tab: EngineTabId) {
        if let Some(side) = self.side.get() {
            let view = side.borrow_mut().devtools.remove(&tab);
            drop(view);
        }
    }

    pub(crate) fn forget_hosted(&self, window: EngineWindowId) {
        self.forget_hidden_page_shelf(window);
        if let Some(side) = self.side.get() {
            let hosted = side.borrow_mut().hosted.remove(&window);
            drop(hosted);
        }
    }

    #[doc(hidden)]
    pub fn host_engine_window(
        &self,
        window: EngineWindowId,
        native: NativeWindow,
        view: NativeView,
    ) {
        if let Some(side) = self.side.get() {
            let new_ptr = view.handle().as_ptr();
            let replaced = side.borrow_mut().hosted.insert(window, (native, view));
            #[cfg(target_os = "macos")]
            if let Some((_, old_view)) = replaced
                && old_view.handle().as_ptr() != new_ptr
            {
                crate::hidden_pages::mac::forget_host(old_view.handle().as_ptr());
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (new_ptr, replaced);
        }
    }

    pub fn should_focus_browser_window(&self, window: &WindowId) -> bool {
        if self.config.background {
            return false;
        }
        let state = self.store.snapshot();
        match state.focus_order.first() {
            Some(focused) => focused == window,
            None => crate::reconcile::primary_browser_window(&state).as_ref() == Some(window),
        }
    }

    pub fn present_window(&self, window: &WindowId) -> Presentation {
        let focused = self.store.snapshot().focus_order.first() == Some(window);
        if focused && !self.config.background {
            return Presentation::Activate;
        }
        if let (Some(engine_window), Some(engine)) = (self.engine_window(window), self.engine())
            && let Err(problem) = engine.show_inactive(engine_window)
        {
            log::warn!("{window} didn't come on screen: {problem}");
        }
        Presentation::ShowInactive
    }

    pub fn host_alive(&self, window: &WindowId, host: HostedWindow) -> bool {
        let (Some(engine_window), Some(side)) = (self.engine_window(window), self.side.get())
        else {
            return false;
        };
        side.borrow()
            .hosted
            .get(&engine_window)
            .is_some_and(|(native, view)| {
                native.handle().as_ptr() as usize == host.window
                    && view.handle().as_ptr() as usize == host.view
            })
    }

    pub fn tab_views(&self, tab: &TabId) -> Option<HostTabView> {
        let state = self.store.snapshot();
        state.tab(tab.as_str())?;
        if let Some(views) = self.webkit_views(tab) {
            return Some(views);
        }
        let empty = HostTabView {
            tab_id: tab.clone(),
            page_view: None,
            devtools_view: None,
        };
        if !self.hands_out_page_views() {
            return Some(empty);
        }
        let engine_tab = self.engine_tab(tab)?;
        let side = self.side.get()?;
        let engine = self.engine()?;
        let cached = side.borrow().views.get(&engine_tab).map(NativeView::handle);
        let page_view = match cached {
            Some(handle) => Some(handle),
            None => match engine.native_view_handle(engine_tab) {
                Ok(view) => {
                    let handle = view.handle();
                    side.borrow_mut().views.insert(engine_tab, view);
                    log::debug!("{tab} shows its page");
                    Some(handle)
                }
                Err(problem) => {
                    log::debug!("{tab} has no page view yet: {problem}");
                    None
                }
            },
        };
        let devtools_view = if self.devtools_open(tab) {
            let cached = side
                .borrow()
                .devtools
                .get(&engine_tab)
                .map(NativeView::handle);
            match cached {
                Some(handle) => Some(handle),
                None => match engine.devtools_view_handle(engine_tab) {
                    Ok(Some(view)) => {
                        let handle = view.handle();
                        side.borrow_mut().devtools.insert(engine_tab, view);
                        Some(handle)
                    }
                    _ => None,
                },
            }
        } else {
            None
        };
        Some(HostTabView {
            page_view,
            devtools_view,
            ..empty
        })
    }

    pub fn request_quit(&self) {
        if let Some(attempt) = self.claim_quit_attempt(false) {
            self.continue_quit(attempt);
        }
    }

    pub(crate) fn claim_quit_attempt(&self, from_system: bool) -> Option<u64> {
        let mut attempt = self.quit_attempt.lock();
        if from_system
            && attempt.is_some_and(|pending| pending.from_system && !pending.handed_to_engine)
        {
            attempt.take();
            ardia_telemetry::counts::count("quit_answers_for_ended_attempts");
            log::info!("a new system quit replaced a question left from an older one");
        }
        let (id, fresh) = match attempt.as_mut() {
            Some(pending) => {
                pending.from_system |= from_system;
                (pending.id, false)
            }
            None => {
                let id = QUIT_ATTEMPTS.fetch_add(1, Ordering::Relaxed) + 1;
                *attempt = Some(QuitAttempt {
                    id,
                    from_system,
                    downloads_confirmed: false,
                    handed_to_engine: false,
                    update_hold_until: None,
                });
                (id, true)
            }
        };
        drop(attempt);
        if from_system {
            self.system_quit.lock().bind_app(id);
        }
        fresh.then_some(id)
    }

    pub(crate) fn quit_attempt_is(&self, id: u64) -> bool {
        self.quit_attempt
            .lock()
            .as_ref()
            .is_some_and(|attempt| attempt.id == id)
    }

    pub(crate) fn continue_quit(&self, attempt: u64) {
        let downloading = self.downloads_in_progress();
        let windowless = self.bridge.lock().windows.is_empty();
        let engine_wont_ask = windowless || self.webkit_downloads_in_progress() > 0;
        if downloading > 0 && engine_wont_ask && !self.config.background && !self.is_shutting_down()
        {
            self.effect(ShellEffect::ConfirmQuitWithDownloads {
                count: downloading,
                attempt,
            });
            return;
        }
        self.finish_quit();
    }

    fn finish_quit(&self) {
        if !crate::updater::rejected_update_outstanding() {
            return self.finish_quit_now();
        }
        let held = match self.quit_attempt.lock().as_mut() {
            None => None,
            Some(attempt) if attempt.update_hold_until.is_some() => return,
            Some(attempt) => {
                attempt.update_hold_until =
                    Some(std::time::Instant::now() + crate::updater::REJECTED_UPDATE_HOLD);
                Some(attempt.id)
            }
        };
        let Some(attempt) = held else {
            return self.finish_quit_now();
        };
        crate::updater::hurry_drop_for_quit();
        ardia_telemetry::counts::count(QUITS_HELD_FOR_REJECTED_UPDATE);
        log::info!("[updater] quitting waits for the rejected update to be cancelled");
        self.check_update_hold_later(attempt);
    }

    fn check_update_hold_later(&self, attempt: u64) {
        let scheduled = self.later_under(
            "ardia-quit-update-hold",
            crate::counted::token(),
            UPDATE_HOLD_CHECK,
            move |coordinator| coordinator.check_update_hold(attempt, std::time::Instant::now()),
        );
        if !scheduled {
            log::warn!(
                "[updater] the quit couldn't wait for the rejected update, so it goes ahead"
            );
            self.release_update_hold(attempt);
        }
    }

    pub(crate) fn check_update_hold(&self, attempt: u64, now: std::time::Instant) {
        let until = self
            .quit_attempt
            .lock()
            .as_ref()
            .filter(|held| held.id == attempt)
            .and_then(|held| held.update_hold_until);
        let Some(until) = until else {
            return;
        };
        if crate::updater::rejected_update_outstanding() {
            if now < until {
                return self.check_update_hold_later(attempt);
            }
            ardia_telemetry::counts::count(QUIT_HOLDS_FOR_UPDATES_TIMED_OUT);
            log::warn!(
                "[updater] Sparkle didn't drop the rejected update before the quit deadline; quitting, and it may install"
            );
        }
        self.release_update_hold(attempt);
    }

    fn release_update_hold(&self, attempt: u64) {
        let released = match self.quit_attempt.lock().as_mut() {
            Some(held) if held.id == attempt && held.update_hold_until.is_some() => {
                held.update_hold_until = None;
                true
            }
            _ => false,
        };
        if released {
            self.finish_quit_now();
        }
    }

    pub(crate) fn hold_download_quit_for_update(
        &self,
        request: u64,
        chosen: bool,
        asked: Option<ardia_engine::EngineEvent>,
    ) -> bool {
        {
            let mut holds = self.download_quit_holds.lock();
            if holds.contains_key(&request) {
                return true;
            }
            holds.insert(
                request,
                DownloadQuitHold {
                    chosen,
                    asked,
                    until: std::time::Instant::now() + crate::updater::REJECTED_UPDATE_HOLD,
                },
            );
        }
        crate::updater::hurry_drop_for_quit();
        ardia_telemetry::counts::count(QUITS_HELD_FOR_REJECTED_UPDATE);
        log::info!(
            "[updater] quitting with downloads waits for the rejected update to be cancelled"
        );
        self.check_download_quit_hold_later(request);
        true
    }

    pub(crate) fn cancel_download_quit_hold(&self, request: u64) {
        self.download_quit_holds.lock().remove(&request);
    }

    pub(crate) fn has_download_quit_hold(&self, request: u64) -> bool {
        self.download_quit_holds.lock().contains_key(&request)
    }

    fn check_download_quit_hold_later(&self, request: u64) {
        let scheduled = self.later_under(
            "ardia-quit-download-update-hold",
            crate::counted::token(),
            UPDATE_HOLD_CHECK,
            move |coordinator| {
                coordinator.check_download_quit_hold(request, std::time::Instant::now())
            },
        );
        if !scheduled {
            log::warn!(
                "[updater] the quit couldn't wait for the rejected update, so it goes ahead"
            );
            self.release_download_quit_hold(request);
        }
    }

    pub(crate) fn check_download_quit_hold(&self, request: u64, now: std::time::Instant) {
        let until = self
            .download_quit_holds
            .lock()
            .get(&request)
            .map(|hold| hold.until);
        let Some(until) = until else {
            return;
        };
        let key = ardia_engine::PromptKey::CloseWithDownloads(request);
        if self
            .engine()
            .is_some_and(|engine| !engine.events().has_open_prompt(&key))
        {
            self.download_quit_holds.lock().remove(&request);
            return;
        }
        if crate::updater::rejected_update_outstanding() {
            if now < until {
                return self.check_download_quit_hold_later(request);
            }
            ardia_telemetry::counts::count(QUIT_HOLDS_FOR_UPDATES_TIMED_OUT);
            log::warn!(
                "[updater] Sparkle didn't drop the rejected update before the quit deadline; quitting, and it may install"
            );
        }
        self.release_download_quit_hold(request);
    }

    fn release_download_quit_hold(&self, request: u64) {
        let Some(hold) = self.download_quit_holds.lock().remove(&request) else {
            return;
        };
        let key = ardia_engine::PromptKey::CloseWithDownloads(request);
        if self
            .engine()
            .is_some_and(|engine| !engine.events().has_open_prompt(&key))
        {
            return;
        }
        self.resolve_downloads_question_now(request, true, hold.chosen, hold.asked);
    }

    fn finish_quit_now(&self) {
        let Some(attempt) = *self.quit_attempt.lock() else {
            return;
        };
        if !attempt.from_system {
            self.mark_quit_handed(attempt.id);
            let ended = self.system_quit.lock().committed_by_app();
            if ended.app != Some(attempt.id) {
                self.engine_quit_ended(ended.app);
            }
            return self.quit_now();
        }
        let decided = self.system_quit.lock().app_decided(attempt.id, true);
        let Some(engine_attempt) =
            decided.filter(|engine_attempt| self.engine_quit_is_open(engine_attempt))
        else {
            self.system_quit.lock().answer_refused();
            self.engine_quit_ended(Some(attempt.id));
            ardia_telemetry::counts::count("quit_answers_for_ended_attempts");
            log::info!("the system quit was answered after the engine had already ended it");
            return;
        };
        self.mark_quit_handed(attempt.id);
        self.hold_for_quit();
        if !self.store.flush(crate::events_pump::SHUTDOWN_FLUSH) {
            log::warn!("the session didn't finish saving before quitting");
        }
        if !self.answer_engine_quit(true, &engine_attempt) {
            let ended = self.system_quit.lock().answer_refused();
            self.quit_attempt.lock().take();
            self.apply_quit_end(ended);
        }
    }

    fn mark_quit_handed(&self, id: u64) {
        if let Some(attempt) = self.quit_attempt.lock().as_mut()
            && attempt.id == id
        {
            attempt.handed_to_engine = true;
        }
    }

    fn answer_engine_quit(
        &self,
        quit: bool,
        engine_attempt: &crate::system_quit::EngineAttempt,
    ) -> bool {
        let Some(engine) = self.engine() else {
            return true;
        };
        match engine.answer_terminate_attempt(quit, engine_attempt.arg().as_deref()) {
            Ok(()) => true,
            Err(problem) => {
                ardia_telemetry::counts::count("system_quit_answers_failed");
                log::error!("the system quit couldn't be answered: {problem}");
                false
            }
        }
    }

    pub(crate) fn holds_system_quit(&self) -> bool {
        self.system_quit.lock().is_asking()
    }

    pub(crate) fn end_quit_attempt(&self, id: u64) {
        let ended = {
            let mut attempt = self.quit_attempt.lock();
            if attempt.is_some_and(|attempt| attempt.id == id) {
                attempt.take()
            } else {
                None
            }
        };
        let Some(ended) = ended else {
            ardia_telemetry::counts::count("quit_answers_for_ended_attempts");
            log::info!("an answer for a quit that already ended changed nothing");
            return;
        };
        if !ended.from_system {
            return;
        }
        let decided = self.system_quit.lock().app_decided(id, false);
        let Some(engine_attempt) = decided else {
            return;
        };
        if !self.engine_quit_is_open(&engine_attempt) {
            self.system_quit.lock().answer_refused();
            ardia_telemetry::counts::count("quit_answers_for_ended_attempts");
            log::info!("a decline arrived after the engine had already ended that quit");
            return;
        }
        if !self.answer_engine_quit(false, &engine_attempt) {
            let refused = self.system_quit.lock().answer_refused();
            self.apply_quit_end(refused);
        }
    }

    fn engine_quit_ended(&self, app: Option<u64>) {
        let Some(app) = app else {
            return;
        };
        let mut attempt = self.quit_attempt.lock();
        if attempt.is_some_and(|open| open.id == app) {
            attempt.take();
        }
    }

    fn apply_quit_end(&self, ended: crate::system_quit::Ended) {
        self.engine_quit_ended(ended.app);
        if ended.leave_shutdown {
            self.leave_shutdown();
        }
    }

    fn leave_shutdown(&self) {
        {
            let mut attempt = self.quit_attempt.lock();
            if attempt.is_some_and(|attempt| attempt.handed_to_engine) {
                attempt.take();
            }
        }
        self.download_quit_holds.lock().clear();
        self.shutting_down.store(false, Ordering::Release);
        self.hidden_wake();
        self.control_quit_cancelled();
    }

    pub(crate) fn quit_cancelled_by_engine(&self) {
        let seen = self
            .engine()
            .map_or(u64::MAX, |engine| engine.events().quit_cancellations());
        let applied = self.quit_cancels_applied.load(Ordering::Acquire);
        self.quit_cancels_applied
            .store(applied.saturating_add(1).min(seen), Ordering::Release);
        let ended = self.system_quit.lock().cancelled();
        self.engine_quit_ended(ended.app);
        if !self.engine_shutting_down_again() {
            self.leave_shutdown();
        }
        if let Some(open) = self
            .engine_quit_open()
            .filter(|_| !self.quit_cancel_in_flight())
        {
            let request = ardia_engine::EngineEvent::MenuCommand {
                command: "terminateRequested".into(),
                arg: open.arg(),
            };
            if !self.event_in_flight(&request) {
                self.terminate_requested(open.arg().as_deref());
            }
        }
    }

    pub(crate) fn engine_still_shutting_down(&self) -> bool {
        self.engine()
            .is_none_or(|engine| engine.events().engine_shutting_down())
    }

    fn engine_shutting_down_again(&self) -> bool {
        self.engine()
            .is_some_and(|engine| engine.events().engine_shutting_down())
    }

    pub(crate) fn engine_will_shut_down(&self) {
        let ended = self.system_quit.lock().will_shut_down();
        self.engine_quit_ended(ended.app);
        self.shutting_down.store(true, Ordering::Release);
        crate::webkit::page::flush_history();
    }

    pub(crate) fn engine_quit_unanswered(&self, attempt: Option<&str>) {
        let Some(attempt) = crate::system_quit::EngineAttempt::from_arg(attempt) else {
            return;
        };
        let ended = self.system_quit.lock().unanswered(&attempt);
        self.apply_quit_end(ended);
    }

    pub(crate) fn resync_system_quit(&self) {
        let Some(engine) = self.engine() else {
            return;
        };
        let events = engine.events();
        let (seen, queued) = self.feed.quit_cancellations_in_flight().unwrap_or((0, 0));
        let batched = self
            .events_ahead
            .lock()
            .iter()
            .filter(|event| matches!(event, ardia_engine::EngineEvent::QuitCancelled))
            .count() as u64;
        let accounted = seen.saturating_sub(queued + batched);
        if accounted > self.quit_cancels_applied.swap(accounted, Ordering::AcqRel) {
            log::info!("a quit cancellation was lost to an event overflow");
            let ended = self.system_quit.lock().cancelled();
            self.engine_quit_ended(ended.app);
            if !events.engine_shutting_down() {
                self.leave_shutdown();
            }
        }
        if events.engine_shutting_down() {
            self.engine_will_shut_down();
        }
        let open = self.engine_quit_open();
        let ended = self.system_quit.lock().engine_holds(open.as_ref());
        if ended != crate::system_quit::Ended::default() {
            ardia_telemetry::counts::count("quit_answers_for_ended_attempts");
            log::info!("a system quit ended while its events were lost to an overflow");
        }
        self.apply_quit_end(ended);
    }

    fn engine_quit_open(&self) -> Option<crate::system_quit::EngineAttempt> {
        let (arg, _) = self.engine()?.events().open_quit()?;
        crate::system_quit::EngineAttempt::from_arg(arg.as_deref())
    }

    fn engine_quit_is_open(&self, attempt: &crate::system_quit::EngineAttempt) -> bool {
        self.engine().is_none() || self.engine_quit_open().as_ref() == Some(attempt)
    }

    pub(crate) fn terminate_requested(&self, attempt: Option<&str>) {
        let Some(attempt) = crate::system_quit::EngineAttempt::from_arg(attempt) else {
            return;
        };
        if !self.engine_quit_is_open(&attempt) {
            ardia_telemetry::counts::count("quit_answers_for_ended_attempts");
            log::info!("a system quit request arrived after that quit had already ended");
            return;
        }
        let step = self.system_quit.lock().requested(attempt.clone());
        match step {
            crate::system_quit::OnRequest::Replay => {}
            crate::system_quit::OnRequest::AnswerYes => {
                if !self.answer_engine_quit(true, &attempt) {
                    let engine_shutting_down = self
                        .engine()
                        .is_some_and(|engine| engine.events().engine_shutting_down());
                    let ended = self
                        .system_quit
                        .lock()
                        .automatic_yes_refused(engine_shutting_down);
                    self.apply_quit_end(ended);
                }
            }
            crate::system_quit::OnRequest::Ask { superseded } => {
                if superseded.is_some() {
                    ardia_telemetry::counts::count("quit_answers_for_ended_attempts");
                    log::info!(
                        "a newer system quit replaced the one the app was still asking about"
                    );
                }
                self.engine_quit_ended(superseded);
                self.ask_before_quitting(true);
            }
        }
    }

    pub(crate) fn quit_downloads_confirmed(&self) -> bool {
        self.quit_attempt
            .lock()
            .as_ref()
            .is_some_and(|attempt| attempt.downloads_confirmed)
    }

    pub fn quit_with_downloads_confirmed(&self, attempt: u64) {
        let current = match self.quit_attempt.lock().as_mut() {
            Some(pending) if pending.id == attempt => {
                pending.downloads_confirmed = true;
                true
            }
            _ => false,
        };
        if !current {
            ardia_telemetry::counts::count("quit_answers_for_ended_attempts");
            log::info!("quitting was confirmed for a quit that already ended");
            return;
        }
        self.finish_quit();
    }

    pub fn quit_with_downloads_declined(&self, attempt: u64) {
        log::info!("quitting stopped so the downloads can finish");
        self.end_quit_attempt(attempt);
    }

    pub fn webkit_downloads_in_progress(&self) -> u32 {
        let state = self.store.snapshot();
        let active = state
            .downloads
            .items()
            .iter()
            .filter(|download| {
                download.is_active() && crate::webkit::downloads::handles(download.id.as_str())
            })
            .count();
        u32::try_from(active).unwrap_or(u32::MAX)
    }

    pub fn quit_now(&self) {
        self.hold_for_quit();
        self.store.flush_soon();
        self.effect(ShellEffect::Quit);
    }

    pub fn downloads_in_progress(&self) -> u32 {
        let state = self.store.snapshot();
        let active = state
            .downloads
            .items()
            .iter()
            .filter(|download| download.is_active())
            .count();
        u32::try_from(active).unwrap_or(u32::MAX)
    }

    pub fn flush(&self) -> bool {
        self.store.flush(crate::events_pump::SHUTDOWN_FLUSH)
    }

    fn resolve_request(&self, request_id: &str, result: PermissionResult, remember: bool) {
        if result == PermissionResult::Accept {
            self.ensure_system_access_for(request_id);
        }
        if self.webkit_resolve_notification_permission(request_id, result, remember)
            || self.webkit_resolve_capture_permission(request_id, result, remember)
        {
            let tab = self.bridge.lock().prompts.settle_request(request_id);
            if let Some(tab) = tab {
                self.publish_prompts(&tab);
            }
            return;
        }
        let Some(engine) = self.engine() else {
            return;
        };
        let request = self.bridge.lock().prompts.request(request_id);
        note_request_answer(
            request.as_ref().map(|(_, kind)| *kind),
            &self.bridge.lock().prompts.permissions_of(request_id),
            result,
            remember,
        );
        let outcome = match request.map(|(_, kind)| kind) {
            Some(RequestKind::ExternalApp) => engine.resolve_external_app(
                request_id,
                result == PermissionResult::Accept,
                remember,
            ),
            _ => engine.resolve_permission(request_id, result, remember),
        };
        if let Err(problem) = outcome {
            log::warn!("couldn't answer {request_id}: {problem}");
        }
        let tab = self.bridge.lock().prompts.settle_request(request_id);
        if let Some(tab) = tab {
            self.publish_prompts(&tab);
        }
    }
}

fn note_request_answer(
    kind: Option<RequestKind>,
    permissions: &[String],
    result: PermissionResult,
    remember: bool,
) {
    use ardia_telemetry::counts::count;
    if kind == Some(RequestKind::ExternalApp) {
        count(match (result, remember) {
            (PermissionResult::Accept, true) => "external_app_allows_always",
            (PermissionResult::Accept, false) => "external_app_allows",
            _ => "external_app_declines",
        });
        return;
    }
    if !permissions.iter().any(|name| name == "multipleDownloads") {
        return;
    }
    count("multiple_download_asks");
    match result {
        PermissionResult::Accept => {
            count("multiple_download_allows");
            crate::library_actions::note_multiple_downloads_allowed();
        }
        PermissionResult::Deny => count("multiple_download_blocks"),
        PermissionResult::Dismiss => {}
    }
}

impl AppCoordinator {
    fn ensure_system_access_for(&self, request_id: &str) {
        let (permissions, tab) = {
            let bridge = self.bridge.lock();
            (
                bridge.prompts.permissions_of(request_id),
                bridge.prompts.request(request_id).map(|(tab, _)| tab),
            )
        };
        let window = tab.and_then(|tab| {
            self.store
                .snapshot()
                .tab(tab.as_str())
                .map(|t| t.window_id.clone())
        });
        if permissions.iter().any(|kind| kind == "notifications") {
            self.ensure_notification_permission(window.clone());
        }
        if permissions
            .iter()
            .any(|kind| kind == "location" || kind == "geolocation")
        {
            self.ensure_location_permission(window);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner {
    pub owner: ProfileOwner,
    pub certain: bool,
}

enum Intent {
    None,
    Navigate(TabId),
    NavigateIfMoved,
    Duplicate(TabId),
    DeleteProfile {
        profile: ProfileId,
        webkit_store: String,
        folder: String,
        engine_profile: Option<EngineProfileId>,
        shared_engine: Option<EngineProfileId>,
    },
    ShareProfileData {
        profile: ProfileId,
        previous_key: String,
        previous_folder: String,
        previous_engine: Option<EngineProfileId>,
    },
}

impl Intent {
    fn of(action: &Action, coordinator: &AppCoordinator) -> Self {
        match action {
            Action::Navigate { tab, .. } => Intent::Navigate(tab.clone()),
            Action::SetPinnedUrl { url: Some(_), .. } => Intent::NavigateIfMoved,
            Action::DuplicateTab { tab, .. } => Intent::Duplicate(tab.clone()),
            Action::DeleteProfile { profile } => {
                let state = coordinator.store.snapshot();
                let folder = crate::reconcile::canonical_profile_folder(&state, profile);
                let engine = coordinator.engine();
                let current_engine = coordinator
                    .engine_profile(profile)
                    .map(|id| (folder.clone(), id))
                    .or_else(|| {
                        coordinator
                            .bridge
                            .lock()
                            .lifecycle
                            .profiles
                            .orphaned
                            .iter()
                            .find(|(other, _)| {
                                crate::idle_profiles::same_folder(other, &folder, engine.as_deref())
                            })
                            .map(|(other, id)| (other.clone(), *id))
                    });
                let shared = state.profiles.keys().any(|other| {
                    other != profile
                        && (crate::idle_profiles::same_profile_folder(
                            &state,
                            other,
                            &folder,
                            engine.as_deref(),
                        ) || current_engine.as_ref().is_some_and(|(owner_folder, id)| {
                            coordinator.engine_profile(other) == Some(*id)
                                || crate::idle_profiles::same_profile_folder(
                                    &state,
                                    other,
                                    owner_folder,
                                    engine.as_deref(),
                                )
                        }))
                });
                let current_engine = current_engine.map(|(_, id)| id);
                Intent::DeleteProfile {
                    profile: profile.clone(),
                    webkit_store: state.engine_profile(profile),
                    folder,
                    engine_profile: (!shared).then_some(current_engine).flatten(),
                    shared_engine: shared.then_some(current_engine).flatten(),
                }
            }
            Action::ShareProfileData { profile, .. } => {
                let state = coordinator.store.snapshot();
                let previous_key = state.engine_profile(profile);
                let previous_folder = crate::reconcile::canonical_profile_folder(&state, profile);
                let engine = coordinator.engine();
                let previous_engine = coordinator.engine_profile(profile).or_else(|| {
                    coordinator
                        .bridge
                        .lock()
                        .lifecycle
                        .profiles
                        .orphaned
                        .iter()
                        .find(|(other, _)| {
                            crate::idle_profiles::same_folder(
                                other,
                                &previous_folder,
                                engine.as_deref(),
                            )
                        })
                        .map(|(_, id)| *id)
                });
                Intent::ShareProfileData {
                    profile: profile.clone(),
                    previous_key,
                    previous_folder,
                    previous_engine,
                }
            }
            _ => Intent::None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClosingPages {
    pub removed: Vec<TabId>,
    pub unloaded: Vec<TabId>,
}

impl ClosingPages {
    pub fn all(&self) -> Vec<TabId> {
        self.removed.iter().chain(&self.unloaded).cloned().collect()
    }
}

fn same_tabs(left: &[TabId], right: &[TabId]) -> bool {
    let left: HashSet<&TabId> = left.iter().collect();
    let right: HashSet<&TabId> = right.iter().collect();
    left == right
}

fn dispatched_counts(action: &Action) -> Vec<(&'static str, u64)> {
    match action {
        Action::ToggleSidebar { .. } => vec![("auto_hide_tabs_toggles", 1)],
        Action::NewTab { tab, .. } if tab.url.as_deref() == Some("chrome://settings") => {
            vec![("chrome_settings_opens", 1)]
        }
        Action::MoveBookmarks { ids, .. } if !ids.is_empty() => {
            vec![("bookmark_moves", 1), ("bookmarks_moved", ids.len() as u64)]
        }
        Action::UpdateSettings {
            patch,
            from_sync: false,
        } => match patch
            .get("busyTabWarnings")
            .and_then(serde_json::Value::as_bool)
        {
            Some(true) => vec![("busy_tab_warnings_turned_on", 1)],
            Some(false) => vec![("busy_tab_warnings_turned_off", 1)],
            None => Vec::new(),
        },
        _ => Vec::new(),
    }
}

pub fn action_name(action: &Action) -> String {
    let shown = format!("{action:?}");
    let end = shown.find([' ', '{', '(']).unwrap_or(shown.len());
    shown[..end].to_owned()
}

fn password_action(action: &str) -> Option<PasswordPromptAction> {
    Some(match action {
        "save" => PasswordPromptAction::Save,
        "update" => PasswordPromptAction::Update,
        "never" => PasswordPromptAction::Never,
        "nope" | "notNow" => PasswordPromptAction::Nope,
        "dismiss" => PasswordPromptAction::Dismiss,
        _ => return None,
    })
}

fn autofill_action(action: &str) -> Option<AutofillPromptAction> {
    Some(match action {
        "accept" => AutofillPromptAction::Accept,
        "decline" => AutofillPromptAction::Decline,
        "dismiss" => AutofillPromptAction::Dismiss,
        _ => return None,
    })
}

fn press_clock_seconds() -> f64 {
    #[cfg(target_os = "macos")]
    {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut now) } == 0 {
            return now.tv_sec as f64 + now.tv_nsec as f64 / 1e9;
        }
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1.0, |d| d.as_secs_f64())
}

impl AppCoordinator {
    fn clear_site_data_of(&self, tab: TabId) {
        let state = self.store.snapshot();
        let Some(listed) = state.tab(tab.as_str()) else {
            return;
        };
        let Some(origin) = ardia_ui::content::toolbar_menus::site_origin(&listed.url) else {
            return;
        };
        let host = origin.split("://").nth(1).unwrap_or(&origin).to_owned();
        let answer = self.ask_in_window(
            &listed.window_id,
            ardia_ui::Confirmation {
                title: format!("Clear cookies and site data for {host}?"),
                message: "You'll be signed out of this site, and its offline data will be deleted."
                    .to_owned(),
                confirm: "Clear".to_owned(),
                destructive: true,
            },
        );
        let profile = listed.profile_id.clone();
        let me = self.me.clone();
        self.spawn(async move {
            if !answer.await.unwrap_or(false) {
                return;
            }
            let Some(me) = me.upgrade() else {
                return;
            };
            let (Some(engine), Some(dir)) = (me.engine(), me.service_profile_dir(&profile)) else {
                return;
            };
            let carry_profile = me.store.snapshot().engine_profile(&profile);
            let reply = me.clear_one_site(engine, dir, carry_profile, origin.clone());
            let outcome = match reply.await {
                Ok(Ok(value)) => Some(value),
                Ok(Err(problem)) => {
                    log::warn!("site data for {origin} wasn't cleared: {problem}");
                    None
                }
                Err(_) => {
                    log::warn!("site data clear for {origin} did not finish");
                    None
                }
            };
            let (note, complete) = crate::site::site_clear_note(outcome.as_ref());
            if !complete {
                log::warn!("site data for {origin} was only partially cleared");
            }
            let now = me.store.snapshot();
            let same = now
                .tab(tab.as_str())
                .and_then(|t| ardia_ui::content::toolbar_menus::site_origin(&t.url))
                .is_some_and(|o| o == origin);
            if same {
                if outcome.is_some() {
                    me.reload(tab.clone(), false);
                }
                me.note_site_cleared(&tab, note);
            }
        });
    }

    fn note_leaving_new_tab(&self, tab: &TabId) {
        let from_new_tab = self
            .store
            .snapshot()
            .tab(tab.as_str())
            .is_some_and(|t| t.url.is_empty());
        let mut bridge = self.bridge.lock();
        let shown = bridge.new_tab_shown.remove(tab).is_some();
        if from_new_tab || shown {
            bridge.back_to_new_tab.insert(tab.clone());
        }
    }

    fn show_new_tab_behind(&self, tab: &TabId) -> bool {
        let state = self.store.snapshot();
        let Some(listed) = state.tab(tab.as_str()) else {
            return false;
        };
        let mut bridge = self.bridge.lock();
        if listed.live.can_go_back
            || listed.url.is_empty()
            || bridge.new_tab_shown.contains_key(tab)
            || !bridge.back_to_new_tab.contains(tab)
        {
            return false;
        }
        bridge.new_tab_shown.insert(
            tab.clone(),
            (
                listed.url.clone(),
                listed.title.clone(),
                listed.favicon.clone(),
            ),
        );
        drop(bridge);
        self.dispatch_quietly(Action::UpdatePage {
            tab: tab.clone(),
            update: PageUpdate {
                url: Some(String::new()),
                title: Some(String::new()),
                favicon: Some(None),
                ..PageUpdate::default()
            },
        });
        true
    }

    fn hide_new_tab(&self, tab: &TabId) -> bool {
        let Some((url, title, favicon)) = self.bridge.lock().new_tab_shown.remove(tab) else {
            return false;
        };
        self.dispatch_quietly(Action::UpdatePage {
            tab: tab.clone(),
            update: PageUpdate {
                url: Some(url),
                title: Some(title),
                favicon: Some(favicon),
                ..PageUpdate::default()
            },
        });
        true
    }
}

impl AppCoordinator {
    fn answer_password_prompt(
        &self,
        tab: TabId,
        generation: Option<u64>,
        action: String,
        username: Option<String>,
        password: Option<String>,
    ) {
        if self.webkit_resolve_password(&tab, &action, username.as_deref(), password.as_deref()) {
            if self.bridge.lock().prompts.clear_password(&tab) {
                self.publish_prompts(&tab);
            }
            return;
        }
        let Some(action) = password_action(&action) else {
            log::warn!("{action} isn't a password prompt answer");
            return;
        };
        let Some(shown) = self.bridge.lock().prompts.shown_password(&tab) else {
            log::info!("{tab} shows no password prompt to answer");
            return;
        };
        if generation.is_some_and(|clicked| clicked != shown.generation()) {
            ardia_telemetry::counts::count("prompt_answers_refused");
            log::info!("{tab}'s password prompt changed before the answer arrived");
            return;
        }
        if self.engine_tab_refuses(&tab, "answer the password prompt", |engine, id| {
            engine.resolve_shown_password_prompt(
                id,
                &shown,
                action,
                username.as_deref(),
                password.as_deref(),
            )
        }) {
            ardia_telemetry::counts::count("prompt_answers_refused");
            return;
        }
        if self.bridge.lock().prompts.clear_password(&tab) {
            self.publish_prompts(&tab);
        }
    }
}

impl UiHost for AppCoordinator {
    fn store(&self) -> &Arc<BrowserStore> {
        &self.store
    }

    fn dispatch(&self, action: Action) {
        if let Action::SetPopover {
            window,
            popover: Some(_),
        } = &action
        {
            self.close_popup(window);
        }
        if let Action::ActivateTab { tab } = &action {
            crate::launch_journey::note_switch_asked(&self.store.snapshot(), tab);
        }
        let asked_at = ardia_telemetry::ids::now_ms();
        let blank_tab = matches!(&action, Action::NewTab { tab, .. } if tab.url.is_none());
        let name = action_name(&action);
        match self.dispatch_action(action) {
            Ok(outcome) if blank_tab => {
                if let Some(tab) = outcome.tab {
                    ardia_telemetry::journeys::begin_new_tab(
                        tab.as_str(),
                        asked_at,
                        ardia_telemetry::ids::now_ms(),
                    );
                }
            }
            Ok(_) => {}
            Err(problem) => log::debug!("{name} changed nothing: {problem}"),
        }
    }

    fn note_typed_navigation(&self, tab: &TabId, url: &str) {
        self.note_typed_intent(tab, url);
    }

    fn note_bar_load(&self, tab: &TabId) {
        self.note_load_focus(tab, crate::load_focus::LoadFrom::Bar);
    }

    fn is_launch_card(&self, tab: &TabId) -> bool {
        self.bridge.lock().launch_cards.contains(tab)
    }

    fn sleep_tabs_from_menu(&self, tabs: Vec<TabId>) {
        self.bridge.lock().lifecycle.note_menu_sleeps(
            &tabs,
            ardia_state::store::now_ms(),
            crate::counted::token(),
        );
        self.dispatch(Action::SleepTabs { tabs });
    }

    fn navigate(&self, _window: WindowId, tab: TabId, input: String) {
        ardia_telemetry::journeys::begin_navigate(tab.as_str(), ardia_telemetry::ids::now_ms());
        self.bridge.lock().new_tab_shown.remove(&tab);
        self.dispatch(Action::Navigate { tab, input });
    }

    fn go_back(&self, tab: TabId) {
        if self.back_from_internal_page(&tab) || self.go_back_across_engines(&tab) {
            return;
        }
        if self.show_new_tab_behind(&tab) {
            return;
        }
        if self.webkit_go_back(&tab) {
            return;
        }
        self.with_engine_tab(&tab, "go back", |engine, id| engine.go_back(id));
    }

    fn go_forward(&self, tab: TabId) {
        if self.hide_new_tab(&tab) || self.webkit_go_forward(&tab) {
            return;
        }
        self.with_engine_tab(&tab, "go forward", |engine, id| engine.go_forward(id));
    }

    fn clear_site_data(&self, tab_id: TabId) {
        self.clear_site_data_of(tab_id);
    }

    fn page_holds_pointer(&self, tab_id: &TabId) -> bool {
        self.engine_tab(tab_id).is_some_and(|tab| {
            crate::pointer_hold::HOLDS
                .lock()
                .is_ok_and(|holds| holds.holds(tab))
        })
    }

    fn back_to_new_tab(&self, tab_id: &TabId) -> bool {
        self.bridge.lock().back_to_new_tab.contains(tab_id)
    }

    fn page_full_screen_takes_window(&self, tab_id: &TabId) -> bool {
        !crate::webkit::page::has(tab_id)
    }

    fn exit_page_full_screen(&self, tab_id: TabId) {
        if crate::webkit::page::has(&tab_id) {
            crate::webkit::page::exit_fullscreen(&tab_id);
            return;
        }
        self.with_engine_tab(&tab_id, "leave full screen", |engine, tab| {
            engine.tab_command(tab, ardia_engine::TabCommand::ExitFullscreen)
        });
    }

    fn window_transitions(&self, window_id: &WindowId) -> u64 {
        self.engine_window(window_id)
            .and_then(|engine_window| self.hosted_native_window(engine_window))
            .map_or(0, |native| {
                crate::acted_full_screen::transitions(native.handle())
            })
    }

    fn cover_page(
        &self,
        tab_id: TabId,
        keep_shape: bool,
    ) -> futures::channel::oneshot::Receiver<Option<u64>> {
        let (tx, rx) = futures::channel::oneshot::channel();
        let (Some(engine_tab), Some(engine)) = (self.engine_tab(&tab_id), self.engine()) else {
            let _ = tx.send(None);
            return rx;
        };
        let reply = engine.cover_page(engine_tab, keep_shape);
        self.spawn(async move {
            let _ = tx.send(reply.await.ok().flatten());
        });
        rx
    }

    fn uncover_page(&self, tab_id: TabId, cover: u64, fade: bool) {
        if let (Some(engine_tab), Some(engine)) = (self.engine_tab(&tab_id), self.engine()) {
            let _ = engine.uncover_page(engine_tab, cover, fade);
        }
    }

    fn page_draw_state(
        &self,
        tab_id: TabId,
    ) -> futures::channel::oneshot::Receiver<Option<ardia_ui::host::PageDrawState>> {
        let (tx, rx) = futures::channel::oneshot::channel();
        let reply = self.evaluate_page(&tab_id, PAGE_DRAW_STATE_SCRIPT);
        self.spawn(async move {
            let drawn = reply.await.and_then(|value| {
                let list = value.as_array()?;
                Some(ardia_ui::host::PageDrawState {
                    width: list.first()?.as_f64()?,
                    height: list.get(1)?.as_f64()?,
                    full_screen: list.get(2)?.as_bool()?,
                })
            });
            let _ = tx.send(drawn);
        });
        rx
    }

    fn move_window_to_display(&self, window_id: WindowId, display: String) {
        if !self.config.hosts_native_windows {
            return;
        }
        let (Some(engine_window), Some(engine)) = (self.engine_window(&window_id), self.engine())
        else {
            return;
        };
        if let Ok(native) = engine.native_window_handle(engine_window) {
            crate::acted_full_screen::move_to_display(native.handle(), display);
        }
    }

    fn act_window_full_screen(&self, window_id: WindowId, on: bool) {
        let (Some(engine_window), Some(engine)) = (self.engine_window(&window_id), self.engine())
        else {
            return;
        };
        if let Err(problem) = engine.set_acted_fullscreen(engine_window, on) {
            log::debug!("{window_id} couldn't act out full screen: {problem}");
        }
        if self.config.hosts_native_windows
            && let Ok(native) = engine.native_window_handle(engine_window)
        {
            crate::acted_full_screen::act(native.handle(), on);
        }
    }

    fn new_tab_shown(&self, tab_id: &TabId) -> bool {
        self.bridge.lock().new_tab_shown.contains_key(tab_id)
    }

    fn reload(&self, tab: TabId, ignore_cache: bool) {
        if self.reload_internal_page(&tab) {
            return;
        }
        self.note_reload(&tab);
        if self.webkit_reload(&tab, ignore_cache) {
            return;
        }
        let Some(engine_tab) = self.engine_tab(&tab) else {
            self.retry_unmaterialized_tab(&tab, ignore_cache);
            return;
        };
        let Some(engine) = self.engine() else {
            log::debug!("{tab} has no page yet to reload");
            return;
        };
        let result = if ignore_cache {
            engine.reload_ignoring_cache(engine_tab)
        } else {
            engine.reload(engine_tab)
        };
        match result {
            Ok(()) => {
                self.bridge.lock().hard_reload_on_bind.remove(&tab);
            }
            Err(ardia_engine::EngineError::Failed(message))
                if message.contains("still opening") =>
            {
                let mut bridge = self.bridge.lock();
                if ignore_cache {
                    bridge.hard_reload_on_bind.insert(tab);
                } else {
                    bridge.hard_reload_on_bind.remove(&tab);
                }
            }
            Err(problem) if problem.is_gone() => {
                let eligible = self.store.read(|state| {
                    state.tab(tab.as_str()).is_some_and(|listed| {
                        !listed.page.is_asleep()
                            && !matches!(
                                listed.page.kind,
                                ardia_state::model::PageKind::Frozen { .. }
                            )
                    })
                });
                let mut bridge = self.bridge.lock();
                if ignore_cache && eligible {
                    bridge.hard_reload_on_bind.insert(tab);
                } else {
                    bridge.hard_reload_on_bind.remove(&tab);
                }
            }
            Err(problem) => {
                log::warn!("{tab} couldn't reload: {problem}");
            }
        }
    }

    fn stop_loading(&self, tab: TabId) {
        self.bridge.lock().hard_reload_on_bind.remove(&tab);
        if self.internal_page_of(&tab).is_some()
            || self.shows_plugin_page(&tab)
            || self.webkit_stop(&tab)
        {
            return;
        }
        self.with_engine_tab(&tab, "stop", |engine, id| engine.stop(id));
    }

    fn set_muted(&self, tab: TabId, muted: bool) {
        self.dispatch(Action::SetMuted { tab, muted });
    }

    fn set_zoom(&self, tab: TabId, factor: f64) {
        self.dispatch(Action::SetZoom { tab, zoom: factor });
    }

    fn zoom_step(&self, tab: TabId, direction: i32) {
        let direction = direction.clamp(-1, 1);
        if self.webkit_zoom_step(&tab, direction) {
            return;
        }
        self.with_engine_tab(&tab, "zoom", |engine, id| engine.zoom_step(id, direction));
    }

    fn find_in_page(&self, tab: TabId, query: String, forward: bool) {
        let state = self.store.snapshot();
        let current = state
            .tab(tab.as_str())
            .map(|t| t.live.find.clone())
            .unwrap_or_default();
        let fresh = current.query != query;
        self.dispatch(Action::SetFind {
            tab: tab.clone(),
            find: FindState {
                open: true,
                query: query.clone(),
                count: if fresh { None } else { current.count },
                ..current
            },
        });
        if self.webkit_find(&tab, &query, forward) {
        } else if query.is_empty() {
            self.with_engine_tab(&tab, "stop finding", |engine, id| engine.stop_finding(id));
        } else {
            self.with_engine_tab(&tab, "find", |engine, id| engine.find(id, &query, forward));
        }
    }

    fn replace_in_page(&self, tab: TabId, query: String, replacement: String, all: bool) {
        self.replace_in_tab(tab, query, replacement, all);
    }

    fn replace_note(&self, tab: &TabId) -> Option<ardia_ui::host::ReplaceNote> {
        self.replace_note_of(tab)
    }

    fn stop_finding(&self, tab: TabId) {
        if !self.webkit_stop_finding(&tab) {
            self.with_engine_tab(&tab, "stop finding", |engine, id| engine.stop_finding(id));
        }
        self.dispatch(Action::SetFind {
            tab,
            find: FindState::default(),
        });
    }

    fn show_devtools_panel(&self, tab: TabId, panel: ardia_ui::DevToolsPanel) {
        if let Err(problem) = self.show_devtools_for(&tab, panel) {
            log::debug!("DevTools didn't open its panel: {problem}");
        }
    }

    fn jump_to_selection(&self, tab: TabId) {
        self.jump_to_selection_in(&tab);
    }

    fn run_app_command(&self, window: WindowId, command: &str) {
        if let Err(problem) = self.run_command_at(command, None, Some(window), None) {
            log::debug!("{command} didn't run: {problem}");
        }
    }

    fn toggle_devtools(&self, tab: TabId) {
        let open = self.devtools_open(&tab);
        self.with_engine_tab(&tab, "toggle DevTools", |engine, id| {
            if open {
                engine.close_devtools(id)
            } else {
                engine.show_devtools(id)
            }
        });
    }

    fn enter_pip(&self, tab: TabId) {
        if self.webkit_set_pip(&tab, true, false) {
            return;
        }
        let (Some(engine_tab), Some(engine)) = (self.engine_tab(&tab), self.engine()) else {
            return;
        };
        let reply = engine.enter_pip(engine_tab, press_clock_seconds());
        self.spawn(async move {
            if let Err(problem) = reply.await {
                log::debug!("picture in picture didn't start: {problem}");
            }
        });
    }

    fn show_cast(&self, tab: TabId) {
        self.with_engine_tab(&tab, "cast", |engine, id| {
            engine.show_cast_dialog(id).map(|_| ())
        });
    }

    fn share_tab(&self, tab: TabId) {
        let state = self.store.snapshot();
        let Some(url) = state
            .tab(tab.as_str())
            .map(|t| t.url.clone())
            .filter(|url| !url.is_empty())
        else {
            return;
        };
        self.share_url(&tab, &url);
    }

    fn open_page_in(&self, tab_id: TabId, engine: ardia_state::model::PageEngine) {
        self.open_page_in_engine(&tab_id, engine, Some(Some(engine)), true);
    }

    fn toggle_page_engine(&self, tab_id: TabId) {
        self.toggle_engine_of(&tab_id);
    }

    fn retiring_page(&self, tab_id: TabId) -> Option<ardia_ui::host::RetiringPage> {
        self.retiring_page_of(&tab_id)
    }

    fn reset_page_engine(&self, tab_id: TabId) {
        let state = self.store.snapshot();
        let url = state
            .tab(tab_id.as_str())
            .map(|tab| ardia_state::engines::current_url(tab).to_owned())
            .unwrap_or_default();
        let engine = ardia_state::engines::recommended_engine_for(&state.settings, &url);
        self.open_page_in_engine(&tab_id, engine, Some(None), true);
    }

    fn set_engine_mode(&self, mode: ardia_state::settings::EngineMode) {
        self.change_engine_mode(mode);
    }

    fn engine_mode_switching(&self) -> bool {
        self.engine_mode_pending().is_some()
    }

    fn offers_engine_choice(&self) -> bool {
        self.offers_webkit()
    }

    fn webkit_passkey_access(&self) -> ardia_ui::settings::engines::PasskeyAccess {
        self.webkit_passkey_access_now()
    }

    fn request_webkit_passkey_access(&self) {
        self.request_passkey_access();
    }

    fn webkit_passkey_requesting(&self) -> bool {
        self.passkey_request_pending()
    }

    fn tab_native_views(&self, tab_id: TabId) -> Option<HostTabView> {
        self.tab_views(&tab_id)
    }

    fn devtools_layout(
        &self,
        tab_id: TabId,
        size: [f32; 2],
    ) -> Option<ardia_engine::DevToolsLayout> {
        if !self.devtools_open(&tab_id) {
            return None;
        }
        let engine_tab = self.engine_tab(&tab_id)?;
        let engine = self.engine()?;
        engine
            .devtools_layout(
                engine_tab,
                ardia_engine::Size {
                    width: f64::from(size[0]),
                    height: f64::from(size[1]),
                },
            )
            .ok()
    }

    fn page_frame(&self, tab_id: &TabId) -> Option<ardia_engine::PageFrame> {
        if self.backend != EngineBackend::Mac {
            return None;
        }
        let engine_tab = self.engine_tab(tab_id)?;
        let side = self.side.get()?;
        let engine = self.engine()?;
        let side = side.borrow();
        let view = side.views.get(&engine_tab)?;
        engine.page_frame(view).ok()
    }

    fn icon_theme_for(&self, tab_id: TabId) -> Option<IconTheme> {
        let cached = self.bridge.lock().icon_themes.get(&tab_id).copied();
        cached.or_else(|| {
            self.store
                .snapshot()
                .tab(tab_id.as_str())
                .and_then(|t| t.live.icon_theme)
        })
    }

    fn download_command(&self, download_id: String, command: DownloadCommand) {
        let profile_dir = self
            .store
            .snapshot()
            .downloads
            .get(&download_id)
            .and_then(|d| d.profile.clone())
            .unwrap_or_default();
        self.command_download(download_id, profile_dir, command);
    }

    fn toast_command(&self, command: &str) -> bool {
        if command == ardia_ui::popovers::toast::ENGINE_VIDEO_SETTINGS_ACTION {
            crate::webkit::telemetry::note_engine_mode_video_notice(true);
            self.effect(ShellEffect::OpenSettings(Some(
                ardia_ui::settings::SettingsDestination::pane(
                    ardia_ui::settings::rows::Pane::General,
                ),
            )));
            return true;
        }
        crate::config_problems::toast_command(command)
            || self.password_app_toast_command(command)
            || self.busy_toast_command(command)
            || self.quote_link_command(command)
    }

    fn toast_copied_url(&self, tab: TabId, message: String) -> bool {
        self.toast_copied_url_of(tab, message)
    }

    fn awaits_first_page(&self, tab: &TabId) -> bool {
        let shown = self
            .store
            .snapshot()
            .tab(tab.as_str())
            .is_some_and(|t| !t.url.is_empty() && t.url != "about:blank");
        shown
            && self
                .engine_tab(tab)
                .zip(self.engine())
                .and_then(|(engine_tab, engine)| engine.tab_info(engine_tab).ok())
                .is_some_and(|info| info.loading && info.committed_initial)
    }

    fn reveal_path(&self, path: String) {
        #[cfg(target_os = "macos")]
        if let Err(problem) =
            ardia_engine::macos::platform::reveal_in_finder(&[std::path::PathBuf::from(&path)])
        {
            log::warn!("couldn't show {path} in Finder: {problem}");
        }
        #[cfg(not(target_os = "macos"))]
        log::info!("revealing {path} isn't supported here yet");
    }

    fn resolve_permission(&self, request_id: String, result: PermissionResult, remember: bool) {
        self.resolve_request(&request_id, result, remember);
    }

    fn resolve_password_prompt(
        &self,
        tab: TabId,
        action: String,
        username: Option<String>,
        password: Option<String>,
    ) {
        self.answer_password_prompt(tab, None, action, username, password);
    }

    fn resolve_shown_password_prompt(
        &self,
        tab: TabId,
        generation: u64,
        action: String,
        username: Option<String>,
        password: Option<String>,
    ) {
        self.answer_password_prompt(tab, Some(generation), action, username, password);
    }

    fn resolve_autofill_prompt(&self, tab: TabId, prompt_id: i64, action: String) {
        if self.webkit_resolve_autofill(&tab, prompt_id, &action) {
            return;
        }
        let Some(action) = autofill_action(&action) else {
            log::warn!("{action} isn't an autofill answer");
            return;
        };
        if self.engine_tab_refuses(&tab, "answer autofill", |engine, id| {
            engine.resolve_autofill_prompt(id, prompt_id, action)
        }) {
            ardia_telemetry::counts::count("prompt_answers_refused");
            return;
        }
        if self
            .bridge
            .lock()
            .prompts
            .clear_autofill(&tab, Some(prompt_id))
        {
            self.publish_prompts(&tab);
        }
    }

    fn execute_extension_action(&self, tab: TabId, extension_id: String) {
        self.run_extension_action(&tab, &extension_id);
    }

    fn open_little_ardia_in_main(&self, window_id: WindowId) {
        self.dispatch(Action::PromoteLittleArdia { window: window_id });
    }

    fn open_utility_window(&self, kind: UtilityWindowKind) {
        self.effect(ShellEffect::OpenUtility(kind));
    }

    fn start_import(&self, source: String, profile_id: ProfileId) {
        crate::import::start(self, source, profile_id);
    }

    fn request_window_close(&self, window_id: WindowId) {
        self.dispatch(Action::CloseWindow { window: window_id });
    }

    fn favicon_image(&self, profile: &ProfileId, url: &str) -> Option<Arc<gpui::Image>> {
        AppCoordinator::favicon_image(self, profile, url)
    }

    fn pinned_backdrop(
        &self,
        icon: &ardia_ui::primitives::favicon::Favicon,
        look: ardia_ui::host::PinnedBackdrop,
    ) -> Option<Arc<gpui::Image>> {
        AppCoordinator::pinned_backdrop(self, icon, look)
    }

    fn favicon_inker(&self, url: &str) -> Option<ardia_ui::primitives::favicon::FaviconInker> {
        AppCoordinator::favicon_inker(self, url)
    }

    fn live(&self) -> Option<Arc<ardia_state::live::LiveState>> {
        crate::live::hub().map(|hub| hub.snapshot())
    }

    fn live_command(&self, command: ardia_state::live::LiveCommand) {
        if let Some(hub) = crate::live::hub() {
            hub.command(command);
        }
    }

    fn report(&self) -> Option<Arc<ardia_ui::report::state::ReportView>> {
        crate::report::hub().map(|hub| hub.view())
    }

    fn report_command(&self, command: ardia_ui::report::state::ReportCommand) {
        self.start_report().command(command);
    }

    fn report_record(&self, window: &mut gpui::Window, cx: &mut gpui::App) {
        let hub = std::sync::Arc::clone(self.start_report());
        let Some(me) = self.weak().upgrade() else {
            return;
        };
        let host: std::sync::Arc<dyn ardia_ui::host::UiHost> = me;
        #[cfg(target_os = "macos")]
        crate::recorder::start(&hub, host, window, cx);
        #[cfg(not(target_os = "macos"))]
        let _ = (hub, host, window, cx);
    }

    fn report_player(&self, path: Option<&str>) -> Option<ardia_engine::NativeViewHandle> {
        #[cfg(target_os = "macos")]
        {
            match path {
                Some(path) => crate::recorder::open_player(path),
                None => {
                    crate::recorder::close_player();
                    None
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = path;
            None
        }
    }

    fn calendar(&self) -> Option<Arc<ardia_ui::live::CalendarView>> {
        crate::calendar::hub().map(|hub| hub.view())
    }

    fn calendar_command(&self, command: ardia_ui::live::CalendarCommand) {
        if let Some(hub) = crate::calendar::hub() {
            hub.command(command);
        }
    }

    fn live_status_text(&self, folder: &str) -> String {
        crate::live::hub().map_or_else(String::new, |hub| hub.status_text(folder))
    }

    fn symbol_image(
        &self,
        request: ardia_ui::icon_picker::symbols::SymbolRequest<'_>,
    ) -> Option<Arc<gpui::Image>> {
        crate::symbols::symbol_image(request)
    }

    fn open_file(&self, window_id: WindowId) {
        if let Err(problem) = self.choose_files_to_open(Some(window_id)) {
            log::debug!("Open File didn't start: {problem}");
        }
    }

    fn page_command(&self, tab_id: TabId, command: ardia_ui::PageCommand) {
        if let Err(problem) = self.run_page_command(&tab_id, command) {
            log::debug!("{command:?} didn't run: {problem}");
        }
    }

    fn run_bookmarklet(&self, tab_id: TabId, url: String) {
        self.run_bookmarklet_in(&tab_id, &url);
    }

    fn start_dictation(&self) {
        crate::ntp_extras::start_dictation();
    }

    fn power_up_frame(
        &self,
        request: &ardia_ui::ntp::power_up::PowerUpRequest,
    ) -> Option<ardia_ui::ntp::power_up::PowerUpFrame> {
        crate::power_up::frame(request)
    }

    fn search_suggestions(
        &self,
        profile_id: ProfileId,
        url: String,
    ) -> futures::channel::oneshot::Receiver<Option<String>> {
        self.fetch_search_suggestions(&profile_id, url)
    }

    fn ntp_extras(&self) -> ardia_state::ntp_extras::NtpExtras {
        self.config
            .data_dir
            .as_deref()
            .map(crate::ntp_extras::extras)
            .unwrap_or_default()
    }

    fn sharing(&self) -> bool {
        self.config
            .data_dir
            .as_deref()
            .is_some_and(crate::ntp_extras::sharing)
    }

    fn set_sharing(
        &self,
        on: bool,
        source: ardia_telemetry::SharingSource,
        placement: Option<ardia_telemetry::AskPlacement>,
    ) {
        crate::webkit::telemetry::set_allowed(on);
        if let Some(dir) = self.config.data_dir.as_deref() {
            crate::ntp_extras::set_sharing(dir, on, source, placement);
        }
    }

    fn default_browser(&self) -> Option<bool> {
        let coordinator = self.weak();
        crate::system_probe::cached_default_browser(move || {
            if let Some(coordinator) = coordinator.upgrade() {
                coordinator
                    .signal
                    .emit(ardia_ui::host_data::HostTopics::SYNC);
            }
        })
    }

    fn make_default_browser(&self) {
        let consent = ardia_telemetry::counts::consent_in_scope();
        ardia_telemetry::counts::add_for(consent.as_ref(), "default_browser_prompts_opened", 1);
        if !self.config.background {
            let coordinator = self.weak();
            crate::system_probe::make_default_browser(move || {
                if crate::system_probe::reprobe_default_browser() {
                    ardia_telemetry::counts::add_for(
                        consent.as_ref(),
                        "default_browser_prompts_accepted",
                        1,
                    );
                }
                if let Some(coordinator) = coordinator.upgrade() {
                    coordinator
                        .signal
                        .emit(ardia_ui::host_data::HostTopics::SYNC);
                }
            });
        }
        self.signal.emit(ardia_ui::host_data::HostTopics::SYNC);
    }

    fn open_at_login(&self) -> Option<ardia_ui::LoginItemState> {
        let coordinator = self.weak();
        let item = crate::system_probe::cached_login_item(move || {
            if let Some(coordinator) = coordinator.upgrade() {
                coordinator
                    .signal
                    .emit(ardia_ui::host_data::HostTopics::SYNC);
            }
        })?;
        Some(ardia_ui::LoginItemState {
            on: item.shown_on(),
            needs_approval: item == crate::system_probe::LoginItem::RequiresApproval,
        })
    }

    fn settings_value(
        &self,
        query: &ardia_ui::settings::data::SettingsQuery,
    ) -> Option<serde_json::Value> {
        self.settings_value_of(query)
    }

    fn settings_revision(&self, query: &ardia_ui::settings::data::SettingsQuery) -> Option<u64> {
        self.settings_revision_of(query)
    }

    fn settings_call(
        &self,
        call: ardia_ui::settings::data::SettingsCall,
    ) -> ardia_ui::settings::data::CallReply {
        self.run_settings_call(call)
    }

    fn app_icon_count(&self) -> usize {
        crate::app_icon_choice::VARIANTS.len()
    }

    fn app_icons(&self) -> Vec<ardia_ui::AppIconChoice> {
        crate::app_icon_choice::VARIANTS
            .iter()
            .map(|variant| ardia_ui::AppIconChoice {
                id: variant.id.to_owned(),
                name: variant.name.to_owned(),
                flat: variant.flat,
                preview: crate::app_icon_choice::preview(variant.id),
            })
            .collect()
    }

    fn current_app_icon(&self) -> Option<String> {
        Some(crate::app_icon_choice::current().to_owned())
    }

    fn set_app_icon(&self, id: String) {
        crate::app_icon_choice::set(&id, true);
        self.signal.emit(ardia_ui::host_data::HostTopics::SYNC);
    }

    fn about(&self) -> Option<ardia_ui::AboutInfo> {
        Some(ardia_ui::AboutInfo {
            app_version: crate::cli::current_app_version(),
            chromium_version: self
                .engine()
                .and_then(|engine| engine.chromium_version().ok()),
        })
    }

    fn profile_flags(&self, profile: &ProfileId) -> Option<ardia_ui::ProfileFlags> {
        self.engine_profile_flags(profile)
    }

    fn set_profile_flag(&self, profile: ProfileId, flag: ardia_ui::ProfileFlagKind, on: bool) {
        self.write_profile_flag(&profile, flag, on);
    }

    fn plugin_rows(&self) -> Vec<ardia_ui::PluginRow> {
        let Some(service) = self.plugins.lock().clone() else {
            return Vec::new();
        };
        let mut rows: Vec<ardia_ui::PluginRow> = service
            .listings()
            .into_iter()
            .map(|(name, active, problems)| ardia_ui::PluginRow {
                name,
                active,
                problems,
            })
            .collect();
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        rows
    }

    fn plugin_folder(&self) -> Option<String> {
        let service = self.plugins.lock().clone()?;
        Some(service.folders().user_root().to_string_lossy().into_owned())
    }

    fn turn_plugin_off(&self, name: String) {
        if let Some(service) = self.plugins.lock().clone() {
            service.turn_plugin_off(&name);
        }
        self.signal.emit(ardia_ui::host_data::HostTopics::PLUGINS);
    }

    fn download_settings(&self, profile: &ProfileId) -> Option<ardia_ui::DownloadSettings> {
        self.cached_download_settings(profile)
    }

    fn set_download_settings(
        &self,
        profiles: Vec<ProfileId>,
        folder: Option<String>,
        ask_where_to_save: Option<bool>,
    ) {
        self.write_download_settings(profiles, folder, ask_where_to_save);
    }

    fn app_links(
        &self,
        profile: &ProfileId,
    ) -> Option<Vec<ardia_ui::settings::automations::AppLink>> {
        self.app_links_for(profile)
    }

    fn remove_app_link(&self, profile: ProfileId, origin: String, scheme: String) {
        self.drop_app_link(profile, origin, scheme);
    }

    fn recent_source_apps(&self) -> Vec<ardia_state::air_traffic::SourceApp> {
        self.recent_link_apps()
    }

    fn live_connect(
        &self,
        request: ardia_ui::settings::automations::LiveConnect,
    ) -> futures::channel::mpsc::UnboundedReceiver<ardia_ui::settings::automations::ConnectProgress>
    {
        self.start_live_connect(request)
    }

    fn cancel_live_connect(&self) {
        self.stop_live_connect();
    }

    fn automation_rules(&self) -> ardia_ui::settings::automations::AutomationRulesView {
        self.automation_rules_view()
    }

    fn approve_automation_rule(&self, key: String) {
        self.approve_rule(&key);
    }

    fn revoke_automation_rule(&self, key: String) {
        self.revoke_approved_rule(&key);
    }

    fn automation_approved(&self, key: &str) -> bool {
        self.is_automation_approved(key)
    }

    fn hook_omnibox_providers(&self) -> Vec<ardia_state::omnibox::providers::PluginProvider> {
        self.hook_providers()
    }

    fn query_hook_omnibox_provider(
        &self,
        id: &str,
        text: &str,
    ) -> futures::channel::oneshot::Receiver<Vec<ardia_state::omnibox::providers::ProviderRow>>
    {
        self.query_hook_provider(id, text)
    }

    fn set_open_at_login(&self, on: bool) {
        if !self.config.background {
            crate::system_probe::set_open_at_login(on);
        }
        crate::system_probe::forget_login_item();
        self.signal.emit(ardia_ui::host_data::HostTopics::SYNC);
    }

    fn change_ntp_extras(&self, change: ardia_state::ntp_extras::NtpExtrasChange) {
        if let Some(dir) = self.config.data_dir.as_deref() {
            crate::ntp_extras::change(dir, change);
        }
    }

    fn export_bookmarks(&self, window_id: WindowId, profile_id: ProfileId) {
        self.export_bookmarks_of(&window_id, &profile_id);
    }

    fn confirm_in_window(
        &self,
        window_id: WindowId,
        question: ardia_ui::Confirmation,
    ) -> futures::channel::oneshot::Receiver<bool> {
        self.ask_in_window(&window_id, question)
    }

    #[cfg(target_os = "macos")]
    fn confirm_attached(
        &self,
        window: &mut gpui::Window,
        question: ardia_ui::Confirmation,
    ) -> futures::channel::oneshot::Receiver<bool> {
        self.ask_attached(window, question)
    }

    fn clear_browsing_data(
        &self,
        profile_id: ProfileId,
        request: ardia_ui::ClearBrowsingData,
    ) -> futures::channel::oneshot::Receiver<bool> {
        self.clear_browsing_data_for(profile_id, request)
    }

    fn show_menu(
        &self,
        items: Vec<ardia_ui::NativeMenuItem>,
    ) -> Option<futures::channel::oneshot::Receiver<Option<String>>> {
        cfg!(target_os = "macos").then(|| self.native_menu(items))
    }

    fn native_menus(&self) -> bool {
        cfg!(target_os = "macos")
    }

    fn prompt_in_window(
        &self,
        window: WindowId,
        prompt: ardia_ui::TextPrompt,
    ) -> Option<futures::channel::oneshot::Receiver<Option<String>>> {
        Some(self.prompt_in(&window, prompt))
    }

    fn arc_themes(&self) -> futures::channel::oneshot::Receiver<Vec<ardia_ui::ArcThemeChoice>> {
        let (answer, reply) = futures::channel::oneshot::channel();
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let spawned = std::thread::Builder::new()
            .name("arc-themes".into())
            .spawn(move || {
                let spaces = home
                    .map(|home| crate::arc_themes::read_spaces(&home))
                    .unwrap_or_default();
                let choices = spaces
                    .into_iter()
                    .map(|space| ardia_ui::ArcThemeChoice {
                        title: space.title(),
                        swatch: crate::arc_themes::accent_rgb(&space.theme),
                        id: space.id,
                        theme: space.theme,
                    })
                    .collect();
                let _ = answer.send(choices);
            });
        if let Err(error) = spawned {
            log::warn!("couldn't start the Arc theme reader: {error}");
        }
        reply
    }

    fn page_favicon(&self, profile: &ProfileId, url: &str) -> Option<Arc<gpui::Image>> {
        AppCoordinator::page_favicon(self, profile, url)
    }

    fn page_favicon_inker(
        &self,
        profile: &ProfileId,
        url: &str,
    ) -> Option<ardia_ui::primitives::favicon::FaviconInker> {
        AppCoordinator::page_favicon_inker(self, profile, url)
    }

    fn file_icon(&self, path: &str, points: f32) -> Option<Arc<gpui::Image>> {
        self.cached_file_icon(path, points)
    }

    fn open_path(&self, path: String) {
        self.open_file_path(&path);
    }

    fn open_download(&self, path: String) {
        self.open_download_file(&path);
    }

    fn move_to_trash(
        &self,
        request: ardia_state::downloads::TrashRequest,
    ) -> futures::channel::oneshot::Receiver<bool> {
        self.trash_download(request)
    }

    fn opens_when_done(&self, download_id: &str) -> bool {
        self.opening_when_done(download_id)
    }

    fn toggle_open_when_done(&self, download_id: String) {
        self.toggle_opening_when_done(download_id);
    }

    fn scrolled_down(&self, tab_id: &TabId) -> bool {
        self.bridge.lock().scrolled_down.contains(tab_id)
    }

    fn reveal_toolbar(&self, tab_id: &TabId) {
        if self.bridge.lock().scrolled_down.remove(tab_id) {
            crate::telemetry_events::note_toolbar_shown(tab_id.as_str());
            self.signal.emit(ardia_ui::host_data::HostTopics::PAGE);
        }
    }

    fn media_session(&self, tab_id: &TabId) -> Option<ardia_ui::media::session::Session> {
        self.media_session_of(tab_id)
    }

    fn media_action(&self, tab_id: TabId, action: ardia_ui::media::session::MediaAction) {
        self.run_media_action(tab_id, action);
    }

    fn dismiss_player(&self, tab_id: TabId) {
        self.dismiss_media_player(&tab_id);
    }

    fn live_pointer(&self, window: &mut gpui::Window) -> Option<gpui::Point<gpui::Pixels>> {
        crate::hover_wake::live_pointer_in(window)
    }

    fn wake_tab_on_hover(&self, tab_id: &TabId, consent: Option<ardia_telemetry::Consent>) {
        let tab = tab_id.clone();
        self.post(move |me| {
            me.wake_on_hover(&tab, consent, ardia_state::store::now_ms());
        });
    }

    fn shows_mini_player(&self, tab_id: &TabId) -> bool {
        self.shows_mini_player_for(tab_id)
    }

    fn hover_player_waits_for_playback(&self, tab_id: &TabId) -> bool {
        self.hover_player_waits_for_playback_for(tab_id)
    }

    fn sidebar_player_tab(&self, window_id: &WindowId, profile_id: &ProfileId) -> Option<TabId> {
        self.sidebar_player_for(window_id, profile_id)
    }

    fn media_pip_open(&self, tab_id: &TabId) -> bool {
        self.media_pip_open_for(tab_id)
    }

    fn pip_window_is_key(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            unsafe extern "C" {
                fn ardia_pip_window_is_key() -> bool;
            }
            unsafe { ardia_pip_window_is_key() }
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    fn toggle_media_pip(&self, tab_id: TabId) {
        self.toggle_pip_for(tab_id);
    }

    fn display_request(&self, tab_id: &TabId) -> Option<ardia_ui::media::share::DisplayRequest> {
        self.display_request_for(tab_id)
    }

    fn answer_display_request(&self, tab_id: TabId, source: Option<String>, audio: bool) {
        AppCoordinator::answer_display_request(self, &tab_id, source, audio);
    }

    fn share_tab_with(&self, tab_id: TabId, shared: TabId, audio: bool) {
        AppCoordinator::share_tab_with(self, &tab_id, &shared, audio);
    }

    fn display_sources(&self) -> Vec<ardia_ui::media::share::DisplaySource> {
        let me = self.weak();
        crate::screen_capture::sources_with(std::sync::Arc::new(move || {
            if let Some(me) = me.upgrade() {
                me.signal.emit(ardia_ui::host_data::HostTopics::PAGE);
            }
        }))
    }

    fn screen_recording_allowed(&self) -> bool {
        crate::screen_capture::screen_recording_allowed()
    }

    fn request_screen_recording(&self) {
        crate::screen_capture::request_screen_recording();
    }

    fn display_thumbnails(
        &self,
        ids: &[String],
        width: f64,
        picker: &str,
    ) -> std::collections::HashMap<String, std::sync::Arc<gpui::Image>> {
        let me = self.weak();
        crate::screen_capture::thumbnails(
            ids,
            width,
            picker,
            std::sync::Arc::new(move || {
                if let Some(me) = me.upgrade() {
                    me.signal.emit(ardia_ui::host_data::HostTopics::PAGE);
                }
            }),
        )
    }

    fn share_bar(&self, tab_id: &TabId) -> Option<(TabId, ardia_ui::media::share::TabShare)> {
        self.share_bar_for(tab_id)
    }

    fn stop_sharing(&self, capturer: TabId) {
        AppCoordinator::stop_sharing(self, &capturer);
    }

    fn share_instead(&self, capturer: TabId, tab_id: TabId) {
        AppCoordinator::share_instead(self, &capturer, &tab_id);
    }

    fn dismiss_share_bar(&self, capturer: TabId, tab_id: TabId) {
        AppCoordinator::dismiss_share_bar(self, &capturer, &tab_id);
    }

    fn media_access(&self, tab_id: &TabId) -> ardia_ui::host_data::MediaCapture {
        self.bridge
            .lock()
            .media_access
            .get(tab_id)
            .map(|access| ardia_ui::host_data::MediaCapture {
                camera: access.camera,
                microphone: access.microphone,
                screen: access.screen,
            })
            .unwrap_or_default()
    }

    fn content_blocker(&self) -> Option<ardia_ui::site::model::ContentBlockerView> {
        self.content_blocker_view()
    }

    fn content_blocker_command(&self, command: ardia_ui::site::model::ContentBlockerCommand) {
        drop(AppCoordinator::content_blocker_command(self, command));
    }

    fn site_page(&self, tab_id: &TabId) -> Option<ardia_ui::site::SitePage> {
        self.site_page_for(tab_id)
    }

    fn site_panel(&self, tab_id: &TabId) -> ardia_ui::site::SitePanel {
        self.site_panel_for(tab_id)
    }

    fn refresh_site_panel(&self, tab_id: TabId) {
        self.refresh_site_panel_for(tab_id);
    }

    fn site_answer(&self, tab_id: TabId, answer: ardia_ui::site::SiteAnswer) {
        self.site_answer_for(tab_id, answer);
    }

    fn page_selection(&self, tab_id: &TabId) -> Option<ardia_ui::site::model::PageSelection> {
        self.page_selection_for(tab_id)
    }

    fn selection_for_find(
        &self,
        tab_id: TabId,
    ) -> futures::channel::oneshot::Receiver<Option<String>> {
        self.selection_for_find_of(tab_id)
    }

    fn translate_view(&self, tab_id: &TabId) -> ardia_ui::site::model::TranslateView {
        self.translate_view_for(tab_id)
    }

    fn translate_languages(&self, tab_id: &TabId) -> Vec<ardia_ui::site::model::TranslateLanguage> {
        self.translate_languages_for(tab_id)
    }

    fn reader_status(&self, tab_id: &TabId) -> ardia_ui::ReaderStatus {
        self.reader_status_of(tab_id)
    }

    fn toggle_reader(&self, tab_id: TabId) {
        self.toggle_reader_in(&tab_id);
    }

    fn note_system_dark(&self, dark: bool) {
        self.note_reader_system_dark(dark);
    }

    fn onboarding_record(&self) -> Option<ardia_ui::OnboardingRecord> {
        crate::onboarding_doc::read(self.config.data_dir.as_deref()?)
    }

    fn save_onboarding(&self, record: ardia_ui::OnboardingRecord) {
        if let Some(dir) = self.config.data_dir.clone() {
            std::thread::spawn(move || crate::onboarding_doc::write(&dir, &record));
        }
    }

    fn open_meadow(&self, night: bool, creeper: bool) -> Option<ardia_engine::NativeViewHandle> {
        #[cfg(target_os = "macos")]
        {
            let page = crate::meadow::write_page(self.config.data_dir.as_deref()?)?;
            let meadow = crate::meadow::mac::create(&page, night, creeper)?;
            let handle = ardia_engine::NativeViewHandle(meadow.view_ptr());
            *crate::meadow::shown().lock() = Some(crate::meadow::Shown(meadow));
            Some(handle)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (night, creeper);
            None
        }
    }

    fn meadow_events(&self) -> Vec<String> {
        crate::meadow::drain()
    }

    fn set_meadow_alpha(&self, alpha: f64) {
        #[cfg(target_os = "macos")]
        if let Some(shown) = crate::meadow::shown().lock().as_ref() {
            shown.0.set_alpha(alpha);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = alpha;
    }

    fn close_meadow(&self) {
        #[cfg(target_os = "macos")]
        crate::meadow::shown().lock().take();
    }

    fn cover_screen(&self, window: &gpui::Window) {
        #[cfg(target_os = "macos")]
        crate::meadow::mac::cover_screen(window);
        #[cfg(not(target_os = "macos"))]
        let _ = window;
    }

    fn watch_sidebar_edge(
        &self,
        window: &gpui::Window,
        window_id: WindowId,
        watch: Option<(
            ardia_ui::sidebar::edge_peek::SidebarEdgeWatch,
            ardia_ui::sidebar::edge_peek::SidebarEdgeSink,
        )>,
    ) {
        crate::sidebar_edge::watch(window, window_id, watch, self.config.background);
    }

    fn app_active(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            crate::meadow::mac::app_active()
        }
        #[cfg(not(target_os = "macos"))]
        {
            true
        }
    }

    fn play_intro_music(&self, muted: bool) {
        crate::intro_music::play(muted, self.config.background);
    }

    fn set_intro_music_muted(&self, muted: bool) {
        crate::intro_music::set_muted(muted);
    }

    fn stop_intro_music(&self, fade: f64) {
        crate::intro_music::stop(fade);
    }

    fn intro_music_muted(&self) -> bool {
        self.config
            .data_dir
            .as_deref()
            .is_some_and(crate::onboarding_doc::intro_music_muted)
    }

    fn save_intro_music_muted(&self, muted: bool) {
        if let Some(dir) = self.config.data_dir.clone() {
            std::thread::spawn(move || crate::onboarding_doc::save_intro_music_muted(&dir, muted));
        }
    }

    fn install_id(&self) -> String {
        let dir = self.config.data_dir.as_deref();
        dir.and_then(crate::telemetry::shown)
            .and_then(|shown| shown.install_id)
            .or_else(|| dir.and_then(crate::sharing_doc::install_id))
            .unwrap_or_else(crate::sharing_doc::upcoming_install_id)
    }

    fn icon_theme_of(&self, bytes: &[u8]) -> ardia_theme::IconTheme {
        crate::favicons::theme_for_bytes(bytes)
    }

    fn onboarding_system(&self) -> ardia_ui::OnboardingSystem {
        #[cfg(target_os = "macos")]
        {
            crate::system_setup::probe(&crate::system_setup::PlatformSystem)
        }
        #[cfg(any(target_os = "linux", windows))]
        {
            crate::system_setup::background::probed()
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        {
            ardia_ui::OnboardingSystem::default()
        }
    }

    fn apply_onboarding_system(&self, choice: ardia_ui::OnboardingSystemChoice) {
        let allowed = !self.config.background && !self.config.scratch;
        let dir = self.config.data_dir.clone();
        #[cfg(any(target_os = "linux", windows))]
        crate::system_setup::background::apply(choice, allowed, dir);
        #[cfg(target_os = "macos")]
        {
            let calls = crate::system_setup::PlatformSystem;
            let before = crate::system_setup::probe(&calls);
            let applied = crate::system_setup::apply(&calls, choice, before, allowed);
            if applied.became_default
                && choice.trial
                && let Some(dir) = dir
            {
                crate::onboarding_doc::record_trial(&dir, ardia_state::store::now_ms());
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        {
            let _ = (choice, allowed, dir);
        }
    }

    fn page_overlay(&self, tab_id: &TabId) -> ardia_ui::window::page_overlays::PageOverlay {
        self.page_overlay_of(tab_id)
    }

    fn new_tab_notice(
        &self,
        window_id: &WindowId,
    ) -> Option<ardia_ui::window::page_overlays::NewTabNotice> {
        self.new_tab_notice_of(window_id)
    }

    fn frozen_picture(&self, window_id: &WindowId) -> Option<Arc<gpui::Image>> {
        self.frozen_picture_in(window_id)
    }

    fn tab_picture(&self, tab_id: &TabId) -> Option<Arc<gpui::RenderImage>> {
        self.picture_of(tab_id)
    }

    fn remember_tab_picture(&self, tab_id: &TabId) {
        self.remember_picture(tab_id);
    }

    fn switcher_keys_held(&self, binding: ardia_state::shortcuts::Modifiers) -> bool {
        crate::synthetic_input::enabled() || crate::menu_tracking::switcher_keys_held(binding)
    }

    fn video_tour(&self) -> bool {
        crate::app_commands::video_tour_url().is_some()
    }

    fn navigation_steps(
        &self,
        tab_id: &TabId,
    ) -> Vec<ardia_ui::window::page_overlays::NavigationStep> {
        self.navigation_steps_of(tab_id)
    }

    fn program_control(&self) -> ardia_ui::window::page_overlays::ProgramControl {
        self.program_control_view()
    }

    fn stop_program_control(&self) {
        self.stop_program_control_now();
    }

    fn program_control_note(&self) -> Option<String> {
        AppCoordinator::program_control_note(self)
    }

    fn dismiss_control_pill(&self) {
        self.dismiss_control_pill_now();
    }

    fn focus_page(&self, tab_id: TabId) -> Option<bool> {
        log::debug!("focusing the page of {tab_id}");
        if crate::webkit::page::has(&tab_id) {
            return crate::webkit::page::focus(&tab_id);
        }
        self.with_engine_tab(&tab_id, "focus", |engine, id| engine.focus(id));
        None
    }

    fn go_to_offset(&self, tab_id: TabId, offset: i32) {
        self.go_to_offset_in(&tab_id, offset);
    }

    fn recover_crashed_page(&self, tab_id: TabId) {
        self.recover_crashed(&tab_id);
        self.reload(tab_id, false);
    }

    fn resolve_unresponsive(&self, tab_id: TabId, exit: bool) {
        self.resolve_unresponsive_in(&tab_id, exit);
    }

    fn register_gpui_window(&self, window_id: WindowId, handle: AnyWindowHandle) {
        crate::telemetry_events::mark_first_window();
        self.post(|c| c.release_approval_notices());
        {
            let mut bridge = self.bridge.lock();
            bridge.gpui_requested.remove(&window_id);
            bridge.gpui.insert(window_id.clone(), handle);
        }
        let kind = self
            .store
            .snapshot()
            .window(window_id.as_str())
            .map(|w| w.kind);
        if kind.is_some_and(|k| k.has_tabs()) && !self.launch_actions_ran.load(Ordering::Acquire) {
            self.post(AppCoordinator::note_launch_window);
        }
        let little = kind == Some(ardia_state::windows::WindowKind::LittleArdia);
        if little
            && let Some(native) = self
                .engine_window(&window_id)
                .and_then(|engine_window| self.hosted_native_window(engine_window))
        {
            crate::acted_full_screen::join_full_screen_spaces(native.handle());
        }
    }

    fn host_signal(&self) -> Option<&HostSignal> {
        Some(&self.signal)
    }

    fn updater(&self) -> Option<ardia_ui::host::UpdaterState> {
        let (scratch, background) = (self.config.scratch, self.config.background);
        Some(crate::updater::with(scratch, background, |updater| {
            updater.state()
        }))
    }

    fn set_automatic_updates(&self, on: bool) {
        let (scratch, background) = (self.config.scratch, self.config.background);
        crate::updater::with(scratch, background, |updater| updater.set_automatic(on));
    }

    fn set_update_channel(&self, channel: ardia_ui::host::UpdateChannel) {
        let (scratch, background) = (self.config.scratch, self.config.background);
        crate::updater::with(scratch, background, |updater| updater.set_channel(channel));
    }

    fn check_for_updates(&self) {
        let (scratch, background) = (self.config.scratch, self.config.background);
        crate::updater::with(scratch, background, |updater| updater.check_now());
    }

    fn pending_update(&self) -> Option<ardia_ui::host::PendingUpdate> {
        crate::updater::pending_update()
    }

    fn install_update(&self) {
        let (scratch, background) = (self.config.scratch, self.config.background);
        crate::updater::with(scratch, background, |updater| updater.install_now());
    }

    fn plugin_detail(&self, name: &str) -> Option<ardia_ui::host::PluginDetail> {
        self.plugins.lock().clone()?.settings_detail(name)
    }

    fn plugin_command(&self, name: &str, command: ardia_ui::host::PluginCommand) {
        let Some(service) = self.plugins.lock().clone() else {
            return;
        };
        match command {
            ardia_ui::host::PluginCommand::Restart => service.restart_plugin(name),
            ardia_ui::host::PluginCommand::Remove => {
                if service.remove_plugin(name) {
                    ardia_telemetry::counts::count("plugin_removals");
                }
            }
            ardia_ui::host::PluginCommand::ShowLog => {
                if let Some(log) = service.plugin_log(name) {
                    self.open_path(log.to_string_lossy().into_owned());
                }
            }
        }
    }

    fn official_plugins(&self) -> Option<Vec<ardia_ui::host::OfficialPlugin>> {
        self.plugin_service()
            .map(|service| service.official_plugins())
    }

    fn install_official_plugin(
        &self,
        name: String,
    ) -> Option<futures::channel::oneshot::Receiver<Result<(), String>>> {
        self.plugin_service()
            .map(|service| service.install_official(&name))
    }

    fn cancel_official_install(&self, name: String) {
        if let Some(service) = self.plugin_service() {
            service.cancel_official_install(&name);
        }
    }

    fn official_install_progress(
        &self,
        name: String,
    ) -> Option<ardia_ui::host::OfficialInstallPhase> {
        self.plugin_service()
            .and_then(|service| service.official_install_progress(&name))
    }

    fn linked_programs(&self, plugin: String) -> Vec<ardia_ui::host::LinkedProgram> {
        self.plugin_service()
            .map(|service| service.linked_programs(&plugin))
            .unwrap_or_default()
    }

    fn plugins(&self) -> Option<Arc<dyn ardia_ui::plugins::PluginHost>> {
        self.plugins
            .lock()
            .clone()
            .map(|service| service as Arc<dyn ardia_ui::plugins::PluginHost>)
    }

    fn extensions(&self, window_id: &WindowId) -> ExtensionList {
        self.extension_list(window_id)
    }

    fn new_tab_home(&self, window_id: &WindowId) -> ardia_state::new_tab_extensions::NewTabChoice {
        self.new_tab_page_choice(window_id)
    }

    fn settle_new_tab_home(&self, window_id: &WindowId, tab_id: &TabId) {
        self.settle_new_tab_page(window_id, tab_id);
    }

    fn cancel_late_new_tab_home(&self, tab_id: &TabId) {
        self.cancel_late_new_tab_page(tab_id);
    }

    fn open_home_window(&self, profile: Option<ProfileId>) {
        self.open_home_window_now(profile);
    }

    fn set_extension_pinned(&self, window_id: WindowId, extension_id: String, pinned: bool) {
        self.pin_extension(&window_id, &extension_id, pinned);
    }

    fn extension_popup(&self, window_id: &WindowId) -> Option<ExtensionPopupView> {
        self.popup_view(window_id)
    }

    fn close_extension_popup(&self, window_id: WindowId) {
        self.close_popup(&window_id);
    }

    fn remove_extension(&self, window_id: WindowId, extension_id: String) {
        self.uninstall_extension(&window_id, &extension_id);
    }

    fn cast_panel(&self, tab_id: &TabId) -> Option<CastPanel> {
        self.cast_panel_for(tab_id)
    }

    fn start_casting(&self, tab_id: TabId, device_id: String) {
        self.cast_to(&tab_id, &device_id);
    }

    fn stop_casting(&self, tab_id: TabId, device_id: String) {
        self.stop_cast(&tab_id, &device_id);
    }

    fn set_cast_source(&self, tab_id: TabId, screen: bool) {
        self.choose_cast_source(&tab_id, screen);
    }

    fn cast_routes(&self, _window_id: &WindowId) -> Vec<ardia_ui::host_data::CastRouteInfo> {
        self.bridge
            .lock()
            .cast_routes
            .iter()
            .map(|route| ardia_ui::host_data::CastRouteInfo {
                id: route.id.clone(),
                sink: route.sink.clone(),
                description: route.description.clone(),
            })
            .collect()
    }

    fn stop_cast_route(&self, route_id: String) {
        let Some(engine) = self.engine() else {
            return;
        };
        if let Err(problem) = engine.global(ardia_engine::GlobalCommand::TerminateCastRoute {
            route_id: route_id.clone(),
        }) {
            log::warn!("casting to {route_id} didn't stop: {problem}");
        }
    }

    fn move_extension(&self, window_id: WindowId, extension_id: String, to: usize) {
        self.reorder_extension(&window_id, &extension_id, to);
    }

    fn side_panel(&self, window_id: &WindowId) -> Option<ardia_ui::host_data::SidePanelView> {
        self.side_panel_view(window_id)
    }

    fn toggle_side_panel(&self, window_id: WindowId, extension_id: String) {
        self.flip_side_panel(&window_id, &extension_id);
    }

    fn close_side_panel(&self, window_id: WindowId) {
        self.close_side_panel_on_tab(&window_id);
    }

    fn side_panel_wanted(&self, window_id: &WindowId) -> bool {
        AppCoordinator::side_panel_wanted(self, window_id)
    }

    fn extension_install(
        &self,
        window_id: &WindowId,
    ) -> Option<ardia_ui::host_data::ExtensionInstallView> {
        self.install_prompt_for(window_id)
    }

    fn resolve_extension_install(&self, request_id: String, accepted: bool) {
        self.answer_install(&request_id, accepted);
    }

    fn install_crx(&self, window_id: WindowId, path: String) {
        self.install_dropped_crx(&window_id, &path);
    }

    fn tab_capture(&self, tab_id: &TabId) -> Option<ardia_ui::host_data::CaptureBadge> {
        if self.shared_tab(tab_id) {
            return Some(ardia_ui::host_data::CaptureBadge::Screen);
        }
        let access = self.bridge.lock().media_access.get(tab_id).copied()?;
        ardia_ui::host_data::capture_badge(access.camera, access.microphone, access.screen)
    }

    fn pin_dialog_open(&self, window_id: &WindowId) -> bool {
        self.bridge.lock().pin_dialogs.contains(window_id)
    }

    fn set_pin_dialog(&self, window_id: WindowId, open: bool) {
        let changed = {
            let mut bridge = self.bridge.lock();
            if open {
                bridge.pin_dialogs.insert(window_id)
            } else {
                bridge.pin_dialogs.remove(&window_id)
            }
        };
        if changed {
            self.signal
                .emit(ardia_ui::host_data::HostTopics::EXTENSIONS);
        }
    }

    fn import_progress(&self) -> Option<ImportProgress> {
        AppCoordinator::import_progress(self)
    }

    fn import_browsers(&self) -> Option<Vec<ardia_ui::host_data::ImportBrowser>> {
        self.bridge.lock().import_browsers.clone()
    }

    fn refresh_import_browsers(&self) {
        crate::import::refresh_browsers(self);
    }

    fn run_import(&self, plan: ardia_ui::host_data::ImportPlan) {
        crate::import::run_plan(self, plan);
    }

    fn cancel_import(&self) {
        self.abort_import();
    }

    fn forget_import_keys(&self) {
        self.forget_unlocked_keys();
    }

    fn unlock_import(
        &self,
        browser_id: String,
        browser_name: String,
    ) -> futures::channel::oneshot::Receiver<Result<(), String>> {
        self.unlock_browser(browser_id, browser_name)
    }

    fn browser_icon(&self, browser_id: &str, points: f32) -> Option<Arc<gpui::Image>> {
        let path = crate::app_icons::browser_app_path(browser_id)?;
        self.file_icon(&path, points)
    }

    fn app_icon_for_pid(&self, pid: i32, points: f32) -> Option<Arc<gpui::Image>> {
        crate::app_icons::running_app_icon(pid, points)
    }

    fn tab_preview(&self, tab_id: &TabId) -> Option<Arc<gpui::Image>> {
        self.tab_preview_for(tab_id)
    }

    fn safari_access(&self) -> bool {
        cfg!(target_os = "macos")
            && std::env::var_os("HOME").is_some_and(|home| {
                crate::import_readers::safari_has_access(std::path::Path::new(&home))
            })
    }

    fn open_full_disk_access_settings(&self) {
        crate::import_readers::open_full_disk_access_settings();
    }

    fn open_extension_store_pages(&self, profile_id: ProfileId, urls: Vec<String>) {
        self.open_store_pages(&profile_id, &urls);
    }

    fn note_store_pages_opened(&self) {
        self.mark_store_pages_opened();
    }

    fn note_theme_preset(&self, event: ardia_ui::ThemePresetEvent) {
        crate::theme_preset_counts::note(event);
    }

    fn sync_status(&self) -> SyncStatus {
        crate::sync_engine::ui_bridge::status(self)
    }

    fn refresh_sync_status(&self) {
        if crate::sync_engine::ui_bridge::running(self).is_none() {
            self.post(|coordinator| {
                crate::sync_engine::ui_bridge::engine(coordinator);
            });
        }
        self.bridge.lock().sync_folder_probe.mark_stale();
        self.refresh_sync();
    }

    fn sync_action(&self, action: ardia_ui::sync_api::SyncAction) -> ardia_ui::sync_api::SyncReply {
        crate::sync_engine::ui_bridge::action(self, action)
    }

    fn set_sync_type(&self, data_type: String, on: bool) {
        self.write_sync_type(&data_type, on);
    }

    fn set_open_tabs_synced(&self, on: bool) {
        self.write_open_tabs_synced(on);
    }

    fn set_profile_synced(&self, profile: ProfileId, on: bool) {
        self.write_profile_synced(profile, on);
    }

    fn set_profile_tabs_synced(&self, profile: ProfileId, on: bool) {
        self.write_profile_tabs_synced(profile, on);
    }

    fn haptic_alignment(&self) {
        crate::profile_sync::haptic_alignment();
    }

    fn take_page_swipes(
        &self,
        window_id: &WindowId,
    ) -> Vec<ardia_ui::window::swipe_overlay::PageSwipe> {
        self.take_page_swipes_of(window_id)
    }

    fn note_swipe_list(&self, window_id: &WindowId, open: bool) {
        self.note_swipe_list_of(window_id, open);
    }

    fn take_user_zooms(&self, window_id: &WindowId) -> Vec<TabId> {
        crate::scroll_zoom::take_user_zooms(&self.store.snapshot(), window_id)
    }

    fn swipe_haptic(&self, haptic: ardia_ui::window::swipe_overlay::SwipeHaptic) {
        crate::page_swipe::haptic(haptic);
    }

    fn page_scroll(
        &self,
        window_id: &WindowId,
        tab_id: Option<&TabId>,
        input: ardia_ui::window::swipe_tracker::ScrollInput,
    ) -> bool {
        self.page_scroll_from_gpui(window_id, tab_id, input)
    }

    fn raise_window(&self, window_id: WindowId) {
        self.effect(ShellEffect::FocusWindow { window: window_id });
    }

    fn unregister_gpui_window(&self, window_id: WindowId) {
        let removed = self.bridge.lock().gpui.remove(&window_id).is_some();
        if !removed || self.config.hosts_native_windows || self.is_shutting_down() {
            return;
        }
        if self.store.snapshot().window(window_id.as_str()).is_none() {
            return;
        }
        self.post(move |coordinator| {
            let open = coordinator
                .store
                .snapshot()
                .window(window_id.as_str())
                .is_some();
            if open
                && !coordinator.is_shutting_down()
                && coordinator.gpui_window(&window_id).is_none()
            {
                coordinator.dispatch(Action::CloseWindow { window: window_id });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_names_are_short() {
        assert_eq!(
            action_name(&Action::OpenLastWindowOrNew),
            "OpenLastWindowOrNew"
        );
        assert_eq!(
            action_name(&Action::ActivateTab {
                tab: TabId::new("t")
            }),
            "ActivateTab"
        );
        assert_eq!(password_action("notNow"), Some(PasswordPromptAction::Nope));
        assert_eq!(password_action("bogus"), None);
        assert_eq!(
            autofill_action("accept"),
            Some(AutofillPromptAction::Accept)
        );
    }

    fn mock_coordinator() -> Arc<AppCoordinator> {
        let store = Arc::new(BrowserStore::in_memory(
            ardia_state::BrowserState::from_session(
                ardia_state::persistence::session::SessionData::fresh(
                    ardia_state::persistence::session::LoadOptions::default(),
                ),
                1_795_000_000_000,
            ),
            ardia_state::ids::IdGen::with_launch("unit"),
        ));
        let engine: Arc<dyn BrowserEngine> = Arc::new(ardia_engine::MockBrowserEngine::started());
        let app = AppCoordinator::new(store, engine, CoordinatorConfig::default());
        app.start();
        app.pump();
        app
    }

    #[test]
    fn launch_tail_work_waits_for_the_pass_after_the_first_windows_and_runs_once() {
        let store = Arc::new(BrowserStore::in_memory(
            ardia_state::BrowserState::from_session(
                ardia_state::persistence::session::SessionData::fresh(
                    ardia_state::persistence::session::LoadOptions::default(),
                ),
                1_795_000_000_000,
            ),
            ardia_state::ids::IdGen::with_launch("unit"),
        ));
        let mock = Arc::new(ardia_engine::MockBrowserEngine::started());
        let engine: Arc<dyn BrowserEngine> = mock.clone();
        let app = AppCoordinator::new(store, engine, CoordinatorConfig::default());
        app.show_windows_before_tabs();
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tabs_when_ran = Arc::new(Mutex::new(None));
        {
            let ran = ran.clone();
            let tabs_when_ran = tabs_when_ran.clone();
            let mock = mock.clone();
            app.after_first_windows(move |_| {
                ran.fetch_add(1, Ordering::SeqCst);
                *tabs_when_ran.lock() = Some(mock.live_tabs().len());
            });
        }
        let restored = app
            .dispatch_action(Action::OpenWindow {
                kind: ardia_state::windows::WindowKind::Main,
                profile: None,
                url: Some("https://restored.example/".into()),
                frame: None,
            })
            .expect("a window")
            .window
            .expect("its id");
        assert!(
            mock.live_tabs().is_empty(),
            "nothing reaches the engine before the app starts"
        );
        app.start();
        assert!(
            app.take_effects().iter().any(|e| matches!(e, ShellEffect::OpenBrowserWindow { window, .. } if *window == restored)),
            "the launch pass asks for the restored window first"
        );
        assert_eq!(
            ran.load(Ordering::SeqCst),
            0,
            "and leaves the launch tail for the next pass"
        );
        app.pump();
        assert_eq!(
            ran.load(Ordering::SeqCst),
            1,
            "the pass after it runs the launch tail"
        );
        assert!(
            tabs_when_ran.lock().is_some_and(|tabs| tabs > 0),
            "the tail runs after that pass has asked the engine for the window's tabs"
        );
        app.pump();
        app.pump();
        assert_eq!(ran.load(Ordering::SeqCst), 1, "and only once");
    }

    #[test]
    fn launch_opens_focused_window_before_secondary_windows() {
        let store = Arc::new(BrowserStore::in_memory(
            ardia_state::BrowserState::from_session(
                ardia_state::persistence::session::SessionData::fresh(
                    ardia_state::persistence::session::LoadOptions::default(),
                ),
                1_795_000_000_000,
            ),
            ardia_state::ids::IdGen::with_launch("unit-multi"),
        ));
        let mock = Arc::new(ardia_engine::MockBrowserEngine::started());
        let engine: Arc<dyn BrowserEngine> = mock.clone();
        let app = AppCoordinator::new(store, engine, CoordinatorConfig::default());
        app.show_windows_before_tabs();
        let first = app
            .dispatch_action(Action::OpenWindow {
                kind: ardia_state::windows::WindowKind::Main,
                profile: None,
                url: Some("https://first.example/".into()),
                frame: None,
            })
            .expect("first window")
            .window
            .expect("first id");
        let second = app
            .dispatch_action(Action::OpenWindow {
                kind: ardia_state::windows::WindowKind::Main,
                profile: None,
                url: Some("https://second.example/".into()),
                frame: None,
            })
            .expect("second window")
            .window
            .expect("second id");
        assert_eq!(app.focused_window().as_ref(), Some(&second));
        assert!(app.should_focus_browser_window(&second));
        assert!(!app.should_focus_browser_window(&first));
        app.start();
        let opened_pass_1: Vec<WindowId> = app
            .take_effects()
            .into_iter()
            .filter_map(|effect| match effect {
                ShellEffect::OpenBrowserWindow { window, .. } => Some(window),
                _ => None,
            })
            .collect();
        assert_eq!(opened_pass_1, vec![second]);
        assert!(mock.live_tabs().is_empty());
        app.pump();
        let opened_pass_2: Vec<WindowId> = app
            .take_effects()
            .into_iter()
            .filter_map(|effect| match effect {
                ShellEffect::OpenBrowserWindow { window, .. } => Some(window),
                _ => None,
            })
            .collect();
        assert_eq!(opened_pass_2, vec![first]);
        assert_eq!(mock.live_tabs().len(), 1);
        app.pump();
        assert_eq!(mock.live_tabs().len(), 2);
    }

    #[test]
    fn saved_plugin_page_and_queued_launch_urls_wait_for_plugin_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let data = std::fs::canonicalize(dir.path()).unwrap();
        let store = Arc::new(BrowserStore::in_memory(
            ardia_state::BrowserState::from_session(
                ardia_state::persistence::session::SessionData::fresh(
                    ardia_state::persistence::session::LoadOptions::default(),
                ),
                1_795_000_000_000,
            ),
            ardia_state::ids::IdGen::with_launch("unit-plugin-defer"),
        ));
        let engine: Arc<dyn BrowserEngine> = Arc::new(ardia_engine::MockBrowserEngine::started());
        let app = AppCoordinator::new(store, engine, CoordinatorConfig::default());
        let service = crate::plugins::create(&app, &data, true);
        service.begin_async_start();
        *app.plugins.lock() = Some(Arc::clone(&service));

        let window = app
            .dispatch_action(Action::OpenWindow {
                kind: ardia_state::windows::WindowKind::Main,
                profile: None,
                url: Some("ardia://demo-plugin/home".into()),
                frame: None,
            })
            .expect("window")
            .window
            .expect("window id");
        let plugin_tab = app
            .store()
            .snapshot()
            .window(window.as_str())
            .and_then(|w| w.active_tab().cloned())
            .expect("plugin tab");
        app.queue_urls(["https://launch-link.example/".to_owned()]);
        app.start();
        app.pump();

        assert!(app.engine_tab(&plugin_tab).is_none());
        assert_eq!(app.pending_urls.lock().len(), 1);

        service.finish_discovery();
        app.pump();

        assert!(app.engine_tab(&plugin_tab).is_some());
        assert!(app.pending_urls.lock().is_empty());
    }

    #[test]
    fn switching_to_a_tab_in_another_window_puts_that_window_on_screen() {
        let app = mock_coordinator();
        let open = |url: &str| {
            app.dispatch_action(Action::OpenWindow {
                kind: ardia_state::windows::WindowKind::Main,
                profile: None,
                url: Some(url.to_owned()),
                frame: None,
            })
            .expect("a window")
            .window
            .expect("its id")
        };
        let here = open("https://here.example/");
        let there = open("https://x.example/");
        app.dispatch_action(Action::FocusWindow { window: here })
            .expect("focused");
        let x = app
            .store
            .snapshot()
            .active_tab(there.as_str())
            .map(|t| t.id.clone())
            .expect("x.com is shown there");
        app.take_effects();
        ardia_ui::switch_tab::switch_to_tab(app.as_ref(), x);
        assert_eq!(app.store.snapshot().focus_order.first(), Some(&there));
        assert!(
            app.take_effects()
                .iter()
                .any(|e| matches!(e, ShellEffect::FocusWindow { window } if *window == there)),
            "the shell activates that window's native window"
        );
    }

    fn downloading(app: &AppCoordinator, id: &str) {
        let row: ardia_state::downloads::Download = serde_json::from_value(serde_json::json!({
            "id": id,
            "url": "https://files.test/big.zip",
            "filename": "big.zip",
            "state": "downloading",
        }))
        .expect("row");
        app.dispatch_action(Action::UpsertDownload {
            download: Box::new(row),
        })
        .expect("listed");
    }

    fn download_questions(app: &AppCoordinator) -> Vec<(u32, bool)> {
        app.take_effects()
            .into_iter()
            .filter_map(|effect| match effect {
                ShellEffect::ConfirmQuitWithDownloads { count, .. } => Some((count, true)),
                ShellEffect::ConfirmCloseWithDownloads {
                    count, quitting, ..
                } => Some((count, quitting)),
                _ => None,
            })
            .collect()
    }

    fn quitting_app() -> (Arc<AppCoordinator>, Arc<ardia_engine::MockBrowserEngine>) {
        let store = Arc::new(BrowserStore::in_memory(
            ardia_state::BrowserState::from_session(
                ardia_state::persistence::session::SessionData::fresh(
                    ardia_state::persistence::session::LoadOptions::default(),
                ),
                1_795_000_000_000,
            ),
            ardia_state::ids::IdGen::with_launch("unit"),
        ));
        let mock = Arc::new(ardia_engine::MockBrowserEngine::started());
        let engine: Arc<dyn BrowserEngine> = mock.clone();
        let app = AppCoordinator::new(store, engine, CoordinatorConfig::default());
        app.start();
        app.pump();
        app.dispatch_action(Action::OpenWindow {
            kind: ardia_state::windows::WindowKind::Main,
            profile: None,
            url: None,
            frame: None,
        })
        .expect("a window");
        app.pump();
        downloading(&app, &format!("{}1", crate::webkit::downloads::ID_PREFIX));
        app.take_effects();
        (app, mock)
    }

    #[test]
    fn asking_to_quit_again_while_asked_shows_one_question() {
        let (app, _mock) = quitting_app();
        app.request_quit_from_user();
        app.request_quit_from_user();
        app.request_quit();
        assert_eq!(download_questions(&app), [(1, true)]);
    }

    #[test]
    fn a_quit_from_the_system_asks_about_downloads_before_the_engine_quits() {
        let (app, mock) = quitting_app();
        mock.emit(ardia_engine::EngineEvent::MenuCommand {
            command: "terminateRequested".into(),
            arg: None,
        });
        app.pump();
        assert_eq!(
            download_questions(&app),
            [(1, true)],
            "a system quit asks about the WebKit download first"
        );
        assert!(!app.is_shutting_down());
        assert!(terminate_answers(&mock).is_empty(), "the engine waits");
        app.quit_with_downloads_confirmed(current_attempt(&app));
        assert_eq!(terminate_answers(&mock), [true]);
        assert!(
            !mock.calls().contains(&ardia_engine::mock::MockCall::Quit),
            "the engine's own terminate goes on instead of a second quit"
        );
    }

    #[test]
    fn declining_a_system_quit_tells_the_engine_and_ends_that_attempt() {
        let (app, mock) = quitting_app();
        mock.emit(ardia_engine::EngineEvent::MenuCommand {
            command: "terminateRequested".into(),
            arg: None,
        });
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        app.quit_with_downloads_declined(current_attempt(&app));
        assert_eq!(terminate_answers(&mock), [false]);
        app.request_quit_from_user();
        assert_eq!(
            download_questions(&app),
            [(1, true)],
            "a new attempt asks again"
        );
        app.quit_with_downloads_declined(current_attempt(&app));
        app.hold_for_quit();
        let window = *app
            .bridge
            .lock()
            .windows
            .iter()
            .next()
            .expect("engine window")
            .1;
        mock.emit(ardia_engine::EngineEvent::ConfirmCloseWithDownloads {
            window,
            count: 1,
            request: 9,
        });
        app.pump();
        assert_eq!(
            download_questions(&app),
            [(2, true)],
            "a declined attempt never answers the engine's question for you"
        );
    }

    #[test]
    fn a_download_question_stands_in_for_the_quit_warning() {
        let (app, _mock) = quitting_app();
        app.dispatch_action(Action::UpdateSettings {
            patch: ardia_state::settings::SettingsPatch::new().set("warnBeforeQuitting", true),
            from_sync: false,
        })
        .expect("settings");
        app.take_effects();
        app.request_quit_from_user();
        assert_eq!(download_questions(&app), [(1, true)]);
    }

    fn system_quit() -> ardia_engine::EngineEvent {
        ardia_engine::EngineEvent::MenuCommand {
            command: "terminateRequested".into(),
            arg: None,
        }
    }

    fn holds_terminate(app: &Arc<AppCoordinator>) -> bool {
        use ardia_engine::HostPolicy;
        crate::policy::AppPolicy::new(Arc::downgrade(app), Vec::new()).holds_terminate()
    }

    #[test]
    fn a_system_quit_lost_to_an_event_overflow_is_asked_after_the_resync() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit());
        for n in 0..(ardia_engine::DEFAULT_EVENT_CAPACITY as u64 * 4 + 8) {
            mock.emit(ardia_engine::EngineEvent::TabWillClose {
                tab: ardia_engine::EngineTabId::from_raw(1_000_000 + n).expect("tab"),
            });
        }
        app.pump();
        assert_eq!(
            download_questions(&app),
            [(1, true)],
            "the dropped system quit comes back with the resync and asks"
        );
        assert!(holds_terminate(&app), "the host holds the system quit");
        app.quit_with_downloads_declined(current_attempt(&app));
        assert_eq!(terminate_answers(&mock), [false]);
        assert!(mock.events().open_prompts().is_empty());
    }

    #[test]
    fn a_system_quit_the_engine_refused_to_hear_answered_is_left_to_cancel() {
        let (app, mock) = quitting_app();
        assert!(!holds_terminate(&app), "nothing is held before a quit");
        mock.emit(system_quit());
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        assert!(
            holds_terminate(&app),
            "while the question is up the bridge keeps waiting"
        );
        mock.refuse_terminate_answers(true);
        app.quit_with_downloads_confirmed(current_attempt(&app));
        assert!(
            !holds_terminate(&app),
            "an answer that didn't get through leaves the bridge to cancel the quit"
        );
        mock.refuse_terminate_answers(false);
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        app.pump();
        mock.emit(system_quit());
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)], "the next quit asks");
        assert!(holds_terminate(&app));
        app.quit_with_downloads_declined(current_attempt(&app));
        assert!(!holds_terminate(&app), "a declined quit isn't held");
    }

    fn system_quit_attempt(command: &str, attempt: &str) -> ardia_engine::EngineEvent {
        ardia_engine::EngineEvent::MenuCommand {
            command: command.into(),
            arg: Some(attempt.into()),
        }
    }

    fn terminate_attempts(mock: &ardia_engine::MockBrowserEngine) -> Vec<(bool, Option<String>)> {
        mock.calls()
            .into_iter()
            .filter_map(|call| match call {
                ardia_engine::mock::MockCall::Global(
                    ardia_engine::GlobalCommand::AnswerTerminate { quit, attempt },
                ) => Some((quit, attempt)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_system_quit_that_ended_before_the_app_heard_it_never_starts_shutting_down() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit());
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        app.pump();
        assert!(download_questions(&app).is_empty(), "nothing asks about it");
        assert!(!app.is_shutting_down());
        assert!(terminate_answers(&mock).is_empty());
        mock.emit(system_quit_attempt("terminateRequested", "4"));
        mock.emit(system_quit_attempt("terminateUnanswered", "4"));
        app.pump();
        assert!(download_questions(&app).is_empty());
        assert!(!app.is_shutting_down());
        assert!(terminate_answers(&mock).is_empty());
    }

    #[test]
    fn a_question_for_an_older_engine_quit_never_answers_the_newer_one() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit_attempt("terminateRequested", "1"));
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        let first = current_attempt(&app);
        mock.emit(system_quit_attempt("terminateUnanswered", "1"));
        app.pump();
        assert_eq!(current_attempt(&app), 0, "the engine ended that quit");
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)], "the new quit asks");
        app.quit_with_downloads_confirmed(first);
        assert!(
            terminate_attempts(&mock).is_empty(),
            "the old question's answer goes nowhere"
        );
        app.quit_with_downloads_confirmed(current_attempt(&app));
        assert_eq!(terminate_attempts(&mock), [(true, Some("2".into()))]);
    }

    #[test]
    fn confirming_a_quit_the_engine_already_ended_never_starts_shutting_down() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit_attempt("terminateRequested", "1"));
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        mock.emit(system_quit_attempt("terminateUnanswered", "1"));
        app.quit_with_downloads_confirmed(current_attempt(&app));
        assert!(
            !app.is_shutting_down(),
            "an ended quit doesn't shut the app down"
        );
        assert!(terminate_attempts(&mock).is_empty());
        app.pump();
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        app.pump();
        assert_eq!(
            download_questions(&app),
            [(1, true)],
            "the next quit asks instead of being approved unseen"
        );
        assert!(terminate_attempts(&mock).is_empty());
    }

    #[test]
    fn a_newer_system_quit_replaces_a_question_whose_end_was_lost() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit_attempt("terminateRequested", "1"));
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        let first = current_attempt(&app);
        mock.events()
            .settle_prompt(&ardia_engine::PromptKey::Terminate);
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)], "the new quit asks");
        assert_ne!(current_attempt(&app), first);
        app.quit_with_downloads_confirmed(current_attempt(&app));
        assert_eq!(terminate_attempts(&mock), [(true, Some("2".into()))]);
    }

    #[test]
    fn a_refused_quit_answer_leaves_shutdown_and_the_next_quit_asks() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit_attempt("terminateRequested", "1"));
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        mock.refuse_terminate_answers(true);
        app.quit_with_downloads_confirmed(current_attempt(&app));
        mock.refuse_terminate_answers(false);
        assert!(!app.is_shutting_down(), "a refused answer leaves shutdown");
        assert_eq!(current_attempt(&app), 0);
        mock.emit(system_quit_attempt("terminateUnanswered", "1"));
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        app.pump();
        assert_eq!(
            download_questions(&app),
            [(1, true)],
            "the next quit is asked, not approved unseen"
        );
        assert!(
            terminate_attempts(&mock)
                .iter()
                .all(|(_, attempt)| attempt.as_deref() != Some("2"))
        );
    }

    #[test]
    fn a_cancelled_handoff_lost_to_an_overflow_frees_the_next_quit() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit_attempt("terminateRequested", "1"));
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        app.quit_with_downloads_confirmed(current_attempt(&app));
        assert!(app.is_shutting_down());
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        for n in 0..(ardia_engine::DEFAULT_EVENT_CAPACITY as u64 * 4 + 8) {
            mock.emit(ardia_engine::EngineEvent::TabWillClose {
                tab: ardia_engine::EngineTabId::from_raw(2_000_000 + n).expect("tab"),
            });
        }
        app.pump();
        assert!(!app.is_shutting_down());
        assert_eq!(
            current_attempt(&app),
            0,
            "the lost cancel's attempt is gone"
        );
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)], "the next quit asks");
    }

    #[test]
    fn an_unnumbered_unanswered_quit_ends_the_question_it_belongs_to() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit());
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        let first = current_attempt(&app);
        mock.emit(ardia_engine::EngineEvent::MenuCommand {
            command: "terminateUnanswered".into(),
            arg: None,
        });
        app.pump();
        assert_eq!(current_attempt(&app), 0);
        mock.emit(system_quit());
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)], "the next quit asks");
        app.quit_with_downloads_confirmed(first);
        assert!(
            terminate_answers(&mock).is_empty(),
            "the old question's answer never approves the new quit"
        );
    }

    #[test]
    fn a_cancel_queued_behind_will_shut_down_still_makes_the_next_quit_ask() {
        let (app, mock) = quitting_app();
        mock.emit(ardia_engine::EngineEvent::WillShutDown);
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        app.pump();
        assert!(
            !app.is_shutting_down(),
            "the cancel applied after the shutdown wins"
        );
        assert_eq!(download_questions(&app), [(1, true)], "the new quit asks");
        assert!(
            terminate_attempts(&mock).is_empty(),
            "nothing approves it unseen"
        );
    }

    #[test]
    fn a_lost_unanswered_notice_frees_a_later_local_quit() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit_attempt("terminateRequested", "1"));
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        mock.emit(system_quit_attempt("terminateUnanswered", "1"));
        for n in 0..(ardia_engine::DEFAULT_EVENT_CAPACITY as u64 * 4 + 8) {
            mock.emit(ardia_engine::EngineEvent::TabWillClose {
                tab: ardia_engine::EngineTabId::from_raw(3_000_000 + n).expect("tab"),
            });
        }
        app.pump();
        assert_eq!(
            current_attempt(&app),
            0,
            "the resync ends the question the engine dropped"
        );
        assert!(!app.holds_system_quit());
        app.request_quit_from_user();
        assert_eq!(
            download_questions(&app),
            [(1, true)],
            "a local quit asks again"
        );
    }

    #[test]
    fn a_cancel_queued_after_an_overflow_applies_once_and_in_order() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit_attempt("terminateRequested", "1"));
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        for n in 0..(ardia_engine::DEFAULT_EVENT_CAPACITY as u64 * 4 + 8) {
            mock.emit(ardia_engine::EngineEvent::TabWillClose {
                tab: ardia_engine::EngineTabId::from_raw(4_000_000 + n).expect("tab"),
            });
        }
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        app.pump();
        assert_eq!(
            download_questions(&app),
            [(1, true)],
            "quit 2 is asked once, after its cancelled predecessor"
        );
        assert!(app.holds_system_quit(), "quit 2 is still being asked");
        app.quit_with_downloads_confirmed(current_attempt(&app));
        assert_eq!(terminate_attempts(&mock), [(true, Some("2".into()))]);
    }

    #[test]
    fn confirming_an_old_unnumbered_quit_never_approves_its_replacement() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit());
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        let first = current_attempt(&app);
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        mock.emit(system_quit());
        app.quit_with_downloads_confirmed(first);
        assert!(
            terminate_attempts(&mock).is_empty(),
            "the old question's yes doesn't reach the new unnumbered quit"
        );
        assert!(!app.is_shutting_down());
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)], "the new quit asks");
        app.quit_with_downloads_confirmed(current_attempt(&app));
        assert_eq!(terminate_attempts(&mock), [(true, Some("~2".into()))]);
    }

    #[test]
    fn a_shutdown_lost_to_an_overflow_is_rebuilt_on_resync() {
        let (app, mock) = quitting_app();
        mock.emit(ardia_engine::EngineEvent::WillShutDown);
        for n in 0..(ardia_engine::DEFAULT_EVENT_CAPACITY as u64 * 4 + 8) {
            mock.emit(ardia_engine::EngineEvent::TabWillClose {
                tab: ardia_engine::EngineTabId::from_raw(5_000_000 + n).expect("tab"),
            });
        }
        app.pump();
        assert_eq!(
            *app.system_quit.lock(),
            crate::system_quit::SystemQuit::ShuttingDown { attempt: None }
        );
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        app.pump();
        assert!(
            download_questions(&app).is_empty(),
            "a quit during a shutdown isn't asked"
        );
        assert_eq!(terminate_attempts(&mock), [(true, Some("2".into()))]);
    }

    #[test]
    fn a_stale_unnumbered_request_never_binds_to_its_replacement() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit());
        app.pump();
        app.quit_with_downloads_confirmed(current_attempt(&app));
        assert_eq!(terminate_attempts(&mock), [(true, Some("~1".into()))]);
        download_questions(&app);
        mock.emit(system_quit());
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        mock.emit(system_quit());
        app.pump();
        assert_eq!(
            terminate_attempts(&mock),
            [(true, Some("~1".into()))],
            "request 2 is stale and request 3 isn't approved on its behalf"
        );
        assert_eq!(download_questions(&app), [(1, true)], "request 3 asks");
    }

    #[test]
    fn declining_an_old_unnumbered_quit_never_answers_its_replacement() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit());
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        let first = current_attempt(&app);
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        mock.emit(system_quit());
        app.quit_with_downloads_declined(first);
        assert!(
            terminate_attempts(&mock).is_empty(),
            "the old question's no doesn't reach the new quit"
        );
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)], "the new quit asks");
    }

    #[test]
    fn a_question_open_through_a_cancelled_shutdown_never_answers_the_next_quit() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit_attempt("terminateRequested", "1"));
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        let first = current_attempt(&app);
        mock.emit(ardia_engine::EngineEvent::WillShutDown);
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        app.pump();
        assert_eq!(
            download_questions(&app),
            [(1, true)],
            "quit 2 asks with its own question"
        );
        assert_ne!(current_attempt(&app), first);
        app.quit_with_downloads_confirmed(first);
        app.quit_with_downloads_declined(first);
        assert!(
            terminate_attempts(&mock).is_empty(),
            "the old question answers nothing"
        );
        app.quit_with_downloads_confirmed(current_attempt(&app));
        assert_eq!(terminate_attempts(&mock), [(true, Some("2".into()))]);
    }

    #[test]
    fn a_request_lost_behind_an_in_flight_cancel_is_asked_after_it() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit_attempt("terminateRequested", "1"));
        app.pump();
        app.quit_with_downloads_confirmed(current_attempt(&app));
        download_questions(&app);
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        drop(app.feed.take_counted());
        *app.events_ahead.lock() = VecDeque::from([ardia_engine::EngineEvent::QuitCancelled]);
        app.resync();
        assert_eq!(
            terminate_attempts(&mock),
            [(true, Some("1".into()))],
            "the replay waits for the cancel instead of approving quit 2"
        );
        app.events_ahead.lock().clear();
        app.quit_cancelled_by_engine();
        assert_eq!(
            download_questions(&app),
            [(1, true)],
            "quit 2 asks after the cancel"
        );
    }

    #[test]
    fn a_shutdown_older_than_a_recovered_cancel_changes_nothing() {
        let (app, mock) = quitting_app();
        mock.emit(ardia_engine::EngineEvent::WillShutDown);
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        drop(app.feed.take_counted());
        *app.events_ahead.lock() = VecDeque::from([ardia_engine::EngineEvent::WillShutDown]);
        app.resync();
        app.apply_counted_events(vec![crate::counted::Counted::new(
            ardia_engine::EngineEvent::WillShutDown,
        )]);
        assert!(
            !app.is_shutting_down(),
            "the cancel the resync recovered outranks the older shutdown notice"
        );
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)], "the next quit asks");
    }

    #[test]
    fn two_cancels_ahead_of_a_request_ask_it_once() {
        let (app, mock) = quitting_app();
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        app.pump();
        assert_eq!(
            download_questions(&app),
            [(1, true)],
            "quit 2 is asked once"
        );
    }

    #[test]
    fn an_automatic_yes_the_engine_refused_ends_the_quit_so_the_next_one_asks() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit_attempt("terminateRequested", "1"));
        app.pump();
        app.quit_with_downloads_confirmed(current_attempt(&app));
        mock.refuse_terminate_answers(true);
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        app.pump();
        mock.refuse_terminate_answers(false);
        assert!(
            !app.is_shutting_down(),
            "a quit the engine wouldn't take, while it isn't shutting down, is over"
        );
        app.take_effects();
        mock.emit(system_quit_attempt("terminateUnanswered", "2"));
        mock.emit(system_quit_attempt("terminateRequested", "3"));
        app.pump();
        assert_eq!(
            download_questions(&app),
            [(1, true)],
            "the next quit asks again instead of being ignored or approved unasked"
        );
    }

    #[test]
    fn an_automatic_yes_refused_while_the_engine_shuts_down_is_retried_on_resync() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit_attempt("terminateRequested", "1"));
        app.pump();
        app.quit_with_downloads_confirmed(current_attempt(&app));
        mock.emit(ardia_engine::EngineEvent::WillShutDown);
        app.pump();
        mock.refuse_terminate_answers(true);
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        app.pump();
        mock.refuse_terminate_answers(false);
        assert!(app.is_shutting_down());
        let before = terminate_attempts(&mock)
            .iter()
            .filter(|(_, attempt)| attempt.as_deref() == Some("2"))
            .count();
        mock.emit(ardia_engine::EngineEvent::EventsDropped {
            count: 1,
            resync: true,
        });
        app.pump();
        let after = terminate_attempts(&mock)
            .iter()
            .filter(|(quit, attempt)| *quit && attempt.as_deref() == Some("2"))
            .count();
        assert!(after > before, "the refused yes for quit 2 is sent again");
    }

    #[test]
    fn a_replacement_quit_never_inherits_a_question_the_user_also_asked() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit_attempt("terminateRequested", "1"));
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        let first = current_attempt(&app);
        app.request_quit_from_user();
        assert!(
            download_questions(&app).is_empty(),
            "the user's quit joins the open question"
        );
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        app.pump();
        assert_eq!(
            download_questions(&app),
            [(1, true)],
            "quit 2 asks with its own question"
        );
        assert_ne!(current_attempt(&app), first);
        app.quit_with_downloads_confirmed(first);
        app.quit_with_downloads_declined(first);
        assert!(
            terminate_attempts(&mock).is_empty(),
            "the old question answers nothing"
        );
    }

    #[test]
    fn only_the_last_cancel_in_flight_asks_the_open_quit() {
        let (app, mock) = quitting_app();
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        mock.emit(system_quit_attempt("terminateRequested", "2"));
        drop(app.feed.take_counted());
        *app.events_ahead.lock() = VecDeque::from([ardia_engine::EngineEvent::QuitCancelled]);
        app.quit_cancelled_by_engine();
        assert!(
            download_questions(&app).is_empty(),
            "a cancel still ahead asks nothing yet"
        );
        app.events_ahead.lock().clear();
        app.quit_cancelled_by_engine();
        assert_eq!(
            download_questions(&app),
            [(1, true)],
            "the last cancel asks once"
        );
    }

    fn current_attempt(app: &AppCoordinator) -> u64 {
        app.quit_attempt.lock().map_or(0, |attempt| attempt.id)
    }

    #[test]
    fn a_late_cancel_or_answer_for_an_ended_quit_leaves_the_next_one_alone() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit());
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        let first = current_attempt(&app);
        app.quit_with_downloads_declined(first);
        assert_eq!(terminate_answers(&mock), [false]);
        app.request_quit_from_user();
        assert_eq!(download_questions(&app), [(1, true)], "the next quit asks");
        let second = current_attempt(&app);
        assert_ne!(first, second);
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        app.pump();
        app.quit_with_downloads_declined(first);
        app.quit_with_downloads_confirmed(first);
        app.request_quit_from_user();
        assert_eq!(
            download_questions(&app),
            [],
            "the first quit's late cancel and answers leave the second one asking"
        );
        assert!(!app.is_shutting_down());
        app.quit_with_downloads_confirmed(second);
        assert!(app.take_effects().contains(&ShellEffect::Quit));
    }

    fn terminate_answers(mock: &ardia_engine::MockBrowserEngine) -> Vec<bool> {
        mock.calls()
            .into_iter()
            .filter_map(|call| match call {
                ardia_engine::mock::MockCall::Global(
                    ardia_engine::GlobalCommand::AnswerTerminate { quit, .. },
                ) => Some(quit),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn quitting_with_a_webkit_download_asks_once_with_every_download_counted() {
        let store = Arc::new(BrowserStore::in_memory(
            ardia_state::BrowserState::from_session(
                ardia_state::persistence::session::SessionData::fresh(
                    ardia_state::persistence::session::LoadOptions::default(),
                ),
                1_795_000_000_000,
            ),
            ardia_state::ids::IdGen::with_launch("unit"),
        ));
        let mock = Arc::new(ardia_engine::MockBrowserEngine::started());
        let engine: Arc<dyn BrowserEngine> = mock.clone();
        let app = AppCoordinator::new(store, engine, CoordinatorConfig::default());
        app.start();
        app.pump();
        app.dispatch_action(Action::OpenWindow {
            kind: ardia_state::windows::WindowKind::Main,
            profile: None,
            url: None,
            frame: None,
        })
        .expect("a window");
        app.pump();
        assert!(!app.bridge.lock().windows.is_empty(), "a window is open");
        downloading(&app, &format!("{}1", crate::webkit::downloads::ID_PREFIX));
        downloading(&app, "chromium-download-1");
        app.take_effects();
        app.request_quit();
        assert_eq!(
            download_questions(&app),
            [(2, true)],
            "a WebKit download asks before quitting even with a window open"
        );
        assert!(!app.is_shutting_down());
        app.quit_with_downloads_confirmed(current_attempt(&app));
        assert!(app.is_shutting_down());
        let window = *app
            .bridge
            .lock()
            .windows
            .iter()
            .next()
            .expect("engine window")
            .1;
        mock.emit(ardia_engine::EngineEvent::ConfirmCloseWithDownloads {
            window,
            count: 1,
            request: 7,
        });
        app.pump();
        assert_eq!(
            download_questions(&app),
            [],
            "the engine's own question isn't asked a second time"
        );
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        app.pump();
        app.hold_for_quit();
        mock.emit(ardia_engine::EngineEvent::ConfirmCloseWithDownloads {
            window,
            count: 1,
            request: 8,
        });
        app.pump();
        assert_eq!(
            download_questions(&app),
            [(2, true)],
            "a quit the engine asks about counts WebKit's downloads too"
        );
    }

    #[test]
    fn a_quit_the_engine_cancels_keeps_plugins_running() {
        let store = Arc::new(BrowserStore::in_memory(
            ardia_state::BrowserState::from_session(
                ardia_state::persistence::session::SessionData::fresh(
                    ardia_state::persistence::session::LoadOptions::default(),
                ),
                1_795_000_000_000,
            ),
            ardia_state::ids::IdGen::with_launch("unit"),
        ));
        let mock = Arc::new(ardia_engine::MockBrowserEngine::started());
        let engine: Arc<dyn BrowserEngine> = mock.clone();
        let app = AppCoordinator::new(store, engine, CoordinatorConfig::default());
        app.start();
        app.pump();
        let dir = tempfile::tempdir().unwrap();
        let service = crate::plugins::PluginService::new(
            crate::plugins::PluginFolders::new(dir.path().to_path_buf(), dir.path().join("config")),
            Arc::new(crate::plugins::CoordinatorEnv::new(app.weak())),
        );
        *app.plugins.lock() = Some(service);
        app.quit_now();
        assert!(app.is_shutting_down());
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        app.pump();
        assert!(!app.is_shutting_down());
        assert!(
            app.plugin_service().is_some(),
            "plugins stop only once the quit is committed"
        );
        app.begin_shutdown();
        assert!(app.plugin_service().is_none());
    }

    fn background_tab(app: &AppCoordinator, window: &WindowId, url: &str) -> TabId {
        app.dispatch_action(Action::NewTab {
            window: window.clone(),
            tab: ardia_state::NewTab {
                url: Some(url.into()),
                background: true,
                ..ardia_state::NewTab::default()
            },
        })
        .unwrap()
        .tab
        .unwrap()
    }

    #[test]
    fn a_page_that_stayed_never_closes_with_its_source() {
        let app = mock_coordinator();
        let window = app.focused_window().unwrap();
        let source = background_tab(&app, &window, "https://source.example/");
        let other = background_tab(&app, &window, "https://other.example/");
        let peek = app
            .dispatch_action(Action::OpenPeek {
                window,
                url: "https://peek.example/".into(),
                source: Some(source.clone()),
            })
            .unwrap()
            .tab
            .unwrap();
        let everything = Action::CloseTabs {
            tabs: vec![source.clone(), other.clone(), peek.clone()],
            last_closes_window: false,
        };
        assert!(
            app.pages_closed_by(&Action::CloseTabs {
                tabs: vec![source.clone()],
                last_closes_window: false,
            })
            .all()
            .contains(&peek),
            "closing the source takes its Peek along"
        );
        let chosen = app
            .closing_after_asking(
                everything,
                &[source.clone(), other.clone()],
                std::slice::from_ref(&peek),
                false,
            )
            .expect("the other tab can still close");
        let closes = app.pages_closed_by(&chosen).all();
        assert!(!closes.contains(&peek), "the page that stayed stays");
        assert!(!closes.contains(&source), "and so does the tab it needs");
        assert!(closes.contains(&other));
    }

    #[test]
    fn a_group_with_a_page_that_stayed_still_closes_as_a_group() {
        let app = mock_coordinator();
        let window = app.focused_window().unwrap();
        let first = background_tab(&app, &window, "https://first.example/");
        let second = background_tab(&app, &window, "https://second.example/");
        let group = app
            .dispatch_action(Action::CreateGroup {
                tabs: vec![first.clone(), second.clone()],
                name: "Pair".into(),
            })
            .unwrap()
            .group
            .unwrap();
        let chosen = app
            .closing_after_asking(
                Action::CloseGroup {
                    group: group.clone(),
                },
                std::slice::from_ref(&first),
                std::slice::from_ref(&second),
                false,
            )
            .expect("the rest of the group closes");
        assert_eq!(chosen, Action::CloseGroup { group });
        assert_eq!(app.pages_closed_by(&chosen).all(), vec![first]);
        let state = app.store().snapshot();
        assert!(
            state.group_of(second.as_str()).is_none(),
            "the page that stayed left the group"
        );
    }

    #[test]
    fn a_little_ardia_switch_that_no_longer_applies_after_asking_closes_nothing() {
        let app = mock_coordinator();
        let little = app
            .dispatch_action(Action::OpenWindow {
                kind: WindowKind::LittleArdia,
                profile: None,
                url: Some("https://form.example/".into()),
                frame: None,
            })
            .unwrap()
            .window
            .unwrap();
        let page = app
            .store()
            .snapshot()
            .active_tab(little.as_str())
            .map(|t| t.id.clone())
            .unwrap();
        let gone = Action::SwitchProfile {
            window: little,
            profile: ProfileId::new("deleted-while-asking"),
        };
        assert_eq!(
            app.closing_after_asking(gone, std::slice::from_ref(&page), &[], false),
            None
        );
    }

    #[test]
    fn a_replay_must_close_the_same_tabs() {
        let tabs = |ids: &[&str]| ids.iter().map(|id| TabId::new(*id)).collect::<Vec<_>>();
        assert!(same_tabs(&tabs(&["a", "b"]), &tabs(&["b", "a"])));
        assert!(!same_tabs(&tabs(&["a", "b"]), &tabs(&["a"])));
        assert!(!same_tabs(&tabs(&["a"]), &tabs(&["c"])));
        let pages = ClosingPages {
            removed: tabs(&["a"]),
            unloaded: tabs(&["p"]),
        };
        assert_eq!(pages.all(), tabs(&["a", "p"]));
    }

    fn plain_app() -> (Arc<AppCoordinator>, Arc<ardia_engine::MockBrowserEngine>) {
        let store = Arc::new(BrowserStore::in_memory(
            ardia_state::BrowserState::from_session(
                ardia_state::persistence::session::SessionData::fresh(
                    ardia_state::persistence::session::LoadOptions::default(),
                ),
                1_795_000_000_000,
            ),
            ardia_state::ids::IdGen::with_launch("unit"),
        ));
        let mock = Arc::new(ardia_engine::MockBrowserEngine::started());
        let engine: Arc<dyn BrowserEngine> = mock.clone();
        let app = AppCoordinator::new(store, engine, CoordinatorConfig::default());
        app.start();
        app.pump();
        app.take_effects();
        (app, mock)
    }

    fn quits(app: &AppCoordinator) -> bool {
        app.take_effects().contains(&ShellEffect::Quit)
    }

    #[test]
    fn a_quit_waits_until_sparkle_has_dropped_the_rejected_staged_copy() {
        let caches = tempfile::tempdir().unwrap();
        let copy = caches.path().join("abc").join("Ardia.app");
        std::fs::create_dir_all(copy.join("Contents")).unwrap();
        std::fs::write(
            copy.join("Contents/Info.plist"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <plist version=\"1.0\"><dict>\
             <key>CFBundleVersion</key><string>100</string>\
             </dict></plist>",
        )
        .unwrap();
        crate::updater::staged_copies::under_for_test(caches.path().to_path_buf());
        crate::updater::reject_staged_for_test("100");
        let (app, _) = plain_app();
        let asked = std::time::Instant::now();
        app.request_quit_from_user();
        assert!(
            !quits(&app),
            "quitting waits while the rejected update is still to be skipped"
        );
        let attempt = current_attempt(&app);
        assert!(matches!(
            crate::updater::answer_for_staged("100", "1.0", None, false),
            crate::updater::StagedAnswer::Skip
        ));
        crate::updater::wait_for_skip_probe_for_test();
        app.check_update_hold(attempt, asked);
        assert!(
            !quits(&app),
            "Sparkle was told to skip, but its staged copy is still there"
        );
        std::fs::remove_dir_all(caches.path().join("abc")).unwrap();
        crate::updater::recheck_skip_probe_for_test();
        app.check_update_hold(attempt, asked);
        assert!(
            quits(&app),
            "once the staged copy is gone, the quit goes ahead"
        );
        assert!(!crate::updater::rejected_update_outstanding());
    }

    #[test]
    fn a_quit_held_for_a_rejected_update_goes_ahead_at_its_deadline() {
        let caches = tempfile::tempdir().unwrap();
        crate::updater::staged_copies::under_for_test(caches.path().to_path_buf());
        crate::updater::reject_staged_for_test("100");
        let (app, _) = plain_app();
        app.request_quit_from_user();
        let attempt = current_attempt(&app);
        app.check_update_hold(attempt, std::time::Instant::now());
        assert!(!quits(&app));
        app.check_update_hold(
            attempt,
            std::time::Instant::now() + crate::updater::REJECTED_UPDATE_HOLD,
        );
        assert!(quits(&app), "the hold ends at its deadline");
        app.check_update_hold(
            attempt,
            std::time::Instant::now() + crate::updater::REJECTED_UPDATE_HOLD,
        );
        assert!(!quits(&app), "a late check doesn't quit a second time");
    }

    #[test]
    fn a_hold_for_a_quit_that_ended_never_moves_another_quit() {
        let caches = tempfile::tempdir().unwrap();
        crate::updater::staged_copies::under_for_test(caches.path().to_path_buf());
        crate::updater::reject_staged_for_test("100");
        let (app, _) = plain_app();
        app.request_quit_from_user();
        let ended = current_attempt(&app);
        app.end_quit_attempt(ended);
        app.request_quit_from_user();
        let next = current_attempt(&app);
        assert_ne!(next, ended);
        crate::updater::answer_for_staged("100", "1.0", None, false);
        crate::updater::wait_for_skip_probe_for_test();
        app.check_update_hold(ended, std::time::Instant::now());
        assert!(
            !quits(&app),
            "the ended quit's check doesn't move the new one"
        );
        app.check_update_hold(next, std::time::Instant::now());
        assert!(quits(&app));
    }

    #[test]
    fn a_system_quit_held_for_a_rejected_update_answers_the_engine_once_dropped() {
        let caches = tempfile::tempdir().unwrap();
        let copy = caches.path().join("abc").join("Ardia.app");
        std::fs::create_dir_all(copy.join("Contents")).unwrap();
        std::fs::write(
            copy.join("Contents/Info.plist"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <plist version=\"1.0\"><dict>\
             <key>CFBundleVersion</key><string>100</string>\
             </dict></plist>",
        )
        .unwrap();
        crate::updater::staged_copies::under_for_test(caches.path().to_path_buf());
        crate::updater::reject_staged_for_test("100");
        let (app, mock) = plain_app();
        let asked = std::time::Instant::now();
        mock.emit(system_quit_attempt("terminateRequested", "7"));
        app.pump();
        assert!(
            app.holds_system_quit(),
            "the bridge keeps waiting while the update hold is active"
        );
        assert!(terminate_attempts(&mock).is_empty());
        let attempt = current_attempt(&app);
        assert!(matches!(
            crate::updater::answer_for_staged("100", "1.0", None, false),
            crate::updater::StagedAnswer::Skip
        ));
        crate::updater::wait_for_skip_probe_for_test();
        app.check_update_hold(attempt, asked);
        assert!(terminate_attempts(&mock).is_empty());
        std::fs::remove_dir_all(caches.path().join("abc")).unwrap();
        crate::updater::recheck_skip_probe_for_test();
        app.check_update_hold(attempt, asked);
        assert_eq!(terminate_attempts(&mock), [(true, Some("7".into()))]);
    }

    #[test]
    fn confirming_engine_downloads_during_quit_waits_for_a_rejected_update_but_window_close_does_not()
     {
        let caches = tempfile::tempdir().unwrap();
        let copy = caches.path().join("abc").join("Ardia.app");
        std::fs::create_dir_all(copy.join("Contents")).unwrap();
        std::fs::write(
            copy.join("Contents/Info.plist"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <plist version=\"1.0\"><dict>\
             <key>CFBundleVersion</key><string>100</string>\
             </dict></plist>",
        )
        .unwrap();
        crate::updater::staged_copies::under_for_test(caches.path().to_path_buf());
        let (app, mock) = quitting_app();
        let window = *app
            .bridge
            .lock()
            .windows
            .iter()
            .next()
            .expect("engine window")
            .1;
        crate::updater::reject_staged_for_test("100");
        mock.emit(ardia_engine::EngineEvent::ConfirmCloseWithDownloads {
            window,
            count: 1,
            request: 41,
        });
        app.pump();
        app.answer_close_with_downloads(41, true);
        assert!(
            mock.calls().contains(&ardia_engine::mock::MockCall::Global(
                ardia_engine::GlobalCommand::ResolveCloseWithDownloads {
                    request: 41,
                    close_anyway: true,
                },
            )),
            "an ordinary window close isn't held for an update"
        );
        app.hold_for_quit();
        mock.emit(ardia_engine::EngineEvent::ConfirmCloseWithDownloads {
            window,
            count: 1,
            request: 42,
        });
        app.pump();
        let asked = std::time::Instant::now();
        app.answer_close_with_downloads(42, true);
        assert!(
            !mock.calls().contains(&ardia_engine::mock::MockCall::Global(
                ardia_engine::GlobalCommand::ResolveCloseWithDownloads {
                    request: 42,
                    close_anyway: true,
                },
            )),
            "confirming a quit's downloads waits while a rejected update is outstanding"
        );
        assert!(matches!(
            crate::updater::answer_for_staged("100", "1.0", None, false),
            crate::updater::StagedAnswer::Skip
        ));
        crate::updater::wait_for_skip_probe_for_test();
        app.check_download_quit_hold(42, asked);
        assert!(
            !mock.calls().contains(&ardia_engine::mock::MockCall::Global(
                ardia_engine::GlobalCommand::ResolveCloseWithDownloads {
                    request: 42,
                    close_anyway: true,
                },
            )),
        );
        std::fs::remove_dir_all(caches.path().join("abc")).unwrap();
        crate::updater::recheck_skip_probe_for_test();
        app.check_download_quit_hold(42, asked);
        assert!(
            mock.calls().contains(&ardia_engine::mock::MockCall::Global(
                ardia_engine::GlobalCommand::ResolveCloseWithDownloads {
                    request: 42,
                    close_anyway: true,
                },
            )),
            "once dropped, the quit downloads confirmation resolves"
        );
    }

    #[test]
    fn a_cancelled_quit_never_resolves_a_held_downloads_confirmation_late() {
        let caches = tempfile::tempdir().unwrap();
        crate::updater::staged_copies::under_for_test(caches.path().to_path_buf());
        crate::updater::reject_staged_for_test("100");
        let (app, mock) = quitting_app();
        let window = *app
            .bridge
            .lock()
            .windows
            .iter()
            .next()
            .expect("engine window")
            .1;
        app.hold_for_quit();
        mock.emit(ardia_engine::EngineEvent::ConfirmCloseWithDownloads {
            window,
            count: 1,
            request: 55,
        });
        app.pump();
        app.answer_close_with_downloads(55, true);
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        app.pump();
        crate::updater::answer_for_staged("100", "1.0", None, false);
        crate::updater::wait_for_skip_probe_for_test();
        app.check_download_quit_hold(55, std::time::Instant::now());
        assert!(
            !mock.calls().contains(&ardia_engine::mock::MockCall::Global(
                ardia_engine::GlobalCommand::ResolveCloseWithDownloads {
                    request: 55,
                    close_anyway: true,
                },
            )),
            "a cancelled quit never answers its old downloads confirmation"
        );
    }

    #[test]
    fn resync_during_a_held_downloads_confirmation_never_reopens_the_dialog() {
        let caches = tempfile::tempdir().unwrap();
        crate::updater::staged_copies::under_for_test(caches.path().to_path_buf());
        crate::updater::reject_staged_for_test("100");
        let (app, mock) = quitting_app();
        let window = *app
            .bridge
            .lock()
            .windows
            .iter()
            .next()
            .expect("engine window")
            .1;
        app.hold_for_quit();
        mock.emit(ardia_engine::EngineEvent::ConfirmCloseWithDownloads {
            window,
            count: 1,
            request: 56,
        });
        app.pump();
        assert_eq!(download_questions(&app), [(2, true)]);
        app.answer_close_with_downloads(56, true);
        app.resync();
        assert!(
            download_questions(&app).is_empty(),
            "resync does not re-show a quit downloads prompt already held for update drop"
        );
    }

    #[test]
    fn a_window_close_downloads_dialog_opened_before_quit_is_not_held_for_an_update() {
        let caches = tempfile::tempdir().unwrap();
        crate::updater::staged_copies::under_for_test(caches.path().to_path_buf());
        crate::updater::reject_staged_for_test("100");
        let (app, mock) = quitting_app();
        let window = *app
            .bridge
            .lock()
            .windows
            .iter()
            .next()
            .expect("engine window")
            .1;
        mock.emit(ardia_engine::EngineEvent::ConfirmCloseWithDownloads {
            window,
            count: 1,
            request: 57,
        });
        app.pump();
        assert_eq!(download_questions(&app), [(1, false)]);
        app.hold_for_quit();
        app.answer_close_with_downloads(57, true);
        assert!(
            mock.calls().contains(&ardia_engine::mock::MockCall::Global(
                ardia_engine::GlobalCommand::ResolveCloseWithDownloads {
                    request: 57,
                    close_anyway: true,
                },
            )),
            "a window-close prompt opened before quit started resolves immediately"
        );
    }

    #[test]
    fn a_newer_staged_build_clears_a_previous_skip_hold() {
        let caches = tempfile::tempdir().unwrap();
        let copy = caches.path().join("abc").join("Ardia.app");
        std::fs::create_dir_all(copy.join("Contents")).unwrap();
        std::fs::write(
            copy.join("Contents/Info.plist"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <plist version=\"1.0\"><dict>\
             <key>CFBundleVersion</key><string>100</string>\
             </dict></plist>",
        )
        .unwrap();
        crate::updater::staged_copies::under_for_test(caches.path().to_path_buf());
        crate::updater::reject_staged_for_test("100");
        assert!(matches!(
            crate::updater::answer_for_staged("100", "1.0", None, false),
            crate::updater::StagedAnswer::Skip
        ));
        crate::updater::wait_for_skip_probe_for_test();
        assert!(crate::updater::rejected_update_outstanding());
        crate::updater::on_staged("101", "1.1", None);
        assert!(!crate::updater::rejected_update_outstanding());
    }

    #[test]
    fn a_system_quit_the_delegate_cancelled_after_our_yes_frees_the_next_quit() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit_attempt("terminateRequested", "9"));
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        let answered = current_attempt(&app);
        app.quit_with_downloads_confirmed(answered);
        assert_eq!(terminate_attempts(&mock), [(true, Some("9".into()))]);
        assert!(app.is_shutting_down());
        mock.emit(ardia_engine::EngineEvent::QuitCancelled);
        app.pump();
        assert!(
            !app.is_shutting_down(),
            "a delegate's cancel clears shutdown state"
        );
        app.request_quit_from_user();
        assert_ne!(
            current_attempt(&app),
            answered,
            "the next quit is a fresh attempt"
        );
        assert_eq!(
            download_questions(&app),
            [(1, true)],
            "the next quit asks instead of joining the cancelled one"
        );
    }

    #[test]
    fn terminate_unanswered_after_an_approved_system_quit_clears_shutting_down() {
        let (app, mock) = quitting_app();
        mock.emit(system_quit_attempt("terminateRequested", "11"));
        app.pump();
        assert_eq!(download_questions(&app), [(1, true)]);
        app.quit_with_downloads_confirmed(current_attempt(&app));
        assert!(app.is_shutting_down());
        mock.emit(system_quit_attempt("terminateUnanswered", "11"));
        app.pump();
        assert!(
            !app.is_shutting_down(),
            "unanswered clears shutting_down when the approved attempt ended"
        );
        app.request_quit_from_user();
        assert_eq!(download_questions(&app), [(1, true)]);
    }
}
