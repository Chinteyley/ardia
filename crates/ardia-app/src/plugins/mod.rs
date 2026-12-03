#[cfg(unix)]
pub mod after_update;
#[cfg(not(unix))]
#[path = "after_update_unsupported.rs"]
pub mod after_update;
#[cfg(unix)]
pub mod beneath;
#[cfg(not(unix))]
#[path = "beneath_unsupported.rs"]
pub mod beneath;
pub mod consent;
pub mod defaults;
pub mod fetch;
pub mod folders;
pub mod legacy_install;
pub mod manifest;
pub mod official;
pub mod official_update;
pub mod page_view;
pub mod process;
pub mod programs;
pub mod records;
pub mod secrets;
pub mod service;
pub mod workspace;

use std::path::Path;
use std::sync::{Arc, Weak};

use ardia_state::windows::{Toast, ToastKind, WindowKind};
use ardia_state::{Action, NewTab, TabId, WindowId};
use ardia_ui::UiHost;
use ardia_ui::host_data::HostTopics;
use ardia_ui::plugins::model::HostAction;

use crate::coordinator::AppCoordinator;

const PAGE_EVALUATE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3);

pub use folders::PluginFolders;
pub use service::{PluginEnv, PluginService};

pub struct CoordinatorEnv {
    coordinator: Weak<AppCoordinator>,
    watching: parking_lot::Mutex<Vec<ardia_state::Subscription>>,
}

impl CoordinatorEnv {
    pub fn new(coordinator: Weak<AppCoordinator>) -> Self {
        CoordinatorEnv {
            coordinator,
            watching: parking_lot::Mutex::new(Vec::new()),
        }
    }

    fn with<T>(&self, use_it: impl FnOnce(&AppCoordinator) -> T) -> Option<T> {
        self.coordinator.upgrade().map(|c| use_it(&c))
    }
}

pub fn eligible(state: &ardia_state::BrowserState, window: &WindowId) -> bool {
    state.window(window.as_str()).is_some_and(|w| {
        matches!(w.kind, WindowKind::Main | WindowKind::LittleArdia) && !w.profile_id.is_incognito()
    })
}

impl PluginEnv for CoordinatorEnv {
    fn notify(&self) {
        self.with(|c| {
            c.signal.emit(HostTopics::PLUGINS);
            crate::config_theme::plugins_changed(c);
        });
    }

    fn discovery_finished(&self) {
        self.with(|c| {
            c.signal.emit(HostTopics::PLUGINS);
            crate::config_theme::plugins_changed(c);
            c.mark_dirty();
        });
    }

    fn window_eligible(&self, window: &WindowId) -> bool {
        self.with(|c| eligible(&c.store().snapshot(), window))
            .unwrap_or(false)
    }

    fn focused_window(&self) -> Option<WindowId> {
        self.with(|c| {
            let state = c.store().snapshot();
            state
                .focus_order
                .iter()
                .find(|w| eligible(&state, w))
                .cloned()
                .or_else(|| {
                    state
                        .window_order
                        .iter()
                        .find(|w| eligible(&state, w))
                        .cloned()
                })
        })
        .flatten()
    }

    fn open_url(&self, window: &WindowId, url: &str, activate: bool) -> Option<TabId> {
        self.open_url_after(window, url, activate, None)
    }

    fn open_url_after(
        &self,
        window: &WindowId,
        url: &str,
        activate: bool,
        after: Option<&TabId>,
    ) -> Option<TabId> {
        self.with(|c| {
            c.store()
                .dispatch(Action::NewTab {
                    window: window.clone(),
                    tab: NewTab {
                        url: Some(url.to_owned()),
                        background: !activate,
                        after: after.cloned(),
                        ..NewTab::default()
                    },
                })
                .ok()
                .and_then(|outcome| outcome.tab)
        })
        .flatten()
    }

    fn toast(&self, window: &WindowId, title: &str, message: Option<&str>) {
        self.toast_with_icon(window, title, message, None);
    }

    fn toast_with_icon(
        &self,
        window: &WindowId,
        title: &str,
        message: Option<&str>,
        icon: Option<&str>,
    ) {
        let now = ardia_state::store::now_ms();
        let icon = icon.map(str::to_owned);
        let text = match message {
            Some(message) => format!("{title}\n{message}"),
            None => title.to_owned(),
        };
        self.with(|c| {
            c.dispatch(Action::PushToast {
                window: window.clone(),
                toast: Toast {
                    id: now.max(0) as u64,
                    kind: ToastKind::Info,
                    message: text,
                    action: None,
                    icon,
                    created_at: now,
                    expires_at: Some(now + 6_000),
                },
            })
        });
    }

