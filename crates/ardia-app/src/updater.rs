use std::cell::RefCell;
use std::time::Duration;

use ardia_ui::host::{PendingUpdate, SwitchPhase, UpdateChannel, UpdaterReport, UpdaterState};

use crate::update_cadence::{
    self, Cadence, InstallStamp, LaunchCheck, Plan, Schedule, StagedVerdict,
};

pub const CHANNEL_DEFAULTS_KEY: &str = "ACUpdateChannel";
pub const INSTALLED_DEFAULTS_KEY: &str = "ACUpdateInstalledAt";
pub const LAST_ATTEMPT_DEFAULTS_KEY: &str = "ACUpdateLastScheduledCheck";
pub const FAILURES_DEFAULTS_KEY: &str = "ACUpdateScheduledCheckFailures";
pub const SPARKLE_INTERVAL_DEFAULTS_KEY: &str = "SUScheduledCheckInterval";
pub const TEST_PENDING_UPDATE_ENV: &str = "ARDIA_TEST_PENDING_UPDATE";
pub const SHOWN_DEFAULTS_KEY: &str = "ACUpdateButtonShownVersion";
pub const FIRST_TICK_AFTER: Duration = Duration::from_secs(10);
pub const BUSY_RETRY_AFTER: Duration = Duration::from_secs(60);
pub const NOT_SET_UP_TITLE: &str = "Updates aren't set up for this build";
pub const SWITCH_RETRY_EVERY: Duration = Duration::from_secs(1);
pub const SWITCH_RETRY_LIMIT: u32 = 1800;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchStep {
    Start,
    Waiting,
    Idle,
}

static RETRIES_STOPPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn stop_retries() {
    RETRIES_STOPPED.store(true, std::sync::atomic::Ordering::Release);
    crate::update_prewarm::stop();
}

