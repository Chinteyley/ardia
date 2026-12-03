use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use ardia_theme::theme_file::{self, ThemeRoles};
use ardia_ui::host_data::HostTopics;
use parking_lot::Mutex;
use serde_json::Value;

use crate::coordinator::AppCoordinator;
use crate::plugins::PluginService;

pub const MAX_FILE: usize = 1 << 20;
pub const CONFIG_FILE: &str = "config.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThemeName {
    Own,
    File(String),
    Plugin { plugin: String, id: String },
}

impl ThemeName {
    fn key(&self) -> String {
        match self {
            ThemeName::Own => String::new(),
            ThemeName::File(name) => name.clone(),
            ThemeName::Plugin { plugin, id } => format!("plugin:{plugin}/{id}"),
        }
    }
}

fn file_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn plugin_key(name: &str) -> Option<ThemeName> {
    let (plugin, id) = name.strip_prefix("plugin:")?.split_once('/')?;
    let plugin_ok = (1..=40).contains(&plugin.len())
        && plugin
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && plugin
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    let id_ok = (1..=40).contains(&id.len())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    (plugin_ok && id_ok).then(|| ThemeName::Plugin {
        plugin: plugin.to_owned(),
        id: id.to_owned(),
    })
}

pub fn theme_name(value: Option<&Value>) -> Result<ThemeName, String> {
    match value {
        None | Some(Value::Null) => Ok(ThemeName::Own),
        Some(Value::String(name)) => plugin_key(name)
            .or_else(|| file_name(name).then(|| ThemeName::File(name.clone())))
            .ok_or_else(|| format!("{CONFIG_FILE}: theme {name} isn't a theme name")),
        Some(_) => Err(format!("{CONFIG_FILE}: theme must be a theme name or null")),
    }
}

pub enum Read {
    Missing,
    Text(String),
    Problem(&'static str),
}

pub fn read_regular(path: &Path) -> Read {
    use crate::fs_modes::OpenFlags;
    use std::io::Read as _;
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .open_flags(crate::fs_modes::NO_WAIT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Read::Missing,
        Err(_) => return Read::Problem("can't be read"),
    };
    let Ok(meta) = file.metadata() else {
        return Read::Problem("can't be read");
    };
    if !meta.is_file() {
        return Read::Problem("isn't a regular file");
    }
    if meta.len() > MAX_FILE as u64 {
        return Read::Problem("is over 1 MB");
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_FILE as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Read::Problem("can't be read");
    }
    if bytes.len() > MAX_FILE {
        return Read::Problem("is over 1 MB");
    }
    match String::from_utf8(bytes) {
        Ok(text) => Read::Text(text),
        Err(_) => Read::Problem("can't be read"),
    }
}

#[derive(Default)]
struct Shown {
    name: Option<ThemeName>,
    plugin_mark: Option<String>,
    plugin_pending: bool,
    last_good: HashMap<String, ThemeRoles>,
    problems: Vec<String>,
}

pub struct ConfigTheme {
    config_dir: PathBuf,
    plugins: Box<dyn Fn() -> Option<Arc<PluginService>> + Send + Sync>,
    on_change: Box<dyn Fn() + Send + Sync>,
    shown: Mutex<Shown>,
    reconciling: Mutex<()>,
    stopped: std::sync::atomic::AtomicBool,
    watcher: Mutex<Option<crate::folder_watch::FolderWatcher>>,
    watched: Mutex<Vec<String>>,
    problems_hook: Mutex<Option<ProblemsHook>>,
    width_hook: Mutex<Option<WidthHook>>,
    settings_hook: Mutex<Option<SettingsHook>>,
    folder_hook: Mutex<Option<FolderHook>>,
}

type FolderHook = Box<dyn Fn() + Send + Sync>;

type SettingsHook = Box<dyn Fn(&serde_json::Map<String, Value>) -> Vec<String> + Send + Sync>;

type WidthHook = Box<dyn Fn(f32) + Send + Sync>;

type ProblemsHook = Box<dyn Fn(Vec<String>) + Send + Sync>;

impl ConfigTheme {
    pub fn new(
        config_dir: PathBuf,
        plugins: impl Fn() -> Option<Arc<PluginService>> + Send + Sync + 'static,
        on_change: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        ConfigTheme {
            config_dir,
            plugins: Box::new(plugins),
            on_change: Box::new(on_change),
            shown: Mutex::new(Shown::default()),
            reconciling: Mutex::new(()),
            stopped: std::sync::atomic::AtomicBool::new(false),
            watcher: Mutex::new(None),
            watched: Mutex::new(Vec::new()),
            problems_hook: Mutex::new(None),
            width_hook: Mutex::new(None),
            settings_hook: Mutex::new(None),
            folder_hook: Mutex::new(None),
        }
    }

