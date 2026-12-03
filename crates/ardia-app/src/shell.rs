use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;

use ardia_state::WindowId;
use ardia_state::windows::WindowKind;
use ardia_ui::{OpenWindowTarget, UiHost, UtilityWindowKind};
use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use gpui::{
    AnyWindowHandle, App, AppContext as _, Bounds, ClipboardItem, Context, ExternalWindowHandle,
    IntoElement, ParentElement, Render, SharedString, Styled, TitlebarOptions, Window,
    WindowBounds, WindowOptions, div, px, rgb, size,
};

use crate::coordinator::{AppCoordinator, HostedWindow, Presentation, ShellEffect};

const FIRST_FRAME_TURN: std::time::Duration = std::time::Duration::from_millis(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellMode {
    Hosted,
    Standalone,
}

#[derive(Clone, Debug, PartialEq, gpui::Action)]
#[action(namespace = ardia, no_json)]
pub struct MenuCommand {
    pub command: String,
    pub arg: Option<String>,
}

pub struct PlaceholderView {
    coordinator: Arc<AppCoordinator>,
    window: Option<WindowId>,
    title: SharedString,
}

impl Render for PlaceholderView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let state = self.coordinator.store().snapshot();
        let mut column = div()
            .size_full()
            .flex()
            .flex_col()
            .gap_1()
            .p_4()
            .bg(rgb(0x1a1a1f))
            .text_color(rgb(0xe9e9ef))
            .text_sm()
            .child(div().text_lg().child(self.title.clone()));
        if let Some(window) = self
            .window
            .as_ref()
            .and_then(|id| state.window(id.as_str()))
        {
            let active = window.active_tab().cloned();
            for tab in state.view_tabs(window.id.as_str(), None) {
                let marker = if active.as_ref() == Some(&tab.id) {
                    "●"
                } else {
                    "○"
                };
                let busy = if tab.live.loading { " …" } else { "" };
                column =
                    column.child(div().child(format!("{marker} {}{busy}", tab.display_title())));
            }
        }
        column
    }
}

fn external(host: Option<HostedWindow>) -> Option<ExternalWindowHandle> {
    let host = host?;
    let window = NonNull::new(host.window as *mut c_void)?;
    let view = NonNull::new(host.view as *mut c_void);
    Some(unsafe { ExternalWindowHandle::new(window, view) })
}

pub fn open_placeholder(
    cx: &mut App,
    coordinator: &Arc<AppCoordinator>,
    window: Option<WindowId>,
    title: &str,
    host: Option<ExternalWindowHandle>,
) -> anyhow::Result<AnyWindowHandle> {
    let background = coordinator.config().background;
    let bounds = host
        .is_none()
        .then(|| WindowBounds::Windowed(Bounds::centered(None, size(px(1100.), px(740.)), cx)));
    let options = WindowOptions {
        window_bounds: bounds,
        titlebar: Some(TitlebarOptions {
            title: Some(SharedString::from(title.to_owned())),
            ..TitlebarOptions::default()
        }),
        focus: !background,
        show: true,
        host_window: host,
        ..WindowOptions::default()
    };
    let view = PlaceholderView {
        coordinator: coordinator.clone(),
        window,
        title: SharedString::from(title.to_owned()),
    };
    let handle = cx.open_window(options, move |_, cx| cx.new(move |_| view))?;
    Ok(handle.into())
}

pub struct Shell {
    coordinator: Arc<AppCoordinator>,
    mode: ShellMode,
    utility: HashMap<UtilityWindowKind, AnyWindowHandle>,
    menu_signature: Option<u64>,
    presented_browser: bool,
    opened_browser: bool,
    onboarding_waits: Option<UtilityWindowKind>,
    interface_scale: f32,
}

fn utility_title(kind: UtilityWindowKind) -> &'static str {
    match kind {
        UtilityWindowKind::Settings => "Settings",
        UtilityWindowKind::Import => "Import",
        UtilityWindowKind::Onboarding => "Welcome to Ardia",
        UtilityWindowKind::Intro => "Ardia",
    }
}

impl Shell {
    pub fn new(coordinator: Arc<AppCoordinator>, mode: ShellMode) -> Self {
        Self {
            coordinator,
            mode,
            utility: HashMap::new(),
            menu_signature: None,
            presented_browser: false,
            opened_browser: false,
            onboarding_waits: None,
            interface_scale: ardia_ui::scale::current(),
        }
    }

    fn follow_interface_scale(&mut self, cx: &mut App) {
        ardia_ui::scale::sync(&self.coordinator.store().snapshot(), cx);
        let now = ardia_ui::scale::current();
        let was = std::mem::replace(&mut self.interface_scale, now);
        if (now - was).abs() <= f32::EPSILON {
            return;
        }
        for (kind, handle) in &self.utility {
            let kind = *kind;
            let _ = handle.update(cx, |_, window, _| {
                if let Some(native) = crate::window_frames::utility_native(window) {
                    ardia_telemetry::counts::count("utility_windows_rescaled");
                    crate::window_frames::rescale_utility(native, kind, was, now);
                }
            });
        }
    }

    fn follow_key_utility(&self, cx: &App) {
        let active = cx.active_window().map(|handle| handle.window_id());
        let kind = active.and_then(|id| {
            self.utility
                .iter()
                .find(|(_, handle)| handle.window_id() == id)
                .map(|(kind, _)| *kind)
        });
        self.coordinator.follow_key_utility(kind);
    }

    pub fn run_pump(&mut self, cx: &mut App) -> bool {
        follow_platform_focus(&self.coordinator, cx);
        self.follow_key_utility(cx);
        self.follow_interface_scale(cx);
        if self.apply_effects(cx) {
            return true;
        }
        let report = self.coordinator.pump();
        let opened = self.apply_effects(cx);
        let hidden =
            crate::hidden_frames::nudges_hidden_windows(self.coordinator.config().background);
        for window in report.refresh {
            if let Some(handle) = self.coordinator.gpui_window(&window) {
                let _ = handle.update(cx, |_, window, _| {
                    window.refresh();
                    if hidden {
                        crate::hidden_frames::request_frame(window);
                    }
                });
            }
        }
        self.sync_menu(cx);
        opened
    }

    fn apply_effects(&mut self, cx: &mut App) -> bool {
        self.opened_browser = false;
        for effect in self.coordinator.take_effects() {
            self.apply(effect, cx);
        }
        std::mem::take(&mut self.opened_browser)
    }