    fn host_action(&self, action: HostAction, window: &WindowId, tab: &TabId) {
        log::debug!(
            "[plugins] host action {} on {tab} in {window} runs from the window",
            action.name()
        );
    }

    fn tab_url(&self, tab: &TabId) -> Option<String> {
        self.with(|c| {
            c.store()
                .snapshot()
                .tab(tab.as_str())
                .map(|t| t.url.clone())
        })
        .flatten()
    }

    fn tab_window(&self, tab: &TabId) -> Option<WindowId> {
        self.with(|c| {
            c.store()
                .snapshot()
                .tab(tab.as_str())
                .map(|t| t.window_id.clone())
        })
        .flatten()
    }

    fn app_version(&self) -> String {
        crate::cli::current_app_version()
    }

    fn control_on(&self) -> bool {
        self.with(|c| c.program_control_on()).unwrap_or(false)
    }

    fn control_on_by_approval(&self) -> bool {
        self.with(|c| c.control_on_by_approval(ardia_telemetry::counts::consent_in_scope()))
            .unwrap_or(false)
    }

    fn control_stopped_itself(&self) -> bool {
        self.with(|c| c.control_stopped_itself()).unwrap_or(false)
    }

    fn restore_control_at_launch(&self) {
        self.with(|c| c.restore_control_at_launch(ardia_telemetry::counts::consent_in_scope()));
    }

    fn open_plugin_settings(&self, name: &str) {
        let name = name.to_owned();
        self.with(|c| c.effect(crate::coordinator::ShellEffect::OpenPluginSettings(name)));
    }

    fn confirm(
        &self,
        window: &WindowId,
        title: String,
        message: String,
        confirm: String,
        destructive: bool,
        answer: Box<dyn FnOnce(Option<bool>) + Send>,
    ) {
        let Some(reply) = self.with(|c| {
            c.confirm_in_window(
                window.clone(),
                ardia_ui::Confirmation {
                    title,
                    message,
                    confirm,
                    destructive,
                },
            )
        }) else {
            return answer(None);
        };
        let carried = crate::counted::carried();
        std::thread::spawn(move || {
            let _counting = carried.enter();
            answer(futures::executor::block_on(reply).ok())
        });
    }

    fn state(&self) -> Option<Arc<ardia_state::BrowserState>> {
        self.with(|c| c.store().snapshot())
    }

    fn dispatch(&self, action: Action) -> Result<Option<TabId>, String> {
        self.with(|c| {
            c.store()
                .dispatch(action)
                .map(|outcome| outcome.tab)
                .map_err(|e| e.to_string())
        })
        .unwrap_or_else(|| Err("Ardia is closing.".into()))
    }

    fn watch_state(&self, changed: Box<dyn Fn(Arc<ardia_state::BrowserState>) + Send + Sync>) {
        let subscription = self.with(|c| {
            c.store().subscribe(
                ardia_state::Interest::Topics(ardia_state::Topics::ALL),
                move |update| changed(Arc::clone(&update.state)),
            )
        });
        if let Some(subscription) = subscription {
            self.watching.lock().push(subscription);
        }
    }

    fn control(&self, method: &str, params: serde_json::Value, done: service::ControlDone) {
        let Some(coordinator) = self.coordinator.upgrade() else {
            return done(Err(("failed".into(), "Ardia is closing.".into())));
        };
        let method = method.to_owned();
        coordinator.post(move |c| {
            done(
                c.answer_control(&method, &params)
                    .map_err(|e| (e.code.to_owned(), e.message)),
            )
        });
    }

    fn evaluate(
        &self,
        tab: &TabId,
        script: &str,
        done: Box<dyn FnOnce(Option<serde_json::Value>) + Send>,
    ) {
        let Some(coordinator) = self.coordinator.upgrade() else {
            return done(None);
        };
        let (tab, script) = (tab.clone(), script.to_owned());
        coordinator.post(move |c| {
            let read = c.evaluate_page_within(&tab, &script, PAGE_EVALUATE_DEADLINE);
            c.spawn(async move { done(read.await) });
        });
    }

    fn document_of(&self, tab: &TabId) -> Option<i32> {
        self.with(|c| {
            let engine_tab = c.engine_tab(tab)?;
            let info = c.engine()?.tab_info(engine_tab).ok()?;
            Some(info.committed_document_count)
        })
        .flatten()
    }

    fn on_main(&self, job: Box<dyn FnOnce() + Send>) {
        if let Some(coordinator) = self.coordinator.upgrade() {
            coordinator.post(move |_| job());
        }
    }