    pub fn on_folder_changed(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.folder_hook.lock() = Some(Box::new(hook));
    }

    fn tell_folder_changed(&self) {
        if let Some(hook) = self.folder_hook.lock().as_ref() {
            hook();
        }
    }

    pub fn on_problems(&self, hook: impl Fn(Vec<String>) + Send + Sync + 'static) {
        *self.problems_hook.lock() = Some(Box::new(hook));
    }

    pub fn on_settings(
        &self,
        hook: impl Fn(&serde_json::Map<String, Value>) -> Vec<String> + Send + Sync + 'static,
    ) {
        *self.settings_hook.lock() = Some(Box::new(hook));
    }

    fn read_settings(&self, doc: &serde_json::Map<String, Value>) -> Vec<String> {
        self.settings_hook
            .lock()
            .as_ref()
            .map(|hook| hook(doc))
            .unwrap_or_default()
    }

    pub fn on_sidebar_width(&self, hook: impl Fn(f32) + Send + Sync + 'static) {
        *self.width_hook.lock() = Some(Box::new(hook));
    }

    fn tell_sidebar_width(&self, width: f32) {
        if let Some(hook) = self.width_hook.lock().as_ref() {
            hook(width);
        }
    }

    fn tell_problems(&self, problems: &[String]) {
        if let Some(hook) = self.problems_hook.lock().as_ref() {
            hook(problems.to_vec());
        }
    }

    pub fn problems(&self) -> Vec<String> {
        self.shown.lock().problems.clone()
    }

    pub fn shown_name(&self) -> Option<ThemeName> {
        self.shown.lock().name.clone()
    }

    fn named(
        &self,
        problems: &mut Vec<String>,
        settings: &mut Option<serde_json::Map<String, Value>>,
    ) -> Option<ThemeName> {
        let path = self.config_dir.join(CONFIG_FILE);
        let text = match read_regular(&path) {
            Read::Missing => return Some(ThemeName::Own),
            Read::Problem(why) => {
                problems.push(format!("{CONFIG_FILE}: {why}"));
                return None;
            }
            Read::Text(text) => text,
        };
        let doc: Value = match serde_json::from_str(&text) {
            Ok(doc) => doc,
            Err(error) => {
                problems.push(format!("{CONFIG_FILE}: isn't valid JSON ({error})"));
                return None;
            }
        };
        let Value::Object(fields) = doc else {
            problems.push(format!("{CONFIG_FILE}: must be an object"));
            return None;
        };
        let named = match theme_name(fields.get("theme")) {
            Ok(name) => Some(name),
            Err(problem) => {
                problems.push(problem);
                None
            }
        };
        *settings = Some(fields);
        named
    }