    fn apply(&mut self, effect: ShellEffect, cx: &mut App) {
        match effect {
            ShellEffect::OpenBrowserWindow { window, kind, host } => {
                self.open_browser_window(window, kind, host, cx)
            }
            ShellEffect::CloseWindow { window } => {
                if let Some(handle) = self.coordinator.gpui_window(&window) {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
                self.coordinator.unregister_gpui_window(window);
            }
            ShellEffect::FocusWindow { window } => {
                if !self.coordinator.config().background
                    && let Some(handle) = self.coordinator.gpui_window(&window)
                {
                    let _ = handle.update(cx, |_, window, _| window.activate_window());
                }
            }
            ShellEffect::OpenUtility(
                kind @ (UtilityWindowKind::Onboarding | UtilityWindowKind::Intro),
            ) if !self.presented_browser => {
                self.onboarding_waits = Some(kind);
            }
            ShellEffect::OpenUtility(kind) => self.open_utility(kind, cx),
            ShellEffect::UtilityCommand { kind, command } => {
                if let Some(handle) = self.utility.get(&kind).copied() {
                    let ran = handle.update(cx, |_, window, cx| {
                        window.dispatch_action(ardia_ui::keybindings::action_for(&command), cx);
                    });
                    if ran.is_err() {
                        log::debug!("{command} found the {kind:?} window closed");
                    }
                }
            }
            ShellEffect::OpenSettings(destination) => {
                if let Some(destination) = destination {
                    ardia_ui::settings::request(destination, cx);
                }
                self.open_utility(UtilityWindowKind::Settings, cx);
            }
            ShellEffect::OpenPluginSettings(name) => {
                ardia_ui::settings::request_plugin_page(&name, cx);
                self.open_utility(UtilityWindowKind::Settings, cx);
            }
            ShellEffect::Confirm(request) => {
                let coordinator = self.coordinator.clone();
                let shown = request
                    .window
                    .as_ref()
                    .and_then(|window| self.coordinator.gpui_window(window))
                    .or_else(|| cx.active_window());
                let prompt = shown.and_then(|handle| {
                    handle
                        .update(cx, |_, window, cx| {
                            window.prompt(
                                gpui::PromptLevel::Warning,
                                &request.title,
                                Some(&request.message),
                                &[request.confirm.as_str(), request.cancel.as_str()],
                                cx,
                            )
                        })
                        .ok()
                });
                let id = request.id;
                let carried = crate::counted::carried();
                match prompt {
                    Some(prompt) => cx
                        .spawn(async move |_| {
                            let chose = prompt.await.is_ok_and(|choice| choice == 0);
                            let _counting = carried.enter();
                            coordinator.answer_confirm(id, chose)
                        })
                        .detach(),
                    None => coordinator.answer_confirm(id, false),
                }
            }
            ShellEffect::ConfirmCloseWithDownloads {
                window,
                request,
                count,
                quitting,
            } => {
                let coordinator = self.coordinator.clone();
                self.ask_about_downloads(
                    window,
                    DownloadsQuestion::new(count, quitting),
                    false,
                    cx,
                    move |choice: DownloadsChoice| {
                        coordinator.answer_downloads_question(request, choice.leave, choice.chosen);
                    },
                );
            }
            ShellEffect::ConfirmQuitWithDownloads { count, attempt } => {
                let coordinator = self.coordinator.clone();
                self.ask_about_downloads(
                    None,
                    DownloadsQuestion::new(count, true),
                    true,
                    cx,
                    move |choice: DownloadsChoice| {
                        if choice.leave {
                            coordinator.quit_with_downloads_confirmed(attempt);
                        } else {
                            coordinator.quit_with_downloads_declined(attempt);
                        }
                    },
                );
            }
            ShellEffect::InstallMenu => self.menu_signature = None,
            ShellEffect::Copy(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
            ShellEffect::SyntheticInput { window, steps } => {
                let found = if window.as_str() == crate::synthetic_input::SETTINGS_WINDOW {
                    cx.windows().into_iter().find(|handle| {
                        handle
                            .downcast::<ardia_ui::settings::SettingsWindowView>()
                            .is_some()
                    })
                } else if window.as_str() == crate::synthetic_input::ONBOARDING_WINDOW {
                    cx.windows().into_iter().find(|handle| {
                        handle
                            .downcast::<ardia_ui::onboarding::OnboardingWindowView>()
                            .is_some()
                    })
                } else if window.as_str() == crate::synthetic_input::RECORDING_PILL_WINDOW {
                    cx.windows().into_iter().find(|handle| {
                        handle
                            .downcast::<ardia_ui::report::pill::RecordingPillView>()
                            .is_some()
                    })
                } else {
                    self.coordinator.gpui_window(&window)
                };
                let Some(handle) = found else {
                    log::debug!("synthetic input for {window} has no GPUI window");
                    return;
                };
                if steps
                    .iter()
                    .any(crate::synthetic_input::Step::goes_through_appkit_text_input)
                {
                    let number = handle
                        .update(cx, |_, window, _| {
                            crate::mouse_shortcuts::window_number_of(window)
                        })
                        .ok()
                        .flatten();
                    let Some(number) = number else {
                        log::debug!("synthetic input for {window} has no native window");
                        return;
                    };
                    let carried = crate::counted::carried();
                    cx.spawn(async move |cx| {
                        let _counting = carried.enter();
                        let mut focus_may_have_moved = false;
                        for step in steps {
                            let is_text =
                                matches!(step, crate::synthetic_input::Step::NativeText(_));
                            if is_text && focus_may_have_moved {
                                let (drawn, frame) = futures::channel::oneshot::channel();
                                let asked = handle.update(cx, |_, window, _| {
                                    window.on_next_frame(move |_, _| {
                                        let _ = drawn.send(());
                                    });
                                    window.refresh();
                                });
                                if asked.is_ok() {
                                    let give_up = cx
                                        .background_executor()
                                        .timer(std::time::Duration::from_millis(250));
                                    let _ = futures::future::select(frame, Box::pin(give_up)).await;
                                }
                            }
                            focus_may_have_moved = !is_text;
                            if step.goes_through_appkit_text_input() || step.native().is_some() {
                                if let Some(scroll) = step.native() {
                                    crate::synthetic_input::post_native_scrolls(number, &[scroll]);
                                } else {
                                    crate::synthetic_input::deliver_through_appkit(number, &step);
                                }
                                continue;
                            }
                            let delivered = handle.update(cx, |_, window, cx| match step {
                                crate::synthetic_input::Step::KeyDown(keystroke) => {
                                    window.dispatch_keystroke(keystroke, cx);
                                }
                                other => {
                                    window.dispatch_event(other.into_platform_input(), cx);
                                }
                            });
                            if delivered.is_err() {
                                return;
                            }
                        }
                        let _ = handle.update(cx, |_, window, _| window.refresh());
                    })
                    .detach();
                    return;
                }
                let (native, steps): (Vec<_>, Vec<_>) =
                    steps.into_iter().partition(|step| step.native().is_some());
                let delivered = handle.update(cx, |_, window, cx| {
                    if !native.is_empty()
                        && let Some(number) = crate::mouse_shortcuts::window_number_of(window)
                    {
                        let scrolls: Vec<_> = native.iter().filter_map(|s| s.native()).collect();
                        crate::synthetic_input::post_native_scrolls(number, &scrolls);
                    }
                    for step in steps {
                        match step {
                            crate::synthetic_input::Step::KeyDown(keystroke) => {
                                window.dispatch_keystroke(keystroke, cx);
                            }
                            other => {
                                window.dispatch_event(other.into_platform_input(), cx);
                            }
                        }
                    }
                    window.refresh();
                });
                if delivered.is_err() {
                    log::debug!("synthetic input for {window} found the window closed");
                }
            }
            ShellEffect::RunCommand {
                window,
                window_number,
                command,
                mouse_flags,
            } => {
                let under_pointer = window_number.and_then(|wanted| {
                    let windows = self.coordinator.bridge.lock().gpui.clone();
                    windows.into_iter().find_map(|(id, handle)| {
                        handle
                            .update(cx, |_, window, _| {
                                crate::mouse_shortcuts::window_number_of(window)
                            })
                            .ok()
                            .flatten()
                            .filter(|number| *number == wanted)
                            .map(|_| id)
                    })
                });
                let state = self.coordinator.store().snapshot();
                let Some(window) =
                    crate::mouse_shortcuts::pick_window(under_pointer, Some(window), |id| {
                        state.window(id.as_str()).is_some_and(|w| w.kind.has_tabs())
                    })
                else {
                    return;
                };
                let Some(handle) = self.coordinator.gpui_window(&window) else {
                    return;
                };
                let ran = handle.update(cx, |_, window, cx| {
                    let action = match mouse_flags {
                        Some(flags) => ardia_ui::keybindings::mouse_action_for(&command, flags),
                        None => ardia_ui::keybindings::action_for(&command),
                    };
                    window.dispatch_action(action, cx);
                });
                if ran.is_err() {
                    log::debug!("a mouse shortcut found {window} closed");
                }
            }
            ShellEffect::AskControlPeer { question, window } => {
                crate::control_doorbell::present(&self.coordinator, question, window, cx);
            }
            ShellEffect::DismissControlPeer { ask } => crate::control_doorbell::dismiss(ask, cx),
            ShellEffect::SystemContrast(on) => ardia_ui::look::set_system_increase_contrast(on, cx),
            ShellEffect::ScreenLocked => crate::screen_lock::locked(&self.coordinator, cx),
            ShellEffect::ToggleKeepOnTop { window } => {
                #[cfg(target_os = "macos")]
                {
                    let flipped = self.coordinator.gpui_window(&window).and_then(|handle| {
                        handle
                            .update(cx, |_, window, _| {
                                crate::app_commands::native::toggle_keep_on_top(window)
                            })
                            .ok()
                            .flatten()
                    });
                    if let Some(floating) = flipped {
                        ardia_ui::sidebar::strip_drag::note_window_floating(&window, floating);
                    } else {
                        log::debug!("{window} has no native window to keep on top");
                    }
                    self.sync_menu(cx);
                }
                #[cfg(not(target_os = "macos"))]
                let _ = window;
            }
            ShellEffect::MinimizeAll => {
                for handle in cx.windows() {
                    let _ = handle.update(cx, |_, window, _| window.minimize_window());
                }
            }
            ShellEffect::ArrangeInFront => crate::app_commands::arrange_in_front(cx),
            ShellEffect::ShowAbout => {
                crate::app_commands::show_about_panel(self.coordinator.config().background)
            }
            ShellEffect::Quit => match self.mode {
                ShellMode::Hosted => match self.coordinator.engine() {
                    Some(engine) => {
                        if let Err(problem) = engine.quit() {
                            log::warn!("the engine didn't quit: {problem}");
                            cx.quit();
                        }
                    }
                    None => cx.quit(),
                },
                ShellMode::Standalone => cx.quit(),
            },
        }
    }

    fn ask_about_downloads(
        &mut self,
        window: Option<WindowId>,
        question: DownloadsQuestion,
        unanswerable: bool,
        cx: &mut App,
        answer: impl FnOnce(DownloadsChoice) + 'static,
    ) {
        let shown = window
            .and_then(|window| self.coordinator.gpui_window(&window))
            .or_else(|| cx.active_window());
        let prompt = shown.and_then(|handle| {
            handle
                .update(cx, |_, window, cx| {
                    window.prompt(
                        gpui::PromptLevel::Warning,
                        &question.title,
                        Some(&question.detail),
                        &[question.leave.as_str(), question.keep.as_str()],
                        cx,
                    )
                })
                .ok()
        });
        let carried = crate::counted::carried();
        match prompt {
            Some(prompt) => cx
                .spawn(async move |_| {
                    let choice = match prompt.await {
                        Ok(choice) => DownloadsChoice::chosen(choice == 0),
                        Err(_) => DownloadsChoice::unchosen(false),
                    };
                    let _counting = carried.enter();
                    answer(choice)
                })
                .detach(),
            None => ask_without_a_window(&self.coordinator, question, unanswerable, answer),
        }
    }

    fn open_browser_window(
        &mut self,
        window: WindowId,
        kind: WindowKind,
        host: Option<HostedWindow>,
        cx: &mut App,
    ) {
        if self.coordinator.gpui_window(&window).is_some() {
            return;
        }
        if self
            .coordinator
            .store()
            .snapshot()
            .window(window.as_str())
            .is_none()
        {
            return;
        }
        if let Some(host) = host
            && !self.coordinator.host_alive(&window, host)
        {
            log::debug!("{window}'s engine window closed before it could show");
            return;
        }
        let background = self.coordinator.config().background
            || (host.is_none() && !self.coordinator.should_focus_browser_window(&window));
        let target = OpenWindowTarget {
            window_id: window.clone(),
            host_window: external(host),
            background,
        };
        let ui: Arc<dyn UiHost> = self.coordinator.clone();
        let opening = ardia_profile::window_opening(match kind {
            WindowKind::LittleArdia => ardia_profile::FrameSlot::Little,
            _ => ardia_profile::FrameSlot::Main,
        });
        let opened = match kind {
            WindowKind::LittleArdia => ardia_ui::open_little_ardia_window(ui, target.clone(), cx),
            _ => ardia_ui::open_browser_window(ui, target.clone(), cx),
        };
        opening.opened(opened.as_ref().map_or(0, |h| h.window_id().as_u64()));
        let handle = match opened {
            Ok(handle) => handle,
            Err(problem) => {
                log::info!("ardia-ui didn't open {window} ({problem}), so a placeholder stands in");
                let title = match kind {
                    WindowKind::LittleArdia => "Little Ardia",
                    WindowKind::Incognito => "Ardia — Incognito",
                    _ => "Ardia",
                };
                match open_placeholder(
                    cx,
                    &self.coordinator,
                    Some(window.clone()),
                    title,
                    target.host_window,
                ) {
                    Ok(handle) => handle,
                    Err(problem) => {
                        log::error!("{window} has no window on screen: {problem}");
                        return;
                    }
                }
            }
        };
        if let Some(role) = crate::window_roles::browser_role(kind) {
            let _ = handle.update(cx, |_, native_window, _| {
                if let Some(native) = crate::window_frames::utility_native(native_window) {
                    crate::window_roles::float_for_window_managers(native, role);
                }
            });
        }
        self.coordinator
            .register_gpui_window(window.clone(), handle);
        if host.is_none()
            && self
                .coordinator
                .engine()
                .is_some_and(|engine| engine.app_owns_windows())
            && let Ok(Some((native, content))) =
                handle.update(cx, |_, window, _| app_window_surface(window))
        {
            self.coordinator.attach_app_window(&window, native, content);
        }
        let opening = (kind == WindowKind::LittleArdia).then(|| {
            let opening = crate::little_handoff::take_opening(&window);
            if !opening.from_link || opening.return_to.is_some() {
                crate::little_handoff::opened(&window, opening.return_to.as_ref());
            }
            opening
        });
        if host.is_some() {
            self.present(&window, handle, opening.as_ref(), cx);
        }
        self.presented_browser = true;
        self.opened_browser = true;
        if let Some(kind) = self.onboarding_waits.take() {
            self.open_utility(kind, cx);
        }
    }

    fn present(
        &mut self,
        window: &WindowId,
        handle: AnyWindowHandle,
        opening: Option<&crate::little_handoff::Opening>,
        cx: &mut App,
    ) {
        if self.coordinator.present_window(window) != Presentation::Activate {
            return;
        }
        let _ = handle.update(cx, |_, window, _| window.activate_window());
        if let Some(opening) = opening.filter(|o| o.from_link || o.summoned) {
            crate::link_activation::little_opened(&self.coordinator, window, opening.summoned);
        }
    }

    fn open_utility(&mut self, kind: UtilityWindowKind, cx: &mut App) {
        if let Some(handle) = self.utility.get(&kind).copied() {
            let background = self.coordinator.config().background;
            let alive = handle
                .update(cx, |_, window, _| {
                    if !background {
                        window.activate_window();
                    }
                })
                .is_ok();
            if alive {
                return;
            }
            self.utility.remove(&kind);
        }
        let ui: Arc<dyn UiHost> = self.coordinator.clone();
        let opening = match kind {
            UtilityWindowKind::Settings => Some(ardia_profile::FrameSlot::Settings),
            UtilityWindowKind::Onboarding => Some(ardia_profile::FrameSlot::Onboarding),
            UtilityWindowKind::Import | UtilityWindowKind::Intro => None,
        }
        .map(ardia_profile::window_opening);
        let opened = match kind {
            UtilityWindowKind::Settings if PLACES_BEFORE_SHOWING => {
                ardia_ui::open_settings_window_unshown(ui, utility_placement(kind), cx)
            }
            UtilityWindowKind::Import if PLACES_BEFORE_SHOWING => {
                ardia_ui::open_import_window_unshown(ui, utility_placement(kind), cx)
            }
            UtilityWindowKind::Settings => ardia_ui::open_settings_window(ui, cx),
            UtilityWindowKind::Import => ardia_ui::open_import_window(ui, cx),
            UtilityWindowKind::Onboarding => ardia_ui::open_onboarding_window(ui, cx),
            UtilityWindowKind::Intro => ardia_ui::open_intro_window(ui, cx),
        };
        if let Some(opening) = opening {
            opening.opened(opened.as_ref().map_or(0, |h| h.window_id().as_u64()));
        }
        let handle = match opened {
            Ok(handle) => {
                let background = self.coordinator.config().background;
                let _ = handle.update(cx, |_, window, _| {
                    float_utility(window, kind);
                    let placed =
                        crate::window_frames::utility_native(window).is_some_and(|native| {
                            crate::window_frames::place_utility(native, kind, !background)
                        });
                    if !placed {
                        crate::window_frames::remember_utility_frame(window, kind);
                        if !background {
                            window.activate_window();
                        }
                    }
                });
                handle
            }
            Err(problem) => {
                log::info!("ardia-ui didn't open {kind:?} ({problem}), so a placeholder stands in");
                match open_placeholder(cx, &self.coordinator, None, utility_title(kind), None) {
                    Ok(handle) => {
                        let _ = handle.update(cx, |_, window, _| float_utility(window, kind));
                        handle
                    }
                    Err(problem) => {
                        log::error!("{kind:?} has no window on screen: {problem}");
                        return;
                    }
                }
            }
        };
        #[cfg(target_os = "macos")]
        if kind == UtilityWindowKind::Settings {
            let _ = handle.update(cx, |_, window, _| {
                if let Some(native) = crate::window_frames::utility_native(window) {
                    self.coordinator
                        .register_settings_window(handle.window_id(), native);
                }
            });
        }
        self.utility.insert(kind, handle);
    }

    #[cfg(target_os = "macos")]
    fn sync_menu(&mut self, cx: &mut App) {
        if self.coordinator.is_shutting_down() {
            return;
        }
        use crate::menu_bridge::native;
        let state = self.coordinator.store().snapshot();
        let mut context = native::menu_context(&state, &self.coordinator.recently_closed());
        context.extensions = self.coordinator.menu_extensions(&state);
        let marks = self.coordinator.menu_marks(&state);
        let window = self.coordinator.command_window(&state);
        let coordinator = &self.coordinator;
        let available = |command: &str, arg: Option<&str>| {
            coordinator.command_enabled_in(&state, window.as_ref(), &marks, command, arg)
        };
        let mut titles = self.coordinator.menu_titles(&state);
        let tile_pin = available("togglePin", Some("tile"));
        if tile_pin {
            titles.push(("togglePin:tile", native::TILE_PIN_TITLE));
        }
        let routes_undo = state.settings.undo_reopens_closed_tab;
        if routes_undo {
            titles.push(("undo", "Undo"));
        }
        let on_top = crate::menu_bridge::focused_window(&state)
            .and_then(|window| self.coordinator.gpui_window(&window))
            .and_then(|handle| {
                handle
                    .update(cx, |_, window, _| {
                        crate::app_commands::native::kept_on_top(window)
                    })
                    .ok()
            })
            .unwrap_or(false);
        let draws_its_own_menus = self.mode == ShellMode::Standalone;
        let initial_bar = draws_its_own_menus.then(|| native::menu_bar(&context));
        let availability = initial_bar
            .as_ref()
            .map_or(0, |bar| native::availability_signature(bar, &available));
        let signature = native::titled_signature(&context, &titles)
            .wrapping_add(u64::from(on_top))
            .wrapping_add(native::marks_signature(&marks))
            .wrapping_add(availability);
        if self.menu_signature == Some(signature) {
            return;
        }
        self.menu_signature = Some(signature);
        let mut bar = initial_bar.unwrap_or_else(|| native::menu_bar(&context));
        native::retitle(&mut bar, &titles);
        crate::app_commands::native::check_command(&mut bar, "toggleKeepOnTop", on_top);
        native::add_tile_pin_item(&mut bar, tile_pin);
        native::apply_marks(&mut bar, &marks);
        if draws_its_own_menus {
            native::apply_availability(&mut bar, &available);
        }
        if routes_undo {
            native::route_undo(&mut bar);
        }
        let dock = ardia_engine::macos::dock_menu::dock_menu(&context);
        match self.mode {
            ShellMode::Hosted => {
                if let Err(problem) = bar.install() {
                    log::warn!("the menu bar didn't install: {problem}");
                }
                if let Err(problem) = ardia_engine::macos::dock_menu::install_dock_menu(&dock) {
                    log::warn!("the Dock menu didn't install: {problem}");
                }
            }
            ShellMode::Standalone => {
                cx.set_menus(gpui_menus(&bar));
                cx.set_dock_menu(gpui_dock_menu(&dock));
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn sync_menu(&mut self, _: &mut App) {}
}

#[cfg(target_os = "macos")]
pub fn gpui_dock_menu(menu: &ardia_engine::macos::menu::Menu) -> Vec<gpui::MenuItem> {
    let bar = ardia_engine::macos::menu::MenuBar {
        menus: vec![menu.clone()],
    };
    gpui_menus(&bar)
        .pop()
        .map(|menu| menu.items)
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
pub fn gpui_menus(bar: &ardia_engine::macos::menu::MenuBar) -> Vec<gpui::Menu> {
    use ardia_engine::macos::menu::{Menu, MenuItem, MenuRole};

    fn items(menu: &Menu) -> Vec<gpui::MenuItem> {
        let mut out = Vec::new();
        for item in &menu.items {
            match item {
                MenuItem::Separator => {
                    if !matches!(out.last(), None | Some(gpui::MenuItem::Separator)) {
                        out.push(gpui::MenuItem::separator());
                    }
                }
                MenuItem::Command(command) if !command.hidden => {
                    out.push(gpui::MenuItem::Action {
                        name: command.title.clone().into(),
                        action: Box::new(MenuCommand {
                            command: command.command.clone(),
                            arg: command.arg.clone(),
                        }),
                        os_action: None,
                        checked: command.checked,
                        disabled: !command.enabled,
                    });
                }
                MenuItem::Standard(standard) if !standard.hidden => {
                    if let Some(command) =
                        crate::menu_bridge::native::standard_command(&standard.action)
                    {
                        out.push(gpui::MenuItem::Action {
                            name: standard.title.clone().into(),
                            action: Box::new(MenuCommand { command, arg: None }),
                            os_action: None,
                            checked: false,
                            disabled: false,
                        });
                    }
                }
                MenuItem::Submenu(submenu) if submenu.role == Some(MenuRole::Services) => {
                    out.push(gpui::MenuItem::os_submenu(
                        submenu.title.clone(),
                        gpui::SystemMenuType::Services,
                    ));
                }
                MenuItem::Submenu(submenu) if !submenu.hidden => {
                    let children = items(submenu);
                    if !children.is_empty() {
                        out.push(gpui::MenuItem::submenu(gpui::Menu {
                            name: submenu.title.clone().into(),
                            items: children,
                            disabled: false,
                        }));
                    }
                }
                _ => {}
            }
        }
        while matches!(out.last(), Some(gpui::MenuItem::Separator)) {
            out.pop();
        }
        out
    }

    bar.menus
        .iter()
        .filter(|menu| !menu.hidden)
        .map(|menu| gpui::Menu {
            name: menu.title.clone().into(),
            items: items(menu),
            disabled: false,
        })
        .collect()
}

const PLACES_BEFORE_SHOWING: bool = cfg!(target_os = "macos");

fn utility_placement(kind: UtilityWindowKind) -> ardia_ui::UtilityPlacement {
    #[cfg(target_os = "macos")]
    if let Some(saved) = crate::window_frames::saved_utility_placement(kind) {
        return saved;
    }
    let design = crate::window_frames::aux_sizes(kind).map_or([800.0, 600.0], |(size, _)| size);
    let scale = ardia_ui::scale::current();
    ardia_ui::UtilityPlacement::centered([design[0] * scale, design[1] * scale])
}

pub fn install(
    cx: &mut App,
    coordinator: Arc<AppCoordinator>,
    mut wakes: UnboundedReceiver<()>,
    mode: ShellMode,
) {
    prewarm_ui_fonts(cx);
    if let Some(dir) = coordinator.config().data_dir.as_deref() {
        crate::symbols::warm_from_last_launch(dir);
    }
    let executor = cx.foreground_executor().clone();
    coordinator.attach_spawner(move |task| executor.spawn(task).detach());
    #[cfg(target_os = "macos")]
    if mode == ShellMode::Standalone {
        bind_menu_keys(cx);
    }
    ardia_ui::bind_global_keybindings(cx);
    crate::text_services::install(cx, coordinator.clone());
    #[cfg(target_os = "macos")]
    crate::scripting::mac::install(cx, coordinator.clone());
    crate::profiling::observe_keys(cx);
    crate::pip_activation::install(&coordinator);
    crate::system_contrast::install(cx, &coordinator);
    crate::screen_lock::install(&coordinator);
    crate::link_activation::install(&coordinator);
    crate::little_handoff::install(&coordinator);
    crate::updater::start_for(&coordinator);
    crate::menu_tracking::install(&coordinator);
    {
        let coordinator = coordinator.clone();
        cx.on_action(move |action: &MenuCommand, cx| {
            follow_platform_focus(&coordinator, cx);
            coordinator.focus_platform_window();
            if let Err(problem) =
                coordinator.run_menu_command(&action.command, action.arg.as_deref())
            {
                log::debug!("{} didn't run: {problem}", action.command);
            }
        });
    }
    {
        let coordinator = coordinator.clone();
        cx.on_app_quit(move |_| {
            let coordinator = coordinator.clone();
            async move {
                crate::updater::stop_retries();
                coordinator.begin_shutdown();
                crate::webkit::page::close_main_pump();
                let rollback = crate::boot::start_standalone_release_notes_rollback(&coordinator);
                if !coordinator.flush() {
                    log::warn!("the session didn't finish saving before quitting");
                }
                crate::boot::finish_standalone_release_notes_rollback(rollback);
                crate::telemetry::quit();
            }
        })
        .detach();
    }
    {
        let coordinator = coordinator.clone();
        cx.on_window_closed(move |_, closed| {
            #[cfg(target_os = "macos")]
            coordinator.unregister_settings_window(closed);
            if let Some(window) = coordinator.state_window_for_gpui(closed) {
                coordinator.unregister_gpui_window(window);
            }
        })
        .detach();
    }
    if crate::hidden_frames::nudges_hidden_windows(coordinator.config().background) {
        crate::hidden_frames::keep_drawing(cx);
    }
    let mut shell = Shell::new(coordinator.clone(), mode);
    coordinator.show_windows_before_tabs();
    coordinator.start();
    let opened_first = shell.run_pump(cx);
    cx.spawn(async move |cx| {
        if opened_first {
            cx.background_executor().timer(FIRST_FRAME_TURN).await;
        }
        loop {
            if cx.update(|cx| shell.run_pump(cx)) {
                cx.background_executor().timer(FIRST_FRAME_TURN).await;
                continue;
            }
            if wakes.next().await.is_none() {
                break;
            }
            while wakes.try_recv().is_ok() {}
        }
    })
    .detach();
}

fn prewarm_ui_fonts(cx: &App) {
    let text = cx.text_system().clone();
    cx.background_executor()
        .spawn(async move {
            let tabular = gpui::FontFeatures(Arc::new(vec![("tnum".into(), 1)]));
            let weights = [
                gpui::FontWeight::NORMAL,
                gpui::FontWeight::MEDIUM,
                gpui::FontWeight::SEMIBOLD,
                gpui::FontWeight::BOLD,
            ];
            let plain = gpui::font(ardia_ui::look::ui_font());
            let fonts: Vec<gpui::Font> = [tabular, plain.features.clone()]
                .into_iter()
                .flat_map(|features| {
                    let plain = plain.clone();
                    weights.into_iter().map(move |weight| gpui::Font {
                        weight,
                        features: features.clone(),
                        ..plain.clone()
                    })
                })
                .collect();
            text.prewarm_fonts(&fonts);
        })
        .detach();
}

fn float_utility(window: &mut gpui::Window, kind: UtilityWindowKind) {
    if let Some(native) = crate::window_frames::utility_native(window) {
        crate::window_roles::float_for_window_managers(
            native,
            crate::window_roles::utility_role(kind),
        );
    }
}

fn follow_platform_focus(coordinator: &AppCoordinator, cx: &App) {
    let active = cx
        .active_window()
        .and_then(|handle| coordinator.state_window_for_gpui(handle.window_id()));
    coordinator.follow_platform_focus(active.as_ref());
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadsQuestion {
    pub title: String,
    pub detail: String,
    pub leave: String,
    pub keep: String,
}

impl DownloadsQuestion {
    pub fn new(count: u32, quitting: bool) -> Self {
        if quitting {
            return Self::quitting(count);
        }
        let detail = if count == 1 {
            "A download is still in progress. Closing the window cancels it.".to_owned()
        } else {
            format!("{count} downloads are still in progress. Closing the window cancels them.")
        };
        Self {
            title: "Close and cancel downloads?".to_owned(),
            detail,
            leave: "Close".to_owned(),
            keep: "Keep Downloading".to_owned(),
        }
    }

    fn quitting(count: u32) -> Self {
        let (leave, verb) = if cfg!(target_os = "windows") {
            ("Exit", "exit")
        } else {
            ("Quit", "quit")
        };
        let detail = if count == 1 {
            format!(
                "You have 1 download in progress. If you {verb} now, this download will be cancelled."
            )
        } else {
            format!(
                "You have {count} downloads in progress. If you {verb} now, these downloads will be cancelled."
            )
        };
        Self {
            title: format!("Are you sure you want to {verb} Ardia?"),
            detail,
            leave: leave.to_owned(),
            keep: "Cancel".to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct DownloadsChoice {
    leave: bool,
    chosen: bool,
}

impl DownloadsChoice {
    fn chosen(leave: bool) -> Self {
        Self {
            leave,
            chosen: true,
        }
    }

    fn unchosen(leave: bool) -> Self {
        Self {
            leave,
            chosen: false,
        }
    }
}

#[cfg(target_os = "macos")]
fn ask_without_a_window(
    coordinator: &AppCoordinator,
    question: DownloadsQuestion,
    _: bool,
    answer: impl FnOnce(DownloadsChoice) + 'static,
) {
    use ardia_engine::macos::dialogs::Alert;
    let reply = Alert::confirm(
        &question.title,
        &question.detail,
        &question.leave,
        &question.keep,
    )
    .show(None);
    coordinator.spawn(async move {
        answer(match reply.await {
            Ok(choice) => DownloadsChoice::chosen(choice.chose(0)),
            Err(_) => DownloadsChoice::unchosen(false),
        });
    });
}

#[cfg(not(target_os = "macos"))]
fn ask_without_a_window(
    _: &AppCoordinator,
    _: DownloadsQuestion,
    unanswerable: bool,
    answer: impl FnOnce(DownloadsChoice) + 'static,
) {
    log::warn!("there's no window to ask about the downloads in");
    answer(DownloadsChoice::unchosen(unanswerable));
}

#[cfg(target_os = "macos")]
fn bind_menu_keys(cx: &mut App) {
    use crate::menu_bridge::native;
    let bar = native::menu_bar(&ardia_engine::macos::menu::MenuContext {
        app_name: "Ardia".into(),
        ..Default::default()
    });
    let mut bindings = Vec::new();
    for (command, arg, keys) in native::commands_with_keys(&bar) {
        match gpui::KeyBinding::load(
            &keys,
            Box::new(MenuCommand { command, arg }),
            None,
            false,
            None,
            cx,
        ) {
            Ok(binding) => bindings.push(binding),
            Err(problem) => log::debug!("{keys} isn't a GPUI keystroke: {problem:?}"),
        }
    }
    cx.bind_keys(bindings);
}

impl AppCoordinator {
    pub fn state_window_for_gpui(&self, closed: gpui::WindowId) -> Option<WindowId> {
        self.bridge
            .lock()
            .gpui
            .iter()
            .find(|(_, handle)| handle.window_id() == closed)
            .map(|(window, _)| window.clone())
    }

    pub fn reopen(&self, cx: &mut gpui::App) {
        crate::link_activation::reopened();
        let browser_shown = self.browser_window_shown(cx);
        self.dock_clicked(browser_shown, floating_window_shown);
    }

    pub fn dock_clicked(&self, browser_shown: bool, past_floating: impl FnOnce() -> bool) {
        if !browser_shown {
            self.reopen_from_dock(past_floating());
        }
    }

    fn browser_window_shown(&self, cx: &mut gpui::App) -> bool {
        self.browser_window_handles().into_iter().any(|handle| {
            handle
                .update(cx, |_, window, _| shown_on_this_space(window))
                .unwrap_or(false)
        })
    }

    fn browser_window_handles(&self) -> Vec<gpui::AnyWindowHandle> {
        let state = self.store().snapshot();
        self.bridge
            .lock()
            .gpui
            .iter()
            .filter(|(window, _)| {
                state
                    .window(window.as_str())
                    .is_some_and(|w| w.kind.has_tabs())
            })
            .map(|(_, handle)| *handle)
            .collect()
    }

    pub fn reopen_from_dock(&self, past_floating: bool) {
        ardia_telemetry::counts::count("dock_reopens");
        if past_floating {
            ardia_telemetry::counts::count("dock_reopens_past_floating");
        }
        let state = self.store().snapshot();
        let shown = state
            .focus_order
            .iter()
            .find(|w| state.window(w.as_str()).is_some_and(|w| w.kind.has_tabs()))
            .cloned();
        match shown {
            Some(window) => self.effect(ShellEffect::FocusWindow { window }),
            None => {
                self.open_last_window_or_new(crate::last_window::LastWindowSource::Dock);
                self.mark_dirty();
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShownWindow {
    pub visible: bool,
    pub miniaturized: bool,
    pub on_active_space: bool,
    pub panel: bool,
    pub ours: bool,
    pub child: bool,
    pub level: isize,
}

pub const FLOATING_WINDOW_LEVEL: isize = 3;

pub fn floats_over_the_app(window: &ShownWindow) -> bool {
    window.visible
        && !window.miniaturized
        && window.on_active_space
        && !window.panel
        && !window.ours
        && !window.child
        && window.level >= FLOATING_WINDOW_LEVEL
}

#[cfg(target_os = "macos")]
fn floating_window_shown() -> bool {
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::{class, msg_send};

    let app: Option<Retained<AnyObject>> =
        unsafe { msg_send![class!(NSApplication), sharedApplication] };
    let Some(app) = app else {
        return false;
    };
    let list: Option<Retained<AnyObject>> = unsafe { msg_send![&*app, windows] };
    let Some(list) = list else {
        return false;
    };
    let count: usize = unsafe { msg_send![&*list, count] };
    (0..count).any(|index| {
        let window: Option<Retained<AnyObject>> =
            unsafe { msg_send![&*list, objectAtIndex: index] };
        let Some(window) = window else {
            return false;
        };
        let class: &AnyClass = window.class();
        let parent: *mut AnyObject = unsafe { msg_send![&*window, parentWindow] };
        let flag = |value: Bool| value.as_bool();
        floats_over_the_app(&ShownWindow {
            visible: flag(unsafe { msg_send![&*window, isVisible] }),
            miniaturized: flag(unsafe { msg_send![&*window, isMiniaturized] }),
            on_active_space: flag(unsafe { msg_send![&*window, isOnActiveSpace] }),
            panel: flag(unsafe { msg_send![&*window, isKindOfClass: class!(NSPanel)] }),
            ours: class.name().to_bytes().starts_with(b"GPUI"),
            child: !parent.is_null(),
            level: unsafe { msg_send![&*window, level] },
        })
    })
}

#[cfg(not(target_os = "macos"))]
fn floating_window_shown() -> bool {
    false
}

#[cfg(target_os = "macos")]
fn shown_on_this_space(window: &mut gpui::Window) -> bool {
    use objc2::msg_send;
    use objc2::runtime::{AnyObject, Bool};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return false;
    };
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return false;
    };
    let view = appkit.ns_view.as_ptr().cast::<AnyObject>();
    let ns_window: *mut AnyObject = unsafe { msg_send![view, window] };
    if ns_window.is_null() {
        return false;
    }
    let flag = |value: Bool| value.as_bool();
    flag(unsafe { msg_send![ns_window, isVisible] })
        && !flag(unsafe { msg_send![ns_window, isMiniaturized] })
        && flag(unsafe { msg_send![ns_window, isOnActiveSpace] })
}

#[cfg(not(target_os = "macos"))]
fn shown_on_this_space(_window: &mut gpui::Window) -> bool {
    true
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
fn app_window_surface(
    window: &mut gpui::Window,
) -> Option<(ardia_engine::NativeWindowHandle, ardia_engine::Rect)> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let native: u64 = match handle.as_raw() {
        #[cfg(target_os = "windows")]
        RawWindowHandle::Win32(win32) => win32.hwnd.get() as u64,
        #[cfg(target_os = "linux")]
        RawWindowHandle::Xlib(xlib) => xlib.window,
        #[cfg(target_os = "linux")]
        RawWindowHandle::Xcb(xcb) => u64::from(xcb.window.get()),
        _ => return None,
    };
    let size = window.viewport_size();
    Some((
        ardia_engine::NativeWindowHandle(native as usize as *mut std::ffi::c_void),
        ardia_engine::Rect::new(
            0.0,
            0.0,
            f64::from(f32::from(size.width)),
            f64::from(f32::from(size.height)),
        ),
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn app_window_surface(
    _window: &mut gpui::Window,
) -> Option<(ardia_engine::NativeWindowHandle, ardia_engine::Rect)> {
    None
}

#[cfg(test)]
mod tests {
    use super::DownloadsQuestion;

    #[test]
    fn only_a_shown_floating_window_that_is_not_ardias_own_counts_as_floating() {
        use super::{ShownWindow, floats_over_the_app};
        let video = ShownWindow {
            visible: true,
            on_active_space: true,
            level: 3,
            ..ShownWindow::default()
        };
        assert!(floats_over_the_app(&video));
        for not in [
            ShownWindow {
                visible: false,
                ..video
            },
            ShownWindow {
                miniaturized: true,
                ..video
            },
            ShownWindow {
                on_active_space: false,
                ..video
            },
            ShownWindow {
                panel: true,
                ..video
            },
            ShownWindow {
                ours: true,
                ..video
            },
            ShownWindow {
                child: true,
                ..video
            },
            ShownWindow { level: 0, ..video },
        ] {
            assert!(!floats_over_the_app(&not), "{not:?}");
        }
    }

    #[test]
    fn launch_cards_are_the_active_tabs_of_the_windows_there_at_start() {
        use std::sync::Arc;

        use ardia_engine::{BrowserEngine, MockBrowserEngine};
        use ardia_state::Action;
        use ardia_state::windows::WindowKind;
        use ardia_ui::host::UiHost;

        let store = Arc::new(ardia_state::BrowserStore::in_memory(
            ardia_state::BrowserState::from_session(
                ardia_state::persistence::session::SessionData::fresh(
                    ardia_state::persistence::session::LoadOptions::default(),
                ),
                1_795_000_000_000,
            ),
            ardia_state::ids::IdGen::with_launch("launch-cards"),
        ));
        let open = |store: &Arc<ardia_state::BrowserStore>| {
            store
                .dispatch(Action::OpenWindow {
                    kind: WindowKind::Main,
                    profile: None,
                    url: None,
                    frame: None,
                })
                .expect("a window");
            let state = store.snapshot();
            let window = state.window_order.last().expect("opened").clone();
            state
                .active_tab(window.as_str())
                .expect("its card")
                .id
                .clone()
        };
        let restored = open(&store);
        let engine: Arc<dyn BrowserEngine> = Arc::new(MockBrowserEngine::started());
        let app =
            crate::AppCoordinator::new(store.clone(), engine, crate::CoordinatorConfig::default());
        let later = open(&store);
        assert!(app.is_launch_card(&restored));
        assert!(
            !app.is_launch_card(&later),
            "a window opened after start, like the one onboarding opens, is not a launch window"
        );
    }

    #[test]
    fn a_dock_click_over_a_floating_video_is_counted_apart() {
        use std::sync::Arc;

        use ardia_engine::{BrowserEngine, MockBrowserEngine};

        let _started = crate::telemetry::test_client::start_isolated(true);
        let store = Arc::new(ardia_state::BrowserStore::in_memory(
            ardia_state::BrowserState::from_session(
                ardia_state::persistence::session::SessionData::fresh(
                    ardia_state::persistence::session::LoadOptions::default(),
                ),
                1_795_000_000_000,
            ),
            ardia_state::ids::IdGen::with_launch("dock-floating"),
        ));
        let engine: Arc<dyn BrowserEngine> = Arc::new(MockBrowserEngine::started());
        let app = crate::AppCoordinator::new(store, engine, crate::CoordinatorConfig::default());
        app.dock_clicked(false, || true);
        app.dock_clicked(false, || false);
        app.dock_clicked(true, || {
            panic!("a shown browser window ends the click first")
        });
        let counts = ardia_telemetry::counts::take(ardia_telemetry::consent_now().as_ref());
        assert_eq!(counts["dock_reopens"], 2);
        assert_eq!(counts["dock_reopens_past_floating"], 1);
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn the_shell_follows_interface_size_before_any_window_draws(cx: &mut gpui::TestAppContext) {
        use std::sync::Arc;

        use ardia_engine::{BrowserEngine, MockBrowserEngine};
        use ardia_state::actions::Action;
        use ardia_state::settings::SettingsPatch;

        let store = Arc::new(ardia_state::BrowserStore::in_memory(
            ardia_state::BrowserState::from_session(
                ardia_state::persistence::session::SessionData::fresh(
                    ardia_state::persistence::session::LoadOptions::default(),
                ),
                1_795_000_000_000,
            ),
            ardia_state::ids::IdGen::with_launch("set-s17"),
        ));
        let engine: Arc<dyn BrowserEngine> = Arc::new(MockBrowserEngine::started());
        let app = crate::AppCoordinator::new(store, engine, crate::CoordinatorConfig::default());
        ardia_ui::scale::set(1.0);
        let mut shell = super::Shell::new(app.clone(), super::ShellMode::Standalone);
        app.dispatch_action(Action::UpdateSettings {
            patch: SettingsPatch::new().set("interfaceScale", 1.25),
            from_sync: false,
        })
        .expect("saved");
        cx.update(|cx| shell.follow_interface_scale(cx));
        assert_eq!(shell.interface_scale, 1.25);
        assert_eq!(ardia_ui::scale::current(), 1.25);
        ardia_ui::scale::set(1.0);
    }

    #[gpui::test]
    fn presenting_the_first_window_leaves_activation_to_the_launcher(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Arc;

        use ardia_engine::{BrowserEngine, MockBrowserEngine};

        struct Blank;
        impl gpui::Render for Blank {
            fn render(
                &mut self,
                _: &mut gpui::Window,
                _: &mut gpui::Context<Self>,
            ) -> impl gpui::IntoElement {
                gpui::div()
            }
        }

        let store = Arc::new(ardia_state::BrowserStore::in_memory(
            ardia_state::BrowserState::from_session(
                ardia_state::persistence::session::SessionData::fresh(
                    ardia_state::persistence::session::LoadOptions::default(),
                ),
                1_795_000_000_000,
            ),
            ardia_state::ids::IdGen::with_launch("w90-focus"),
        ));
        let engine: Arc<dyn BrowserEngine> = Arc::new(MockBrowserEngine::started());
        let app = crate::AppCoordinator::new(store, engine, crate::CoordinatorConfig::default());
        app.dispatch_action(ardia_state::actions::Action::OpenWindow {
            kind: ardia_state::windows::WindowKind::Main,
            profile: None,
            url: None,
            frame: None,
        })
        .expect("opened");
        let focused = app
            .store()
            .snapshot()
            .focus_order
            .first()
            .cloned()
            .expect("a fresh session has a window");
        assert_eq!(
            app.present_window(&focused),
            crate::coordinator::Presentation::Activate
        );
        let mut shell = super::Shell::new(app, super::ShellMode::Standalone);
        let handle: gpui::AnyWindowHandle = cx.add_window(|_, _| Blank).into();
        cx.update(|cx| shell.present(&focused, handle, None, cx));
        cx.run_until_parked();
        assert_eq!(
            cx.app_activations(),
            Vec::<bool>::new(),
            "a launch with open -g stays in the background, as the old app did"
        );
    }

    #[test]
    fn the_downloads_question_names_what_cancels_them() {
        let closing = DownloadsQuestion::new(1, false);
        assert_eq!(closing.title, "Close and cancel downloads?");
        assert_eq!(
            closing.detail,
            "A download is still in progress. Closing the window cancels it."
        );
        assert_eq!(closing.keep, "Keep Downloading");
        let quitting = DownloadsQuestion::new(3, true);
        let (word, verb) = if cfg!(target_os = "windows") {
            ("Exit", "exit")
        } else {
            ("Quit", "quit")
        };
        assert_eq!(quitting.leave, word);
        assert_eq!(quitting.keep, "Cancel");
        assert_eq!(
            quitting.title,
            format!("Are you sure you want to {verb} Ardia?")
        );
        assert_eq!(
            quitting.detail,
            format!(
                "You have 3 downloads in progress. If you {verb} now, these downloads will be cancelled."
            )
        );
        assert_eq!(
            DownloadsQuestion::new(1, true).detail,
            format!(
                "You have 1 download in progress. If you {verb} now, this download will be cancelled."
            )
        );
    }
}