    fn subscribe_events(
        &self,
        connection: u64,
        writer: crate::control_events::Writer,
        permit: crate::control_events::Permit,
        params: serde_json::Value,
        done: service::ControlDone,
    ) {
        let Some(coordinator) = self.coordinator.upgrade() else {
            return done(Err(("failed".into(), "Ardia is closing.".into())));
        };
        coordinator.post(move |c| {
            if !permit() {
                return done(Err((
                    "refused".into(),
                    "This run of the plugin has ended.".into(),
                )));
            }
            crate::control_events::connected_with(connection, writer, permit);
            let request = HOOK_REQUESTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let answered = crate::control_events::serving(
                request,
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                || c.control_subscribe(connection, &params),
            );
            done(answered.map_err(|e| (e.code.to_owned(), e.message)));
            crate::control_events::after_reply(connection, request);
        });
    }

    fn events_closed(&self, connection: u64) {
        match self.coordinator.upgrade() {
            Some(coordinator) => {
                coordinator.post(move |_| crate::control_events::closed(connection));
            }
            None => crate::control_events::closed(connection),
        }
    }
}

static HOOK_REQUESTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub fn create(
    coordinator: &Arc<AppCoordinator>,
    data_dir: &Path,
    scratch: bool,
) -> Arc<PluginService> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let config = folders::config_dir_for(data_dir, scratch, home.as_deref());
    let secrets = if scratch {
        secrets::PluginSecrets::isolated(data_dir.to_path_buf())
    } else {
        secrets::PluginSecrets::keychain()
    };
    let service = PluginService::with_secrets(
        PluginFolders::new(data_dir.to_path_buf(), config),
        Arc::new(CoordinatorEnv::new(Arc::downgrade(coordinator))),
        secrets,
    );
    let instance = std::env::var("ARDIA_INSTANCE").ok();
    configure(
        &service,
        data_dir,
        scratch,
        home.as_deref(),
        instance.as_deref(),
    );
    service.set_trash_free(scratch);
    service.set_refuses_removal(coordinator.config.background && !scratch);
    crate::control_events::record_launch(&coordinator.store().snapshot());
    service
}

pub fn finish_start(service: &PluginService, data_dir: &Path) {
    after_update::take_quit_stops(
        data_dir,
        &crate::counted::token()
            .map(|c| c.epoch().to_owned())
            .unwrap_or_default(),
    );
    if service.start_if_running() {
        service.watch_folders();
    }
}

pub fn start(
    coordinator: &Arc<AppCoordinator>,
    data_dir: &Path,
    scratch: bool,
) -> Arc<PluginService> {
    let service = create(coordinator, data_dir, scratch);
    finish_start(&service, data_dir);
    service
}

const MAX_UNBOUND_TABS: usize = 64;
const MAX_UNBOUND_COMMITS: usize = 4;

type UnboundCommits = std::collections::VecDeque<(
    ardia_engine::EngineTabId,
    Vec<crate::counted::Counted<ardia_engine::EngineEvent>>,
)>;

static UNBOUND: parking_lot::Mutex<UnboundCommits> =
    parking_lot::Mutex::new(std::collections::VecDeque::new());

fn stash_unbound(tab: ardia_engine::EngineTabId, event: &ardia_engine::EngineEvent) {
    let mut unbound = UNBOUND.lock();
    if let Some((_, events)) = unbound.iter_mut().find(|(t, _)| *t == tab) {
        if events.len() >= MAX_UNBOUND_COMMITS {
            events.remove(0);
        }
        events.push(crate::counted::Counted::new(event.clone()));
        return;
    }
    if unbound.len() >= MAX_UNBOUND_TABS {
        unbound.pop_front();
    }
    unbound.push_back((tab, vec![crate::counted::Counted::new(event.clone())]));
}

impl AppCoordinator {
    pub(crate) fn note_plugin_page_commit(&self, event: &ardia_engine::EngineEvent) {
        use ardia_engine::EngineEvent;
        let (EngineEvent::DocumentCommitted { tab } | EngineEvent::UrlChanged { tab, .. }) = event
        else {
            return;
        };
        let Some(service) = self.plugin_service().filter(|s| s.wants_page_commits()) else {
            return;
        };
        let Some(engine) = self.engine() else {
            return;
        };
        let Some(state_tab) = self.state_tab(*tab) else {
            stash_unbound(*tab, event);
            return;
        };
        let Ok(info) = engine.tab_info(*tab) else {
            return;
        };
        if matches!(event, EngineEvent::UrlChanged { .. }) && info.loading {
            return;
        }
        let url = if info.committed_url.is_empty() {
            &info.url
        } else {
            &info.committed_url
        };
        service.note_page_commit(
            &state_tab,
            url,
            info.committed_document_count,
            matches!(event, EngineEvent::DocumentCommitted { .. }),
        );
    }