    fn roles_of(
        &self,
        name: &ThemeName,
        last_good: &mut HashMap<String, ThemeRoles>,
        problems: &mut Vec<String>,
    ) -> (Option<ThemeRoles>, Option<String>, bool) {
        let key = name.key();
        let (file, text, mark) = match name {
            ThemeName::Own => return (None, None, false),
            ThemeName::File(theme) => {
                let file = format!("themes/{theme}.json");
                match read_regular(&self.config_dir.join(&file)) {
                    Read::Missing => {
                        problems.push(format!("{CONFIG_FILE}: theme {theme} has no file {file}"));
                        return (None, None, false);
                    }
                    Read::Problem(why) => {
                        problems.push(format!("{file}: {why}"));
                        return (last_good.get(&key).cloned(), None, false);
                    }
                    Read::Text(text) => (file, text, None),
                }
            }
            ThemeName::Plugin { plugin, id } => {
                let service = (self.plugins)();
                if service.as_ref().is_some_and(|s| s.is_discovering()) {
                    return (None, None, true);
                }
                let mark = service.as_ref().and_then(|s| s.theme_mark(plugin, id));
                let Some(service) = service.filter(|_| mark.is_some()) else {
                    problems.push(format!(
                        "{CONFIG_FILE}: theme {key} needs the {plugin} plugin turned on with a theme {id}"
                    ));
                    return (None, None, false);
                };
                match service.theme_text(plugin, id) {
                    Ok((file, text)) => (file, text, mark),
                    Err(reason) => {
                        problems.push(format!("{CONFIG_FILE}: theme {key}: {reason}"));
                        return (last_good.get(&key).cloned(), mark, false);
                    }
                }
            }
        };
        let parsed = theme_file::parse_theme_file(&file, &text);
        problems.extend(parsed.problems);
        match parsed.roles {
            Some(roles) => {
                last_good.insert(key, roles.clone());
                (Some(roles), mark, false)
            }
            None => (last_good.get(&key).cloned(), mark, false),
        }
    }

    pub fn reconcile(&self) -> bool {
        let _one_at_a_time = self.reconciling.lock();
        self.reconcile_held()
    }

    fn reconcile_held(&self) -> bool {
        if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        let mut problems = Vec::new();
        let mut settings = None;
        let named = self.named(&mut problems, &mut settings);
        if let Some(doc) = &settings {
            problems.extend(self.read_settings(doc));
        }
        let (name, mut last_good) = {
            let mut shown = self.shown.lock();
            let Some(name) = named.or_else(|| shown.name.clone()) else {
                if shown.problems != problems {
                    for problem in &problems {
                        log::warn!("[config] {problem}");
                    }
                    shown.problems = problems.clone();
                }
                drop(shown);
                self.tell_problems(&problems);
                return false;
            };
            shown.name = Some(name.clone());
            (name, std::mem::take(&mut shown.last_good))
        };
        let (roles, mark, plugin_pending) = self.roles_of(&name, &mut last_good, &mut problems);
        self.follow_links(&name);
        let key = name.key();
        let mut shown = self.shown.lock();
        shown.last_good = last_good;
        shown.plugin_mark = mark;
        shown.plugin_pending = plugin_pending;
        if shown.problems != problems {
            for problem in &problems {
                log::warn!("[config] {problem}");
            }
            shown.problems = problems.clone();
        }
        drop(shown);
        if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        self.tell_problems(&problems);
        if plugin_pending {
            return false;
        }
        let look = roles.as_ref().and_then(|r| r.look.clone());
        let (changed, next_sidebar_width) = {
            #[cfg(test)]
            let _base_theme_lock = lock_base_theme();
            let width_before = ardia_theme::theme_look::active_look().and_then(|l| l.sidebar_width);
            let restyled = theme_file::set_base_theme(roles);
            let relooked = ardia_theme::theme_look::set_active_look(look.clone());
            let mut next_sidebar_width = None;
            if relooked {
                gpui::set_font_weight_map(font_weights(look.as_ref()));
                ardia_ui::primitives::symbol_glyphs::set_symbol_names(
                    look.as_ref()
                        .map(|l| l.icons.clone().into_iter().collect())
                        .unwrap_or_default(),
                );
                if let Some(width) = look.as_ref().and_then(|l| l.sidebar_width)
                    && Some(width) != width_before
                {
                    next_sidebar_width = Some(width);
                }
            }
            (restyled || relooked, next_sidebar_width)
        };
        if let Some(width) = next_sidebar_width {
            self.tell_sidebar_width(width);
        }
        if changed {
            log::info!(
                "[config] theme {} applied",
                if key.is_empty() {
                    "(Ardia's own)"
                } else {
                    &key
                }
            );
            ardia_telemetry::counts::count("config_theme_applies");
            (self.on_change)();
        }
        changed
    }

