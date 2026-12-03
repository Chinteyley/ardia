use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ardia_engine::{
    Adoption, BrowserEngine, EngineBackend, EngineError, EngineEvent, EngineProfileId, EngineTabId,
    EngineWindowId, OpenTab, Rect, Reply, Rgba, TabCommand,
};
use ardia_state::actions::{Action, PageUpdate};
use ardia_state::model::PageKind;
use ardia_state::windows::{BrowserWindow, WindowKind};
use ardia_state::{BrowserState, ProfileId, TabId, WindowId};
use ardia_ui::UtilityWindowKind;
use serde_json::{Value, json};

use crate::coordinator::{AppCoordinator, Applied, HostedWindow, ShellEffect};

const PROFILE_ATTEMPTS: u32 = 3;
const WINDOW_ATTEMPTS: u32 = 2;

pub(crate) enum ExpectedProfile {
    Regular(String),
    Private {
        original: ProfileId,
        original_engine: EngineProfileId,
        expected_folder: String,
    },
}

fn contents_background(state: &BrowserState, window: &WindowId, system_dark: bool) -> Rgba {
    let treatment = state.theme(window.as_str(), system_dark, false).treatment();
    let base = if treatment.dark {
        ardia_theme::RgbaColor::rgb8(36, 36, 36)
    } else {
        ardia_theme::RgbaColor::WHITE
    };
    let color = treatment
        .content_fill
        .over(treatment.composite(0.5, 0.5, base));
    Rgba {
        r: f64::from(color.r),
        g: f64::from(color.g),
        b: f64::from(color.b),
        a: 1.0,
    }
}

fn apply_contents_background(engine: &dyn BrowserEngine, tab: EngineTabId, color: Rgba) -> bool {
    engine
        .tab_command(
            tab,
            TabCommand::SetContentsBackgroundColor { color: Some(color) },
        )
        .is_ok()
}

fn frame_rect(window: &BrowserWindow, fallback: Rect) -> Rect {
    window
        .frame
        .filter(|frame| frame.is_valid())
        .map_or(fallback, |frame| {
            Rect::new(frame.x, frame.y, frame.width, frame.height)
        })
}

fn little_ardia_frame(saved: [f64; 2]) -> Rect {
    let [width, height] = saved;
    let fallback = ardia_theme::layout::LITTLE_ARDIA_DEFAULT_SIZE;
    let side = |value: f64, default: f32| {
        if value.is_finite() && value > 0.0 {
            value
        } else {
            f64::from(default)
        }
    };
    Rect::new(
        0.0,
        0.0,
        side(width, fallback[0]),
        side(height, fallback[1]),
    )
}

fn utility_kind(kind: WindowKind) -> Option<UtilityWindowKind> {
    match kind {
        WindowKind::Settings => Some(UtilityWindowKind::Settings),
        WindowKind::Import => Some(UtilityWindowKind::Import),
        WindowKind::Onboarding => Some(UtilityWindowKind::Onboarding),
        _ => None,
    }
}

pub(crate) fn primary_browser_window(state: &BrowserState) -> Option<WindowId> {
    state
        .focus_order
        .iter()
        .find(|id| state.window(id.as_str()).is_some_and(|w| w.kind.has_tabs()))
        .or_else(|| {
            state
                .window_order
                .iter()
                .find(|id| state.window(id.as_str()).is_some_and(|w| w.kind.has_tabs()))
        })
        .cloned()
}

pub fn shown_tabs(state: &BrowserState, window: &BrowserWindow) -> Vec<TabId> {
    let Some(active) = window.active_tab().filter(|tab| {
        state
            .tab(tab.as_str())
            .is_some_and(|t| t.window_id == window.id && !t.live.peek)
    }) else {
        return Vec::new();
    };
    let mut shown = vec![active.clone()];
    if let Some(split) = state.split_of(active.as_str()) {
        for pane in split.tab_ids() {
            if !shown.contains(&pane) && state.tab(pane.as_str()).is_some() {
                shown.push(pane);
            }
        }
    }
    if let Some(peek) = state.shown_peek(window.id.as_str())
        && !shown.contains(&peek.tab_id)
    {
        shown.push(peek.tab_id.clone());
    }
    shown
}

pub fn hidden_pages(state: &BrowserState, window: &BrowserWindow, shown: &[TabId]) -> Vec<TabId> {
    window
        .tab_ids
        .iter()
        .filter(|tab| !shown.contains(tab))
        .filter(|tab| {
            state.tab(tab.as_str()).is_some_and(|t| {
                t.window_id == window.id && crate::tab_lifecycle::keeps_hidden_page(t)
            })
        })
        .cloned()
        .collect()
}

impl AppCoordinator {
    pub(crate) fn reconcile(&self) {
        self.reconcile_in(false);
    }

    pub(crate) fn reconcile_showing_windows_first(&self) {
        self.reconcile_in(true);
    }