pub fn retries_stopped() -> bool {
    RETRIES_STOPPED.load(std::sync::atomic::Ordering::Acquire)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SwitchRetry {
    scheduled: bool,
    retries: u32,
}

impl SwitchRetry {
    pub fn next(&mut self, step: SwitchStep, stopped: bool) -> Option<Duration> {
        if step != SwitchStep::Waiting {
            self.retries = 0;
            return None;
        }
        if stopped || self.scheduled || self.retries >= SWITCH_RETRY_LIMIT {
            return None;
        }
        self.retries += 1;
        self.scheduled = true;
        Some(SWITCH_RETRY_EVERY)
    }

    pub fn fired(&mut self) {
        self.scheduled = false;
    }

    pub fn gave_up(&self) -> bool {
        self.retries >= SWITCH_RETRY_LIMIT
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SwitchCheck {
    phase: Option<SwitchPhase>,
    channel: Option<UpdateChannel>,
    version: Option<String>,
    user_asked: bool,
    resume: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwitchEvent {
    Switched(UpdateChannel),
    Started,
    Found(String),
    NotFound { newer_than_latest: bool },
    Finished { failed: bool },
    ManualCheck,
}

impl SwitchCheck {
    pub fn pending(&self) -> bool {
        matches!(
            self.phase,
            Some(SwitchPhase::Waiting | SwitchPhase::Checking)
        )
    }

    pub fn user_asked(&self) -> bool {
        self.user_asked
    }

    pub fn take_resume(&mut self) -> bool {
        std::mem::take(&mut self.resume) && self.phase == Some(SwitchPhase::Waiting)
    }

    pub fn waiting(&self) -> bool {
        self.phase == Some(SwitchPhase::Waiting)
    }

    pub fn starts_now(&mut self, sparkle_busy: bool) -> bool {
        let resumed = self.take_resume();
        (resumed || self.waiting()) && !sparkle_busy
    }

    pub fn step(&mut self, sparkle_busy: bool) -> SwitchStep {
        if self.starts_now(sparkle_busy) {
            SwitchStep::Start
        } else if self.waiting() {
            SwitchStep::Waiting
        } else {
            SwitchStep::Idle
        }
    }

    pub fn handle(&mut self, event: SwitchEvent) {
        match event {
            SwitchEvent::Switched(channel) => {
                *self = SwitchCheck {
                    phase: Some(SwitchPhase::Waiting),
                    channel: Some(channel),
                    ..SwitchCheck::default()
                };
            }
            SwitchEvent::Started => {
                if self.phase == Some(SwitchPhase::Waiting) {
                    self.phase = Some(SwitchPhase::Checking);
                }
            }
            SwitchEvent::Found(version) => {
                if self.phase == Some(SwitchPhase::Checking) {
                    self.phase = Some(SwitchPhase::Found);
                    self.version = Some(version);
                }
            }
            SwitchEvent::NotFound { newer_than_latest } => {
                if self.phase == Some(SwitchPhase::Checking) {
                    self.phase = Some(if newer_than_latest {
                        SwitchPhase::NewerThanLatest
                    } else {
                        SwitchPhase::UpToDate
                    });
                }
            }
            SwitchEvent::Finished { failed } => {
                if self.phase == Some(SwitchPhase::Checking) {
                    self.phase = failed.then_some(SwitchPhase::Failed);
                } else if self.phase == Some(SwitchPhase::Waiting) {
                    self.resume = true;
                }
            }
            SwitchEvent::ManualCheck => {
                if self.pending() {
                    self.user_asked = true;
                } else {
                    *self = SwitchCheck::default();
                }
            }
        }
    }

    pub fn report(&self) -> Option<UpdaterReport> {
        Some(UpdaterReport {
            phase: self.phase?,
            channel: self.channel?,
            version: self.version.clone(),
        })
    }
}

pub fn display_version(version: &str) -> String {
    let Some(at) = version.rfind("-nightly.") else {
        return version.to_owned();
    };
    let number = &version[at + "-nightly.".len()..];
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return version.to_owned();
    }
    format!("{} Nightly {number}", &version[..at])
}

pub fn channel_named(name: &str) -> Option<UpdateChannel> {
    match name {
        "stable" => Some(UpdateChannel::Stable),
        "nightly" => Some(UpdateChannel::Nightly),
        _ => None,
    }
}

pub fn channel_name(channel: UpdateChannel) -> &'static str {
    match channel {
        UpdateChannel::Stable => "stable",
        UpdateChannel::Nightly => "nightly",
    }
}

pub fn feed_configured(feed: &str, key: &str) -> bool {
    let feed = feed.trim();
    let scheme = feed
        .split_once("://")
        .map(|(scheme, _)| scheme.to_ascii_lowercase());
    matches!(scheme.as_deref(), Some("https" | "http")) && !key.trim().is_empty()
}

pub struct Updater {
    isolated: bool,
    background: bool,
    switch: SwitchCheck,
    retry: SwitchRetry,
    sparkle: Option<platform::Sparkle>,
    installed_at: Option<i64>,
    just_installed: bool,
    first_tick: bool,
    force_next: bool,
    scheduled_check: Option<Cadence>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Staged {
    pub build: String,
    pub shown: String,
    pub channel: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StagedAction {
    Drop,
    Install,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StagedAnswer {
    Skip,
    Install,
    Keep,
    Ask,
}

pub fn on_channel(item_channel: Option<&str>, current: UpdateChannel) -> bool {
    item_channel.is_none_or(|name| allowed_channels(current).contains(&name))
}

pub fn staged_answer(
    action: Option<&(String, StagedAction)>,
    build: &str,
    allowed: bool,
    user_initiated: bool,
) -> StagedAnswer {
    match action {
        _ if !allowed => StagedAnswer::Skip,
        Some((asked, StagedAction::Drop)) if asked == build => StagedAnswer::Skip,
        Some((asked, StagedAction::Install)) if asked == build => StagedAnswer::Install,
        _ if user_initiated => StagedAnswer::Ask,
        _ => StagedAnswer::Keep,
    }
}

type PendingListener = Box<dyn Fn()>;

thread_local! {
    static UPDATER: RefCell<Option<Updater>> = const { RefCell::new(None) };
    static NOTED: RefCell<Vec<SwitchEvent>> = const { RefCell::new(Vec::new()) };
    static CHANNEL: std::cell::Cell<UpdateChannel> = const { std::cell::Cell::new(UpdateChannel::Stable) };
    static PENDING: RefCell<Option<PendingUpdate>> = const { RefCell::new(None) };
    static ON_PENDING: RefCell<Option<PendingListener>> = const { RefCell::new(None) };
    static TICK_GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static STAGED: RefCell<Option<Staged>> = const { RefCell::new(None) };
    static STAGED_ACTION: RefCell<Option<(String, StagedAction)>> = const { RefCell::new(None) };
    static DROPPED_FOR: RefCell<Option<(String, String, i64)>> = const { RefCell::new(None) };
    static READING: RefCell<Option<(String, UpdateChannel, u64)>> = const { RefCell::new(None) };
    static READ_GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static INSTALLING: RefCell<Option<String>> = const { RefCell::new(None) };
    static SHOWN_COUNTED: RefCell<Option<String>> = const { RefCell::new(None) };
    static FEED: RefCell<Option<String>> = const { RefCell::new(None) };
    static FOLLOW_UP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ANSWERING: RefCell<Option<(String, StagedAction)>> = const { RefCell::new(None) };
    static DROP_FAILURES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static HURRY_UNTIL: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
    static SKIP_PROBE: RefCell<Option<SkipProbe>> = const { RefCell::new(None) };
}

pub const REJECTED_UPDATE_HOLD: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeStatus {
    Pending,
    Present,
    Absent,
    Unreadable,
}

struct ProbeState {
    status: ProbeStatus,
    running: bool,
}

struct SkipProbe {
    build: String,
    target: staged_copies::ProbeTarget,
    state: std::sync::Arc<(parking_lot::Mutex<ProbeState>, parking_lot::Condvar)>,
}

impl SkipProbe {
    fn new(build: String) -> Self {
        let probe = Self {
            build,
            target: staged_copies::capture_target(),
            state: std::sync::Arc::new((
                parking_lot::Mutex::new(ProbeState {
                    status: ProbeStatus::Pending,
                    running: false,
                }),
                parking_lot::Condvar::new(),
            )),
        };
        probe.start();
        probe
    }

    fn start(&self) {
        {
            let mut state = self.state.0.lock();
            if state.running {
                return;
            }
            state.running = true;
        }
        let target = self.target.clone();
        let build = self.build.clone();
        let shared = self.state.clone();
        let carried = crate::counted::carried();
        let spawned = std::thread::Builder::new()
            .name("ardia-updater-skip-probe".into())
            .spawn(move || {
                let _counting = carried.enter();
                let outcome = staged_copies::probe(&target, &build);
                let mut state = shared.0.lock();
                state.status = outcome;
                state.running = false;
                shared.1.notify_all();
            });
        if spawned.is_err() {
            let mut state = self.state.0.lock();
            state.status = ProbeStatus::Present;
            state.running = false;
            self.state.1.notify_all();
        }
    }
}

fn mark_skip_sent(build: String) {
    SKIP_PROBE.with(|slot| *slot.borrow_mut() = Some(SkipProbe::new(build)));
}

fn clear_skip_sent(other_than: Option<&str>) {
    SKIP_PROBE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let clear = match (slot.as_ref(), other_than) {
            (Some(_), None) => true,
            (Some(probe), Some(build)) => probe.build != build,
            (None, _) => false,
        };
        if clear {
            *slot = None;
        }
    });
}

pub fn rejected_update_outstanding() -> bool {
    let dropping = STAGED_ACTION
        .with(|action| matches!(action.borrow().as_ref(), Some((_, StagedAction::Drop))));
    let checking = READING.with(|reading| reading.borrow().is_some())
        && STAGED.with(|staged| staged.borrow().is_some());
    dropping || checking || skip_unconfirmed()
}

fn hurrying_drop() -> bool {
    HURRY_UNTIL.with(|until| match until.get() {
        Some(deadline) if std::time::Instant::now() < deadline => true,
        Some(_) => {
            until.set(None);
            false
        }
        None => false,
    })
}

pub fn hurry_drop_for_quit() {
    let pending_drop = STAGED_ACTION
        .with(|action| matches!(action.borrow().as_ref(), Some((_, StagedAction::Drop))));
    if !pending_drop {
        return;
    }
    HURRY_UNTIL.with(|until| until.set(Some(std::time::Instant::now() + REJECTED_UPDATE_HOLD)));
    DROP_FAILURES.with(|failures| failures.set(0));
    answer_soon();
}

fn skip_unconfirmed() -> bool {
    enum Step {
        None,
        Clear,
        Hold,
    }
    let step = SKIP_PROBE.with(|slot| {
        let slot = slot.borrow();
        let Some(probe) = slot.as_ref() else {
            return Step::None;
        };
        let (status, running) = {
            let state = probe.state.0.lock();
            (state.status, state.running)
        };
        match status {
            ProbeStatus::Absent => Step::Clear,
            ProbeStatus::Unreadable | ProbeStatus::Pending => Step::Hold,
            ProbeStatus::Present => {
                if !running {
                    probe.start();
                }
                Step::Hold
            }
        }
    });
    match step {
        Step::None => false,
        Step::Clear => {
            clear_skip_sent(None);
            false
        }
        Step::Hold => true,
    }
}

#[cfg(test)]
pub fn wait_for_skip_probe_for_test() {
    let shared = SKIP_PROBE.with(|slot| slot.borrow().as_ref().map(|probe| probe.state.clone()));
    let Some(shared) = shared else {
        return;
    };
    let mut state = shared.0.lock();
    while state.running {
        shared.1.wait(&mut state);
    }
}

#[cfg(test)]
pub fn recheck_skip_probe_for_test() {
    wait_for_skip_probe_for_test();
    let shared = SKIP_PROBE.with(|slot| {
        let slot = slot.borrow();
        let probe = slot.as_ref()?;
        probe.start();
        Some(probe.state.clone())
    });
    let Some(shared) = shared else {
        return;
    };
    let mut state = shared.0.lock();
    while state.running {
        shared.1.wait(&mut state);
    }
}

pub(crate) mod staged_copies {
    use std::path::{Path, PathBuf};

    use super::ProbeStatus;

    const DEPTH: usize = 4;

    #[cfg(test)]
    thread_local! {
        static TEST_ROOT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    }

    #[cfg(test)]
    pub fn under_for_test(root: PathBuf) {
        TEST_ROOT.with(|slot| *slot.borrow_mut() = Some(root));
    }

    #[derive(Clone)]
    pub(super) struct ProbeTarget {
        test_root: Option<PathBuf>,
        bundle: Option<String>,
        home: Option<std::ffi::OsString>,
    }

    pub(super) fn capture_target() -> ProbeTarget {
        #[cfg(test)]
        let test_root = TEST_ROOT.with(|slot| slot.borrow().clone());
        #[cfg(not(test))]
        let test_root = None;
        ProbeTarget {
            test_root,
            bundle: super::platform::info_string("CFBundleIdentifier"),
            home: std::env::var_os("HOME").filter(|home| !home.is_empty()),
        }
    }

    enum Root {
        NoUpdater,
        Unknown,
        At(PathBuf),
    }

    fn root(target: &ProbeTarget) -> Root {
        if let Some(root) = &target.test_root {
            return Root::At(root.clone());
        }
        let Some(bundle) = target.bundle.as_deref() else {
            return Root::NoUpdater;
        };
        if installs_as_another_user() {
            return Root::Unknown;
        }
        let Some(home) = &target.home else {
            return Root::Unknown;
        };
        Root::At(
            PathBuf::from(home)
                .join("Library/Caches")
                .join(cache_name(bundle))
                .join("org.sparkle-project.Sparkle/Installation"),
        )
    }

    fn cache_name(bundle: &str) -> String {
        if bundle.ends_with(".app") || bundle.ends_with(".APP") {
            format!("{bundle}.sparkle")
        } else {
            bundle.to_owned()
        }
    }

    fn installs_as_another_user() -> bool {
        let Ok(exe) = std::env::current_exe() else {
            return true;
        };
        let Some(app) = exe
            .ancestors()
            .find(|folder| folder.extension().is_some_and(|ext| ext == "app"))
        else {
            return false;
        };
        let Some(parent) = app.parent() else {
            return true;
        };
        !writable(parent) || !writable(app)
    }

    #[cfg(unix)]
    fn writable(folder: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let Ok(path) = std::ffi::CString::new(folder.as_os_str().as_bytes()) else {
            return false;
        };
        unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
    }

    #[cfg(not(unix))]
    fn writable(_: &Path) -> bool {
        true
    }

    #[cfg(target_os = "macos")]
    fn bundle_version(app: &Path) -> Option<String> {
        use objc2::rc::{Retained, autoreleasepool};
        use objc2::{class, msg_send};
        use objc2_foundation::NSString;

        let plist = app.join("Contents/Info.plist");
        let text = plist.to_str()?;
        autoreleasepool(|_| {
            let path = NSString::from_str(text);
            let dict: Option<Retained<objc2::runtime::AnyObject>> =
                unsafe { msg_send![class!(NSDictionary), dictionaryWithContentsOfFile: &*path] };
            let dict = dict?;
            let key = NSString::from_str("CFBundleVersion");
            let value: Option<Retained<objc2::runtime::AnyObject>> =
                unsafe { msg_send![&*dict, objectForKey: &*key] };
            let version = value?.downcast::<NSString>().ok()?;
            Some(version.to_string())
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn bundle_version(app: &Path) -> Option<String> {
        let text = std::fs::read_to_string(app.join("Contents/Info.plist")).ok()?;
        let after_key = text.split_once("<key>CFBundleVersion</key>")?.1;
        let after_start = after_key.split_once("<string>")?.1;
        let version = after_start.split_once("</string>")?.0;
        (!version.is_empty()).then(|| version.to_owned())
    }

    pub(super) fn probe(target: &ProbeTarget, expected_build: &str) -> ProbeStatus {
        match root(target) {
            Root::NoUpdater => ProbeStatus::Absent,
            Root::Unknown => ProbeStatus::Unreadable,
            Root::At(root) => match present_under(&root, expected_build) {
                Some(false) => ProbeStatus::Absent,
                Some(true) | None => ProbeStatus::Present,
            },
        }
    }

    pub fn present_under(root: &Path, expected_build: &str) -> Option<bool> {
        match std::fs::symlink_metadata(root) {
            Err(problem) if problem.kind() == std::io::ErrorKind::NotFound => Some(false),
            Err(_) => None,
            Ok(meta) if !meta.is_dir() => None,
            Ok(_) => app_inside(root, DEPTH, expected_build),
        }
    }

    fn app_inside(folder: &Path, depth: usize, expected_build: &str) -> Option<bool> {
        let entries = match std::fs::read_dir(folder) {
            Err(problem) if problem.kind() == std::io::ErrorKind::NotFound => return Some(false),
            Err(_) => return None,
            Ok(entries) => entries,
        };
        let mut blind = false;
        for entry in entries {
            let Ok(entry) = entry else {
                blind = true;
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                blind = true;
                continue;
            };
            if !kind.is_dir() {
                continue;
            }
            let path = entry.path();
            if path.extension().is_some_and(|extension| extension == "app") {
                match bundle_version(&path) {
                    Some(version) if version == expected_build => return Some(true),
                    Some(_) => continue,
                    None => {
                        blind = true;
                        continue;
                    }
                }
            }
            if depth > 1 {
                match app_inside(&path, depth - 1, expected_build) {
                    Some(true) => return Some(true),
                    None => blind = true,
                    Some(false) => {}
                }
            }
        }
        (!blind).then_some(false)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn write_plist(app: &Path, build: &str) {
            let contents = app.join("Contents");
            std::fs::create_dir_all(&contents).unwrap();
            std::fs::write(
                contents.join("Info.plist"),
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                     <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
                     \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\
                     <plist version=\"1.0\"><dict>\
                     <key>CFBundleVersion</key><string>{build}</string>\
                     </dict></plist>"
                ),
            )
            .unwrap();
        }

        #[test]
        fn a_staged_copy_is_found_until_sparkle_removes_it() {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("Installation");
            assert_eq!(
                present_under(&root, "100"),
                Some(false),
                "no folder, nothing staged"
            );
            let copy = root.join("abc").join("1").join("Ardia.app");
            write_plist(&copy, "100");
            assert_eq!(present_under(&root, "100"), Some(true));
            assert_eq!(
                present_under(&root, "200"),
                Some(false),
                "a copy of a different build isn't evidence for the rejected build"
            );
            std::fs::remove_file(copy.join("Contents/Info.plist")).unwrap();
            assert_eq!(
                present_under(&root, "100"),
                None,
                "an app bundle whose plist can't be read is treated as uncertain, not absent"
            );
            std::fs::remove_dir_all(root.join("abc")).unwrap();
            assert_eq!(present_under(&root, "100"), Some(false));
            std::fs::write(root.join("note.app"), b"").unwrap();
            assert_eq!(
                present_under(&root, "100"),
                Some(false),
                "a file named .app isn't a copy"
            );
            std::fs::remove_dir_all(&root).unwrap();
            std::fs::write(&root, b"").unwrap();
            assert_eq!(
                present_under(&root, "100"),
                None,
                "a root that isn't a folder can't be read"
            );
        }
    }
}

#[cfg(test)]
pub fn reject_staged_for_test(build: &str) {
    clear_skip_sent(None);
    STAGED.with(|staged| {
        *staged.borrow_mut() = Some(Staged {
            build: build.to_owned(),
            shown: build.to_owned(),
            channel: None,
        })
    });
    STAGED_ACTION
        .with(|action| *action.borrow_mut() = Some((build.to_owned(), StagedAction::Drop)));
}

pub fn staged() -> Option<Staged> {
    STAGED.with(|staged| staged.borrow().clone())
}

fn staged_action_waiting() -> bool {
    STAGED_ACTION.with(|action| action.borrow().is_some())
}

fn dropping(build: &str) -> bool {
    STAGED_ACTION.with(|action| {
        matches!(action.borrow().as_ref(), Some((asked, StagedAction::Drop)) if asked == build)
    })
}

pub fn answer_for_staged(
    build: &str,
    shown: &str,
    channel: Option<&str>,
    user_initiated: bool,
) -> StagedAnswer {
    let allowed = on_channel(channel, current_channel());
    let answer = STAGED_ACTION.with(|action| {
        let mut action = action.borrow_mut();
        let answer = staged_answer(action.as_ref(), build, allowed, user_initiated);
        if matches!(answer, StagedAnswer::Skip | StagedAnswer::Install) {
            *action = None;
        }
        answer
    });
    match answer {
        StagedAnswer::Skip => {
            log::info!(
                "[updater] dropping the downloaded {shown}: {}",
                if allowed {
                    "a newer release is out"
                } else {
                    "it isn't on this copy's update channel"
                }
            );
            answered(build);
            DROP_FAILURES.with(|failures| failures.set(0));
            HURRY_UNTIL.with(|until| until.set(None));
            STAGED.with(|staged| *staged.borrow_mut() = None);
            mark_skip_sent(build.to_owned());
            set_pending(None);
            FOLLOW_UP.with(|follow| follow.set(true));
            if !allowed && user_initiated {
                note_later(SwitchEvent::Switched(current_channel()));
            }
        }
        StagedAnswer::Install => {
            answered(build);
            DROP_FAILURES.with(|failures| failures.set(0));
            HURRY_UNTIL.with(|until| until.set(None));
            clear_skip_sent(None);
            INSTALLING.with(|installing| *installing.borrow_mut() = Some(build.to_owned()));
            log::info!("[updater] installing {shown} and relaunching");
        }
        StagedAnswer::Keep => on_staged(build, shown, channel),
        StagedAnswer::Ask => {}
    }
    answer
}

fn answered(build: &str) {
    ANSWERING.with(|answering| {
        let mut answering = answering.borrow_mut();
        if answering.as_ref().is_some_and(|(asked, _)| asked == build) {
            *answering = None;
        }
    });
}

pub fn on_staged(build: &str, shown: &str, channel: Option<&str>) {
    clear_skip_sent(Some(build));
    DROP_FAILURES.with(|failures| failures.set(0));
    let staged = Staged {
        build: build.to_owned(),
        shown: shown.to_owned(),
        channel: channel.map(str::to_owned),
    };
    let known = STAGED.with(|slot| slot.replace(Some(staged.clone()))) == Some(staged.clone());
    if dropping(build) || (known && pending_update().is_some()) {
        return;
    }
    read_feed_for(staged);
}

fn effective_feed() -> Option<String> {
    Updater::feed_override()
        .or_else(|| FEED.with(|feed| feed.borrow().clone()))
        .or_else(|| platform::info_string("SUFeedURL"))
}

pub fn begin_read(build: &str, channel: UpdateChannel) -> Option<u64> {
    READING.with(|reading| {
        let mut reading = reading.borrow_mut();
        if reading
            .as_ref()
            .is_some_and(|(asked, read_for, _)| asked == build && *read_for == channel)
        {
            return None;
        }
        let generation = READ_GENERATION.with(|counter| {
            let next = counter.get().wrapping_add(1);
            counter.set(next);
            next
        });
        *reading = Some((build.to_owned(), channel, generation));
        Some(generation)
    })
}

fn read_feed_for(staged: Staged) {
    let channel = current_channel();
    let Some(generation) = begin_read(&staged.build, channel) else {
        return;
    };
    log::info!(
        "[updater] {} (build {}) is downloaded; checking it is still the newest",
        staged.shown,
        staged.build
    );
    let allowed: Vec<String> = allowed_channels(channel)
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    match effective_feed() {
        Some(feed) => platform::read_feed(staged.build, channel, generation, feed, allowed),
        None => staged_checked(staged.build, channel, generation, Ok(None)),
    }
}

pub fn staged_checked(
    build: String,
    read_for: UpdateChannel,
    generation: u64,
    outcome: Result<Option<String>, ()>,
) {
    let current_read = READING.with(|reading| {
        let mut reading = reading.borrow_mut();
        let current = reading.as_ref() == Some(&(build.clone(), read_for, generation));
        if current {
            *reading = None;
        }
        current
    });
    if !current_read {
        return;
    }
    if updater_running() {
        let failures = match &outcome {
            Ok(_) => 0,
            Err(()) => {
                ardia_telemetry::counts::count("update_checks_scheduled_failed");
                Updater::failures().saturating_add(1)
            }
        };
        platform::set_default_string(FAILURES_DEFAULTS_KEY, &failures.to_string());
    }
    let Some(staged) = staged().filter(|staged| staged.build == build) else {
        return;
    };
    if dropping(&build) {
        return;
    }
    if read_for != current_channel() {
        return read_feed_for(staged);
    }
    if !on_channel(staged.channel.as_deref(), read_for) {
        return drop_staged(&staged, None);
    }
    let latest = outcome.ok().flatten();
    let now = platform::now_secs();
    let dropped_for = DROPPED_FOR.with(|dropped| {
        dropped
            .borrow()
            .as_ref()
            .filter(|(old, _, at)| *old == build && update_cadence::drop_still_holds(*at, now))
            .map(|(_, latest, _)| latest.clone())
    });
    match update_cadence::staged_verdict(&build, latest.as_deref(), dropped_for.as_deref()) {
        StagedVerdict::Fresh | StagedVerdict::Unknown => set_pending(Some(PendingUpdate {
            version: staged.shown,
            downloaded: true,
        })),
        StagedVerdict::Stale { latest } => drop_staged(&staged, Some(latest)),
    }
}

fn drop_staged(staged: &Staged, latest: Option<String>) {
    match &latest {
        Some(latest) => {
            ardia_telemetry::counts::count("update_stale_downloads_replaced");
            log::info!(
                "[updater] the downloaded {} (build {}) is older than build {latest}; replacing it",
                staged.shown,
                staged.build
            );
            DROPPED_FOR.with(|dropped| {
                *dropped.borrow_mut() =
                    Some((staged.build.clone(), latest.clone(), platform::now_secs()))
            });
        }
        None => log::info!(
            "[updater] the downloaded {} isn't on the {} channel; dropping it",
            staged.shown,
            channel_name(current_channel())
        ),
    }
    crate::update_prewarm::reject();
    STAGED_ACTION
        .with(|action| *action.borrow_mut() = Some((staged.build.clone(), StagedAction::Drop)));
    set_pending(None);
    answer_soon();
}

pub fn staged_skipped_by_user(build: Option<String>) {
    log::info!("[updater] the update was skipped in the updater's window");
    crate::update_prewarm::reject();
    let staged_build = STAGED.with(|staged| staged.borrow_mut().take().map(|staged| staged.build));
    STAGED_ACTION.with(|action| *action.borrow_mut() = None);
    if let Some(build) = build.or(staged_build) {
        mark_skip_sent(build);
    }
    set_pending(None);
}

fn forget_staged(build: &str) {
    let was_it = STAGED.with(|staged| {
        let mut staged = staged.borrow_mut();
        let was_it = staged.as_ref().is_some_and(|staged| staged.build == build);
        if was_it {
            *staged = None;
        }
        was_it
    });
    if was_it {
        set_pending(None);
    }
}

fn updater_running() -> bool {
    UPDATER.with(|cell| cell.try_borrow().map_or(true, |cell| cell.is_some()))
}

fn answer_soon() {
    let answered = UPDATER.with(|cell| match cell.try_borrow_mut() {
        Ok(mut cell) => cell.as_mut().is_some_and(Updater::answer_now),
        Err(_) => false,
    });
    if !answered {
        arm_tick(Duration::from_secs(1));
    }
}

pub(crate) fn start_for(coordinator: &std::sync::Arc<crate::coordinator::AppCoordinator>) {
    let told = std::sync::Arc::downgrade(coordinator);
    on_pending_change(move || {
        if let Some(coordinator) = told.upgrade() {
            coordinator
                .signal
                .emit(ardia_ui::host_data::HostTopics::UPDATES);
        }
    });
    let scratch = coordinator.config.scratch;
    let background = coordinator.config.background;
    coordinator.after_first_windows(move |_| {
        with(scratch, background, |_| ());
    });
}

pub fn pending_update() -> Option<PendingUpdate> {
    PENDING.with(|pending| pending.borrow().clone())
}

pub fn on_pending_change(listener: impl Fn() + 'static) {
    ON_PENDING.with(|slot| *slot.borrow_mut() = Some(Box::new(listener)));
}

pub fn newly_shown(last_counted: Option<&str>, after: Option<&PendingUpdate>) -> bool {
    after.is_some_and(|after| last_counted != Some(after.version.as_str()))
}

fn count_shown(next: Option<&PendingUpdate>) {
    let counted = SHOWN_COUNTED.with(|slot| slot.borrow().clone());
    let Some(next) = next.filter(|next| newly_shown(counted.as_deref(), Some(next))) else {
        return;
    };
    ardia_telemetry::counts::count("update_button_shown");
    SHOWN_COUNTED.with(|slot| *slot.borrow_mut() = Some(next.version.clone()));
    if updater_running() {
        platform::set_default_string(SHOWN_DEFAULTS_KEY, &next.version);
    }
}

pub fn set_pending(next: Option<PendingUpdate>) {
    let before = PENDING.with(|pending| pending.replace(next.clone()));
    if before == next {
        return;
    }
    count_shown(next.as_ref());
    match &next {
        Some(update) => log::info!(
            "[updater] update {} is {}",
            update.version,
            if update.downloaded {
                "ready to install"
            } else {
                "available"
            }
        ),
        None => log::info!("[updater] no update is waiting"),
    }
    ON_PENDING.with(|slot| {
        if let Some(listener) = slot.borrow().as_ref() {
            listener();
        }
    });
}

fn arm_tick(after: Duration) {
    if retries_stopped() {
        return;
    }
    let generation = TICK_GENERATION.with(|current| {
        let next = current.get().wrapping_add(1);
        current.set(next);
        next
    });
    platform::later(after, move || scheduled_tick(generation));
}

pub fn scheduled_tick(generation: u64) {
    if retries_stopped() || TICK_GENERATION.with(|current| current.get()) != generation {
        return;
    }
    let ran = UPDATER.with(|cell| match cell.try_borrow_mut() {
        Ok(mut cell) => {
            if let Some(updater) = cell.as_mut() {
                updater.tick();
            }
            true
        }
        Err(_) => false,
    });
    if !ran {
        arm_tick(SWITCH_RETRY_EVERY);
    }
}

pub fn with<T>(isolated: bool, background: bool, run: impl FnOnce(&mut Updater) -> T) -> T {
    UPDATER.with(|cell| {
        let mut cell = cell.borrow_mut();
        let updater = cell.get_or_insert_with(|| Updater::new(isolated, background));
        updater.settle_noted();
        CHANNEL.with(|current| current.set(updater.channel()));
        let result = run(updater);
        updater.settle_noted();
        CHANNEL.with(|current| current.set(updater.channel()));
        result
    })
}

pub fn settle_now() {
    UPDATER.with(|cell| {
        if let Ok(mut cell) = cell.try_borrow_mut()
            && let Some(updater) = cell.as_mut()
        {
            updater.settle_noted();
        }
    });
}

pub fn retry_switch() {
    let ran = UPDATER.with(|cell| match cell.try_borrow_mut() {
        Ok(mut cell) => {
            if let Some(updater) = cell.as_mut() {
                updater.retry.fired();
                if !retries_stopped() {
                    updater.settle_noted();
                }
            }
            true
        }
        Err(_) => false,
    });
    if !ran && !retries_stopped() {
        platform::retry_after(SWITCH_RETRY_EVERY);
    }
}

pub fn note_later(event: SwitchEvent) {
    NOTED.with(|noted| noted.borrow_mut().push(event));
}

pub fn current_channel() -> UpdateChannel {
    CHANNEL.with(|current| current.get())
}

impl Updater {
    fn new(isolated: bool, background: bool) -> Self {
        let mut updater = Updater {
            isolated,
            background,
            switch: SwitchCheck::default(),
            retry: SwitchRetry::default(),
            sparkle: None,
            installed_at: None,
            just_installed: false,
            first_tick: true,
            force_next: false,
            scheduled_check: None,
        };
        if !isolated {
            SHOWN_COUNTED
                .with(|slot| *slot.borrow_mut() = platform::default_string(SHOWN_DEFAULTS_KEY));
            updater.remember_channel();
            let (installed_at, just_installed) = Self::remember_install(platform::now_secs());
            updater.installed_at = Some(installed_at);
            updater.just_installed = just_installed;
            platform::set_default_integer(
                SPARKLE_INTERVAL_DEFAULTS_KEY,
                update_cadence::SPARKLE_FALLBACK_EVERY,
            );
        }
        if crate::cli::test_hooks_allowed(isolated)
            && let Some(version) = std::env::var(TEST_PENDING_UPDATE_ENV)
                .ok()
                .filter(|version| !version.is_empty())
        {
            set_pending(Some(PendingUpdate {
                version: display_version(&version),
                downloaded: true,
            }));
        }
        if updater.configured_by_bundle() {
            updater.sparkle = platform::Sparkle::start();
            if let Some(feed) = updater
                .sparkle
                .as_ref()
                .and_then(platform::Sparkle::feed_url)
            {
                FEED.with(|slot| *slot.borrow_mut() = Some(feed));
            }
            if updater.sparkle.is_some() {
                arm_tick(FIRST_TICK_AFTER);
            }
            match &updater.sparkle {
                Some(_) => log::info!(
                    "[updater] Sparkle started on the {} channel",
                    channel_name(updater.channel())
                ),
                None => log::warn!("[updater] Sparkle didn't start"),
            }
        }
        updater
    }

    fn remember_install(now: i64) -> (i64, bool) {
        let version = platform::info_string("CFBundleShortVersionString").unwrap_or_default();
        let stored = platform::default_string(INSTALLED_DEFAULTS_KEY)
            .as_deref()
            .and_then(update_cadence::parse_stamp);
        let (stamp, changed): (InstallStamp, bool) =
            update_cadence::install_stamp(stored, &version, now);
        if changed {
            platform::set_default_string(
                INSTALLED_DEFAULTS_KEY,
                &update_cadence::format_stamp(&stamp),
            );
        }
        (stamp.at, changed)
    }

    fn last_check(&self, now: i64) -> Option<i64> {
        let ours =
            platform::default_string(LAST_ATTEMPT_DEFAULTS_KEY).and_then(|at| at.parse().ok());
        let sparkle = self
            .sparkle
            .as_ref()
            .and_then(platform::Sparkle::last_check_ms)
            .filter(|ms| ms.is_finite())
            .map(|ms| (ms / 1000.0) as i64);
        update_cadence::latest_past_check(ours, sparkle, now)
    }

    fn failures() -> u32 {
        platform::default_string(FAILURES_DEFAULTS_KEY)
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    }

    pub fn plan(&self, now: i64) -> Plan {
        update_cadence::plan(Schedule {
            channel: self.channel(),
            installed_at: self.installed_at,
            now,
            last_check: self.last_check(now),
            failures: Self::failures(),
        })
    }

    fn tick(&mut self) {
        if self.sparkle.is_none() {
            return;
        }
        if staged_action_waiting() {
            if !self.answer_now() {
                arm_tick(if hurrying_drop() {
                    Duration::from_secs(1)
                } else {
                    BUSY_RETRY_AFTER
                });
            }
            return;
        }
        let Some(sparkle) = &self.sparkle else {
            return;
        };
        let now = platform::now_secs();
        let plan = self.plan(now);
        let launch = if self.first_tick {
            update_cadence::launch_check(self.just_installed, plan, now)
        } else {
            LaunchCheck::Wait
        };
        let wanted = self.force_next || self.just_installed || plan.due(now);
        if !wanted {
            self.first_tick = false;
            return arm_tick(Duration::from_secs(plan.wait_from(now) as u64));
        }
        if !sparkle.automatic_checks() && !self.force_next {
            return arm_tick(Duration::from_secs(update_cadence::RECHECK_AT_MOST as u64));
        }
        if let Some(feed) = sparkle.feed_url() {
            FEED.with(|slot| *slot.borrow_mut() = Some(feed));
        }
        if sparkle.session_in_progress() || self.switch.pending() || !sparkle.can_check() {
            return arm_tick(BUSY_RETRY_AFTER);
        }
        if let Some(field) = launch.count_field() {
            ardia_telemetry::counts::count(field);
        }
        self.first_tick = false;
        self.force_next = false;
        self.just_installed = false;
        let channel = self.channel();
        platform::set_default_string(LAST_ATTEMPT_DEFAULTS_KEY, &now.to_string());
        ardia_telemetry::counts::count(plan.cadence.count_field(channel));
        log::info!(
            "[updater] scheduled {} check ({:?}, {:?}, every {} min)",
            channel_name(channel),
            plan.cadence,
            launch,
            plan.every / 60
        );
        match staged() {
            Some(staged) => read_feed_for(staged),
            None => {
                self.scheduled_check = Some(plan.cadence);
                sparkle.check_in_background();
            }
        }
        let after = self.plan(now);
        arm_tick(Duration::from_secs(after.wait_from(now).max(1) as u64));
    }

    fn answer_now(&mut self) -> bool {
        let Some(sparkle) = &self.sparkle else {
            return false;
        };
        let Some(action) = STAGED_ACTION.with(|action| action.borrow().clone()) else {
            return false;
        };
        if ANSWERING.with(|answering| answering.borrow().is_some())
            || sparkle.session_in_progress()
            || !sparkle.can_check()
        {
            return false;
        }
        ANSWERING.with(|answering| *answering.borrow_mut() = Some(action));
        sparkle.check_in_background();
        true
    }

    fn cycle_finished(&mut self, failed: bool) {
        if !failed {
            DROP_FAILURES.with(|failures| failures.set(0));
            HURRY_UNTIL.with(|until| until.set(None));
        }
        if let Some((build, action)) = ANSWERING.with(|answering| answering.borrow_mut().take())
            && STAGED_ACTION.with(|slot| slot.borrow().as_ref() == Some(&(build.clone(), action)))
        {
            if action == StagedAction::Drop && failed {
                let shift = DROP_FAILURES.with(|failures| {
                    let count = failures.get();
                    failures.set(count.saturating_add(1));
                    count.min(8)
                });
                let cap = if hurrying_drop() {
                    Duration::from_secs(2)
                } else {
                    Duration::from_secs(60)
                };
                let retry_after =
                    Duration::from_millis(250u64.saturating_mul(1u64 << shift)).min(cap);
                log::warn!(
                    "[updater] the cycle to drop build {build} failed before Sparkle asked; retrying in {} ms",
                    retry_after.as_millis()
                );
                arm_tick(retry_after);
            } else {
                DROP_FAILURES.with(|failures| failures.set(0));
                HURRY_UNTIL.with(|until| until.set(None));
                log::info!(
                    "[updater] the installer for build {build} was gone before it could be asked to {}",
                    if action == StagedAction::Drop {
                        "stop"
                    } else {
                        "install"
                    }
                );
                STAGED_ACTION.with(|slot| *slot.borrow_mut() = None);
                forget_staged(&build);
                if action == StagedAction::Drop {
                    mark_skip_sent(build);
                }
                self.force_next = true;
                arm_tick(Duration::from_secs(1));
            }
        }
        if let Some(build) = INSTALLING.with(|installing| installing.borrow_mut().take())
            && failed
        {
            log::warn!("[updater] installing build {build} failed");
            forget_staged(&build);
            self.force_next = true;
            arm_tick(Duration::from_secs(1));
        }
        if FOLLOW_UP.with(|follow| follow.replace(false)) {
            self.force_next = true;
            arm_tick(Duration::from_secs(1));
        }
        if self.scheduled_check.take().is_none() {
            return;
        }
        let failures = if failed {
            ardia_telemetry::counts::count("update_checks_scheduled_failed");
            Self::failures().saturating_add(1)
        } else {
            0
        };
        platform::set_default_string(FAILURES_DEFAULTS_KEY, &failures.to_string());
        arm_tick(Duration::from_secs(1));
    }

    pub fn install_now(&mut self) {
        let Some(pending) = pending_update() else {
            return;
        };
        ardia_telemetry::counts::count("update_button_clicks");
        if self.sparkle.is_none() {
            return log::info!(
                "[updater] install of {} asked, with no updater here",
                pending.version
            );
        }
        match staged().filter(|_| pending.downloaded) {
            Some(staged) if dropping(&staged.build) => {}
            Some(staged) => {
                STAGED_ACTION.with(|action| {
                    *action.borrow_mut() = Some((staged.build, StagedAction::Install))
                });
                if !self.answer_now() {
                    arm_tick(Duration::from_secs(1));
                }
            }
            None => {
                if let Some(sparkle) = &self.sparkle {
                    sparkle.check();
                }
            }
        }
    }

    fn feed_override() -> Option<String> {
        std::env::var("ARDIA_UPDATE_FEED")
            .ok()
            .filter(|feed| !feed.is_empty())
    }

    fn configured_by_bundle(&self) -> bool {
        if self.isolated && Self::feed_override().is_none() {
            return false;
        }
        let feed = Self::feed_override()
            .or_else(|| platform::info_string("SUFeedURL"))
            .unwrap_or_default();
        let key = platform::info_string("SUPublicEDKey").unwrap_or_default();
        feed_configured(&feed, &key)
    }

    pub fn configured(&self) -> bool {
        self.sparkle.is_some() && self.configured_by_bundle()
    }

    pub fn build_channel() -> UpdateChannel {
        match platform::info_string(CHANNEL_DEFAULTS_KEY).as_deref() {
            Some("nightly") => UpdateChannel::Nightly,
            _ => UpdateChannel::Stable,
        }
    }

    pub fn channel(&self) -> UpdateChannel {
        platform::default_string(CHANNEL_DEFAULTS_KEY)
            .as_deref()
            .and_then(channel_named)
            .unwrap_or_else(Self::build_channel)
    }

    fn remember_channel(&self) {
        if platform::default_string(CHANNEL_DEFAULTS_KEY).is_none() {
            platform::set_default_string(CHANNEL_DEFAULTS_KEY, channel_name(Self::build_channel()));
        }
    }

    pub fn state(&self) -> UpdaterState {
        let version = platform::info_string("CFBundleShortVersionString").unwrap_or_default();
        let sparkle = self.sparkle.as_ref();
        UpdaterState {
            configured: self.configured(),
            automatic_checks: sparkle.map_or_else(
                || platform::default_bool("SUEnableAutomaticChecks"),
                platform::Sparkle::automatic_checks,
            ),
            automatic_downloads: sparkle.map_or_else(
                || platform::default_bool("SUAutomaticallyUpdate"),
                platform::Sparkle::automatic_downloads,
            ),
            can_check: sparkle.is_none_or(platform::Sparkle::can_check),
            session_in_progress: sparkle.is_some_and(platform::Sparkle::session_in_progress),
            last_check_ms: sparkle.and_then(platform::Sparkle::last_check_ms),
            display_version: display_version(&version),
            version,
            channel: self.channel(),
            switch_check: self.switch.report(),
        }
    }

    pub fn set_automatic(&mut self, on: bool) {
        match &self.sparkle {
            Some(sparkle) => {
                sparkle.set_automatic(on);
                arm_tick(FIRST_TICK_AFTER);
            }
            None => {
                platform::set_default_bool("SUEnableAutomaticChecks", on);
                platform::set_default_bool("SUAutomaticallyUpdate", on);
            }
        }
    }

    pub fn set_channel(&mut self, channel: UpdateChannel) {
        let switched = channel != self.channel();
        platform::set_default_string(CHANNEL_DEFAULTS_KEY, channel_name(channel));
        if !switched {
            return;
        }
        CHANNEL.with(|current| current.set(channel));
        if let Some(staged) = staged() {
            set_pending(None);
            read_feed_for(staged);
        }
        let Some(sparkle) = &self.sparkle else {
            return;
        };
        self.switch.handle(SwitchEvent::Switched(channel));
        if sparkle.session_in_progress() {
            return;
        }
        self.start_switched_check();
    }

    fn start_switched_check(&mut self) {
        let Some(sparkle) = &self.sparkle else {
            return;
        };
        self.switch.handle(SwitchEvent::Started);
        if sparkle.can_check() {
            sparkle.check();
        } else {
            log::info!(
                "Sparkle can't check the {} channel after the switch yet",
                channel_name(self.channel())
            );
            self.switch.handle(SwitchEvent::Finished { failed: true });
        }
    }

    fn settle_noted(&mut self) {
        for event in NOTED.with(|noted| std::mem::take(&mut *noted.borrow_mut())) {
            if let SwitchEvent::Finished { failed } = event {
                self.cycle_finished(failed);
            }
            self.switch.handle(event);
        }
        let busy = self
            .sparkle
            .as_ref()
            .is_some_and(platform::Sparkle::session_in_progress);
        let step = self.switch.step(busy);
        if step == SwitchStep::Start {
            self.start_switched_check();
        }
        if let Some(after) = self.retry.next(step, retries_stopped()) {
            if self.retry.gave_up() {
                log::warn!(
                    "[updater] the switch to the {} channel waited {} s for Sparkle; it checks on the next update action",
                    channel_name(self.channel()),
                    SWITCH_RETRY_LIMIT
                );
            }
            platform::retry_after(after);
        }
    }

    pub fn check_now(&mut self) {
        if !self.configured() {
            if self.background {
                log::info!("update checks are off in this instance");
            } else {
                platform::show_not_set_up();
            }
            return;
        }
        let pending = self.switch.pending();
        self.switch.handle(SwitchEvent::ManualCheck);
        if pending {
            return;
        }
        if let Some(sparkle) = &self.sparkle {
            sparkle.check();
        }
    }
}

pub fn allowed_channels(channel: UpdateChannel) -> &'static [&'static str] {
    match channel {
        UpdateChannel::Nightly => &["nightly"],
        UpdateChannel::Stable => &[],
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool, NSObject, Sel};
    use objc2::{AnyThread, DefinedClass, class, define_class, msg_send};
    use objc2_foundation::{NSError, NSSet, NSString};

    use super::{
        PendingUpdate, StagedAnswer, SwitchEvent, allowed_channels, answer_for_staged,
        current_channel, display_version, note_later, pending_update, set_pending,
    };

    pub const STAGE_INSTALLING: isize = 2;
    pub const CHOICE_SKIP: isize = 0;
    pub const CHOICE_INSTALL: isize = 1;
    pub const CHOICE_DISMISS: isize = 2;

    pub fn retry_after(after: std::time::Duration) {
        crate::counted::main_queue::later_under(
            crate::counted::token(),
            after,
            super::retry_switch,
        );
    }

    pub fn later(after: std::time::Duration, job: impl FnOnce() + Send + 'static) {
        crate::counted::main_queue::later_under(crate::counted::token(), after, job);
    }

    pub fn now_secs() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs() as i64)
    }

    pub fn read_feed(
        build: String,
        channel: super::UpdateChannel,
        generation: u64,
        feed: String,
        allowed: Vec<String>,
    ) {
        let os = crate::telemetry::os_version().unwrap_or_default();
        let current = info_string("CFBundleVersion").unwrap_or_default();
        let failed = build.clone();
        let started =
            crate::counted::thread_under("update-feed", crate::counted::token(), move || {
                let names: Vec<&str> = allowed.iter().map(String::as_str).collect();
                let outcome = crate::net::shared()
                    .and_then(|transport| transport.send("GET", &feed, &[], None).ok())
                    .filter(|reply| reply.ok())
                    .ok_or(())
                    .and_then(|reply| {
                        crate::update_cadence::feed_read(&reply.text(), &names, &os, &current)
                            .map_err(drop)
                    });
                later(std::time::Duration::ZERO, move || {
                    super::staged_checked(build, channel, generation, outcome)
                });
            });
        if let Err(problem) = started {
            log::warn!("[updater] couldn't read the update feed: {problem}");
            super::staged_checked(failed, channel, generation, Err(()));
        }
    }

    pub const SKIP_KEYS: [&str; 3] = [
        "SUSkippedVersion",
        "SUSkippedMajorVersion",
        "SUSkippedMajorSubreleaseVersion",
    ];

    fn default_object(key: &str) -> Option<Retained<AnyObject>> {
        let defaults = defaults()?;
        let key = NSString::from_str(key);
        unsafe { msg_send![&*defaults, objectForKey: &*key] }
    }

    fn set_default_object(key: &str, value: Option<&AnyObject>) {
        let Some(defaults) = defaults() else {
            return;
        };
        let key = NSString::from_str(key);
        match value {
            Some(value) => {
                let _: () = unsafe { msg_send![&*defaults, setObject: value, forKey: &*key] };
            }
            None => {
                let _: () = unsafe { msg_send![&*defaults, removeObjectForKey: &*key] };
            }
        }
    }

    fn skip_keeping_skips(reply: &block2::Block<dyn Fn(isize)>) {
        let saved: Vec<Option<Retained<AnyObject>>> =
            SKIP_KEYS.iter().map(|key| default_object(key)).collect();
        reply.call((CHOICE_SKIP,));
        let restore = RestoreSkips(saved);
        later(std::time::Duration::ZERO, move || restore.apply());
    }

    struct RestoreSkips(Vec<Option<Retained<AnyObject>>>);

    unsafe impl Send for RestoreSkips {}

    impl RestoreSkips {
        fn apply(self) {
            for (key, value) in SKIP_KEYS.iter().zip(self.0) {
                set_default_object(key, value.as_deref());
            }
        }
    }

    fn item_channel(item: &AnyObject) -> Option<String> {
        let channel: Option<Retained<NSString>> = unsafe { msg_send![item, channel] };
        channel
            .map(|channel| channel.to_string())
            .filter(|channel| !channel.is_empty())
    }

    fn item_build(item: &AnyObject) -> String {
        let build: Option<Retained<NSString>> = unsafe { msg_send![item, versionString] };
        build.map(|build| build.to_string()).unwrap_or_default()
    }

    fn item_version(item: &AnyObject) -> String {
        let shown: Option<Retained<NSString>> = unsafe { msg_send![item, displayVersionString] };
        shown
            .map(|version| display_version(&version.to_string()))
            .unwrap_or_default()
    }

    pub fn set_default_integer(key: &str, value: i64) {
        let Some(defaults) = defaults() else {
            return;
        };
        let key = NSString::from_str(key);
        let _: () = unsafe { msg_send![&*defaults, setInteger: value as isize, forKey: &*key] };
    }

    fn defaults() -> Option<Retained<AnyObject>> {
        unsafe { msg_send![class!(NSUserDefaults), standardUserDefaults] }
    }

    pub fn info_string(key: &str) -> Option<String> {
        let bundle: Option<Retained<AnyObject>> =
            unsafe { msg_send![class!(NSBundle), mainBundle] };
        let bundle = bundle?;
        let key = NSString::from_str(key);
        let value: Option<Retained<AnyObject>> =
            unsafe { msg_send![&*bundle, objectForInfoDictionaryKey: &*key] };
        let value = value?;
        let is_string: bool = unsafe { msg_send![&*value, isKindOfClass: class!(NSString)] };
        if !is_string {
            return None;
        }
        let text: Retained<NSString> = unsafe { Retained::cast_unchecked(value) };
        Some(text.to_string()).filter(|text| !text.is_empty())
    }

    pub fn default_string(key: &str) -> Option<String> {
        let defaults = defaults()?;
        let key = NSString::from_str(key);
        let value: Option<Retained<NSString>> =
            unsafe { msg_send![&*defaults, stringForKey: &*key] };
        value.map(|value| value.to_string())
    }

    pub fn set_default_string(key: &str, value: &str) {
        let Some(defaults) = defaults() else {
            return;
        };
        let key = NSString::from_str(key);
        let value = NSString::from_str(value);
        let _: () = unsafe { msg_send![&*defaults, setObject: &*value, forKey: &*key] };
    }

    pub fn default_bool(key: &str) -> bool {
        let Some(defaults) = defaults() else {
            return false;
        };
        let key = NSString::from_str(key);
        let on: Bool = unsafe { msg_send![&*defaults, boolForKey: &*key] };
        on.as_bool()
    }

    pub fn set_default_bool(key: &str, on: bool) {
        let Some(defaults) = defaults() else {
            return;
        };
        let key = NSString::from_str(key);
        let _: () = unsafe { msg_send![&*defaults, setBool: Bool::new(on), forKey: &*key] };
    }

    pub fn show_not_set_up() {
        let alert: Option<Retained<AnyObject>> = unsafe { msg_send![class!(NSAlert), new] };
        let Some(alert) = alert else {
            return;
        };
        let name: Retained<NSString> = unsafe {
            let info: Retained<AnyObject> = msg_send![class!(NSProcessInfo), processInfo];
            msg_send![&*info, processName]
        };
        let title = NSString::from_str(super::NOT_SET_UP_TITLE);
        let detail = NSString::from_str(&format!(
            "This copy of {name} doesn't have an update feed, so it can't check for new versions. Get newer versions from wherever you got this one."
        ));
        let ok = NSString::from_str("OK");
        unsafe {
            let _: () = msg_send![&*alert, setMessageText: &*title];
            let _: () = msg_send![&*alert, setInformativeText: &*detail];
            let _: Option<Retained<AnyObject>> = msg_send![&*alert, addButtonWithTitle: &*ok];
            let app: Retained<AnyObject> = msg_send![class!(NSApplication), sharedApplication];
            let key: Option<Retained<AnyObject>> = msg_send![&*app, keyWindow];
            let sheet: Option<Retained<AnyObject>> = match &key {
                Some(window) => msg_send![&**window, attachedSheet],
                None => None,
            };
            match (key, sheet) {
                (Some(window), None) => {
                    let _: () = msg_send![&*alert, beginSheetModalForWindow: &*window, completionHandler: std::ptr::null::<AnyObject>()];
                }
                _ => {
                    let _: isize = msg_send![&*alert, runModal];
                }
            }
        }
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "ArdiaGpuiUpdaterDelegate"]
        struct UpdaterDelegate;

        impl UpdaterDelegate {
            #[unsafe(method_id(allowedChannelsForUpdater:))]
            fn allowed(&self, _updater: &AnyObject) -> Retained<NSSet<NSString>> {
                let channel = current_channel();
                let names: Vec<Retained<NSString>> = allowed_channels(channel)
                    .iter()
                    .map(|name| NSString::from_str(name))
                    .collect();
                NSSet::from_retained_slice(&names)
            }

            #[unsafe(method_id(feedURLStringForUpdater:))]
            fn feed_override(&self, _updater: &AnyObject) -> Option<Retained<NSString>> {
                super::Updater::feed_override().map(|feed| NSString::from_str(&feed))
            }

            #[unsafe(method(updater:didFindValidUpdate:))]
            fn found(&self, _updater: &AnyObject, item: &AnyObject) {
                if !super::on_channel(item_channel(item).as_deref(), current_channel()) {
                    return;
                }
                let shown: Option<Retained<NSString>> = unsafe { msg_send![item, displayVersionString] };
                let version = shown.map(|v| display_version(&v.to_string())).unwrap_or_default();
                note_later(SwitchEvent::Found(version));
            }

            #[unsafe(method(updaterDidNotFindUpdate:error:))]
            fn not_found(&self, _updater: &AnyObject, error: &NSError) {
                if pending_update().is_some_and(|pending| !pending.downloaded) {
                    set_pending(None);
                }
                let reason_key = NSString::from_str("SPUNoUpdateFoundReason");
                let info = error.userInfo();
                let reason: Option<Retained<AnyObject>> = info.objectForKey(&reason_key);
                let code: i32 = reason
                    .map(|number| unsafe { msg_send![&*number, intValue] })
                    .unwrap_or(0);
                note_later(SwitchEvent::NotFound { newer_than_latest: code == 2 });
            }

            #[unsafe(method(updater:willInstallUpdateOnQuit:immediateInstallationBlock:))]
            fn install_on_quit(
                &self,
                _updater: &AnyObject,
                item: &AnyObject,
                _install: &block2::Block<dyn Fn()>,
            ) -> Bool {
                let build = item_build(item);
                crate::update_prewarm::start(&build);
                super::on_staged(&build, &item_version(item), item_channel(item).as_deref());
                Bool::NO
            }

            #[unsafe(method(updater:didFinishUpdateCycleForUpdateCheck:error:))]
            fn finished(&self, _updater: &AnyObject, _check: isize, error: Option<&NSError>) {
                let failed = error.is_some_and(|error| {
                    !(error.domain().to_string() == "SUSparkleErrorDomain" && error.code() == 1001)
                });
                note_later(SwitchEvent::Finished { failed });
                super::settle_now();
            }
        }
    );

    struct SendChoiceReply(block2::RcBlock<dyn Fn(isize)>);

    unsafe impl Send for SendChoiceReply {}

    impl SendChoiceReply {
        fn call(&self, choice: isize) {
            self.0.call((choice,));
        }

        fn skip_keeping_skips(&self) {
            skip_keeping_skips(&self.0);
        }

        fn answer_install(&self, outcome: crate::update_prewarm::InstallOutcome) {
            match outcome {
                crate::update_prewarm::InstallOutcome::Proceed => self.call(CHOICE_INSTALL),
                crate::update_prewarm::InstallOutcome::Reject => self.skip_keeping_skips(),
            }
        }
    }

    type PendingInstall =
        std::sync::Arc<parking_lot::Mutex<Option<crate::update_prewarm::InstallHold>>>;

    fn replace_pending_install(
        slot: &PendingInstall,
        next: Option<crate::update_prewarm::InstallHold>,
    ) {
        if let Some(previous) = std::mem::replace(&mut *slot.lock(), next) {
            previous.cancel();
        }
    }

    pub struct DriverIvars {
        standard: Retained<AnyObject>,
        shown_build: std::cell::RefCell<Option<String>>,
        pending_install: PendingInstall,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "ArdiaGpuiUserDriver"]
        #[ivars = DriverIvars]
        struct QuietDriver;

        impl QuietDriver {
            #[unsafe(method(respondsToSelector:))]
            fn responds(&self, selector: Sel) -> Bool {
                let own: Bool = unsafe { msg_send![super(self), respondsToSelector: selector] };
                let standard: Bool =
                    unsafe { msg_send![&*self.ivars().standard, respondsToSelector: selector] };
                Bool::new(own.as_bool() || standard.as_bool())
            }

            #[unsafe(method_id(forwardingTargetForSelector:))]
            fn forward(&self, selector: Sel) -> Option<Retained<AnyObject>> {
                let standard: Bool =
                    unsafe { msg_send![&*self.ivars().standard, respondsToSelector: selector] };
                standard.as_bool().then(|| self.ivars().standard.clone())
            }

            #[unsafe(method(showUpdateFoundWithAppcastItem:state:reply:))]
            fn found(&self, item: &AnyObject, state: &AnyObject, reply: &block2::Block<dyn Fn(isize)>) {
                let stage: isize = unsafe { msg_send![state, stage] };
                let user: Bool = unsafe { msg_send![state, userInitiated] };
                let channel = item_channel(item);
                let build = item_build(item);
                *self.ivars().shown_build.borrow_mut() = Some(build.clone());
                if stage != STAGE_INSTALLING
                    && !super::on_channel(channel.as_deref(), current_channel())
                {
                    if user.as_bool() {
                        note_later(SwitchEvent::Switched(current_channel()));
                    }
                    replace_pending_install(&self.ivars().pending_install, None);
                    crate::update_prewarm::reject();
                    return skip_keeping_skips(reply);
                }
                if stage == STAGE_INSTALLING {
                    match answer_for_staged(&build, &item_version(item), channel.as_deref(), user.as_bool()) {
                        StagedAnswer::Skip => {
                            replace_pending_install(&self.ivars().pending_install, None);
                            crate::update_prewarm::reject();
                            return skip_keeping_skips(reply);
                        }
                        StagedAnswer::Install => {
                            let reply = SendChoiceReply(reply.copy());
                            let hold =
                                crate::update_prewarm::before_install(&build, move |outcome| {
                                    reply.answer_install(outcome);
                                });
                            replace_pending_install(&self.ivars().pending_install, Some(hold));
                            return;
                        }
                        StagedAnswer::Keep => {
                            crate::update_prewarm::warm(&build);
                            return reply.call((CHOICE_DISMISS,));
                        }
                        StagedAnswer::Ask => {
                            crate::update_prewarm::warm(&build);
                        }
                    }
                } else if !user.as_bool() {
                    if pending_update().is_none_or(|pending| !pending.downloaded) {
                        set_pending(Some(PendingUpdate {
                            version: item_version(item),
                            downloaded: false,
                        }));
                    }
                    return reply.call((CHOICE_DISMISS,));
                }
                let installing_build = (stage == STAGE_INSTALLING).then_some(build);
                let pending_install = std::sync::Arc::clone(&self.ivars().pending_install);
                let reply = reply.copy();
                let carried = crate::counted::carried();
                let watched = block2::RcBlock::new(move |choice: isize| {
                    let _counting = carried.enter();
                    if choice == CHOICE_SKIP {
                        replace_pending_install(&pending_install, None);
                        crate::update_prewarm::reject();
                        let build = installing_build.clone();
                        later(std::time::Duration::ZERO, move || {
                            super::staged_skipped_by_user(build)
                        });
                        reply.call((choice,));
                        return;
                    }
                    if choice == CHOICE_INSTALL
                        && let Some(build) = installing_build.as_deref()
                    {
                        let reply = SendChoiceReply(reply.clone());
                        let hold = crate::update_prewarm::before_install(build, move |outcome| {
                            reply.answer_install(outcome);
                        });
                        replace_pending_install(&pending_install, Some(hold));
                        return;
                    }
                    reply.call((choice,));
                });
                let _: () = unsafe {
                    msg_send![&*self.ivars().standard, showUpdateFoundWithAppcastItem: item, state: state, reply: &*watched]
                };
            }

            #[unsafe(method(showReadyToInstallAndRelaunch:))]
            fn ready_to_install(&self, reply: &block2::Block<dyn Fn(isize)>) {
                let build = self
                    .ivars()
                    .shown_build
                    .borrow()
                    .clone()
                    .or_else(|| super::staged().map(|staged| staged.build));
                if let Some(build) = build.as_deref() {
                    crate::update_prewarm::warm(build);
                }
                let pending_install = std::sync::Arc::clone(&self.ivars().pending_install);
                let reply = reply.copy();
                let carried = crate::counted::carried();
                let watched = block2::RcBlock::new(move |choice: isize| {
                    let _counting = carried.enter();
                    if choice == CHOICE_INSTALL
                        && let Some(build) = build.as_deref()
                    {
                        let reply = SendChoiceReply(reply.clone());
                        let hold = crate::update_prewarm::before_install(build, move |outcome| {
                            reply.answer_install(outcome);
                        });
                        replace_pending_install(&pending_install, Some(hold));
                        return;
                    }
                    if choice == CHOICE_SKIP {
                        replace_pending_install(&pending_install, None);
                        crate::update_prewarm::reject();
                    }
                    reply.call((choice,));
                });
                let _: () = unsafe {
                    msg_send![&*self.ivars().standard, showReadyToInstallAndRelaunch: &*watched]
                };
            }

            #[unsafe(method(dismissUpdateInstallation))]
            fn dismiss_installation(&self) {
                replace_pending_install(&self.ivars().pending_install, None);
                *self.ivars().shown_build.borrow_mut() = None;
                let _: () = unsafe { msg_send![&*self.ivars().standard, dismissUpdateInstallation] };
            }
        }
    );

    impl QuietDriver {
        fn new(standard: Retained<AnyObject>) -> Retained<QuietDriver> {
            let this = QuietDriver::alloc().set_ivars(DriverIvars {
                standard,
                shown_build: std::cell::RefCell::new(None),
                pending_install: std::sync::Arc::new(parking_lot::Mutex::new(None)),
            });
            unsafe { msg_send![super(this), init] }
        }
    }

    pub struct Sparkle {
        updater: Retained<AnyObject>,
        _standard: Retained<AnyObject>,
        _driver: Retained<QuietDriver>,
        _delegate: Retained<UpdaterDelegate>,
    }

    impl Sparkle {
        pub fn start() -> Option<Sparkle> {
            let bundle: Option<Retained<AnyObject>> =
                unsafe { msg_send![class!(NSBundle), mainBundle] };
            let bundle = bundle?;
            let frameworks: Option<Retained<NSString>> =
                unsafe { msg_send![&*bundle, privateFrameworksPath] };
            let path = NSString::from_str(&format!("{}/Sparkle.framework", frameworks?));
            let sparkle: Option<Retained<AnyObject>> =
                unsafe { msg_send![class!(NSBundle), bundleWithPath: &*path] };
            let sparkle = sparkle?;
            let loaded: Bool = unsafe { msg_send![&*sparkle, load] };
            if !loaded.as_bool() {
                return None;
            }
            let standard_class = AnyClass::get(c"SPUStandardUserDriver")?;
            let updater_class = AnyClass::get(c"SPUUpdater")?;
            let delegate: Retained<UpdaterDelegate> =
                unsafe { msg_send![UpdaterDelegate::alloc(), init] };
            let standard: Option<Retained<AnyObject>> = unsafe {
                let made: *mut AnyObject = msg_send![standard_class, alloc];
                Retained::from_raw(
                    msg_send![made, initWithHostBundle: &*bundle, delegate: &*delegate],
                )
            };
            let standard = standard?;
            let driver = QuietDriver::new(standard.clone());
            if let Some(protocol) = objc2::runtime::AnyProtocol::get(c"SPUUserDriver") {
                let class: *const AnyClass = <QuietDriver as objc2::ClassType>::class();
                unsafe { objc2::ffi::class_addProtocol(class.cast_mut(), protocol) };
            }
            let updater: Option<Retained<AnyObject>> = unsafe {
                let made: *mut AnyObject = msg_send![updater_class, alloc];
                Retained::from_raw(msg_send![
                    made,
                    initWithHostBundle: &*bundle,
                    applicationBundle: &*bundle,
                    userDriver: &*driver,
                    delegate: &*delegate
                ])
            };
            let updater = updater?;
            let mut error: *mut NSError = std::ptr::null_mut();
            let started: Bool = unsafe { msg_send![&*updater, startUpdater: &mut error] };
            if !started.as_bool() {
                let reason = unsafe { error.as_ref() }
                    .map(|error| error.localizedDescription().to_string())
                    .unwrap_or_default();
                log::warn!("[updater] Sparkle didn't start: {reason}");
                return None;
            }
            Some(Sparkle {
                updater,
                _standard: standard,
                _driver: driver,
                _delegate: delegate,
            })
        }

        pub fn automatic_checks(&self) -> bool {
            let on: Bool = unsafe { msg_send![&*self.updater, automaticallyChecksForUpdates] };
            on.as_bool()
        }

        pub fn automatic_downloads(&self) -> bool {
            let on: Bool = unsafe { msg_send![&*self.updater, automaticallyDownloadsUpdates] };
            on.as_bool()
        }

        pub fn set_automatic(&self, on: bool) {
            unsafe {
                let _: () =
                    msg_send![&*self.updater, setAutomaticallyChecksForUpdates: Bool::new(on)];
                let _: () =
                    msg_send![&*self.updater, setAutomaticallyDownloadsUpdates: Bool::new(on)];
            }
        }

        pub fn can_check(&self) -> bool {
            let on: Bool = unsafe { msg_send![&*self.updater, canCheckForUpdates] };
            on.as_bool()
        }

        pub fn session_in_progress(&self) -> bool {
            let on: Bool = unsafe { msg_send![&*self.updater, sessionInProgress] };
            on.as_bool()
        }

        pub fn last_check_ms(&self) -> Option<f64> {
            let date: Option<Retained<AnyObject>> =
                unsafe { msg_send![&*self.updater, lastUpdateCheckDate] };
            let seconds: f64 = unsafe { msg_send![&*date?, timeIntervalSince1970] };
            Some(seconds * 1000.0)
        }

        pub fn check(&self) {
            let _: () = unsafe { msg_send![&*self.updater, checkForUpdates] };
        }

        pub fn check_in_background(&self) {
            let _: () = unsafe { msg_send![&*self.updater, checkForUpdatesInBackground] };
        }

        pub fn feed_url(&self) -> Option<String> {
            let url: Option<Retained<AnyObject>> = unsafe { msg_send![&*self.updater, feedURL] };
            let text: Option<Retained<NSString>> = unsafe { msg_send![&*url?, absoluteString] };
            text.map(|text| text.to_string())
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    pub fn info_string(_key: &str) -> Option<String> {
        None
    }
    pub fn default_string(_key: &str) -> Option<String> {
        None
    }
    pub fn set_default_string(_key: &str, _value: &str) {}
    pub fn default_bool(_key: &str) -> bool {
        false
    }
    pub fn set_default_bool(_key: &str, _on: bool) {}
    pub fn show_not_set_up() {}
    pub fn retry_after(_after: std::time::Duration) {}
    pub fn later(_after: std::time::Duration, _job: impl FnOnce() + Send + 'static) {}
    pub fn now_secs() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs() as i64)
    }
    pub fn read_feed(
        build: String,
        channel: super::UpdateChannel,
        generation: u64,
        _feed: String,
        _allowed: Vec<String>,
    ) {
        super::staged_checked(build, channel, generation, Ok(None))
    }
    pub fn set_default_integer(_key: &str, _value: i64) {}

    pub struct Sparkle;

    impl Sparkle {
        pub fn start() -> Option<Sparkle> {
            None
        }
        pub fn automatic_checks(&self) -> bool {
            false
        }
        pub fn automatic_downloads(&self) -> bool {
            false
        }
        pub fn set_automatic(&self, _on: bool) {}
        pub fn can_check(&self) -> bool {
            true
        }
        pub fn session_in_progress(&self) -> bool {
            false
        }
        pub fn last_check_ms(&self) -> Option<f64> {
            None
        }
        pub fn check(&self) {}
        pub fn check_in_background(&self) {}
        pub fn feed_url(&self) -> Option<String> {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_waiting_switch_starts_once_sparkle_is_idle_even_without_a_finished_cycle() {
        let mut switch = SwitchCheck::default();
        switch.handle(SwitchEvent::Switched(UpdateChannel::Nightly));
        assert!(!switch.starts_now(true), "Sparkle is still busy");
        assert!(switch.waiting());
        assert!(
            switch.starts_now(false),
            "idle with no didFinishUpdateCycle: the switch goes ahead"
        );
        switch.handle(SwitchEvent::Started);
        assert!(
            !switch.starts_now(false),
            "a running switch check isn't started twice"
        );
    }

    #[test]
    fn a_switch_made_while_sparkle_was_busy_checks_once_that_check_ends() {
        let mut switch = SwitchCheck::default();
        switch.handle(SwitchEvent::Switched(UpdateChannel::Nightly));
        assert!(switch.pending());
        assert!(!switch.take_resume());
        switch.handle(SwitchEvent::ManualCheck);
        assert!(switch.user_asked());
        switch.handle(SwitchEvent::Finished { failed: false });
        assert!(switch.take_resume());
        assert!(!switch.take_resume());
        switch.handle(SwitchEvent::Started);
        switch.handle(SwitchEvent::NotFound {
            newer_than_latest: false,
        });
        switch.handle(SwitchEvent::Finished { failed: false });
        assert!(!switch.pending());
        assert_eq!(
            switch.report().map(|r| r.phase),
            Some(SwitchPhase::UpToDate)
        );
        switch.handle(SwitchEvent::ManualCheck);
        assert!(!switch.pending());
    }

    fn settle(
        switch: &mut SwitchCheck,
        retry: &mut SwitchRetry,
        busy: bool,
        stopped: bool,
    ) -> (bool, Option<Duration>) {
        let step = switch.step(busy);
        (step == SwitchStep::Start, retry.next(step, stopped))
    }

    #[test]
    fn a_switch_left_waiting_with_no_updater_call_after_it_starts_from_its_own_retries() {
        let mut switch = SwitchCheck::default();
        let mut retry = SwitchRetry::default();
        switch.handle(SwitchEvent::Switched(UpdateChannel::Nightly));
        switch.handle(SwitchEvent::Finished { failed: false });
        assert_eq!(
            settle(&mut switch, &mut retry, true, false),
            (false, Some(SWITCH_RETRY_EVERY)),
            "Sparkle still reads busy in its own didFinishUpdateCycle callback: a retry is scheduled"
        );
        assert_eq!(
            settle(&mut switch, &mut retry, true, false),
            (false, None),
            "a later settle doesn't stack a second timer"
        );
        let mut fired = 0;
        let started = loop {
            retry.fired();
            fired += 1;
            match settle(&mut switch, &mut retry, fired < 3, false) {
                (true, _) => break true,
                (false, Some(_)) => continue,
                (false, None) => break false,
            }
        };
        assert!(started, "the retries start the switch once Sparkle is idle");
        assert_eq!(fired, 3);
        switch.handle(SwitchEvent::Started);
        retry.fired();
        assert_eq!(settle(&mut switch, &mut retry, false, false), (false, None));
    }

    #[test]
    fn a_manual_check_during_a_waiting_switch_doesnt_queue_a_second_timer() {
        let mut switch = SwitchCheck::default();
        let mut retry = SwitchRetry::default();
        switch.handle(SwitchEvent::Switched(UpdateChannel::Nightly));
        assert!(settle(&mut switch, &mut retry, true, false).1.is_some());
        switch.handle(SwitchEvent::ManualCheck);
        switch.handle(SwitchEvent::Switched(UpdateChannel::Stable));
        assert_eq!(
            settle(&mut switch, &mut retry, true, false),
            (false, None),
            "the switch state was reset, the timer already queued still stands for it"
        );
        retry.fired();
        assert!(settle(&mut switch, &mut retry, true, false).1.is_some());
    }

    #[test]
    fn no_retry_is_queued_once_shutdown_starts() {
        let mut switch = SwitchCheck::default();
        let mut retry = SwitchRetry::default();
        switch.handle(SwitchEvent::Switched(UpdateChannel::Nightly));
        assert_eq!(settle(&mut switch, &mut retry, true, true), (false, None));
    }

    #[test]
    fn the_switch_retries_stop_at_their_limit() {
        let mut switch = SwitchCheck::default();
        let mut retry = SwitchRetry::default();
        switch.handle(SwitchEvent::Switched(UpdateChannel::Stable));
        let mut scheduled = 0;
        for _ in 0..SWITCH_RETRY_LIMIT + 50 {
            if settle(&mut switch, &mut retry, true, false).1.is_some() {
                scheduled += 1;
            }
            retry.fired();
        }
        assert_eq!(scheduled, SWITCH_RETRY_LIMIT);
        assert!(retry.gave_up());
        assert!(
            switch.waiting(),
            "it still starts on the next update action"
        );
        assert_eq!(switch.step(false), SwitchStep::Start);
    }

    #[test]
    fn a_finished_check_with_no_switch_waiting_resumes_nothing() {
        let mut switch = SwitchCheck::default();
        switch.handle(SwitchEvent::Finished { failed: false });
        assert!(!switch.take_resume());
        switch.handle(SwitchEvent::Switched(UpdateChannel::Stable));
        switch.handle(SwitchEvent::Started);
        switch.handle(SwitchEvent::Finished { failed: true });
        assert!(!switch.take_resume());
        assert_eq!(switch.report().map(|r| r.phase), Some(SwitchPhase::Failed));
    }

    #[test]
    fn switch_check_follows_the_old_state_machine() {
        let mut check = SwitchCheck::default();
        assert_eq!(check.report(), None);
        check.handle(SwitchEvent::Started);
        assert_eq!(check.report(), None);
        check.handle(SwitchEvent::Switched(UpdateChannel::Nightly));
        assert_eq!(check.report().map(|r| r.phase), Some(SwitchPhase::Waiting));
        assert!(check.pending());
        check.handle(SwitchEvent::Found("1".into()));
        assert_eq!(check.report().map(|r| r.phase), Some(SwitchPhase::Waiting));
        check.handle(SwitchEvent::Started);
        check.handle(SwitchEvent::ManualCheck);
        assert!(check.user_asked());
        assert_eq!(check.report().map(|r| r.phase), Some(SwitchPhase::Checking));
        check.handle(SwitchEvent::Found("0.3 Nightly 2".into()));
        let report = check.report().expect("report");
        assert_eq!(report.phase, SwitchPhase::Found);
        assert_eq!(report.channel, UpdateChannel::Nightly);
        assert_eq!(report.version.as_deref(), Some("0.3 Nightly 2"));
        check.handle(SwitchEvent::Finished { failed: true });
        assert_eq!(check.report().map(|r| r.phase), Some(SwitchPhase::Found));
        check.handle(SwitchEvent::ManualCheck);
        assert_eq!(check.report(), None);
    }

    #[test]
    fn switch_check_reports_newer_than_latest_and_failures() {
        let mut check = SwitchCheck::default();
        check.handle(SwitchEvent::Switched(UpdateChannel::Stable));
        check.handle(SwitchEvent::Started);
        check.handle(SwitchEvent::NotFound {
            newer_than_latest: true,
        });
        assert_eq!(
            check.report().map(|r| r.phase),
            Some(SwitchPhase::NewerThanLatest)
        );
        let mut failing = SwitchCheck::default();
        failing.handle(SwitchEvent::Switched(UpdateChannel::Stable));
        failing.handle(SwitchEvent::Started);
        failing.handle(SwitchEvent::Finished { failed: true });
        assert_eq!(failing.report().map(|r| r.phase), Some(SwitchPhase::Failed));
        let mut quiet = SwitchCheck::default();
        quiet.handle(SwitchEvent::Switched(UpdateChannel::Stable));
        quiet.handle(SwitchEvent::Started);
        quiet.handle(SwitchEvent::Finished { failed: false });
        assert_eq!(quiet.report(), None);
    }

    #[test]
    fn a_staged_update_is_kept_dropped_or_installed_only_as_asked() {
        let drop = ("142".to_owned(), StagedAction::Drop);
        let install = ("142".to_owned(), StagedAction::Install);
        assert_eq!(
            staged_answer(Some(&drop), "142", true, false),
            StagedAnswer::Skip
        );
        assert_eq!(
            staged_answer(Some(&install), "142", true, false),
            StagedAnswer::Install
        );
        assert_eq!(
            staged_answer(Some(&drop), "143", true, false),
            StagedAnswer::Keep
        );
        assert_eq!(staged_answer(None, "142", true, false), StagedAnswer::Keep);
        assert_eq!(staged_answer(None, "142", true, true), StagedAnswer::Ask);
        assert_eq!(
            staged_answer(Some(&install), "142", false, true),
            StagedAnswer::Skip,
            "a build off this copy's channel is dropped even when asked to install"
        );
        assert!(on_channel(None, UpdateChannel::Stable));
        assert!(on_channel(Some("nightly"), UpdateChannel::Nightly));
        assert!(!on_channel(Some("nightly"), UpdateChannel::Stable));
    }

    fn reset() {
        STAGED.with(|slot| *slot.borrow_mut() = None);
        STAGED_ACTION.with(|slot| *slot.borrow_mut() = None);
        DROPPED_FOR.with(|slot| *slot.borrow_mut() = None);
        READING.with(|slot| *slot.borrow_mut() = None);
        INSTALLING.with(|slot| *slot.borrow_mut() = None);
        FOLLOW_UP.with(|slot| slot.set(false));
        ANSWERING.with(|slot| *slot.borrow_mut() = None);
        DROP_FAILURES.with(|failures| failures.set(0));
        HURRY_UNTIL.with(|until| until.set(None));
        clear_skip_sent(None);
        CHANNEL.with(|slot| slot.set(UpdateChannel::Nightly));
        set_pending(None);
    }

    fn stage(build: &str, shown: &str, channel: Option<&str>) {
        STAGED.with(|staged| {
            *staged.borrow_mut() = Some(Staged {
                build: build.into(),
                shown: shown.into(),
                channel: channel.map(str::to_owned),
            })
        });
    }

    const NIGHTLY: UpdateChannel = UpdateChannel::Nightly;

    fn read(build: &str, channel: UpdateChannel, outcome: Result<Option<String>, ()>) {
        let generation = begin_read(build, channel).expect("no read in flight");
        staged_checked(build.into(), channel, generation, outcome);
    }

    #[test]
    fn a_stale_download_is_dropped_through_the_updater_and_the_newer_one_shown() {
        reset();
        stage("142", "0.2.50 Nightly 1", Some("nightly"));
        read("142", NIGHTLY, Ok(Some("143".into())));
        assert_eq!(
            pending_update(),
            None,
            "the stale build never lights the button"
        );
        assert!(staged_action_waiting());
        assert_eq!(
            answer_for_staged("142", "0.2.50 Nightly 1", Some("nightly"), false),
            StagedAnswer::Skip
        );
        assert_eq!(staged(), None);
        assert!(FOLLOW_UP.with(|follow| follow.replace(false)));
        assert!(!staged_action_waiting());
        stage("143", "0.2.50 Nightly 2", Some("nightly"));
        read("143", NIGHTLY, Ok(Some("143".into())));
        assert_eq!(
            pending_update(),
            Some(PendingUpdate {
                version: "0.2.50 Nightly 2".into(),
                downloaded: true
            })
        );
        reset();
    }

    #[test]
    fn a_second_read_of_a_build_being_dropped_never_brings_its_button_back() {
        reset();
        stage("142", "0.2.50 Nightly 1", Some("nightly"));
        read("142", NIGHTLY, Ok(Some("143".into())));
        read("142", NIGHTLY, Ok(Some("143".into())));
        assert_eq!(pending_update(), None);
        assert!(staged_action_waiting());
        on_staged("142", "0.2.50 Nightly 1", Some("nightly"));
        assert_eq!(pending_update(), None);
        assert!(READING.with(|reading| reading.borrow().is_none()));
        reset();
    }

    #[test]
    fn an_older_read_finishing_after_a_newer_one_started_changes_nothing() {
        reset();
        stage("142", "0.2.50 Nightly 1", Some("nightly"));
        let first = begin_read("142", NIGHTLY).expect("first read");
        assert_eq!(
            begin_read("142", NIGHTLY),
            None,
            "the same read isn't started twice"
        );
        READING.with(|slot| *slot.borrow_mut() = None);
        let second = begin_read("142", NIGHTLY).expect("second read");
        staged_checked("142".into(), NIGHTLY, first, Ok(Some("143".into())));
        assert!(!staged_action_waiting(), "the outdated result is ignored");
        staged_checked("142".into(), NIGHTLY, second, Ok(Some("142".into())));
        assert!(pending_update().is_some());
        reset();
    }

    #[test]
    fn the_same_old_build_coming_back_for_that_release_is_kept_not_dropped_again() {
        reset();
        stage("142", "0.2.50 Nightly 1", Some("nightly"));
        read("142", NIGHTLY, Ok(Some("143".into())));
        assert_eq!(
            answer_for_staged("142", "x", Some("nightly"), false),
            StagedAnswer::Skip
        );
        stage("142", "0.2.50 Nightly 1", Some("nightly"));
        read("142", NIGHTLY, Ok(Some("143".into())));
        assert!(!staged_action_waiting());
        assert!(pending_update().is_some());
        reset();
    }

    #[test]
    fn a_nightly_left_staged_after_switching_to_stable_is_dropped() {
        reset();
        CHANNEL.with(|slot| slot.set(UpdateChannel::Stable));
        stage("142", "0.2.50 Nightly 1", Some("nightly"));
        read("142", UpdateChannel::Stable, Ok(Some("140".into())));
        assert_eq!(pending_update(), None);
        assert!(staged_action_waiting());
        reset();
    }

    #[test]
    fn a_read_for_the_old_channel_is_redone_for_the_new_one() {
        reset();
        stage("142", "0.2.50 Nightly 1", Some("nightly"));
        CHANNEL.with(|slot| slot.set(UpdateChannel::Stable));
        read("142", NIGHTLY, Ok(Some("142".into())));
        assert_eq!(
            pending_update(),
            None,
            "a nightly verdict doesn't light the button on stable"
        );
        reset();
    }

    #[test]
    fn an_unreadable_feed_shows_the_download_it_has_and_counts_a_failure() {
        reset();
        stage("150", "0.2.52", None);
        read("150", NIGHTLY, Err(()));
        assert_eq!(pending_update().map(|p| p.version), Some("0.2.52".into()));
        read("999", NIGHTLY, Ok(Some("1000".into())));
        assert!(
            !staged_action_waiting(),
            "a verdict for another build changes nothing"
        );
        reset();
    }

    #[test]
    fn a_vanished_installer_clears_only_its_own_build() {
        reset();
        let mut updater = Updater::new(true, true);
        STAGED_ACTION.with(|slot| *slot.borrow_mut() = Some(("142".into(), StagedAction::Drop)));
        ANSWERING.with(|slot| *slot.borrow_mut() = Some(("142".into(), StagedAction::Drop)));
        stage("143", "0.2.50 Nightly 2", Some("nightly"));
        set_pending(Some(PendingUpdate {
            version: "0.2.50 Nightly 2".into(),
            downloaded: true,
        }));
        updater.cycle_finished(false);
        assert_eq!(staged().map(|s| s.build), Some("143".into()));
        assert!(pending_update().is_some());
        assert!(!staged_action_waiting());
        assert!(updater.force_next);
        reset();
    }

    #[test]
    fn a_failed_install_forgets_its_build_and_button() {
        reset();
        let mut updater = Updater::new(true, true);
        stage("142", "0.2.50 Nightly 1", Some("nightly"));
        set_pending(Some(PendingUpdate {
            version: "0.2.50 Nightly 1".into(),
            downloaded: true,
        }));
        INSTALLING.with(|slot| *slot.borrow_mut() = Some("142".into()));
        updater.cycle_finished(true);
        assert_eq!(staged(), None);
        assert_eq!(pending_update(), None);
        reset();
    }

    #[test]
    fn the_button_counts_as_shown_once_per_new_version() {
        let ready = |version: &str| PendingUpdate {
            version: version.into(),
            downloaded: true,
        };
        let found = PendingUpdate {
            downloaded: false,
            ..ready("0.2.51")
        };
        assert!(newly_shown(None, Some(&found)));
        assert!(!newly_shown(Some("0.2.51"), Some(&ready("0.2.51"))));
        assert!(
            !newly_shown(Some("0.2.51"), Some(&found)),
            "a relaunch or a cleared and relit button doesn't count the same version again"
        );
        assert!(newly_shown(Some("0.2.51"), Some(&ready("0.2.52"))));
        assert!(!newly_shown(Some("0.2.51"), None));
        assert!(!newly_shown(None, None));
    }

    #[test]
    fn display_versions_read_like_the_old_about_box() {
        assert_eq!(display_version("0.2.49-nightly.1"), "0.2.49 Nightly 1");
        assert_eq!(display_version("0.2.49"), "0.2.49");
        assert_eq!(display_version("0.2.49-nightly."), "0.2.49-nightly.");
        assert_eq!(display_version("0.2.49-nightly.x"), "0.2.49-nightly.x");
    }

    #[test]
    fn feeds_need_a_web_url_and_a_key() {
        assert!(feed_configured("https://ardia.dev/appcast.xml", "key"));
        assert!(feed_configured(" http://x/appcast.xml ", "key"));
        assert!(!feed_configured("https://ardia.dev/appcast.xml", " "));
        assert!(!feed_configured("file:///appcast.xml", "key"));
        assert!(!feed_configured("", "key"));
        assert_eq!(allowed_channels(UpdateChannel::Nightly), &["nightly"]);
        assert!(allowed_channels(UpdateChannel::Stable).is_empty());
        assert_eq!(channel_named("nightly"), Some(UpdateChannel::Nightly));
        assert_eq!(channel_name(UpdateChannel::Stable), "stable");
    }

    #[test]
    fn a_failed_drop_cycle_keeps_the_rejected_update_outstanding() {
        reset();
        let mut updater = Updater::new(true, true);
        reject_staged_for_test("142");
        ANSWERING.with(|slot| *slot.borrow_mut() = Some(("142".into(), StagedAction::Drop)));
        updater.cycle_finished(true);
        assert!(
            rejected_update_outstanding(),
            "a failed Sparkle cycle before Skip keeps the rejected update held"
        );
        assert!(staged_action_waiting());
        for _ in 0..8 {
            ANSWERING.with(|slot| *slot.borrow_mut() = Some(("142".into(), StagedAction::Drop)));
            updater.cycle_finished(true);
        }
        let backoff_generation = TICK_GENERATION.with(|g| g.get());
        assert!(DROP_FAILURES.with(|f| f.get()) >= 8);
        hurry_drop_for_quit();
        assert_eq!(DROP_FAILURES.with(|f| f.get()), 0);
        assert!(
            TICK_GENERATION.with(|g| g.get()) > backoff_generation,
            "starting a quit hold brings a backed-off Drop retry forward"
        );
        reset();
    }

    #[test]
    fn a_user_skip_keeps_quitting_held_until_the_staged_copy_is_gone() {
        reset();
        let caches = tempfile::tempdir().unwrap();
        let copy = caches.path().join("abc").join("Ardia.app");
        std::fs::create_dir_all(copy.join("Contents")).unwrap();
        std::fs::write(
            copy.join("Contents/Info.plist"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <plist version=\"1.0\"><dict>\
             <key>CFBundleVersion</key><string>142</string>\
             </dict></plist>",
        )
        .unwrap();
        staged_copies::under_for_test(caches.path().to_path_buf());
        staged_skipped_by_user(Some("142".into()));
        wait_for_skip_probe_for_test();
        assert!(
            rejected_update_outstanding(),
            "skipping in Sparkle's window still waits until the staged copy is removed, even when STAGED was empty"
        );
        std::fs::remove_dir_all(caches.path().join("abc")).unwrap();
        recheck_skip_probe_for_test();
        assert!(!rejected_update_outstanding());
        reset();
    }
}