    pub fn plugins_changed(&self) -> bool {
        let _one_at_a_time = self.reconciling.lock();
        let (plugin, id, mark, pending) = {
            let shown = self.shown.lock();
            match &shown.name {
                Some(ThemeName::Plugin { plugin, id }) => (
                    plugin.clone(),
                    id.clone(),
                    shown.plugin_mark.clone(),
                    shown.plugin_pending,
                ),
                _ => return false,
            }
        };
        let now = (self.plugins)().and_then(|s| s.theme_mark(&plugin, &id));
        (pending || now != mark) && self.reconcile_held()
    }

    pub(crate) fn watch_paths(&self, name: &ThemeName) -> Vec<String> {
        let mut paths = vec![self.config_dir.clone(), self.config_dir.join("themes")];
        let mut linked = vec![
            self.config_dir.join(CONFIG_FILE),
            self.config_dir.join("themes"),
        ];
        match name {
            ThemeName::File(theme) => {
                linked.push(self.config_dir.join(format!("themes/{theme}.json")));
            }
            ThemeName::Plugin { plugin, .. } => {
                if let Some(folder) = (self.plugins)().and_then(|s| s.theme_folder(plugin)) {
                    paths.push(folder);
                }
            }
            ThemeName::Own => {}
        }
        for path in linked {
            if let Ok(real) = std::fs::canonicalize(&path) {
                paths.push(if real.is_dir() {
                    real
                } else {
                    real.parent().map(Path::to_path_buf).unwrap_or(real)
                });
            } else if let Ok(target) = std::fs::read_link(&path) {
                let target = path.parent().map_or(target.clone(), |at| at.join(&target));
                if let Some(folder) = target
                    .ancestors()
                    .skip(1)
                    .find_map(|folder| std::fs::canonicalize(folder).ok())
                {
                    paths.push(folder);
                }
            }
        }
        let mut paths: Vec<String> = paths
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }

    fn follow_links(&self, name: &ThemeName) {
        let paths = self.watch_paths(name);
        let mut watched = self.watched.lock();
        if *watched == paths {
            return;
        }
        if let Some(watcher) = self.watcher.lock().as_ref() {
            watcher.watch(paths.clone());
            *watched = paths;
        }
    }

    pub fn watch(self: &Arc<Self>) {
        let _one_at_a_time = self.reconciling.lock();
        if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let me = Arc::downgrade(self);
        let watcher = crate::folder_watch::FolderWatcher::new(Box::new(move |_| {
            if let Some(me) = me.upgrade() {
                me.reconcile();
                me.tell_folder_changed();
            }
        }));
        let paths = self.watch_paths(&self.shown_name().unwrap_or(ThemeName::Own));
        watcher.watch(paths.clone());
        *self.watched.lock() = paths;
        *self.watcher.lock() = Some(watcher);
    }