    fn reconcile_in(&self, show_windows_first: bool) {
        let Some(engine) = self.engine() else {
            return;
        };
        if !engine.is_started() || self.is_shutting_down() {
            return;
        }
        let state = self.store().snapshot();
        let requested = self.bridge.lock().gpui_requested.len();
        let shows_before_tabs = show_windows_first
            && self
                .shows_windows_before_tabs
                .load(std::sync::atomic::Ordering::Acquire);
        let primary_tabs_shown = self
            .first_window_tabs_shown
            .load(std::sync::atomic::Ordering::Acquire);
        if shows_before_tabs && !primary_tabs_shown && requested == 0 {
            let primary = primary_browser_window(&state);
            self.open_new_windows(&state, &engine, primary.as_ref());
            if self.bridge.lock().gpui_requested.len() > requested {
                self.windows_waiting_to_show
                    .store(true, std::sync::atomic::Ordering::Release);
                self.mark_dirty();
                return;
            }
        } else if !shows_before_tabs || primary_tabs_shown {
            self.open_new_windows(&state, &engine, None);
            if shows_before_tabs && self.bridge.lock().gpui_requested.len() > requested {
                self.windows_waiting_to_show
                    .store(true, std::sync::atomic::Ordering::Release);
                self.mark_dirty();
                return;
            }
        }
        self.take_in_strays(&state, &engine);
        self.refresh_profile_bindings(&state);
        self.show_extension_install_notices(&state);
        self.adopt_moved_tabs(&state, &engine);
        self.close_vanished_tabs(&state, &engine);
        self.close_vanished_windows(&state, &engine);
        if crate::webkit::page::set_fraud_warnings(state.settings.webkit_fraud_warnings) {
            log::info!(
                "WebKit fraud warnings are {}",
                if state.settings.webkit_fraud_warnings {
                    "on"
                } else {
                    "off"
                }
            );
        }
        let search = state.default_search_engine();
        crate::webkit::context_menu::set_search_engine(&search.id, &search.name);
        self.reconcile_webkit(&self.store().snapshot());
        let state = self.store().snapshot();
        self.bridge.lock().lifecycle.begin_pass();
        for window in state
            .window_order
            .iter()
            .filter_map(|id| state.window(id.as_str()))
        {
            if window.kind.has_tabs() {
                self.show_window_tabs(&state, window, &engine);
            }
        }
        self.bridge.lock().lifecycle.end_pass();
        self.note_shown_tabs(&state, ardia_state::store::now_ms());
        self.release_closed_hidden_pages();
        if !primary_tabs_shown {
            self.first_window_tabs_shown
                .store(true, std::sync::atomic::Ordering::Release);
            let state = self.store().snapshot();
            let before = self.bridge.lock().gpui_requested.len();
            self.open_new_windows(&state, &engine, None);
            if self.bridge.lock().gpui_requested.len() > before {
                if shows_before_tabs {
                    self.windows_waiting_to_show
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                self.mark_dirty();
            }
        }
        let state = self.store().snapshot();
        self.apply_tab_settings(&state, &engine);
        self.apply_auto_pip_for(&state, &engine);
        self.apply_video_upscaling(state.settings.video_upscaling, &engine);
        self.sync_global_hotkey();
        self.apply_command_scroll_zoom(state.settings.command_scroll_zoom);
        self.apply_page_scroll_bars(state.settings.page_scroll_bars);
    }

    fn open_new_windows(
        &self,
        state: &BrowserState,
        engine: &Arc<dyn BrowserEngine>,
        only_window: Option<&WindowId>,
    ) {
        for window in state
            .window_order
            .iter()
            .filter_map(|id| state.window(id.as_str()))
        {
            if let Some(only) = only_window
                && &window.id != only
            {
                continue;
            }
            if let Some(kind) = utility_kind(window.kind) {
                let fresh = self.bridge.lock().gpui_requested.insert(window.id.clone());
                if fresh {
                    self.effect(ShellEffect::OpenUtility(kind));
                }
                continue;
            }
            if !window.kind.has_tabs() || self.engine_window(&window.id).is_some() {
                continue;
            }
            let failures = self
                .bridge
                .lock()
                .window_failures
                .get(&window.id)
                .copied()
                .unwrap_or(0);
            if failures >= WINDOW_ATTEMPTS {
                continue;
            }
            if engine.app_owns_windows() {
                let retry = {
                    let bridge = self.bridge.lock();
                    bridge
                        .unattached
                        .get(&window.id)
                        .copied()
                        .filter(|_| bridge.gpui.contains_key(&window.id))
                };
                match retry {
                    Some((native, content)) => self.attach_app_window(
                        &window.id,
                        ardia_engine::NativeWindowHandle(native as usize as *mut std::ffi::c_void),
                        content,
                    ),
                    None => self.request_gpui_window(&window.id, window.kind, None),
                }
                continue;
            }
            let fallback = if window.kind == WindowKind::LittleArdia {
                little_ardia_frame(state.settings.little_ardia_size)
            } else {
                self.config.default_frame
            };
            match engine.create_window(frame_rect(window, fallback)) {
                Ok(engine_window) => {
                    self.bridge
                        .lock()
                        .windows
                        .insert(window.id.clone(), engine_window);
                    let native = self.hosted_native_window(engine_window);
                    let fit = native.as_ref().and_then(|native| {
                        crate::window_frames::place(
                            native.handle(),
                            &crate::window_frames::Placement {
                                kind: window.kind,
                                frame: window.frame,
                                display: window.display.as_deref(),
                                little_size: state.settings.little_ardia_size,
                                pointer: window.chrome.link_pointer,
                            },
                        )
                    });
                    self.open_gpui_window(&window.id, window.kind, engine_window);
                    if let Some(native) = native {
                        crate::window_frames::watch(
                            native.handle(),
                            window.id.clone(),
                            window.kind,
                            fit,
                            self.frame_sink(),
                        );
                    }
                }
                Err(problem) => {
                    log::warn!("{} has no engine window: {problem}", window.id);
                    *self
                        .bridge
                        .lock()
                        .window_failures
                        .entry(window.id.clone())
                        .or_default() += 1;
                    if failures + 1 >= WINDOW_ATTEMPTS {
                        self.request_gpui_window(&window.id, window.kind, None);
                    }
                }
            }
        }
    }

    pub(crate) fn open_gpui_window(
        &self,
        window: &WindowId,
        kind: WindowKind,
        engine_window: EngineWindowId,
    ) {
        let host = if self.config.hosts_native_windows {
            self.retain_host(engine_window)
        } else {
            None
        };
        if kind == WindowKind::LittleArdia
            && let Some(native) = self.hosted_native_window(engine_window)
        {
            crate::acted_full_screen::join_full_screen_spaces(native.handle());
        }
        self.request_gpui_window(window, kind, host);
    }

    pub fn attach_app_window(
        &self,
        window: &WindowId,
        native: ardia_engine::NativeWindowHandle,
        content: Rect,
    ) {
        let Some(engine) = self.engine().filter(|engine| engine.app_owns_windows()) else {
            return;
        };
        if self.engine_window(window).is_some() {
            return;
        }
        match engine.attach_app_window(native, Some(content)) {
            Ok(engine_window) => {
                let mut bridge = self.bridge.lock();
                bridge.unattached.remove(window);
                bridge.windows.insert(window.clone(), engine_window);
                drop(bridge);
                self.mark_dirty();
            }
            Err(problem) => {
                log::warn!("{window} couldn't take page content: {problem}");
                let mut bridge = self.bridge.lock();
                *bridge.window_failures.entry(window.clone()).or_default() += 1;
                bridge
                    .unattached
                    .insert(window.clone(), (native.as_ptr() as usize as u64, content));
                drop(bridge);
                self.mark_dirty();
            }
        }
    }

    pub fn detach_app_windows(&self) {
        let Some(engine) = self.engine().filter(|engine| engine.app_owns_windows()) else {
            return;
        };
        let windows: Vec<EngineWindowId> = self
            .bridge
            .lock()
            .windows
            .iter()
            .map(|(_, window)| *window)
            .collect();
        for window in windows {
            engine.detach_app_window(window);
        }
    }

    pub(crate) fn frame_sink(&self) -> crate::window_frames::FrameSink {
        let coordinator = self.weak();
        std::rc::Rc::new(move |window, frame, fitted| {
            if let Some(coordinator) = coordinator.upgrade() {
                coordinator.dispatch_quietly(Action::SetWindowFrame {
                    window,
                    frame: Some(frame),
                    maximized: false,
                    fitted,
                });
            }
        })
    }

    pub(crate) fn hosted_native_window(
        &self,
        engine_window: EngineWindowId,
    ) -> Option<ardia_engine::NativeWindow> {
        if !self.config.hosts_native_windows {
            return None;
        }
        self.engine()?.native_window_handle(engine_window).ok()
    }

    fn request_gpui_window(&self, window: &WindowId, kind: WindowKind, host: Option<HostedWindow>) {
        let fresh = {
            let mut bridge = self.bridge.lock();
            !bridge.gpui.contains_key(window) && bridge.gpui_requested.insert(window.clone())
        };
        if fresh {
            self.effect(ShellEffect::OpenBrowserWindow {
                window: window.clone(),
                kind,
                host,
            });
        }
    }

    fn retain_host(&self, engine_window: EngineWindowId) -> Option<HostedWindow> {
        let engine = self.engine()?;
        let _ = self.side()?;
        let native = engine.native_window_handle(engine_window).ok()?;
        let view = engine.window_host_view(engine_window).ok()?;
        let host = HostedWindow {
            window: native.handle().as_ptr() as usize,
            view: view.handle().as_ptr() as usize,
        };
        if host.window == 0 || host.view == 0 {
            return None;
        }
        self.host_engine_window(engine_window, native, view);
        Some(host)
    }

    fn take_in_strays(&self, state: &BrowserState, engine: &Arc<dyn BrowserEngine>) {
        let strays: Vec<(WindowId, EngineTabId)> = self
            .bridge
            .lock()
            .strays
            .iter()
            .map(|(window, tab)| (window.clone(), *tab))
            .collect();
        for (window, stray) in strays {
            if state.window(window.as_str()).is_none() {
                self.forget_stray_rewrite(stray);
                let mut bridge = self.bridge.lock();
                bridge.strays.remove(&window);
                bridge.closing_tabs.insert(stray);
                drop(bridge);
                let _ = engine.close_now(stray);
                continue;
            }
            let Some(engine_window) = self.engine_window(&window) else {
                continue;
            };
            let adoption = engine.adopt_tab(engine_window, stray);
            if matches!(adoption, Ok(Adoption::Busy)) {
                self.mark_dirty();
                continue;
            }
            let placeholder = {
                let mut bridge = self.bridge.lock();
                bridge.strays.remove(&window);
                bridge.placeholders.remove(&window)
            };
            match (adoption, placeholder) {
                (Ok(Adoption::Adopted), Some(placeholder)) => {
                    self.bind_tab(&placeholder, stray, &window);
                    self.apply_stray_rewrite(stray, Some(&placeholder));
                }
                (Ok(Adoption::Adopted), None) => self.apply_stray_rewrite(stray, None),
                _ => {
                    self.forget_stray_rewrite(stray);
                    log::info!(
                        "a private page couldn't move to its private window, so it reloads there"
                    );
                    self.bridge.lock().closing_tabs.insert(stray);
                    let _ = engine.close_now(stray);
                    self.mark_dirty();
                }
            }
        }
    }

    fn adopt_moved_tabs(&self, state: &BrowserState, engine: &Arc<dyn BrowserEngine>) {
        let moved: Vec<(TabId, EngineTabId, WindowId)> = {
            let bridge = self.bridge.lock();
            bridge
                .tabs
                .iter()
                .filter_map(|(tab, engine_tab)| {
                    let listed = state.tab(tab.as_str())?;
                    let home = bridge.tab_homes.get(tab)?;
                    (*home != listed.window_id)
                        .then(|| (tab.clone(), *engine_tab, listed.window_id.clone()))
                })
                .collect()
        };
        for (tab, engine_tab, target) in moved {
            let Some(engine_window) = self.engine_window(&target) else {
                continue;
            };
            match engine.adopt_tab(engine_window, engine_tab) {
                Ok(Adoption::Adopted) => {
                    self.bridge.lock().tab_homes.insert(tab, target);
                }
                Ok(Adoption::Busy) => self.mark_dirty(),
                Ok(Adoption::Refused) | Err(_) => {
                    log::info!(
                        "{tab} couldn't move with its page, so it reloads in its new window"
                    );
                    self.retire_engine_tab(&tab, engine_tab, engine);
                }
            }
        }
    }

    pub(crate) fn retire_engine_tab(
        &self,
        tab: &TabId,
        engine_tab: EngineTabId,
        engine: &Arc<dyn BrowserEngine>,
    ) {
        self.note_shown_tab_closing(engine_tab);
        self.drop_tab_held_prompts(engine_tab);
        self.unbind_tab(tab);
        let confirmed = {
            let mut bridge = self.bridge.lock();
            bridge.closing_tabs.insert(engine_tab);
            bridge.leave_confirmed.remove(&engine_tab)
        };
        let closed = if confirmed {
            engine.close_now(engine_tab)
        } else {
            engine.close(engine_tab)
        };
        if let Err(problem) = closed
            && !problem.is_gone()
        {
            log::warn!("{tab}'s old page didn't close: {problem}");
        }
    }

    fn refresh_profile_bindings(&self, state: &BrowserState) {
        let cleared_settings = {
            let mut bridge = self.bridge.lock();
            let stale: Vec<ProfileId> = bridge
                .profile_keys
                .iter()
                .filter(|(profile, key)| {
                    !profile.is_incognito()
                        && (!state.profiles.contains_key(*profile)
                            || canonical_profile_folder(state, profile)
                                != chromium_profile_folder(key))
                })
                .map(|(profile, _)| profile.clone())
                .collect();
            let mut cleared_settings = false;
            for profile in &stale {
                bridge.bump_profile_generation(profile);
                bridge.forget_native_profile(profile);
                bridge.profile_failures.remove(profile);
                bridge.stale_profile_recoveries.remove(profile);
                bridge.profile_waits.remove(profile);
                bridge.settings_services.forget_profile(profile);
                bridge.new_tab_pages.forget_profile(profile);
                bridge.toolbar_snapshots.retain(|window, _| {
                    state
                        .window(window.as_str())
                        .is_none_or(|listed| &listed.profile_id != profile)
                });
                bridge.pending_restores.retain(|tab, _| {
                    state
                        .tab(tab.as_str())
                        .is_none_or(|listed| &listed.profile_id != profile)
                });
                cleared_settings |= bridge.settings_data.forget_profile(profile);
            }
            if !stale.is_empty() {
                let keep_private =
                    |profile: &ProfileId| !stale.contains(&profile.incognito_original());
                bridge.profiles.retain_private(keep_private);
                let closed_loads: HashSet<_> = bridge
                    .extension_loads
                    .keys()
                    .chain(bridge.extension_watched.iter())
                    .chain(bridge.extension_lists.keys())
                    .filter(|profile| profile.is_incognito() && !keep_private(profile))
                    .cloned()
                    .collect();
                for profile in closed_loads {
                    bridge.forget_extension_load(&profile);
                }
                bridge
                    .profile_keys
                    .retain(|profile, _| !profile.is_incognito() || keep_private(profile));
                bridge
                    .profile_paths
                    .retain(|profile, _| !profile.is_incognito() || keep_private(profile));
                bridge
                    .profile_failures
                    .retain(|profile, _| !profile.is_incognito() || keep_private(profile));
                bridge
                    .profile_waits
                    .retain(|profile, _| !profile.is_incognito() || keep_private(profile));
                bridge.window_profiles.retain(|_, profile| {
                    !stale.contains(profile)
                        && !(profile.is_incognito()
                            && stale.contains(&profile.incognito_original()))
                });
            }
            cleared_settings
        };
        if cleared_settings {
            self.signal.emit(ardia_ui::host_data::HostTopics::SYNC);
        }
    }

    fn close_vanished_tabs(&self, state: &BrowserState, engine: &Arc<dyn BrowserEngine>) {
        let current = self.store().snapshot();
        let gone: Vec<(TabId, EngineTabId)> = {
            let bridge = self.bridge.lock();
            bridge
                .tabs
                .iter()
                .filter(|(tab, _)| {
                    state.tab(tab.as_str()).is_none()
                        || changed_profile(
                            &current,
                            &bridge.profiles,
                            &bridge.profile_keys,
                            tab,
                            bridge.tab_profiles.get(*tab).copied(),
                        )
                })
                .map(|(tab, engine_tab)| (tab.clone(), *engine_tab))
                .collect()
        };
        for (tab, engine_tab) in gone {
            self.retire_engine_tab(&tab, engine_tab, engine);
        }
        let mut bridge = self.bridge.lock();
        bridge.forget_closed_tabs(|tab| state.tab(tab.as_str()).is_some());
        bridge.pending_restores.retain(|tab, _| {
            state
                .tab(tab.as_str())
                .is_some_and(|listed| !listed.page.is_asleep())
        });
        bridge
            .closing_rows
            .retain(|tab| state.tab(tab.as_str()).is_some());
        let stale: Vec<TabId> = bridge
            .prompts
            .tabs()
            .into_iter()
            .filter(|tab| state.tab(tab.as_str()).is_none())
            .collect();
        for tab in &stale {
            bridge.prompts.forget_tab(tab);
            bridge.site.forget_tab(tab);
        }
        let ended = bridge
            .translate
            .forget_missing(|tab| state.tab(tab.as_str()).is_some());
        drop(bridge);
        if !ended.is_empty() {
            self.cancel_translations(ended);
        }
    }

    fn close_vanished_windows(&self, state: &BrowserState, engine: &Arc<dyn BrowserEngine>) {
        let gone: Vec<(WindowId, EngineWindowId)> = {
            let bridge = self.bridge.lock();
            bridge
                .windows
                .iter()
                .filter(|(window, _)| state.window(window.as_str()).is_none())
                .map(|(window, engine_window)| (window.clone(), *engine_window))
                .collect()
        };
        for (window, engine_window) in gone {
            let homed: Vec<TabId> = {
                let bridge = self.bridge.lock();
                bridge
                    .tab_homes
                    .iter()
                    .filter(|(_, home)| **home == window)
                    .map(|(tab, _)| tab.clone())
                    .collect()
            };
            for tab in &homed {
                self.unbind_tab(tab);
            }
            {
                let mut bridge = self.bridge.lock();
                bridge.windows.remove_left(&window);
                bridge
                    .closing_windows
                    .insert(engine_window, crate::counted::token());
                bridge.engine_active.remove(&window);
                bridge.strip_follow.forget(&window);
                bridge.shown.remove(&window);
                bridge.window_profiles.remove(&window);
                bridge.placeholders.remove(&window);
                bridge.gpui_requested.remove(&window);
                bridge.unattached.remove(&window);
            }
            self.forget_closed_window(&window);
            self.rehome_waiting_links(&window, state, engine);
            if let Err(problem) = engine.close_window(engine_window)
                && !problem.is_gone()
            {
                log::warn!("{window}'s engine window didn't close: {problem}");
            }
            self.forget_hosted(engine_window);
            self.effect(ShellEffect::CloseWindow { window });
        }
        let utilities: Vec<WindowId> = {
            let bridge = self.bridge.lock();
            bridge
                .gpui_requested
                .iter()
                .filter(|window| state.window(window.as_str()).is_none())
                .filter(|window| bridge.windows.by_left(window).is_none())
                .cloned()
                .collect()
        };
        let mut bridge = self.bridge.lock();
        for window in utilities {
            if !bridge.gpui.contains_key(&window) {
                bridge.gpui_requested.remove(&window);
            }
        }
        let open_private = |profile: &ProfileId| {
            state
                .windows
                .values()
                .any(|window| &window.profile_id == profile)
        };
        bridge.profiles.retain_private(open_private);
        bridge
            .profile_keys
            .retain(|profile, _| !profile.is_incognito() || open_private(profile));
        bridge
            .profile_paths
            .retain(|profile, _| !profile.is_incognito() || open_private(profile));
        bridge
            .profile_failures
            .retain(|profile, _| !profile.is_incognito() || open_private(profile));
    }

    fn show_window_tabs(
        &self,
        state: &BrowserState,
        window: &BrowserWindow,
        engine: &Arc<dyn BrowserEngine>,
    ) {
        let Some(engine_window) = self.engine_window(&window.id) else {
            return;
        };
        let Some(profile) = self.resolve_profile(&window.profile_id) else {
            return;
        };
        let set = self.bridge.lock().window_profiles.get(&window.id) != Some(&window.profile_id);
        if set {
            match engine.set_active_profile(engine_window, Some(profile)) {
                Ok(()) => {
                    self.bridge
                        .lock()
                        .window_profiles
                        .insert(window.id.clone(), window.profile_id.clone());
                }
                Err(problem) => {
                    log::warn!("{} couldn't show its profile: {problem}", window.id);
                    if self.handle_stale_profile(
                        engine.as_ref(),
                        profile,
                        &window.profile_id,
                        &problem,
                    ) {
                        return;
                    }
                }
            }
        }
        let wanted = shown_tabs(state, window);
        let mut live: Vec<(TabId, EngineTabId)> = Vec::new();
        for tab in &wanted {
            if !self.new_tab_page_ready(state, window, tab) {
                continue;
            }
            if let Some(engine_tab) =
                self.materialize(state, tab, &window.id, engine_window, engine)
            {
                live.push((tab.clone(), engine_tab));
            }
        }
        let active = window
            .active_tab()
            .and_then(|tab| live.iter().find(|(shown, _)| shown == tab))
            .map(|(_, engine_tab)| *engine_tab);
        if let Some(engine_tab) = active {
            let current = self.bridge.lock().engine_active.get(&window.id).copied();
            if current != Some(engine_tab) {
                if let Some(previous) = current {
                    self.cancel_scroll_for_engine_tab(previous);
                }
                let now = std::time::Instant::now();
                self.bridge
                    .lock()
                    .strip_follow
                    .sent(&window.id, engine_tab, now);
                match engine.activate_tab(engine_window, engine_tab) {
                    Ok(()) => {
                        {
                            let mut bridge = self.bridge.lock();
                            let left = current.and_then(|c| bridge.tabs.by_right(&c).cloned());
                            bridge.engine_active.insert(window.id.clone(), engine_tab);
                            if let Some(tab) = window.active_tab() {
                                bridge
                                    .strip_follow
                                    .switched(&window.id, left, tab.clone(), now);
                            }
                        }
                        if let Some(tab) = window.active_tab() {
                            self.note_front_tab(&window.id, tab);
                        }
                    }
                    Err(problem) => {
                        ardia_telemetry::counts::count("tab_strip_commands_refused");
                        log::debug!("{} couldn't show its tab: {problem}", window.id)
                    }
                }
            }
        }
        let shown_now: Vec<TabId> = live.iter().map(|(tab, _)| tab.clone()).collect();
        let before = self
            .bridge
            .lock()
            .shown
            .insert(window.id.clone(), shown_now.clone())
            .unwrap_or_default();
        for (tab, engine_tab) in &live {
            if !before.contains(tab) {
                let _ = engine.note_shown(*engine_tab, true);
                let _ = engine.tab_command(*engine_tab, ardia_engine::TabCommand::NoteInShownSlot);
                let _ = engine.tab_command(*engine_tab, ardia_engine::TabCommand::LoadIfNeeded);
            }
        }
        for tab in before.iter().filter(|tab| !shown_now.contains(tab)) {
            let shown_elsewhere = self
                .bridge
                .lock()
                .shown
                .iter()
                .any(|(other, tabs)| *other != window.id && tabs.contains(tab));
            if shown_elsewhere {
                continue;
            }
            self.note_tab_left_screen(tab);
            if let Some(engine_tab) = self.engine_tab(tab) {
                self.cancel_scroll_for_engine_tab(engine_tab);
                let _ = engine.note_shown(engine_tab, false);
                let _ =
                    engine.tab_command(engine_tab, ardia_engine::TabCommand::ExitExclusiveAccess);
            }
        }
        for tab in hidden_pages(state, window, &wanted) {
            if self.engine_tab(&tab).is_some() {
                continue;
            }
            let first = state
                .tab(tab.as_str())
                .is_some_and(|listed| self.strip_is_empty(state, &window.id, &listed.profile_id));
            if let Some(engine_tab) =
                self.materialize(state, &tab, &window.id, engine_window, engine)
            {
                let _ = engine.note_shown(engine_tab, false);
                self.park_hidden_page(engine_window, engine_tab, first);
            }
        }
    }

    pub(crate) fn forget_engine_profile(&self, engine_profile: EngineProfileId) -> Vec<ProfileId> {
        self.close_blocker_for_profile(engine_profile);
        let state = self.store().snapshot();
        let mut bridge = self.bridge.lock();
        bridge
            .lifecycle
            .profiles
            .orphaned
            .retain(|_, current| *current != engine_profile);
        let forgotten = bridge.profiles.forget_engine(engine_profile);
        for profile in &forgotten {
            bridge.bump_profile_generation(profile);
            bridge.profile_keys.remove(profile);
            if let Some(path) = bridge.profile_paths.remove(profile) {
                bridge.downloads_watched.remove(&path);
            }
            bridge.history_loaded.remove(profile);
            bridge.forget_extension_load(profile);
            bridge.settings_services.forget_profile(profile);
            bridge.settings_data.forget_profile(profile);
            bridge.toolbar_snapshots.retain(|window, _| {
                state
                    .window(window.as_str())
                    .is_none_or(|listed| &listed.profile_id != profile)
            });
            bridge
                .window_profiles
                .retain(|_, current| current != profile);
            bridge.pending_restores.retain(|tab, _| {
                state
                    .tab(tab.as_str())
                    .is_none_or(|listed| &listed.profile_id != profile)
            });
            if state.profiles.contains_key(profile) {
                let raw = state.engine_profile(profile);
                let canonical = chromium_profile_folder(&raw);
                bridge.bookmark_sync.forget_engine(&raw);
                bridge.bookmark_sync.forget_engine(&canonical);
            }
        }
        forgotten
    }

    pub(crate) fn forget_profile_binding(&self, profile: &ProfileId) {
        let state = self.store().snapshot();
        let mut bridge = self.bridge.lock();
        bridge.bump_profile_generation(profile);
        bridge.profiles.forget(profile);
        bridge.profile_keys.remove(profile);
        bridge.profile_paths.remove(profile);
        bridge.profile_waits.remove(profile);
        bridge.profile_failures.remove(profile);
        bridge.stale_profile_recoveries.remove(profile);
        bridge.history_loaded.remove(profile);
        bridge.forget_extension_load(profile);
        bridge.settings_services.forget_profile(profile);
        bridge.settings_data.forget_profile(profile);
        bridge.new_tab_pages.forget_profile(profile);
        bridge.toolbar_snapshots.retain(|window, _| {
            state
                .window(window.as_str())
                .is_none_or(|listed| &listed.profile_id != profile)
        });
        bridge.pending_restores.retain(|tab, _| {
            state
                .tab(tab.as_str())
                .is_none_or(|listed| &listed.profile_id != profile)
        });
        if !profile.is_incognito() {
            let keep_private = |other: &ProfileId| other.incognito_original() != *profile;
            bridge.profiles.retain_private(keep_private);
            let closed_loads: HashSet<_> = bridge
                .extension_loads
                .keys()
                .chain(bridge.extension_watched.iter())
                .chain(bridge.extension_lists.keys())
                .filter(|other| other.is_incognito() && !keep_private(other))
                .cloned()
                .collect();
            for private in closed_loads {
                bridge.forget_extension_load(&private);
            }
            bridge
                .profile_keys
                .retain(|other, _| !other.is_incognito() || keep_private(other));
            bridge
                .profile_paths
                .retain(|other, _| !other.is_incognito() || keep_private(other));
            bridge
                .profile_failures
                .retain(|other, _| !other.is_incognito() || keep_private(other));
            bridge
                .stale_profile_recoveries
                .retain(|other, _| !other.is_incognito() || keep_private(other));
            bridge
                .profile_waits
                .retain(|other, _| !other.is_incognito() || keep_private(other));
            let private_ids: Vec<ProfileId> = state
                .windows
                .values()
                .filter(|window| {
                    window.profile_id.is_incognito() && !keep_private(&window.profile_id)
                })
                .map(|window| window.profile_id.clone())
                .collect();
            for private in &private_ids {
                bridge.bump_profile_generation(private);
            }
            bridge.window_profiles.retain(|_, current| {
                current != profile
                    && !(current.is_incognito() && current.incognito_original() == *profile)
            });
        } else {
            bridge
                .window_profiles
                .retain(|_, current| current != profile);
            bridge.pending_restores.retain(|tab, _| {
                state
                    .tab(tab.as_str())
                    .is_none_or(|listed| &listed.profile_id != profile)
            });
        }
    }

    pub(crate) fn clear_profile_failures(&self, profile: &ProfileId) {
        let mut bridge = self.bridge.lock();
        bridge.profile_failures.remove(profile);
        bridge.stale_profile_recoveries.remove(profile);
        if profile.is_incognito() {
            let original = profile.incognito_original();
            bridge.profile_failures.remove(&original);
            bridge.stale_profile_recoveries.remove(&original);
        }
    }

    pub(crate) fn retry_unmaterialized_tab(&self, tab: &TabId, ignore_cache: bool) {
        let state = self.store().snapshot();
        let Some(listed) = state.tab(tab.as_str()) else {
            return;
        };
        let url = listed
            .live
            .navigation
            .as_deref()
            .filter(|url| !url.is_empty())
            .unwrap_or(listed.url.as_str());
        let closing = {
            let bridge = self.bridge.lock();
            bridge.closing_rows.contains(tab)
                || bridge
                    .windows
                    .by_left(&listed.window_id)
                    .is_some_and(|w| bridge.closing_windows.contains_key(w))
        };
        if listed.page.is_asleep()
            || matches!(listed.page.kind, PageKind::Frozen { .. })
            || ardia_ui::InternalPage::of(url).is_some()
            || self.plugin_page_title(url).is_some()
            || self.is_webkit_page(tab)
            || (self.offers_webkit()
                && ardia_state::engines::tab_engine(&state, tab.as_str())
                    != ardia_state::model::PageEngine::Chromium)
            || closing
        {
            return;
        }
        let shown = state
            .window(listed.window_id.as_str())
            .is_some_and(|window| shown_tabs(&state, window).contains(tab));
        let keeps_hidden = crate::tab_lifecycle::keeps_hidden_page(listed);
        if !shown && !keeps_hidden {
            if url.is_empty() || listed.live.peek {
                return;
            }
            self.dispatch_quietly(Action::UpdatePage {
                tab: tab.clone(),
                update: PageUpdate {
                    url: Some(url.to_owned()),
                    discarded: Some(false),
                    ..PageUpdate::default()
                },
            });
        }
        self.clear_profile_failures(&listed.profile_id);
        {
            let mut bridge = self.bridge.lock();
            if ignore_cache {
                bridge.hard_reload_on_bind.insert(tab.clone());
            } else {
                bridge.hard_reload_on_bind.remove(tab);
            }
        }
        if let Some(engine) = self.engine().filter(|engine| engine.is_started()) {
            if let Some(engine_profile) = self.engine_profile(&listed.profile_id)
                && engine_profile_gone(engine.as_ref(), engine_profile)
            {
                self.recover_stale_engine_profile(engine_profile, &listed.profile_id);
            }
            if listed.profile_id.is_incognito() {
                let original = listed.profile_id.incognito_original();
                if let Some(engine_profile) = self.engine_profile(&original)
                    && engine_profile_gone(engine.as_ref(), engine_profile)
                {
                    self.recover_stale_engine_profile(engine_profile, &original);
                }
            }
        }
        if self.side().is_some() && self.is_started() {
            self.reconcile();
        } else {
            self.mark_dirty();
        }
    }

    pub(crate) fn recover_stale_engine_profile(
        &self,
        engine_profile: EngineProfileId,
        profile: &ProfileId,
    ) {
        if self.engine_profile(profile) != Some(engine_profile) {
            return;
        }
        let state = self.store().snapshot();
        let folder = if profile.is_incognito() {
            profile.as_str().to_owned()
        } else {
            canonical_profile_folder(&state, profile)
        };
        let forgotten = self.forget_engine_profile(engine_profile);
        let exhausted = {
            let mut bridge = self.bridge.lock();
            let attempts = bridge
                .stale_profile_recoveries
                .entry(profile.clone())
                .or_insert(0);
            *attempts += 1;
            let exhausted = *attempts > PROFILE_ATTEMPTS;
            if exhausted {
                bridge.recovering_stale_folders.remove(&folder);
                bridge
                    .profile_failures
                    .insert(profile.clone(), PROFILE_ATTEMPTS);
                for space in &forgotten {
                    bridge
                        .profile_failures
                        .insert(space.clone(), PROFILE_ATTEMPTS);
                }
            } else {
                bridge.recovering_stale_folders.insert(folder);
                bridge.profile_failures.remove(profile);
                for space in &forgotten {
                    bridge.profile_failures.remove(space);
                }
            }
            exhausted
        };
        if exhausted {
            log::warn!(
                "{profile} stopped recovering after {PROFILE_ATTEMPTS} consecutive stale engine profile failures"
            );
            return;
        }
        self.mark_dirty();
    }

    fn note_recovered_stale_profile(&self, folder: &str) {
        if self.bridge.lock().recovering_stale_folders.remove(folder) {
            ardia_telemetry::counts::count("stale_engine_profiles_recovered");
        }
    }

    fn handle_stale_profile(
        &self,
        engine: &dyn BrowserEngine,
        engine_profile: EngineProfileId,
        profile: &ProfileId,
        problem: &EngineError,
    ) -> bool {
        if !matches!(problem, EngineError::UnknownProfile(_))
            && !engine_profile_gone(engine, engine_profile)
        {
            return false;
        }
        self.recover_stale_engine_profile(engine_profile, profile);
        let _ = self.resolve_profile(profile);
        true
    }

    fn shared_loaded_profile(
        &self,
        state: &BrowserState,
        canonical_folder: &str,
        engine: &dyn BrowserEngine,
    ) -> Option<EngineProfileId> {
        let candidate = {
            let bridge = self.bridge.lock();
            bridge.profiles.iter().find_map(|(other, id)| {
                (!other.is_incognito()
                    && state.profiles.contains_key(other)
                    && canonical_profile_folder(state, other) == canonical_folder)
                    .then_some((other.clone(), id))
            })
        };
        if let Some((other, id)) = candidate {
            return match engine.profile_info(id) {
                Ok(info) if !info.destroyed => Some(id),
                Ok(_) => {
                    self.recover_stale_engine_profile(id, &other);
                    None
                }
                Err(problem) => {
                    if problem.is_gone() {
                        self.recover_stale_engine_profile(id, &other);
                    }
                    None
                }
            };
        }
        let orphaned = self
            .bridge
            .lock()
            .lifecycle
            .profiles
            .orphaned
            .get(canonical_folder)
            .copied()?;
        match engine.profile_info(orphaned) {
            Ok(info) if !info.destroyed => Some(orphaned),
            Ok(_) => {
                self.forget_engine_profile(orphaned);
                None
            }
            Err(problem) => {
                if problem.is_gone() {
                    self.forget_engine_profile(orphaned);
                }
                None
            }
        }
    }

    pub(crate) fn resolve_profile(&self, profile: &ProfileId) -> Option<EngineProfileId> {
        let state = self.store().snapshot();
        if !profile.is_incognito() {
            self.refresh_profile_bindings(&state);
        }
        if let Some(known) = self.engine_profile(profile) {
            return Some(known);
        }
        {
            let bridge = self.bridge.lock();
            if bridge.profile_waits.contains_key(profile)
                || bridge.profile_failures.get(profile).copied().unwrap_or(0) >= PROFILE_ATTEMPTS
            {
                return None;
            }
        }
        let engine = self.engine()?;
        let (reply, expected): (Reply<EngineProfileId>, ExpectedProfile) = if profile.is_incognito()
        {
            let original_profile = profile.incognito_original();
            let original_engine = self.resolve_profile(&original_profile)?;
            let expected_folder = self.store().snapshot().engine_profile(&original_profile);
            (
                engine.off_the_record_profile(original_engine),
                ExpectedProfile::Private {
                    original: original_profile,
                    original_engine,
                    expected_folder,
                },
            )
        } else {
            if !state.profiles.contains_key(profile) {
                return None;
            }
            let folder = state.engine_profile(profile);
            let wanted = chromium_profile_folder(&folder);
            let loaded = self
                .shared_loaded_profile(&state, &wanted, engine.as_ref())
                .or_else(|| {
                    engine.default_profile().ok().filter(|id| {
                        engine.profile_info(*id).is_ok_and(|info| {
                            !info.destroyed
                                && std::path::Path::new(&info.path)
                                    .file_name()
                                    .is_some_and(|name| name == wanted.as_str())
                        })
                    })
                });
            if let Some(id) = loaded {
                {
                    let mut bridge = self.bridge.lock();
                    bridge.profiles.insert(profile.clone(), id);
                    bridge.profile_keys.insert(profile.clone(), folder);
                    bridge.profile_failures.remove(profile);
                    bridge.lifecycle.profiles.orphaned.remove(&wanted);
                    bridge
                        .lifecycle
                        .profiles
                        .orphaned
                        .retain(|_, current| *current != id);
                }
                self.note_recovered_stale_profile(&wanted);
                self.content_blocker_profile_loaded(profile, id);
                self.note_profile_loaded(profile);
                self.note_profile_reloaded(profile);
                self.page_icons_profile_opened();
                #[cfg(target_os = "macos")]
                self.fetch_extensions(profile);
                return Some(id);
            }
            self.note_profile_reopening(&wanted);
            (
                engine.load_profile(&wanted),
                ExpectedProfile::Regular(folder),
            )
        };
        let wait_id = {
            let mut bridge = self.bridge.lock();
            bridge.next_profile_wait = bridge.next_profile_wait.wrapping_add(1).max(1);
            let wait_id = bridge.next_profile_wait;
            bridge.profile_waits.insert(profile.clone(), wait_id);
            wait_id
        };
        let me = self.weak();
        let wanted = profile.clone();
        self.spawn(async move {
            let result = reply.await;
            if let Some(me) = me.upgrade() {
                me.profile_ready(&wanted, wait_id, expected, result);
            }
        });
        self.engine_profile(profile)
    }

    pub fn service_profile_dir(&self, profile: &ProfileId) -> Option<String> {
        let engine_profile = self.engine_profile(profile)?;
        let engine = self.engine()?;
        let cached = self.bridge.lock().profile_paths.get(profile).cloned();
        if let Some(path) = cached {
            return match engine.profile_info(engine_profile) {
                Ok(info) if !info.destroyed => Some(path),
                Ok(_) => {
                    self.recover_stale_engine_profile(engine_profile, profile);
                    None
                }
                Err(problem) => {
                    if problem.is_gone() {
                        self.recover_stale_engine_profile(engine_profile, profile);
                    }
                    None
                }
            };
        }
        let info = match engine.profile_info(engine_profile) {
            Ok(info) if !info.destroyed => info,
            Ok(_) => {
                self.recover_stale_engine_profile(engine_profile, profile);
                return None;
            }
            Err(problem) => {
                if problem.is_gone() {
                    self.recover_stale_engine_profile(engine_profile, profile);
                }
                return None;
            }
        };
        if info.path.is_empty() {
            return None;
        }
        self.bridge
            .lock()
            .profile_paths
            .insert(profile.clone(), info.path.clone());
        Some(info.path)
    }

    fn release_if_unreferenced_folder(&self, folder: &str, engine_profile: EngineProfileId) {
        if !crate::idle_profiles::unloadable(folder) {
            return;
        }
        let state = self.store().snapshot();
        let still_referenced = {
            let bridge = self.bridge.lock();
            bridge.profiles.iter().any(|(_, id)| id == engine_profile)
                || bridge.profile_waits.keys().any(|waiting| {
                    state.profiles.contains_key(waiting)
                        && canonical_profile_folder(&state, waiting) == folder
                })
        };
        if still_referenced {
            return;
        }
        let still_mapped = state
            .profiles
            .keys()
            .any(|other| canonical_profile_folder(&state, other) == folder);
        if still_mapped {
            let mut bridge = self.bridge.lock();
            bridge
                .lifecycle
                .profiles
                .orphaned
                .insert(folder.to_owned(), engine_profile);
            bridge
                .lifecycle
                .profiles
                .had_pages
                .insert(folder.to_owned());
            return;
        }
        let engine = self.engine().filter(|engine| engine.is_started());
        self.release_abandoned_engine_profile(folder, engine_profile, engine.as_deref());
    }

    pub(crate) fn profile_ready(
        &self,
        profile: &ProfileId,
        wait_id: u64,
        expected: ExpectedProfile,
        result: Result<EngineProfileId, EngineError>,
    ) {
        let current_wait = {
            let mut bridge = self.bridge.lock();
            if bridge.profile_waits.get(profile) == Some(&wait_id) {
                bridge.profile_waits.remove(profile);
                true
            } else {
                false
            }
        };
        if !current_wait {
            if let Ok(id) = result
                && let ExpectedProfile::Regular(folder) = &expected
            {
                self.release_if_unreferenced_folder(&chromium_profile_folder(folder), id);
            }
            self.mark_dirty();
            return;
        }
        match result {
            Ok(id) => {
                let current = self.store().snapshot();
                let canonical = match &expected {
                    ExpectedProfile::Regular(folder) => chromium_profile_folder(folder),
                    ExpectedProfile::Private { .. } => profile.as_str().to_owned(),
                };
                if let Some(engine) = self.engine() {
                    let Ok(info) = engine.profile_info(id) else {
                        self.profile_failed(profile, &EngineError::UnknownProfile(id));
                        return;
                    };
                    if info.destroyed {
                        self.profile_failed(profile, &EngineError::UnknownProfile(id));
                        return;
                    }
                    if let ExpectedProfile::Regular(_) = &expected
                        && !info.path.is_empty()
                        && std::path::Path::new(&info.path).file_name()
                            != Some(std::ffi::OsStr::new(canonical.as_str()))
                    {
                        self.profile_failed(
                            profile,
                            &EngineError::failed(format!(
                                "profile path {} does not match {canonical}",
                                info.path
                            )),
                        );
                        return;
                    }
                }
                let valid = {
                    let mut bridge = self.bridge.lock();
                    let still_matches = match &expected {
                        ExpectedProfile::Regular(folder) => {
                            current.profiles.contains_key(profile)
                                && canonical_profile_folder(&current, profile)
                                    == chromium_profile_folder(folder)
                        }
                        ExpectedProfile::Private {
                            original,
                            original_engine,
                            expected_folder,
                        } => {
                            current.profiles.contains_key(original)
                                && canonical_profile_folder(&current, original)
                                    == chromium_profile_folder(expected_folder)
                                && bridge.profiles.engine_of(original) == Some(*original_engine)
                        }
                    };
                    if still_matches {
                        bridge.profiles.insert(profile.clone(), id);
                        bridge.profile_failures.remove(profile);
                        bridge.lifecycle.profiles.orphaned.remove(&canonical);
                        bridge
                            .lifecycle
                            .profiles
                            .orphaned
                            .retain(|_, current| *current != id);
                        if let ExpectedProfile::Regular(folder) = &expected {
                            bridge.profile_keys.insert(profile.clone(), folder.clone());
                        }
                    }
                    still_matches
                };
                if !valid {
                    if let ExpectedProfile::Regular(_) = &expected {
                        self.release_if_unreferenced_folder(&canonical, id);
                    }
                    self.mark_dirty();
                    return;
                }
                self.note_recovered_stale_profile(&canonical);
                self.content_blocker_profile_loaded(profile, id);
                #[cfg(target_os = "macos")]
                if !profile.is_incognito() {
                    self.fetch_extensions(profile);
                }
                self.mark_dirty();
                self.note_profile_loaded(profile);
                self.note_profile_reloaded(profile);
                self.page_icons_profile_opened();
            }
            Err(problem) => {
                if let ExpectedProfile::Private {
                    original,
                    original_engine,
                    ..
                } = &expected
                    && (matches!(problem, EngineError::UnknownProfile(id) if id == *original_engine)
                        || self.engine().is_some_and(|engine| {
                            engine_profile_gone(engine.as_ref(), *original_engine)
                        }))
                {
                    self.recover_stale_engine_profile(*original_engine, original);
                    let _ = self.resolve_profile(original);
                    self.mark_dirty();
                    return;
                }
                self.profile_failed(profile, &problem);
            }
        }
    }

    fn profile_failed(&self, profile: &ProfileId, problem: &EngineError) {
        log::warn!("{profile} didn't load in the engine: {problem}");
        *self
            .bridge
            .lock()
            .profile_failures
            .entry(profile.clone())
            .or_default() += 1;
        self.mark_dirty();
    }

    fn materialize(
        &self,
        state: &BrowserState,
        tab: &TabId,
        window: &WindowId,
        engine_window: EngineWindowId,
        engine: &Arc<dyn BrowserEngine>,
    ) -> Option<EngineTabId> {
        if state
            .tab(tab.as_str())
            .is_some_and(|t| matches!(t.page.kind, PageKind::Frozen { .. }))
        {
            return None;
        }
        if self.materialize_webkit(state, tab) {
            return None;
        }
        if let Some(known) = self.engine_tab(tab) {
            return Some(known);
        }
        {
            let bridge = self.bridge.lock();
            if bridge.pending_restores.contains_key(tab)
                || bridge.closing_rows.contains(tab)
                || bridge.placeholders.get(window) == Some(tab)
            {
                return None;
            }
        }
        let listed = state.tab(tab.as_str())?;
        let candidate_url = listed
            .live
            .navigation
            .as_deref()
            .filter(|url| !url.is_empty())
            .unwrap_or(&listed.url);
        if self.plugins_discovering()
            && ardia_ui::InternalPage::of(candidate_url).is_none()
            && ardia_ui::plugins::overlays::plugin_page_name(candidate_url).is_some()
        {
            return None;
        }
        let profile = self.resolve_profile(&listed.profile_id)?;
        let restore = listed
            .page
            .pending_restore()
            .filter(|_| !listed.is_incognito())
            .map(str::to_owned);
        if let Some(key) = restore {
            self.restore_through_engine(tab, &key, &listed.profile_id, engine);
            return None;
        }
        if self.restore_saved_history(listed, engine) {
            return None;
        }
        if self.engine_profile(&listed.profile_id) != Some(profile) {
            let _ = self.resolve_profile(&listed.profile_id);
            return None;
        }
        let url = listed
            .live
            .navigation
            .clone()
            .unwrap_or_else(|| listed.url.clone());
        let internal = ardia_ui::InternalPage::of(&url);
        let plugin_page = self
            .plugin_page_title(&url)
            .filter(|_| internal.is_none())
            .map(|title| (url.clone(), title));
        let url = if internal.is_some() || plugin_page.is_some() {
            String::new()
        } else {
            ardia_state::omnibox::url::to_engine_url(&url)
        };
        match engine.open_tab(
            engine_window,
            OpenTab {
                url,
                profile,
                foreground: false,
            },
        ) {
            Ok(engine_tab) => {
                self.bind_tab_in(tab, engine_tab, window, Some(profile));
                self.note_page_opened(listed);
                self.tag_for_restore(tab, engine_tab, &listed.profile_id, engine);
                if let Some(page) = internal {
                    self.show_internal_page(tab, &page);
                }
                if let Some((url, title)) = plugin_page {
                    self.show_plugin_page(tab, &url, title);
                }
                Some(engine_tab)
            }
            Err(problem) => {
                log::warn!("{tab} couldn't open its page: {problem}");
                self.handle_stale_profile(engine.as_ref(), profile, &listed.profile_id, &problem);
                None
            }
        }
    }

    pub(crate) fn begin_restore(&self, tab: &TabId) -> u64 {
        let mut bridge = self.bridge.lock();
        bridge.next_restore += 1;
        let generation = bridge.next_restore;
        bridge.pending_restores.insert(tab.clone(), generation);
        generation
    }

    fn restore_through_engine(
        &self,
        tab: &TabId,
        key: &str,
        profile: &ProfileId,
        engine: &Arc<dyn BrowserEngine>,
    ) {
        let Some(folder) = self.service_profile_dir(profile) else {
            return;
        };
        let generation = self.begin_restore(tab);
        let reply = engine.call_service(
            "ac_tab_restore_take",
            &folder,
            &json!({ "key": key, "keep": true }).to_string(),
        );
        let engine = engine.clone();
        let me = self.weak();
        let tab = tab.clone();
        self.spawn(async move {
            let saved = reply.await.ok();
            let entry = saved
                .as_ref()
                .and_then(|reply| reply.get("entry"))
                .and_then(Value::as_i64);
            if let Some(me) = me.upgrade()
                && me.finish_restore(&tab, generation, saved)
                && let Some(entry) = entry
            {
                let _ = engine
                    .call_service(
                        "ac_tab_restore_forget",
                        &folder,
                        &json!({ "entry": entry }).to_string(),
                    )
                    .await;
            }
        });
    }

    pub(crate) fn finish_restore(
        &self,
        tab: &TabId,
        generation: u64,
        saved: Option<Value>,
    ) -> bool {
        {
            let mut bridge = self.bridge.lock();
            if bridge.pending_restores.get(tab).copied() != Some(generation) {
                return false;
            }
            bridge.pending_restores.remove(tab);
        }
        let state = self.store().snapshot();
        let (Some(listed), Some(engine)) = (state.tab(tab.as_str()), self.engine()) else {
            return false;
        };
        if matches!(listed.page.kind, PageKind::Asleep | PageKind::Frozen { .. })
            || self.engine_tab(tab).is_some()
            || !engine.is_started()
        {
            return false;
        }
        let (Some(engine_window), Some(profile)) = (
            self.engine_window(&listed.window_id),
            self.engine_profile(&listed.profile_id),
        ) else {
            self.mark_dirty();
            return false;
        };
        let state_text = saved
            .as_ref()
            .and_then(|value| value.get("state"))
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty());
        let into_empty_strip = self.strip_is_empty(&state, &listed.window_id, &listed.profile_id);
        let reopening = listed.page.pending_restore().is_some();
        let restored = match state_text {
            Some(text) => match engine.restore_tab(engine_window, Some(text), profile, false) {
                Ok(tab) => tab,
                Err(problem) => {
                    log::warn!("{tab} couldn't restore its saved page: {problem}");
                    if self.handle_stale_profile(
                        engine.as_ref(),
                        profile,
                        &listed.profile_id,
                        &problem,
                    ) {
                        return false;
                    }
                    None
                }
            },
            None => None,
        };
        if let Some(engine_tab) = restored {
            let _ = engine.tab_command(engine_tab, ardia_engine::TabCommand::LoadIfNeeded);
        }
        let navigation = listed.live.navigation.clone().filter(|url| !url.is_empty());
        let internal = ardia_ui::InternalPage::of(navigation.as_deref().unwrap_or(&listed.url));
        let plugin_page = internal
            .is_none()
            .then(|| navigation.clone().unwrap_or_else(|| listed.url.clone()))
            .and_then(|url| self.plugin_page_title(&url).map(|title| (url, title)));
        let navigation = navigation.filter(|_| internal.is_none() && plugin_page.is_none());
        if !reopening && saved.is_some() && internal.is_none() && plugin_page.is_none() {
            ardia_telemetry::counts::count(if restored.is_some() {
                crate::saved_history::LAUNCH_HISTORY_RESTORED
            } else {
                crate::saved_history::LAUNCH_HISTORY_MISSING
            });
        }
        let engine_tab = match restored {
            Some(engine_tab) => {
                if let Some(url) = navigation.as_deref() {
                    let target = ardia_state::omnibox::url::to_engine_url(url);
                    if let Err(problem) = engine.load_url(engine_tab, &target, true) {
                        log::warn!("{tab} couldn't load {url} after it was restored: {problem}");
                    }
                }
                Some(engine_tab)
            }
            None => match engine.open_tab(
                engine_window,
                OpenTab {
                    url: match (&internal, &plugin_page) {
                        (None, None) => ardia_state::omnibox::url::to_engine_url(
                            &navigation.unwrap_or_else(|| listed.url.clone()),
                        ),
                        _ => String::new(),
                    },
                    profile,
                    foreground: false,
                },
            ) {
                Ok(engine_tab) => Some(engine_tab),
                Err(problem) => {
                    log::warn!("{tab} couldn't reopen its page: {problem}");
                    self.handle_stale_profile(
                        engine.as_ref(),
                        profile,
                        &listed.profile_id,
                        &problem,
                    );
                    None
                }
            },
        };
        if let Some(engine_tab) = engine_tab {
            self.bind_tab(tab, engine_tab, &listed.window_id);
            let hidden = state
                .window(listed.window_id.as_str())
                .is_none_or(|window| !shown_tabs(&state, window).contains(tab));
            if hidden {
                let _ = engine.note_shown(engine_tab, false);
                self.park_hidden_page(
                    engine_window,
                    engine_tab,
                    into_empty_strip && restored.is_none(),
                );
            }
            self.tag_for_restore(tab, engine_tab, &listed.profile_id, &engine);
            if reopening && internal.is_none() && plugin_page.is_none() {
                self.bridge
                    .lock()
                    .lifecycle
                    .reopening
                    .insert(tab.clone(), crate::counted::token());
            }
            if let Some(page) = internal.as_ref() {
                self.show_internal_page(tab, page);
            }
            if let Some((url, title)) = plugin_page {
                self.show_plugin_page(tab, &url, title);
            }
        }
        self.mark_dirty();
        restored.is_some()
    }