    pub(crate) fn replay_unbound_plugin_commits(&self, tab: ardia_engine::EngineTabId) {
        let events = {
            let mut unbound = UNBOUND.lock();
            let at = unbound.iter().position(|(t, _)| *t == tab);
            at.and_then(|at| unbound.remove(at))
                .map(|(_, events)| events)
                .unwrap_or_default()
        };
        for event in events {
            event.run(|event| self.note_plugin_page_commit(&event));
        }
    }

    pub(crate) fn note_plugin_webkit_commit(&self, tab: &TabId) {
        if let Some(service) = self.plugin_service().filter(|s| s.wants_page_commits()) {
            service.note_webkit_commit(tab);
        }
    }

    pub(crate) fn plugins_decide(&self, event: &str) -> bool {
        self.plugin_service()
            .is_some_and(|s| s.is_discovering() || !s.plugins_deciding(event).is_empty())
    }

    pub(crate) fn ask_plugins_then<T: 'static>(
        &self,
        event: &'static str,
        held: Option<&str>,
        data: serde_json::Value,
        read: impl FnOnce(&AppCoordinator, &serde_json::Value) -> Option<T> + 'static,
        then: impl FnOnce(&AppCoordinator, Option<T>) + 'static,
    ) {
        let Some(service) = self.plugin_service() else {
            return then(self, None);
        };
        if let Some(wait) = service.when_discovered() {
            let me = self.weak();
            let held = held.map(str::to_owned);
            self.spawn(async move {
                let _ = wait.await;
                let Some(me) = me.upgrade() else {
                    return;
                };
                me.ask_plugins_ready(event, held.as_deref(), data, read, then);
            });
            return;
        }
        self.ask_plugins_ready(event, held, data, read, then);
    }

    fn ask_plugins_ready<T: 'static>(
        &self,
        event: &'static str,
        held: Option<&str>,
        data: serde_json::Value,
        read: impl FnOnce(&AppCoordinator, &serde_json::Value) -> Option<T> + 'static,
        then: impl FnOnce(&AppCoordinator, Option<T>) + 'static,
    ) {
        let Some(service) = self
            .plugin_service()
            .filter(|s| !s.plugins_deciding(event).is_empty())
        else {
            return then(self, None);
        };
        let (sender, answer) = futures::channel::oneshot::channel();
        let calls = service.decide(
            event,
            &data,
            Box::new(move |found| {
                let _ = sender.send(found);
            }),
        );
        if let Some(decision) = held {
            crate::control_decide::hold_plugin_calls(decision, Arc::downgrade(&service), calls);
        }
        let me = self.weak();
        self.spawn(async move {
            let found = answer.await.ok().flatten();
            let Some(me) = me.upgrade() else {
                return;
            };
            let verdict = found.and_then(|(_, verdict)| read(&me, &verdict));
            then(&me, verdict);
        });
    }

    pub(crate) fn note_plugin_webkit_navigation(&self, tab: &TabId, committed_url: &str) {
        if let Some(service) = self.plugin_service().filter(|s| s.wants_page_commits()) {
            service.note_webkit_navigation(tab, committed_url);
        }
    }
}

fn configure(
    service: &PluginService,
    data_dir: &Path,
    scratch: bool,
    home: Option<&Path>,
    instance: Option<&str>,
) {
    service.set_isolated(scratch);
    service.set_program_places(programs::places_for(data_dir, scratch, home, instance));
    if scratch {
        service.set_official_source(instance.and_then(official::instance_source));
    }
}

#[cfg(all(test, target_os = "macos"))]
mod hosted_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_launch_scratch_flag_isolates_plugins() {
        let dir = tempfile::tempdir().unwrap();
        let data = std::fs::canonicalize(dir.path()).unwrap();
        let home = data.join("home");
        let service = PluginService::new(
            PluginFolders::new(data.clone(), data.join("config")),
            Arc::new(CoordinatorEnv::new(Weak::new())),
        );
        configure(&service, &data, false, Some(&home), Some("bin=/nowhere"));
        assert!(!service.is_isolated());
        configure(&service, &data, true, Some(&home), None);
        assert!(service.is_isolated());
    }

    #[test]
    fn stopped_plugin_service_does_not_start_or_watch_when_background_start_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let data = std::fs::canonicalize(dir.path()).unwrap();
        let service = PluginService::new(
            PluginFolders::new(data.clone(), data.join("config")),
            Arc::new(CoordinatorEnv::new(Weak::new())),
        );
        service.begin_async_start();
        let waiter = service.when_discovered().expect("discovery waiter");
        service.stop_all();
        assert!(!service.is_discovering());
        assert!(futures::executor::block_on(waiter).is_ok());
        assert!(!service.start_if_running());
        service.watch_folders();
        assert!(!service.watching_folders());
    }
}