    pub fn stop(&self) {
        {
            let _one_at_a_time = self.reconciling.lock();
            self.stopped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let watcher = self.watcher.lock().take();
        if let Some(watcher) = watcher {
            watcher.stop();
        }
    }
}

pub fn font_weights(
    look: Option<&ardia_theme::theme_look::ThemeLook>,
) -> [Option<gpui::FontWeight>; 4] {
    let stock = ["400", "500", "600", "700"];
    let mut out = [None; 4];
    if let Some(look) = look {
        for (index, given) in look.weights.iter().enumerate() {
            if given != stock[index] {
                out[index] = given.parse::<f32>().ok().map(gpui::FontWeight);
            }
        }
    }
    out
}

static CURRENT: Mutex<Option<Arc<ConfigTheme>>> = Mutex::new(None);

pub fn start(coordinator: &Arc<AppCoordinator>, config_dir: PathBuf) {
    let theme = wired(coordinator, config_dir);
    let old = CURRENT.lock().replace(Arc::clone(&theme));
    if let Some(old) = old {
        old.stop();
    }
    let carried = crate::counted::carried();
    let reader = Arc::downgrade(coordinator);
    let spawned = std::thread::Builder::new()
        .name("config-theme".into())
        .spawn(move || {
            let _counting = carried.enter();
            read_at_launch(&theme, &reader);
            theme.watch();
            theme.reconcile();
        });
    if let Err(error) = spawned {
        log::warn!("[config] the theme reader didn't start: {error}");
        coordinator.post(AppCoordinator::end_launch_config_read);
    }
}

pub(crate) fn read_at_launch(theme: &ConfigTheme, coordinator: &Weak<AppCoordinator>) {
    theme.reconcile();
    if let Some(c) = coordinator.upgrade() {
        c.post(AppCoordinator::end_launch_config_read);
    }
}

pub fn wired(coordinator: &Arc<AppCoordinator>, config_dir: PathBuf) -> Arc<ConfigTheme> {
    let plugins: Weak<AppCoordinator> = Arc::downgrade(coordinator);
    let signal: Weak<AppCoordinator> = Arc::downgrade(coordinator);
    let theme = Arc::new(ConfigTheme::new(
        config_dir,
        move || plugins.upgrade().and_then(|c| c.plugin_service()),
        move || {
            if let Some(c) = signal.upgrade() {
                c.signal.emit(HostTopics::PLUGINS);
            }
        },
    ));
    let sizer: Weak<AppCoordinator> = Arc::downgrade(coordinator);
    theme.on_sidebar_width(move |width| {
        if let Some(c) = sizer.upgrade() {
            c.post(move |c| {
                let width = f64::from(width.round());
                if (c.store().snapshot().settings.sidebar_width - width).abs() >= 0.5 {
                    let _ = c.dispatch_action(ardia_state::Action::UpdateSettings {
                        patch: ardia_state::settings::SettingsPatch::new()
                            .set("sidebarWidth", width),
                        from_sync: false,
                    });
                }
            });
        }
    });
    let reader: Weak<AppCoordinator> = Arc::downgrade(coordinator);
    let last_read_settings: Mutex<Option<Option<Value>>> = Mutex::new(None);
    theme.on_settings(move |doc| {
        let Some(c) = reader.upgrade() else {
            return Vec::new();
        };
        let state = c.store().snapshot();
        let read = crate::config_settings::read(doc, &state.settings, &state.profile_order);
        let file_settings = doc.get("settings").cloned();
        let file_changed = {
            let mut last = last_read_settings.lock();
            let changed = last.as_ref() != Some(&file_settings);
            *last = Some(file_settings);
            changed
        };
        let differs = !crate::config_settings::changed(&read.values, &state.settings).is_empty();
        if differs && !file_changed {
            let values = read.values.clone();
            c.post(move |c| {
                let settings = &c.store().snapshot().settings;
                if !crate::config_settings::changed(&values, settings).is_empty() {
                    ardia_telemetry::counts::count("config_settings_kept_your_choice");
                }
            });
        }
        if file_changed {
            let values = read.values;
            c.post(move |c| c.apply_config_settings(&values));
        }
        read.problems
    });
    let noticer: Weak<AppCoordinator> = Arc::downgrade(coordinator);
    theme.on_folder_changed(move || {
        if let Some(c) = noticer.upgrade() {
            c.post(|c| c.check_approval_notices(false));
        }
    });
    let poster: Weak<AppCoordinator> = Arc::downgrade(coordinator);
    theme.on_problems(move |problems| {
        if let Some(c) = poster.upgrade() {
            c.post(move |_| crate::config_problems::report(problems));
        }
    });
    theme
}

pub fn plugins_changed(coordinator: &AppCoordinator) {
    let current = CURRENT.lock().clone();
    let Some(theme) = current else {
        return;
    };
    if !matches!(theme.shown_name(), Some(ThemeName::Plugin { .. })) {
        return;
    }
    coordinator.post(move |_| {
        let carried = crate::counted::carried();
        let _ = std::thread::Builder::new()
            .name("config-theme".into())
            .spawn(move || {
                let _counting = carried.enter();
                theme.plugins_changed();
            });
    });
}

pub fn stop() {
    let current = CURRENT.lock().take();
    if let Some(theme) = current {
        theme.stop();
    }
}

#[cfg(test)]
pub(crate) fn lock_base_theme() -> parking_lot::ReentrantMutexGuard<'static, ()> {
    static LOCK: parking_lot::ReentrantMutex<()> = parking_lot::ReentrantMutex::new(());
    LOCK.lock()
}

#[cfg(test)]
fn reset_base_theme_globals() {
    theme_file::set_base_theme(None);
    ardia_theme::theme_look::set_active_look(None);
    gpui::set_font_weight_map([None; 4]);
    ardia_ui::primitives::symbol_glyphs::set_symbol_names(Default::default());
}

#[cfg(test)]
pub(crate) struct BaseThemeGuard {
    _lock: parking_lot::ReentrantMutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for BaseThemeGuard {
    fn drop(&mut self) {
        reset_base_theme_globals();
    }
}

#[cfg(test)]
pub(crate) fn isolated_base_theme() -> BaseThemeGuard {
    let lock = lock_base_theme();
    reset_base_theme_globals();
    BaseThemeGuard { _lock: lock }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn theme_weights_map_only_the_names_a_theme_changes() {
        assert_eq!(font_weights(None), [None; 4]);
        let mut look = ardia_theme::theme_look::ThemeLook::default();
        look.weights[1] = "600".into();
        assert_eq!(
            font_weights(Some(&look)),
            [None, Some(gpui::FontWeight(600.0)), None, None]
        );
    }

    #[test]
    fn theme_names_follow_the_config_rules() {
        assert_eq!(theme_name(None), Ok(ThemeName::Own));
        assert_eq!(theme_name(Some(&Value::Null)), Ok(ThemeName::Own));
        assert_eq!(
            theme_name(Some(&json!("nord-2_b"))),
            Ok(ThemeName::File("nord-2_b".into()))
        );
        assert_eq!(
            theme_name(Some(&json!("plugin:w102probe/dusk"))),
            Ok(ThemeName::Plugin {
                plugin: "w102probe".into(),
                id: "dusk".into()
            })
        );
        for bad in [
            json!("Nord"),
            json!("-x"),
            json!("../x"),
            json!("plugin:A/b"),
            json!(1),
        ] {
            assert!(theme_name(Some(&bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn plugin_theme_waits_for_discovery_without_false_problem() {
        let _isolated = isolated_base_theme();
        let dir = tempfile::tempdir().unwrap();
        let data = std::fs::canonicalize(dir.path()).unwrap();
        let config_dir = data.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join(CONFIG_FILE),
            r#"{"theme":"plugin:demo/dusk"}"#,
        )
        .unwrap();
        let service = crate::plugins::PluginService::new(
            crate::plugins::PluginFolders::new(data, config_dir.clone()),
            Arc::new(crate::plugins::CoordinatorEnv::new(Weak::new())),
        );
        service.begin_async_start();
        let shared = Arc::clone(&service);
        let theme = ConfigTheme::new(config_dir, move || Some(Arc::clone(&shared)), || {});
        assert!(!theme.reconcile());
        assert!(theme.problems().is_empty());

        service.finish_discovery();
        assert!(!theme.plugins_changed());
        assert_eq!(theme.problems().len(), 1);
    }
}