    pub(crate) fn note_reopened_page(&self, event: &EngineEvent) {
        let (EngineEvent::UrlChanged {
            tab: engine_tab, ..
        }
        | EngineEvent::NavigationStateChanged {
            tab: engine_tab, ..
        }) = event
        else {
            return;
        };
        let Some(tab) = self.state_tab(*engine_tab) else {
            return;
        };
        if !self.bridge.lock().lifecycle.reopening.contains_key(&tab) {
            return;
        }
        let Some(info) = self
            .engine()
            .and_then(|engine| engine.tab_info(*engine_tab).ok())
        else {
            return;
        };
        if info.url.is_empty() || ardia_state::tabs::is_blank_address(&info.url) {
            return;
        }
        let Some(consent) = self.bridge.lock().lifecycle.reopening.remove(&tab) else {
            return;
        };
        ardia_telemetry::counts::add_for(consent.as_ref(), "reopened_pages", 1);
        if info.can_go_back {
            ardia_telemetry::counts::add_for(consent.as_ref(), "reopened_pages_with_back", 1);
        }
    }

    fn tag_for_restore(
        &self,
        tab: &TabId,
        engine_tab: EngineTabId,
        profile: &ProfileId,
        engine: &Arc<dyn BrowserEngine>,
    ) {
        if profile.is_incognito() {
            return;
        }
        self.bridge
            .lock()
            .lifecycle
            .history_bound
            .insert(tab.clone());
        let Ok(info) = engine.tab_info(engine_tab) else {
            return;
        };
        let Some(folder) = self.service_profile_dir(profile) else {
            return;
        };
        let reply = engine.call_service(
            "ac_tab_restore_tag",
            &folder,
            &json!({ "tab": info.tab_id, "key": tab.as_str() }).to_string(),
        );
        self.spawn(async move {
            if let Err(problem) = reply.await {
                log::debug!("the page couldn't be tagged for reopening: {problem}");
            }
        });
    }

    pub(crate) fn bind_tab(&self, tab: &TabId, engine_tab: EngineTabId, window: &WindowId) {
        self.bind_tab_in(tab, engine_tab, window, None);
    }

    pub(crate) fn bind_tab_in(
        &self,
        tab: &TabId,
        engine_tab: EngineTabId,
        window: &WindowId,
        known_profile: Option<EngineProfileId>,
    ) {
        let state = self.store().snapshot();
        let engine = self.engine();
        let listed = state.tab(tab.as_str());
        let resuming = listed.is_some_and(|tab| crate::media::can_resume_discarded_page(tab));
        let native = if known_profile.is_none() || resuming {
            engine
                .as_ref()
                .and_then(|engine| engine.tab_info(engine_tab).ok())
        } else {
            None
        };
        let profile = known_profile
            .or_else(|| native.as_ref().and_then(|info| info.profile))
            .or_else(|| self.bridge.lock().profiles.engine_of(&listed?.profile_id));
        let (replaced, woke) = {
            let mut bridge = self.bridge.lock();
            let prev = bridge.tabs.by_left(tab).copied();
            bridge.tabs.insert(tab.clone(), engine_tab);
            bridge.tab_homes.insert(tab.clone(), window.clone());
            match profile {
                Some(profile) => {
                    bridge.tab_profiles.insert(tab.clone(), profile);
                    let epoch = bridge.profiles.epoch(profile);
                    bridge
                        .tab_engine_profiles
                        .insert(tab.clone(), (profile, epoch));
                }
                None => {
                    bridge.tab_profiles.remove(tab);
                    bridge.tab_engine_profiles.remove(tab);
                }
            }
            let fresh = prev != Some(engine_tab);
            let replaced = prev.is_some() && fresh;
            let woke = fresh
                && resuming
                && native
                    .as_ref()
                    .is_some_and(|info| !info.closed && !info.discarded);
            let applied = bridge.applied.entry(tab.clone()).or_default();
            if woke {
                applied.asleep = false;
            }
            let confirmed_open = native
                .as_ref()
                .is_some_and(|info| info.tab_id > 0 && !info.closed);
            if confirmed_open
                && let Some(listed) = listed
                && profile.is_some()
                && bridge.profiles.engine_of(&listed.profile_id) == profile
                && state
                    .window(listed.window_id.as_str())
                    .is_some_and(|w| shown_tabs(&state, w).contains(tab))
            {
                bridge.stale_profile_recoveries.remove(&listed.profile_id);
            }
            bridge.pending_restores.remove(tab);
            if replaced || woke {
                bridge.media.waiting_for_wake.remove(tab);
            }
            if fresh
                && resuming
                && native
                    .as_ref()
                    .is_some_and(|info| info.discarded && !info.closed)
            {
                bridge.media.waiting_for_wake.insert(tab.clone());
            }
            (replaced, woke)
        };
        if replaced {
            self.end_upload_arms_for_unbound_tab(tab);
            self.clear_page_media(tab);
        }
        if let Some(engine) = engine.as_ref()
            && self.backend() == EngineBackend::Mac
        {
            let color = contents_background(&state, window, self.system_dark());
            let applied = apply_contents_background(engine.as_ref(), engine_tab, color);
            if let Some(settings) = self.bridge.lock().applied.get_mut(tab) {
                settings.contents_background = applied.then_some(color);
            }
            if applied {
                ardia_telemetry::counts::count("tab_loading_backdrops_applied");
            }
        }
        self.note_tab_had_page(tab);
        self.dispatch_quietly(Action::UpdatePage {
            tab: tab.clone(),
            update: PageUpdate {
                engine_tab_id: Some(Some(engine_tab.to_string())),
                discarded: woke.then_some(false),
                ..PageUpdate::default()
            },
        });
        if let Some(engine) = engine {
            let _ = engine.tab_command(engine_tab, TabCommand::DeliverHeldPageMessages);
        }
        self.flush_hard_reload(tab, engine_tab, true);
        self.mark_dirty();
    }

    pub(crate) fn flush_hard_reload(
        &self,
        tab: &TabId,
        engine_tab: EngineTabId,
        defer_if_opening: bool,
    ) {
        if !self.bridge.lock().hard_reload_on_bind.contains(tab) {
            return;
        }
        let Some(engine) = self.engine() else {
            return;
        };
        if self.engine_tab(tab) != Some(engine_tab) {
            return;
        }
        match engine.reload_ignoring_cache(engine_tab) {
            Ok(()) => {
                self.bridge.lock().hard_reload_on_bind.remove(tab);
            }
            Err(EngineError::Failed(message))
                if defer_if_opening && message.contains("still opening") => {}
            Err(problem) if problem.is_gone() => {}
            Err(problem) => {
                self.bridge.lock().hard_reload_on_bind.remove(tab);
                log::warn!("{tab} couldn't hard reload after materializing: {problem}");
            }
        }
    }

    fn cancel_scroll_for_engine_tab(&self, engine_tab: EngineTabId) {
        #[cfg(target_os = "macos")]
        {
            let Some(side) = self.side() else {
                return;
            };
            let handle = side
                .borrow()
                .views
                .get(&engine_tab)
                .map(|view| view.handle().0.cast_const());
            if let Some(handle) = handle {
                unsafe {
                    crate::scroll_phase::cancel_for_ancestor_view_ptr(handle);
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = engine_tab;
    }

    pub(crate) fn unbind_tab(&self, tab: &TabId) {
        let engine_tab = {
            let mut bridge = self.bridge.lock();
            let engine_tab = bridge.tabs.remove_left(tab);
            bridge.tab_homes.remove(tab);
            bridge.tab_profiles.remove(tab);
            bridge.tab_engine_profiles.remove(tab);
            bridge.applied.remove(tab);
            bridge.media.waiting_for_wake.remove(tab);
            bridge.icon_themes.remove(tab);
            bridge.icon_urls.remove(tab);
            bridge.favicon_pages.remove(tab);
            bridge.readers.remove(tab);
            bridge.devtools_open.remove(tab);
            bridge.pending_restores.remove(tab);
            for shown in bridge.shown.values_mut() {
                shown.retain(|known| known != tab);
            }
            if let Some(engine_tab) = engine_tab {
                bridge
                    .engine_active
                    .retain(|_, active| *active != engine_tab);
            }
            engine_tab
        };
        if engine_tab.is_some() {
            self.clear_page_media(tab);
        }
        if let Some(engine_tab) = engine_tab {
            self.cancel_scroll_for_engine_tab(engine_tab);
            self.drop_tab_held_prompts(engine_tab);
            if let Some(side) = self.side() {
                let (view, devtools) = {
                    let mut side = side.borrow_mut();
                    (
                        side.views.remove(&engine_tab),
                        side.devtools.remove(&engine_tab),
                    )
                };
                drop((view, devtools));
            }
        }
        if engine_tab.is_some() {
            self.end_upload_arms_for_unbound_tab(tab);
        }
        if engine_tab.is_some() && self.store().snapshot().tab(tab.as_str()).is_some() {
            self.dispatch_quietly(Action::UpdatePage {
                tab: tab.clone(),
                update: PageUpdate {
                    engine_tab_id: Some(None),
                    loading: Some(false),
                    ..PageUpdate::default()
                },
            });
        }
    }

    pub(crate) fn duplicate_in_engine(&self, source: &TabId, copy: &TabId) {
        let state = self.store().snapshot();
        let (Some(listed), Some(engine)) = (state.tab(copy.as_str()), self.engine()) else {
            return;
        };
        let live = ardia_state::pin_share::live_page_of(&state, source);
        let (Some(source_tab), Some(engine_window), Some(profile)) = (
            self.engine_tab(&live),
            self.engine_window(&listed.window_id),
            self.engine_profile(&listed.profile_id),
        ) else {
            return;
        };
        match engine.duplicate_tab(engine_window, source_tab, profile, false) {
            Ok(Some(engine_tab)) => {
                self.bind_tab_in(copy, engine_tab, &listed.window_id, Some(profile))
            }
            Ok(None) => log::debug!("the engine didn't copy {source}'s history"),
            Err(problem) => log::warn!("{source} couldn't be copied: {problem}"),
        }
    }

    fn apply_tab_settings(&self, state: &BrowserState, engine: &Arc<dyn BrowserEngine>) {
        let mapped: Vec<(TabId, EngineTabId, Applied)> = {
            let bridge = self.bridge.lock();
            bridge
                .tabs
                .iter()
                .map(|(tab, engine_tab)| {
                    (
                        tab.clone(),
                        *engine_tab,
                        bridge.applied.get(tab).copied().unwrap_or_default(),
                    )
                })
                .collect()
        };
        let shown: HashSet<TabId> = self
            .bridge
            .lock()
            .shown
            .values()
            .flatten()
            .cloned()
            .collect();
        let system_dark = self.system_dark();
        let mut backgrounds = HashMap::new();
        for (tab, engine_tab, applied) in mapped {
            let Some(listed) = state.tab(tab.as_str()) else {
                continue;
            };
            let mut next = applied;
            if self.backend() == EngineBackend::Mac {
                let color = *backgrounds
                    .entry(&listed.window_id)
                    .or_insert_with(|| contents_background(state, &listed.window_id, system_dark));
                if applied.contents_background != Some(color)
                    && apply_contents_background(engine.as_ref(), engine_tab, color)
                {
                    next.contents_background = Some(color);
                }
            }
            let silenced = ardia_state::mute::silenced(state, listed);
            if silenced != applied.muted && engine.set_muted(engine_tab, silenced).is_ok() {
                next.muted = silenced;
            }
            if (listed.zoom - applied.zoom).abs() > 1e-6
                && engine.set_zoom(engine_tab, listed.zoom).is_ok()
            {
                next.zoom = listed.zoom;
            }
            let pinned = listed.is_pinned();
            if pinned != applied.pinned
                && let Some(engine_window) = self.engine_window(&listed.window_id)
            {
                let index = state
                    .profile_index(&listed.window_id, &listed.profile_id, &tab)
                    .unwrap_or(0);
                if engine
                    .place_tab(engine_window, engine_tab, index as i32, pinned)
                    .is_ok()
                {
                    next.pinned = pinned;
                }
            }
            let asleep = matches!(listed.page.kind, PageKind::Asleep | PageKind::Frozen { .. })
                && !shown.contains(&tab);
            let mut stays_asleep = asleep;
            if asleep && !applied.asleep {
                if listed.page.kind == PageKind::Asleep {
                    stays_asleep = self.sleep_when_asked(listed, engine_tab, engine);
                } else if engine.discard(engine_tab).unwrap_or(false) {
                    self.suspend_media_for_discard(&tab);
                }
            }
            next.asleep = stays_asleep;
            if next != applied {
                self.bridge.lock().applied.insert(tab, next);
            }
        }
    }
}

impl AppCoordinator {
    pub(crate) fn forget_closed_window(&self, window: &WindowId) {
        crate::little_handoff::closed(window);
        self.close_popup(window);
        self.shut_side_panel(window);
        let mut bridge = self.bridge.lock();
        bridge.toolbar_snapshots.remove(window);
        bridge.snapshots_pending.remove(window);
        bridge.pin_dialogs.remove(window);
    }
}

impl crate::coordinator::Bridge {
    pub(crate) fn profile_generation(&self, profile: &ProfileId) -> u64 {
        self.profile_generations.get(profile).copied().unwrap_or(0)
    }

    pub(crate) fn bump_profile_generation(&mut self, profile: &ProfileId) -> u64 {
        let next = self.profile_generation(profile).wrapping_add(1);
        self.profile_generations.insert(profile.clone(), next);
        next
    }

    pub(crate) fn forget_closed_tabs(&mut self, open: impl Fn(&TabId) -> bool) {
        self.media_access.retain(|tab, _| open(tab));
        self.scrolled_down.retain(|tab| open(tab));
        self.back_to_new_tab.retain(|tab| open(tab));
        self.new_tab_shown.retain(|tab, _| open(tab));
        self.replace_notes.retain(|tab, _| open(tab));
        self.action_states.retain(|tab, _| open(tab));
        self.hard_reload_on_bind.retain(|tab| open(tab));
        self.site.keep_tabs(&open);
        self.typed_redirects.keep_tabs(&open);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProfileStatus {
    Live,
    Gone,
    Indeterminate,
}

pub(crate) fn profile_info_status(
    result: &ardia_engine::EngineResult<ardia_engine::ProfileInfo>,
) -> ProfileStatus {
    match result {
        Ok(info) if !info.destroyed => ProfileStatus::Live,
        Ok(_) => ProfileStatus::Gone,
        Err(problem) if problem.is_gone() => ProfileStatus::Gone,
        Err(_) => ProfileStatus::Indeterminate,
    }
}

pub(crate) fn engine_profile_status(
    engine: &dyn BrowserEngine,
    id: EngineProfileId,
) -> ProfileStatus {
    profile_info_status(&engine.profile_info(id))
}

pub(crate) fn engine_profile_gone(engine: &dyn BrowserEngine, id: EngineProfileId) -> bool {
    engine_profile_status(engine, id) == ProfileStatus::Gone
}

pub(crate) fn canonical_profile_folder(state: &BrowserState, profile: &ProfileId) -> String {
    chromium_profile_folder(&state.engine_profile(profile))
}

fn changed_profile(
    state: &BrowserState,
    profiles: &crate::maps::ProfileMap,
    profile_keys: &std::collections::HashMap<ProfileId, String>,
    tab: &TabId,
    bound: Option<EngineProfileId>,
) -> bool {
    bound.is_some_and(|bound| {
        state.tab(tab.as_str()).is_some_and(|listed| {
            if let Some(target) = profiles.engine_of(&listed.profile_id) {
                target != bound
            } else {
                let wanted = canonical_profile_folder(state, &listed.profile_id);
                !profile_keys.iter().any(|(other, key)| {
                    !other.is_incognito()
                        && chromium_profile_folder(key) == wanted
                        && profiles.engine_of(other) == Some(bound)
                })
            }
        })
    })
}

pub fn chromium_profile_folder(engine_profile: &str) -> String {
    if engine_profile.is_empty() {
        "Default".to_owned()
    } else if engine_profile == "Default" || engine_profile.starts_with("Profile ") {
        engine_profile.to_owned()
    } else {
        format!("Profile {engine_profile}")
    }
}

#[cfg(test)]
mod little_frame_tests {
    use super::*;

    #[test]
    fn little_ardia_engine_windows_open_at_the_saved_size() {
        let frame = little_ardia_frame([900.0, 640.0]);
        assert_eq!((frame.width, frame.height), (900.0, 640.0));
        let broken = little_ardia_frame([f64::NAN, -4.0]);
        assert_eq!((broken.width, broken.height), (900.0, 640.0));
    }

    fn coordinator_with_mock() -> (Arc<AppCoordinator>, Arc<ardia_engine::MockBrowserEngine>) {
        coordinator_with_backend(EngineBackend::Mock)
    }

    fn coordinator_with_backend(
        backend: EngineBackend,
    ) -> (Arc<AppCoordinator>, Arc<ardia_engine::MockBrowserEngine>) {
        let store = Arc::new(ardia_state::BrowserStore::in_memory(
            BrowserState::from_session(
                ardia_state::persistence::session::SessionData::fresh(Default::default()),
                1_795_000_000_000,
            ),
            ardia_state::ids::IdGen::with_launch("reconcile"),
        ));
        let engine = Arc::new(ardia_engine::MockBrowserEngine::started().reporting(backend));
        let app = AppCoordinator::new(
            store,
            engine.clone(),
            crate::coordinator::CoordinatorConfig {
                scratch: true,
                ..Default::default()
            },
        );
        app.set_waker(|| {});
        app.start();
        for _ in 0..12 {
            if app.pump().rounds == 0 {
                break;
            }
        }
        (app, engine)
    }

    #[test]
    fn an_existing_chromium_tab_refreshes_its_loading_color_after_appearance_changes() {
        use ardia_engine::mock::MockCall;
        use ardia_state::settings::SettingsPatch;

        let (app, engine) = coordinator_with_backend(EngineBackend::Mac);
        let window = app.store().snapshot().window_order[0].clone();
        let set_appearance = |appearance| {
            app.dispatch_action(Action::UpdateSettings {
                patch: SettingsPatch::new().set("appearance", appearance),
                from_sync: false,
            })
            .unwrap();
            app.pump();
        };
        set_appearance("light");
        let tab = app
            .dispatch_action(Action::NewTab {
                window,
                tab: ardia_state::actions::NewTab {
                    url: Some("https://page.example/".into()),
                    ..Default::default()
                },
            })
            .unwrap()
            .tab
            .unwrap();
        app.pump();
        let bound = app
            .engine_tab(&tab)
            .expect("tab is bound before the switch");
        let colors = || {
            engine
                .calls()
                .into_iter()
                .filter_map(|call| match call {
                    MockCall::Tab(id, TabCommand::SetContentsBackgroundColor { color })
                        if id == bound =>
                    {
                        color
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let light = colors();
        assert_eq!(light.len(), 1);
        set_appearance("dark");
        let dark = colors();
        assert_eq!(dark.len(), 2);
        assert_eq!(app.engine_tab(&tab), Some(bound));
        assert!(dark[1].r < light[0].r);
        app.reconcile();
        assert_eq!(colors(), dark);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn menu_shared_profile_binding_starts_loading_extensions() {
        let (app, engine) = coordinator_with_mock();
        let default = app.store().snapshot().profile_order[0].clone();
        let engine_profile = app.engine_profile(&default).expect("loaded default");
        let work = app
            .dispatch_action(Action::CreateProfile {
                name: "Work".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .unwrap();
        app.dispatch_action(Action::ShareProfileData {
            profile: work.clone(),
            with: default,
        })
        .unwrap();
        assert_eq!(app.engine_profile(&work), None);
        let calls_before = engine.calls().len();
        assert_eq!(app.resolve_profile(&work), Some(engine_profile));
        assert!(engine.calls()[calls_before..].iter().any(|call| matches!(
            call,
            ardia_engine::mock::MockCall::Service { name, .. } if name == "ac_extensions_list"
        )));
    }

    #[test]
    fn shared_profile_shortcut_resumes_waiting_download_settings() {
        let (app, engine) = coordinator_with_mock();
        let default = app.store().snapshot().profile_order[0].clone();
        let work = app
            .dispatch_action(Action::CreateProfile {
                name: "Work".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .unwrap();
        app.dispatch_action(Action::ShareProfileData {
            profile: work.clone(),
            with: default,
        })
        .unwrap();
        assert_eq!(app.engine_profile(&work), None);
        let calls_before = engine.calls().len();
        let _ = app.cached_download_settings(&work);
        for _ in 0..12 {
            if app.pump().rounds == 0 {
                break;
            }
        }
        assert!(app.engine_profile(&work).is_some());
        assert!(
            engine.calls()[calls_before..].iter().any(|call| matches!(
                call,
                ardia_engine::mock::MockCall::Service { name, .. } if name == "ac_downloads_settings"
            )),
            "shared-profile shortcut must resume waiting download settings via note_profile_loaded"
        );
    }

    #[test]
    fn stale_private_profile_reply_is_discarded_after_original_shares_data() {
        let (app, _) = coordinator_with_mock();
        let window = app.store().snapshot().window_order[0].clone();
        let default = app.store().snapshot().profile_order[0].clone();
        let work = app
            .dispatch_action(Action::CreateProfile {
                name: "Work".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .unwrap();
        app.dispatch_action(Action::SwitchProfile {
            window: window.clone(),
            profile: work.clone(),
        })
        .unwrap();
        for _ in 0..12 {
            if app.pump().rounds == 0 {
                break;
            }
        }
        let old_work_engine = app.engine_profile(&work).expect("work loaded");
        let old_folder = app.store().snapshot().engine_profile(&work);
        let private_work = ProfileId::incognito(&window, &work);
        let stale_wait_id = {
            let mut bridge = app.bridge.lock();
            bridge.next_profile_wait += 1;
            let id = bridge.next_profile_wait;
            bridge.extension_watched.insert(private_work.clone());
            bridge.profile_waits.insert(private_work.clone(), id);
            id
        };

        app.dispatch_action(Action::ShareProfileData {
            profile: work.clone(),
            with: default,
        })
        .unwrap();
        for _ in 0..12 {
            if app.pump().rounds == 0 {
                break;
            }
        }

        assert!(!app.bridge.lock().extension_watched.contains(&private_work));

        let newer_wait_id = {
            let mut bridge = app.bridge.lock();
            bridge.next_profile_wait += 1;
            let id = bridge.next_profile_wait;
            bridge.profile_waits.insert(private_work.clone(), id);
            id
        };

        let stale_private_engine = EngineProfileId::from_raw(999).unwrap();
        app.profile_ready(
            &private_work,
            stale_wait_id,
            ExpectedProfile::Private {
                original: work,
                original_engine: old_work_engine,
                expected_folder: old_folder,
            },
            Ok(stale_private_engine),
        );
        assert_eq!(
            app.engine_profile(&private_work),
            None,
            "late private completion from pre-share storage must be discarded"
        );
        assert_eq!(
            app.bridge.lock().profile_waits.get(&private_work),
            Some(&newer_wait_id),
            "a superseded private reply must not clear a newer pending private load"
        );
    }

    #[test]
    fn sharing_a_profile_clears_stale_cached_download_settings() {
        let (app, engine) = coordinator_with_mock();
        engine.set_service_handler("ac_downloads_settings", |profile_dir, _| {
            let folder = if profile_dir.ends_with("Default") {
                "/tmp/personal-downloads"
            } else {
                "/tmp/work-downloads"
            };
            Ok(json!({
                "folder": folder,
                "askWhereToSave": false,
                "managed": false
            }))
        });
        let window = app.store().snapshot().window_order[0].clone();
        let default = app.store().snapshot().profile_order[0].clone();
        let work = app
            .dispatch_action(Action::CreateProfile {
                name: "Work".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .unwrap();
        app.dispatch_action(Action::SwitchProfile {
            window,
            profile: work.clone(),
        })
        .unwrap();
        for _ in 0..12 {
            if app.pump().rounds == 0 {
                break;
            }
        }
        let _ = app.cached_download_settings(&work);
        for _ in 0..12 {
            if app.pump().rounds == 0 {
                break;
            }
        }
        assert_eq!(
            app.cached_download_settings(&work)
                .map(|settings| settings.folder),
            Some("/tmp/work-downloads".to_owned())
        );

        app.dispatch_action(Action::ShareProfileData {
            profile: work.clone(),
            with: default,
        })
        .unwrap();
        for _ in 0..12 {
            if app.pump().rounds == 0 {
                break;
            }
        }
        assert_eq!(
            app.cached_download_settings(&work),
            None,
            "sharing a profile clears stale cached download settings and triggers a fresh read"
        );
        for _ in 0..12 {
            if app.pump().rounds == 0 {
                break;
            }
        }
        assert_eq!(
            app.cached_download_settings(&work)
                .map(|settings| settings.folder),
            Some("/tmp/personal-downloads".to_owned()),
            "after sharing, download settings reflect the shared profile's folder"
        );
    }

    #[test]
    fn binding_a_pre_share_engine_tab_records_the_engines_actual_profile_and_retires_it() {
        let (app, engine) = coordinator_with_mock();
        let window = app.store().snapshot().window_order[0].clone();
        let engine_window = app.engine_window(&window).expect("engine window");
        let default = app.store().snapshot().profile_order[0].clone();
        let default_engine = app.engine_profile(&default).expect("default loaded");
        let work = app
            .dispatch_action(Action::CreateProfile {
                name: "Work".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .unwrap();
        let work_sibling = app
            .dispatch_action(Action::CreateProfile {
                name: "Work Sibling".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .unwrap();
        app.dispatch_action(Action::ShareProfileData {
            profile: work_sibling,
            with: work.clone(),
        })
        .unwrap();
        app.dispatch_action(Action::SwitchProfile {
            window: window.clone(),
            profile: work.clone(),
        })
        .unwrap();
        for _ in 0..12 {
            if app.pump().rounds == 0 {
                break;
            }
        }
        let old_work_engine = app.engine_profile(&work).expect("work loaded");
        assert_ne!(old_work_engine, default_engine);

        app.dispatch_action(Action::ShareProfileData {
            profile: work.clone(),
            with: default,
        })
        .unwrap();
        for _ in 0..12 {
            if app.pump().rounds == 0 {
                break;
            }
        }
        assert_eq!(app.engine_profile(&work), Some(default_engine));

        let pre_share_engine_tab = engine
            .open_tab(
                engine_window,
                OpenTab {
                    url: "https://pending-link.example/".into(),
                    profile: old_work_engine,
                    foreground: false,
                },
            )
            .expect("pre-share engine tab");
        assert_eq!(
            engine.tab_info(pre_share_engine_tab).unwrap().profile,
            Some(old_work_engine)
        );

        let link_tab = app
            .dispatch_action(Action::NewTab {
                window: window.clone(),
                tab: ardia_state::actions::NewTab {
                    url: Some("https://pending-link.example/".into()),
                    profile: Some(work),
                    ..Default::default()
                },
            })
            .unwrap()
            .tab
            .expect("link tab");
        app.bind_tab(&link_tab, pre_share_engine_tab, &window);
        assert_eq!(
            app.bridge.lock().tab_profiles.get(&link_tab).copied(),
            Some(old_work_engine),
            "bind_tab must record the engine tab's actual profile rather than the refreshed cache"
        );
        for _ in 0..12 {
            if app.pump().rounds == 0 {
                break;
            }
        }
        let replacement = app
            .engine_tab(&link_tab)
            .expect("link tab reopened in shared profile");
        assert_ne!(
            replacement, pre_share_engine_tab,
            "changed_profile retires a pre-share link tab once bind_tab records its real engine profile"
        );
        assert_eq!(
            engine.tab_info(replacement).unwrap().profile,
            Some(default_engine)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tab_lifecycle::tests::World;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn a_restore_from_before_close_cannot_load_a_pins_previous_url() {
        let world = World::new(1);
        let tab = &world.hidden[0];
        let old_url = "https://away.example/";
        world
            .app
            .dispatch_action(Action::SetPin {
                tab: tab.clone(),
                pin: Some(ardia_state::model::TabPin::Row),
            })
            .unwrap();
        let pinned = world.app.store().snapshot().tabs[tab].url.clone();
        world
            .app
            .dispatch_action(Action::Navigate {
                tab: tab.clone(),
                input: old_url.into(),
            })
            .unwrap();
        world.pump();
        let profile = world.app.store().snapshot().tabs[tab].profile_id.clone();
        assert_eq!(world.app.store().snapshot().tabs[tab].url, old_url);
        world.app.unbind_tab(tab);

        let consumed = Arc::new(AtomicBool::new(false));
        let consumed_by_take = consumed.clone();
        world
            .engine
            .set_service_handler("ac_tab_restore_take", move |_, args| {
                let keep = args["keep"].as_bool().unwrap_or(false);
                consumed_by_take.store(!keep, Ordering::Relaxed);
                Ok(json!({ "state": json!([old_url]).to_string(), "entry": 41 }))
            });
        let consumed_by_forget = consumed.clone();
        world
            .engine
            .set_service_handler("ac_tab_restore_forget", move |_, _| {
                consumed_by_forget.store(true, Ordering::Relaxed);
                Ok(json!({}))
            });
        world.engine.gate().hold_services(&["ac_tab_restore_take"]);
        let engine: Arc<dyn BrowserEngine> = world.engine.clone();
        world
            .app
            .restore_through_engine(tab, "old-history", &profile, &engine);
        let held = world.engine.gate().held();
        assert_eq!(held.len(), 1);

        world
            .app
            .dispatch_action(Action::CloseTabs {
                tabs: vec![tab.clone()],
                last_closes_window: false,
            })
            .unwrap();
        assert!(world.app.store().snapshot().tabs[tab].page.is_asleep());
        world
            .app
            .dispatch_action(Action::ActivateTab { tab: tab.clone() })
            .unwrap();
        assert!(world.engine.gate().release(held[0].id));
        world.app.poll_parked();
        world.pump();

        let info = world.engine.tab_info(world.engine_tab(tab)).unwrap();
        assert_eq!(info.url, pinned);
        assert!(!consumed.load(Ordering::Relaxed));
    }

    #[test]
    fn mismatched_profile_path_counts_as_a_load_failure() {
        let world = World::new(1);
        let work = world
            .app
            .dispatch_action(Action::CreateProfile {
                name: "Work".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .expect("work profile");
        let default_engine = world.engine.default_profile().unwrap();
        let wait_id = 77;
        world
            .app
            .bridge
            .lock()
            .profile_waits
            .insert(work.clone(), wait_id);
        world.app.profile_ready(
            &work,
            wait_id,
            ExpectedProfile::Regular(work.as_str().to_owned()),
            Ok(default_engine),
        );
        assert_eq!(
            world.app.bridge.lock().profile_failures.get(&work).copied(),
            Some(1),
            "a mismatched profile path basename must count toward the retry limit"
        );
        assert_eq!(world.app.engine_profile(&work), None);
    }

    #[test]
    fn reload_recovers_unmaterialized_tab_after_profile_failures_and_stale_profile() {
        use ardia_ui::UiHost;
        let started = crate::telemetry::test_client::start_isolated(true);
        let consent = ardia_telemetry::consent_now();
        let world = World::new(1);
        let window = world.app.store().snapshot().window_order[0].clone();
        let work = world
            .app
            .dispatch_action(Action::CreateProfile {
                name: "Profile 2".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .expect("secondary profile");
        world
            .app
            .dispatch_action(Action::SwitchProfile {
                window: window.clone(),
                profile: work.clone(),
            })
            .unwrap();
        let tab = world
            .app
            .dispatch_action(Action::NewTab {
                window,
                tab: ardia_state::actions::NewTab {
                    url: Some("https://x.com/?lang=en".into()),
                    profile: Some(work.clone()),
                    ..Default::default()
                },
            })
            .unwrap()
            .tab
            .expect("pinned tab");
        world
            .app
            .dispatch_action(Action::PinTabs {
                tabs: vec![tab.clone()],
                pin: Some(ardia_state::model::TabPin::Tile { folder: None }),
            })
            .unwrap();
        world.pump();
        let old_engine_profile = world.app.engine_profile(&work).expect("profile loaded");
        let work_tabs: Vec<TabId> = world
            .app
            .store()
            .snapshot()
            .tabs
            .values()
            .filter(|listed| listed.profile_id == work)
            .map(|listed| listed.id.clone())
            .collect();
        for work_tab in &work_tabs {
            if let Some(engine_tab) = world.app.engine_tab(work_tab) {
                world.app.unbind_tab(work_tab);
                let _ = world.engine.close_now(engine_tab);
            }
        }
        assert_eq!(
            world.engine.unload_idle_profile(old_engine_profile),
            Ok("released".into())
        );
        assert!(engine_profile_gone(
            world.engine.as_ref(),
            old_engine_profile
        ));
        {
            let mut bridge = world.app.bridge.lock();
            bridge
                .profile_failures
                .insert(work.clone(), PROFILE_ATTEMPTS);
            bridge
                .stale_profile_recoveries
                .insert(work.clone(), PROFILE_ATTEMPTS);
        }
        assert_eq!(world.app.engine_tab(&tab), None);

        let _ = ardia_telemetry::counts::take(consent.as_ref());
        world.app.reload(tab.clone(), false);
        world.pump();

        let recovered_tab = world
            .app
            .engine_tab(&tab)
            .expect("reload must clear transient failures and materialize the tab");
        assert_eq!(
            world.engine.tab_info(recovered_tab).unwrap().url,
            "https://x.com/?lang=en"
        );
        assert!(!world.app.bridge.lock().profile_failures.contains_key(&work));
        assert!(
            !world
                .app
                .bridge
                .lock()
                .stale_profile_recoveries
                .contains_key(&work)
        );
        let counts = ardia_telemetry::counts::take(consent.as_ref());
        assert_eq!(
            counts
                .get("stale_engine_profiles_recovered")
                .and_then(Value::as_u64),
            Some(1)
        );
        drop(started);
    }

    #[test]
    fn reload_does_not_materialize_asleep_tab_without_engine_tab() {
        use ardia_ui::UiHost;
        let world = World::new(1);
        let tab = world.hidden[0].clone();
        let old_engine_tab = world.app.engine_tab(&tab).expect("hidden tab materialized");
        world.app.dispatch_quietly(Action::SleepTabs {
            tabs: vec![tab.clone()],
        });
        world.app.unbind_tab(&tab);
        let _ = world.engine.close_now(old_engine_tab);
        world.pump();
        assert!(world.app.store().snapshot().tabs[&tab].page.is_asleep());
        assert_eq!(world.app.engine_tab(&tab), None);

        world.app.reload(tab.clone(), false);
        world.pump();

        assert!(world.app.store().snapshot().tabs[&tab].page.is_asleep());
        assert_eq!(world.app.engine_tab(&tab), None);
    }

    #[test]
    fn engine_profile_gone_only_flags_destroyed_or_unknown_profiles() {
        let engine = ardia_engine::MockBrowserEngine::started();
        let work = futures::executor::block_on(engine.load_profile("Profile work")).unwrap();
        let live_info = engine.profile_info(work).unwrap();
        assert!(!engine_profile_gone(&engine, work));
        assert_eq!(
            profile_info_status(&Ok(live_info.clone())),
            ProfileStatus::Live
        );
        assert_eq!(
            profile_info_status(&Ok(ardia_engine::ProfileInfo {
                destroyed: true,
                ..live_info
            })),
            ProfileStatus::Gone
        );
        assert_eq!(
            profile_info_status(&Err(EngineError::UnknownProfile(work))),
            ProfileStatus::Gone
        );
        assert_eq!(
            profile_info_status(&Err(EngineError::NotStarted)),
            ProfileStatus::Indeterminate
        );
        assert_eq!(
            profile_info_status(&Err(EngineError::Cancelled)),
            ProfileStatus::Indeterminate
        );
        assert_eq!(
            profile_info_status(&Err(EngineError::Failed("transient".into()))),
            ProfileStatus::Indeterminate
        );
        assert_eq!(engine.unload_idle_profile(work), Ok("released".into()));
        assert!(engine_profile_gone(&engine, work));
    }

    #[test]
    fn reload_recovers_unbound_tab_with_internal_saved_url_and_pending_web_navigation() {
        use ardia_ui::UiHost;
        let world = World::new(1);
        let window = world.app.store().snapshot().window_order[0].clone();
        let tab = world
            .app
            .dispatch_action(Action::NewTab {
                window,
                tab: ardia_state::actions::NewTab {
                    url: Some("ardia://history".into()),
                    ..Default::default()
                },
            })
            .unwrap()
            .tab
            .expect("internal tab");
        assert!(ardia_ui::InternalPage::of(&world.app.store().snapshot().tabs[&tab].url).is_some());
        world.pump();
        if let Some(engine_tab) = world.app.engine_tab(&tab) {
            world.app.unbind_tab(&tab);
            let _ = world.engine.close_now(engine_tab);
        }
        world
            .app
            .bridge
            .lock()
            .profile_failures
            .insert(ProfileId::default_profile(), PROFILE_ATTEMPTS);
        world.app.dispatch_quietly(Action::Navigate {
            tab: tab.clone(),
            input: "https://example.com/after-internal".into(),
        });
        assert_eq!(world.app.engine_tab(&tab), None);
        assert_eq!(
            world.app.store().snapshot().tabs[&tab]
                .live
                .navigation
                .as_deref(),
            Some("https://example.com/after-internal")
        );

        world.app.reload(tab.clone(), false);
        world.pump();

        let recovered = world
            .app
            .engine_tab(&tab)
            .expect("reload must materialize a pending web navigation over an internal saved URL");
        assert_eq!(
            world.engine.tab_info(recovered).unwrap().url,
            "https://example.com/after-internal"
        );
    }

    #[test]
    fn hard_reload_bypasses_cache_after_unmaterialized_tab_binds() {
        use ardia_engine::mock::MockCall;
        use ardia_ui::UiHost;
        let world = World::new(1);
        let window = world.app.store().snapshot().window_order[0].clone();
        let tab = world
            .app
            .dispatch_action(Action::NewTab {
                window,
                tab: ardia_state::actions::NewTab {
                    url: Some("https://example.com/hard".into()),
                    ..Default::default()
                },
            })
            .unwrap()
            .tab
            .expect("tab");
        world.pump();
        let old = world.app.engine_tab(&tab).expect("materialized");
        world.app.unbind_tab(&tab);
        let _ = world.engine.close_now(old);
        assert_eq!(world.app.engine_tab(&tab), None);

        world.app.reload(tab.clone(), true);
        world.pump();

        let recovered = world.app.engine_tab(&tab).expect("re-materialized");
        assert!(
            world
                .engine
                .calls()
                .contains(&MockCall::Tab(recovered, TabCommand::ReloadIgnoringCache)),
            "hard reload on an unmaterialized tab must issue ReloadIgnoringCache once bound"
        );
    }

    #[test]
    fn late_stale_profile_recovery_for_old_generation_does_not_evict_replacement() {
        let world = World::new(1);
        let work = world
            .app
            .dispatch_action(Action::CreateProfile {
                name: "Profile 2".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .expect("secondary profile");
        let _ = world.app.resolve_profile(&work);
        world.pump();
        let gen_b = world.app.engine_profile(&work).expect("profile loaded");
        let old_gen_a = world.engine.default_profile().unwrap();
        assert_ne!(old_gen_a, gen_b);

        world.app.recover_stale_engine_profile(old_gen_a, &work);

        assert_eq!(world.app.engine_profile(&work), Some(gen_b));
        assert!(
            !world
                .app
                .bridge
                .lock()
                .stale_profile_recoveries
                .contains_key(&work)
        );
    }

    #[test]
    fn background_tab_bind_does_not_reset_stale_profile_recoveries() {
        let world = World::new(1);
        let window = world.app.store().snapshot().window_order[0].clone();
        let bg = world.hidden[0].clone();
        let profile = world.app.store().snapshot().tabs[&bg].profile_id.clone();
        let engine_profile = world.app.engine_profile(&profile).expect("profile loaded");
        let engine_window = world.app.engine_window(&window).expect("engine window");
        world
            .app
            .bridge
            .lock()
            .stale_profile_recoveries
            .insert(profile.clone(), 2);
        let extra = world
            .engine
            .open_tab(
                engine_window,
                OpenTab {
                    url: "https://example.com/bg-bind".into(),
                    profile: engine_profile,
                    foreground: false,
                },
            )
            .unwrap();

        world
            .app
            .bind_tab_in(&bg, extra, &window, Some(engine_profile));

        assert_eq!(
            world
                .app
                .bridge
                .lock()
                .stale_profile_recoveries
                .get(&profile)
                .copied(),
            Some(2)
        );
    }

    #[test]
    fn reload_skips_unbound_tab_while_window_is_closing() {
        use ardia_ui::UiHost;
        let world = World::new(1);
        let window = world.app.store().snapshot().window_order[0].clone();
        let tab = world.front.clone();
        let profile = world.app.store().snapshot().tabs[&tab].profile_id.clone();
        let old = world.app.engine_tab(&tab).expect("front materialized");
        let engine_window = world.app.engine_window(&window).expect("engine window");
        let engine_profile = world.app.engine_profile(&profile).expect("profile");
        world.app.forget_engine_profile(engine_profile);
        world
            .app
            .bridge
            .lock()
            .profile_failures
            .insert(profile.clone(), PROFILE_ATTEMPTS);
        world.app.unbind_tab(&tab);
        let _ = world.engine.close_now(old);
        world.pump();
        assert_eq!(world.app.engine_tab(&tab), None);
        world
            .app
            .bridge
            .lock()
            .closing_windows
            .insert(engine_window, crate::counted::token());

        world.app.reload(tab.clone(), true);
        world.pump();

        assert_eq!(world.app.engine_tab(&tab), None);
        assert_eq!(
            world
                .app
                .bridge
                .lock()
                .profile_failures
                .get(&profile)
                .copied(),
            Some(PROFILE_ATTEMPTS)
        );
        assert!(!world.app.bridge.lock().hard_reload_on_bind.contains(&tab));
    }

    #[test]
    fn reload_materializes_background_idle_tab_with_url() {
        use ardia_engine::mock::MockCall;
        use ardia_ui::UiHost;
        let world = World::new(1);
        let window = world.app.store().snapshot().window_order[0].clone();
        let bg = world
            .app
            .dispatch_action(Action::NewTab {
                window,
                tab: ardia_state::actions::NewTab {
                    url: Some("https://example.com/bg-idle".into()),
                    background: true,
                    ..Default::default()
                },
            })
            .unwrap()
            .tab
            .expect("bg idle tab");
        world.pump();
        if let Some(old) = world.app.engine_tab(&bg) {
            world.app.unbind_tab(&bg);
            let _ = world.engine.close_now(old);
        }
        world.app.dispatch_quietly(Action::ForgetPages {
            tabs: vec![bg.clone()],
        });
        world.pump();
        assert_eq!(
            world.app.store().snapshot().tabs[&bg].page.kind,
            PageKind::Idle
        );
        assert_eq!(world.app.engine_tab(&bg), None);

        world.app.reload(bg.clone(), true);
        world.pump();

        let opened = world
            .app
            .engine_tab(&bg)
            .expect("reload must materialize an unbound background Idle tab with a URL");
        assert_eq!(
            world.engine.tab_info(opened).unwrap().url,
            "https://example.com/bg-idle"
        );
        assert!(
            world
                .engine
                .calls()
                .contains(&MockCall::Tab(opened, TabCommand::ReloadIgnoringCache))
        );
    }

    #[test]
    fn transient_profile_probe_error_during_tab_close_keeps_open_tab_row() {
        let world = World::new(1);
        let tab = world.hidden[0].clone();
        let profile = world.app.store().snapshot().tabs[&tab].profile_id.clone();
        let engine_profile = world.app.engine_profile(&profile).expect("profile loaded");
        let engine_tab = world.app.engine_tab(&tab).expect("hidden tab materialized");
        world.engine.fail_profile_info(
            engine_profile,
            Some(EngineError::BadReply("transient probe failure".into())),
        );

        world.engine.close_now(engine_tab).unwrap();
        world.pump();

        assert!(
            world.app.store().snapshot().tab(tab.as_str()).is_some(),
            "transient profile_info error must not remove an open tab row"
        );
        assert_eq!(world.app.engine_profile(&profile), Some(engine_profile));
        world.engine.fail_profile_info(engine_profile, None);
    }

    #[test]
    fn hard_reload_survives_deferred_desktop_open_until_tab_inserted() {
        use ardia_engine::mock::MockCall;
        use ardia_ui::UiHost;
        let world = World::new(1);
        let tab = world.front.clone();
        let old = world.app.engine_tab(&tab).expect("front materialized");
        world.app.unbind_tab(&tab);
        let _ = world.engine.close_now(old);
        world.engine.defer_tab_opens(true);

        world.app.reload(tab.clone(), true);
        world.pump();

        let opening = world.app.engine_tab(&tab).expect("bound while opening");
        assert!(world.app.bridge.lock().hard_reload_on_bind.contains(&tab));
        assert!(
            !world
                .engine
                .calls()
                .contains(&MockCall::Tab(opening, TabCommand::ReloadIgnoringCache))
        );

        world.engine.finish_tab_open(opening);
        world.pump();

        assert!(!world.app.bridge.lock().hard_reload_on_bind.contains(&tab));
        assert!(
            world
                .engine
                .calls()
                .contains(&MockCall::Tab(opening, TabCommand::ReloadIgnoringCache))
        );
    }

    #[test]
    fn single_stale_profile_id_does_not_consume_two_recovery_attempts() {
        let world = World::new(0);
        let window = world.app.store().snapshot().window_order[0].clone();
        let work = world
            .app
            .dispatch_action(Action::CreateProfile {
                name: "Work".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .expect("work profile");
        world
            .app
            .dispatch_action(Action::SwitchProfile {
                window: window.clone(),
                profile: work.clone(),
            })
            .unwrap();
        world.pump();
        let bg = world
            .app
            .dispatch_action(Action::NewTab {
                window: window.clone(),
                tab: ardia_state::actions::NewTab {
                    url: Some("https://example.com/saved-bg".into()),
                    background: true,
                    ..Default::default()
                },
            })
            .unwrap()
            .tab
            .expect("background tab");
        world.pump();
        world
            .app
            .dispatch_action(Action::SwitchProfile {
                window,
                profile: ProfileId::default_profile(),
            })
            .unwrap();
        world.pump();
        let dead_profile = world.app.engine_profile(&work).expect("work loaded");
        let work_tabs: Vec<TabId> = world
            .app
            .store()
            .snapshot()
            .tabs
            .values()
            .filter(|listed| listed.profile_id == work)
            .map(|listed| listed.id.clone())
            .collect();
        for work_tab in &work_tabs {
            if let Some(engine_tab) = world.app.engine_tab(work_tab) {
                world.app.unbind_tab(work_tab);
                let _ = world.engine.close_now(engine_tab);
            }
        }
        assert_eq!(
            world.engine.unload_idle_profile(dead_profile),
            Ok("released".into())
        );
        world
            .app
            .bridge
            .lock()
            .stale_profile_recoveries
            .insert(work.clone(), PROFILE_ATTEMPTS - 1);

        world.app.reconcile();
        assert_eq!(
            world
                .app
                .bridge
                .lock()
                .stale_profile_recoveries
                .get(&work)
                .copied(),
            Some(PROFILE_ATTEMPTS)
        );
        assert!(!world.app.bridge.lock().profile_failures.contains_key(&work));

        world.pump();

        assert!(
            world.app.engine_tab(&bg).is_some(),
            "one dead EngineProfileId must consume only one recovery attempt and still materialize"
        );

        let second_dead = world.app.engine_profile(&work).expect("work reloaded");
        world
            .app
            .bridge
            .lock()
            .stale_profile_recoveries
            .insert(work.clone(), PROFILE_ATTEMPTS - 1);
        world.app.recover_stale_engine_profile(second_dead, &work);
        world.app.recover_stale_engine_profile(second_dead, &work);
        assert_eq!(
            world
                .app
                .bridge
                .lock()
                .stale_profile_recoveries
                .get(&work)
                .copied(),
            Some(PROFILE_ATTEMPTS)
        );
        assert!(!world.app.bridge.lock().profile_failures.contains_key(&work));
    }

    #[test]
    fn reload_recovers_private_tab_when_original_profile_handle_is_stale() {
        use ardia_ui::UiHost;
        let world = World::new(0);
        let window = world.app.store().snapshot().window_order[0].clone();
        let work = world
            .app
            .dispatch_action(Action::CreateProfile {
                name: "Work".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .expect("work profile");
        world
            .app
            .dispatch_action(Action::SwitchProfile {
                window,
                profile: work.clone(),
            })
            .unwrap();
        world.pump();
        let private_window = world
            .app
            .dispatch_action(Action::OpenWindow {
                kind: WindowKind::Incognito,
                profile: Some(work.clone()),
                url: Some("https://private.example/stale".into()),
                frame: None,
            })
            .unwrap()
            .window
            .expect("private window");
        world.pump();
        let (private_profile, private_tab) = {
            let state = world.app.store().snapshot();
            let listed = state
                .window(private_window.as_str())
                .expect("private window");
            (listed.profile_id.clone(), listed.tab_ids[0].clone())
        };
        assert!(private_profile.is_incognito());
        assert!(world.app.engine_tab(&private_tab).is_some());

        let stale_both = || {
            let old_work = world.app.engine_profile(&work).expect("work loaded");
            let old_private = world
                .app
                .engine_profile(&private_profile)
                .expect("private loaded");
            let tabs_to_unbind: Vec<TabId> = world
                .app
                .store()
                .snapshot()
                .tabs
                .values()
                .filter(|listed| listed.profile_id == work || listed.profile_id == private_profile)
                .map(|listed| listed.id.clone())
                .collect();
            for tab in &tabs_to_unbind {
                if let Some(engine_tab) = world.app.engine_tab(tab) {
                    world.app.unbind_tab(tab);
                    let _ = world.engine.close_now(engine_tab);
                }
            }
            world.app.forget_engine_profile(old_private);
            let _ = world.engine.release_profile(old_private);
            assert_eq!(
                world.engine.unload_idle_profile(old_work),
                Ok("released".into())
            );
            assert_eq!(world.app.engine_profile(&private_profile), None);
            assert_eq!(world.app.engine_profile(&work), Some(old_work));
            old_work
        };

        let before_first_gen = world.app.bridge.lock().profile_generation(&work);
        let _ = stale_both();
        let _ = world.app.resolve_profile(&private_profile);
        world.pump();
        let first_recovered_work = world.app.engine_profile(&work).expect("work recovered");
        assert!(!engine_profile_gone(
            world.engine.as_ref(),
            first_recovered_work
        ));
        assert!(world.app.bridge.lock().profile_generation(&work) > before_first_gen);
        assert!(
            world.app.engine_tab(&private_tab).is_some(),
            "off_the_record_profile UnknownProfile must recover the stale original profile"
        );

        let before_second_gen = world.app.bridge.lock().profile_generation(&work);
        let _ = stale_both();
        world
            .app
            .bridge
            .lock()
            .profile_failures
            .insert(private_profile.clone(), PROFILE_ATTEMPTS);
        world.app.reload(private_tab.clone(), false);
        world.pump();
        let second_recovered_work = world.app.engine_profile(&work).expect("work recovered");
        assert!(!engine_profile_gone(
            world.engine.as_ref(),
            second_recovered_work
        ));
        assert!(world.app.bridge.lock().profile_generation(&work) > before_second_gen);
        let recovered = world
            .app
            .engine_tab(&private_tab)
            .expect("reload must recover a private tab when its original profile handle is stale");
        assert_eq!(
            world.engine.tab_info(recovered).unwrap().url,
            "https://private.example/stale"
        );
    }

    #[test]
    fn sleeping_tab_clears_queued_hard_reload() {
        use ardia_engine::mock::MockCall;
        use ardia_ui::UiHost;
        let world = World::new(1);
        let tab = world.hidden[0].clone();
        let old = world.app.engine_tab(&tab).expect("hidden tab materialized");
        world.app.unbind_tab(&tab);
        let _ = world.engine.close_now(old);
        world.engine.defer_tab_opens(true);

        world.app.reload(tab.clone(), true);
        world.pump();
        assert!(world.app.bridge.lock().hard_reload_on_bind.contains(&tab));

        world
            .app
            .dispatch_action(Action::SleepTabs {
                tabs: vec![tab.clone()],
            })
            .unwrap();
        assert!(!world.app.bridge.lock().hard_reload_on_bind.contains(&tab));

        world.engine.defer_tab_opens(false);
        world
            .app
            .dispatch_action(Action::ActivateTab { tab: tab.clone() })
            .unwrap();
        world.pump();

        let woke = world.app.engine_tab(&tab).expect("woken tab bound");
        assert!(
            !world
                .engine
                .calls()
                .contains(&MockCall::Tab(woke, TabCommand::ReloadIgnoringCache))
        );
    }

    #[test]
    fn provisional_desktop_bind_does_not_clear_stale_profile_recoveries() {
        let world = World::new(1);
        let tab = world.front.clone();
        let profile = world.app.store().snapshot().tabs[&tab].profile_id.clone();
        let old = world.app.engine_tab(&tab).expect("front materialized");
        world.app.unbind_tab(&tab);
        let _ = world.engine.close_now(old);
        world
            .app
            .bridge
            .lock()
            .stale_profile_recoveries
            .insert(profile.clone(), 2);
        world.engine.defer_tab_opens(true);

        world.app.reconcile();

        let opening = world.app.engine_tab(&tab).expect("provisional tab bound");
        assert_eq!(world.engine.tab_info(opening).unwrap().tab_id, 0);
        assert_eq!(
            world
                .app
                .bridge
                .lock()
                .stale_profile_recoveries
                .get(&profile)
                .copied(),
            Some(2)
        );

        world.engine.finish_tab_open(opening);
        world.pump();

        assert!(
            !world
                .app
                .bridge
                .lock()
                .stale_profile_recoveries
                .contains_key(&profile)
        );
    }

    #[test]
    fn late_incognito_unknown_profile_reply_after_replacement_schedules_reconcile() {
        let world = World::new(0);
        let window = world.app.store().snapshot().window_order[0].clone();
        let work = world
            .app
            .dispatch_action(Action::CreateProfile {
                name: "Work".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .expect("work profile");
        world
            .app
            .dispatch_action(Action::SwitchProfile {
                window,
                profile: work.clone(),
            })
            .unwrap();
        world.pump();
        let private_window = world
            .app
            .dispatch_action(Action::OpenWindow {
                kind: WindowKind::Incognito,
                profile: Some(work.clone()),
                url: Some("https://private.example/late".into()),
                frame: None,
            })
            .unwrap()
            .window
            .expect("private window");
        world.pump();
        let (private_profile, private_tab, expected_folder) = {
            let state = world.app.store().snapshot();
            let listed = state
                .window(private_window.as_str())
                .expect("private window");
            (
                listed.profile_id.clone(),
                listed.tab_ids[0].clone(),
                state.engine_profile(&work),
            )
        };
        let old_private = world
            .app
            .engine_profile(&private_profile)
            .expect("private loaded");
        if let Some(engine_tab) = world.app.engine_tab(&private_tab) {
            world.app.unbind_tab(&private_tab);
            let _ = world.engine.close_now(engine_tab);
        }
        world.app.forget_engine_profile(old_private);
        let _ = world.engine.release_profile(old_private);
        let stale_gen_a = world.engine.default_profile().unwrap();
        let live_gen_b = world.app.engine_profile(&work).expect("work live");
        assert_ne!(stale_gen_a, live_gen_b);
        let wait_id = {
            let mut bridge = world.app.bridge.lock();
            bridge.next_profile_wait = bridge.next_profile_wait.wrapping_add(1).max(1);
            let id = bridge.next_profile_wait;
            bridge.profile_waits.insert(private_profile.clone(), id);
            id
        };
        world.pump();
        assert_eq!(world.app.engine_tab(&private_tab), None);

        world.app.profile_ready(
            &private_profile,
            wait_id,
            ExpectedProfile::Private {
                original: work.clone(),
                original_engine: stale_gen_a,
                expected_folder,
            },
            Err(EngineError::UnknownProfile(stale_gen_a)),
        );
        world.pump();

        assert_eq!(world.app.engine_profile(&work), Some(live_gen_b));
        let recovered = world
            .app
            .engine_tab(&private_tab)
            .expect("late UnknownProfile reply must mark dirty so private tab recovers");
        assert_eq!(
            world.engine.tab_info(recovered).unwrap().url,
            "https://private.example/late"
        );
    }

    #[test]
    fn hard_reload_during_deferred_open_after_regular_reload_flushes_when_inserted() {
        use ardia_engine::mock::MockCall;
        use ardia_ui::UiHost;
        let world = World::new(1);
        let tab = world.front.clone();
        let old = world.app.engine_tab(&tab).expect("front materialized");
        world.app.unbind_tab(&tab);
        let _ = world.engine.close_now(old);
        world.engine.defer_tab_opens(true);

        world.app.reload(tab.clone(), false);
        world.pump();
        let opening = world.app.engine_tab(&tab).expect("provisional tab bound");
        assert!(!world.app.bridge.lock().hard_reload_on_bind.contains(&tab));

        world.app.reload(tab.clone(), true);
        assert!(world.app.bridge.lock().hard_reload_on_bind.contains(&tab));
        assert!(
            !world
                .engine
                .calls()
                .contains(&MockCall::Tab(opening, TabCommand::ReloadIgnoringCache))
        );

        world.engine.finish_tab_open(opening);
        world.pump();

        assert!(!world.app.bridge.lock().hard_reload_on_bind.contains(&tab));
        assert!(
            world
                .engine
                .calls()
                .contains(&MockCall::Tab(opening, TabCommand::ReloadIgnoringCache))
        );
    }

    #[test]
    fn hard_reload_survives_stale_profile_close_before_tab_will_close_is_pumped() {
        use ardia_engine::mock::MockCall;
        use ardia_ui::UiHost;
        let world = World::new(0);
        let window = world.app.store().snapshot().window_order[0].clone();
        let work = world
            .app
            .dispatch_action(Action::CreateProfile {
                name: "Work".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .expect("work profile");
        world
            .app
            .dispatch_action(Action::SwitchProfile {
                window: window.clone(),
                profile: work.clone(),
            })
            .unwrap();
        world.pump();
        let tab = world
            .app
            .dispatch_action(Action::NewTab {
                window,
                tab: ardia_state::actions::NewTab {
                    url: Some("https://example.com/stale-hard".into()),
                    ..Default::default()
                },
            })
            .unwrap()
            .tab
            .expect("work tab");
        world.pump();
        let old_profile = world.app.engine_profile(&work).expect("work loaded");
        let old_tab = world.app.engine_tab(&tab).expect("work tab materialized");
        let other_work_tabs: Vec<TabId> = world
            .app
            .store()
            .snapshot()
            .tabs
            .values()
            .filter(|listed| listed.profile_id == work && listed.id != tab)
            .map(|listed| listed.id.clone())
            .collect();
        for other in &other_work_tabs {
            if let Some(engine_tab) = world.app.engine_tab(other) {
                world.app.unbind_tab(other);
                let _ = world.engine.close_now(engine_tab);
            }
        }
        world.engine.close_now(old_tab).unwrap();
        assert_eq!(
            world.engine.unload_idle_profile(old_profile),
            Ok("released".into())
        );
        assert_eq!(world.app.engine_tab(&tab), Some(old_tab));

        world.app.reload(tab.clone(), true);
        world.pump();

        let replacement = world
            .app
            .engine_tab(&tab)
            .expect("replacement tab bound after stale profile recovery");
        assert_ne!(replacement, old_tab);
        assert!(
            world
                .engine
                .calls()
                .contains(&MockCall::Tab(replacement, TabCommand::ReloadIgnoringCache)),
            "hard reload requested before TabWillClose must fire on the replacement tab"
        );
    }

    #[test]
    fn live_hard_reload_before_tab_inserted_does_not_fire_twice() {
        use ardia_engine::mock::MockCall;
        use ardia_ui::UiHost;
        let world = World::new(1);
        let tab = world.front.clone();
        let old = world.app.engine_tab(&tab).expect("front materialized");
        world.app.unbind_tab(&tab);
        let _ = world.engine.close_now(old);
        world.engine.defer_tab_opens(true);

        world.app.reload(tab.clone(), true);
        world.pump();
        let opening = world.app.engine_tab(&tab).expect("provisional tab bound");
        assert!(world.app.bridge.lock().hard_reload_on_bind.contains(&tab));

        world.engine.finish_tab_open(opening);
        world.app.reload(tab.clone(), true);
        assert!(!world.app.bridge.lock().hard_reload_on_bind.contains(&tab));

        world.pump();

        let hard_reloads = world
            .engine
            .calls()
            .into_iter()
            .filter(|call| *call == MockCall::Tab(opening, TabCommand::ReloadIgnoringCache))
            .count();
        assert_eq!(
            hard_reloads, 1,
            "TabInserted must not re-fire a hard reload after an immediate live hard reload succeeded"
        );
    }
}
