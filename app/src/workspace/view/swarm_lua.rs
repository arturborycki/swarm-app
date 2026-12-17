//! swarm-term: key bindings, modes and actions from `~/.config/swarm/init.lua`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use warp_terminal::local_tty::daemon;
use warpui::keymap::macros::*;
use warpui::keymap::{BindingDescription, EditableBinding, FixedBinding, Keystroke, Trigger};
use warpui::{SingletonEntity, ViewContext};

use super::{CodeReviewPaneContext, Workspace};
use super::swarm_tools::swarmctl_command;
use crate::code::buffer_location::LocalOrRemotePath;
use crate::code::editor_management::CodeSource;
use crate::code_review::diff_state::DiffMode;
use crate::code_review::telemetry_event::CodeReviewPaneEntrypoint;
use crate::swarm::lua_config::{self, AppRequest, Config, Loaded, Target};
use crate::swarm::{board, notify, panels};
use crate::swarm::sessions::SwarmSessions;
use warp_terminal::local_tty::daemon::DaemonSession;

type Host = Option<String>;
use crate::terminal::view::TerminalAction;
use crate::util::file::external_editor::settings::EditorChoice;
use crate::util::file::external_editor::{EditorSettings, open_text_file_to_edit};
use crate::util::openable_file_type::{FileTarget, resolve_file_target};
use crate::view_components::DismissibleToast;
use crate::workspace::WorkspaceAction;

/// How often init.lua (and the files beside it) is checked for changes.
const POLL: Duration = Duration::from_secs(2);

/// The group of the keys init.lua binds, replaced as a whole on every load.
const BINDING_GROUP: &str = "swarm_lua";

/// A load is running: windows don't start a second one.
static LOADING: AtomicBool = AtomicBool::new(false);

/// The toast that shows the active mode.
const MODE_TOAST: &str = "swarm_lua_mode";

/// The mode the toast shows now (one toast for all windows' modes, which are shared).
static SHOWN_MODE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Keys an exclusive mode swallows when it doesn't bind them.
const EXCLUSIVE_KEYS: &str = "abcdefghijklmnopqrstuvwxyz0123456789-=[]\\;',./`";
const EXCLUSIVE_NAMED: &[&str] = &[
    "space",
    "enter",
    "tab",
    "backspace",
    "delete",
    "left",
    "right",
    "up",
    "down",
    "home",
    "end",
    "pageup",
    "pagedown",
];

impl Workspace {
    pub(super) fn schedule_swarm_lua_poll(&mut self, ctx: &mut ViewContext<Self>) {
        self.swarm_reload_lua_config(false, ctx);
        self.swarm_show_held_notifications(ctx);
        self.swarm_keep_board_up(ctx);
        if panels::prune() {
            ctx.notify();
        }
        let _ = ctx.spawn(
            async move { warpui::r#async::Timer::after(POLL).await },
            |me, _, ctx| {
                me.schedule_swarm_lua_poll(ctx);
            },
        );
    }

    /// Opens init.lua in an editor, making it first if there is none (Open Configuration).
    pub(super) fn swarm_open_lua_config(&mut self, ctx: &mut ViewContext<Self>) {
        let path = lua_config::config_path();
        if let Err(e) = lua_config::create_if_missing(&path) {
            self.swarm_alert("Couldn't make init.lua", format!("{}: {e}", path.display()), ctx);
            return;
        }
        // Swarm's own editor or $EDITOR if that's the choice in Settings, and Swarm's when
        // there is no other.
        let choice = *EditorSettings::as_ref(ctx).open_file_editor;
        let target = if matches!(choice, EditorChoice::Warp | EditorChoice::EnvEditor) {
            resolve_file_target(&path, EditorSettings::as_ref(ctx), None)
        } else if open_text_file_to_edit(&path, ctx) {
            return;
        } else {
            FileTarget::CodeEditor(*EditorSettings::as_ref(ctx).open_file_layout)
        };
        let source = CodeSource::Link { path: path.clone(), range_start: None, range_end: None };
        self.open_file_with_target(path, target, None, source, ctx);
    }

    /// Loads init.lua again if it changed since the last load, or always with `force`
    /// (Reload Configuration), when it also reports the result.
    pub(super) fn swarm_reload_lua_config(&mut self, force: bool, ctx: &mut ViewContext<Self>) {
        let path = lua_config::config_path();
        let modified = lua_config::modified(&path);
        if !force {
            let current = lua_config::CURRENT.lock().ok();
            let unchanged = match current.as_ref().and_then(|c| c.as_ref()) {
                Some(loaded) => loaded.path == path && loaded.modified == modified,
                None => modified.is_none(),
            };
            if unchanged {
                return;
            }
        }
        if LOADING.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(mut command) = swarmctl_command(None) else {
            LOADING.store(false, Ordering::SeqCst);
            return;
        };
        command.args(["--json", "config", "check"]).arg(&path);
        let Some(daemons) = daemon::daemons() else {
            LOADING.store(false, Ordering::SeqCst);
            return;
        };
        let rx = daemons.run(async move {
            let output = tokio::process::Command::from(command).output().await?;
            match lua_config::parse(&output.stdout) {
                Ok(config) => anyhow::Ok(config),
                Err(_) => anyhow::bail!(
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                        .trim()
                        .trim_start_matches("swarmctl: ")
                ),
            }
        });
        let _ = ctx.spawn(async move { rx.recv().await }, move |me, result, ctx| {
            LOADING.store(false, Ordering::SeqCst);
            match result {
                Ok(Ok(config)) => me.swarm_apply_lua_config(config, path, modified, force, ctx),
                Ok(Err(e)) => {
                    // Remember the file as seen, so a broken swarmctl isn't run every two seconds.
                    if let Ok(mut current) = lua_config::CURRENT.lock() {
                        if let Some(loaded) = current.as_mut() {
                            loaded.modified = modified;
                        } else {
                            *current = Some(empty_load(path.clone(), modified));
                        }
                    }
                    if force {
                        me.swarm_alert("Couldn't load init.lua", format!("{e:#}"), ctx);
                    } else {
                        log::warn!("swarm: couldn't load {}: {e:#}", path.display());
                    }
                }
                Err(_) => {}
            }
        });
    }

    fn swarm_apply_lua_config(
        &mut self,
        config: Config,
        path: std::path::PathBuf,
        modified: Option<std::time::SystemTime>,
        force: bool,
        ctx: &mut ViewContext<Self>,
    ) {
        let (generation, cleared_before) = lua_config::CURRENT
            .lock()
            .ok()
            .and_then(|c| c.as_ref().map(|l| (l.generation + 1, l.cleared.clone())))
            .unwrap_or((1, Vec::new()));
        if !cleared_before.is_empty() {
            for name in &cleared_before {
                ctx.remove_custom_trigger(name);
            }
            crate::keyboard::load_custom_keybindings(ctx);
        }
        lua_config::exit_mode(true);

        let flag = lua_config::leak(format!("SwarmLua{generation}"));
        let mut mode_flags: HashMap<String, &'static str> = HashMap::new();
        for name in config
            .modes
            .keys()
            .chain(config.bindings.iter().filter_map(|b| b.mode.as_ref()))
        {
            mode_flags
                .entry(name.clone())
                .or_insert_with(|| lua_config::leak(format!("SwarmLua{generation}Mode_{name}")));
        }

        let mut targets: Vec<(Target, Option<String>)> = Vec::new();
        let mut bindings: Vec<FixedBinding> = Vec::new();
        let mut problems: Vec<String> = config.errors().map(|d| d.to_string()).collect();
        let mut add = |keys: &str,
                       target: Target,
                       mode: Option<&String>,
                       targets: &mut Vec<(Target, Option<String>)>| {
            let index = targets.len();
            targets.push((target, mode.cloned()));
            let when = match mode.and_then(|m| mode_flags.get(m)) {
                Some(mode_flag) => id!("Workspace") & id!(flag) & id!(*mode_flag),
                None => id!("Workspace") & id!(flag) & !id!(lua_config::EXCLUSIVE_FLAG),
            };
            bindings.push(
                FixedBinding::new(keys, WorkspaceAction::SwarmLuaKey(index), when)
                    .with_group(BINDING_GROUP),
            );
        };

        // Matched last-registered first: keys outside modes, then what modes swallow, then
        // the modes' own keys.
        let binding_target =
            |b: &lua_config::Binding, problems: &mut Vec<String>| -> Option<Target> {
                match lua_config::app_action(&b.action, &b.args) {
                    Ok(Target::App(name)) if ctx.get_binding_by_name(&name).is_none() => {
                        problems.push(format!(
                            "{}: {} is bound to {name}, which the app doesn't have",
                            b.source, b.key
                        ));
                        None
                    }
                    Ok(Target::Custom { name, .. }) if !config.actions.contains_key(&name) => None,
                    Ok(Target::Custom { name, args, .. }) => Some(Target::Custom {
                        name,
                        args,
                        key: Some(b.key.clone()),
                    }),
                    Ok(t) => Some(t),
                    Err(e) => {
                        problems.push(format!("{}: {}: {e}", b.source, b.key));
                        None
                    }
                }
            };
        let resolved: Vec<(&lua_config::Binding, Target)> = config
            .bindings
            .iter()
            .filter_map(|b| binding_target(b, &mut problems).map(|t| (b, t)))
            .collect();
        for (b, t) in resolved.iter().filter(|(b, _)| b.mode.is_none()) {
            add_sequence(&mut add, b, t, &mut problems, &mut targets);
        }
        for (name, mode) in &config.modes {
            if mode.exclusive {
                let swallowed = EXCLUSIVE_KEYS
                    .chars()
                    .map(|c| c.to_string())
                    .chain(EXCLUSIVE_NAMED.iter().map(|k| k.to_string()))
                    .flat_map(|k| lua_config::keystroke_variants(&k).unwrap_or_default())
                    .chain(('a'..='z').map(|c| format!("shift-{}", c.to_ascii_uppercase())));
                for key in swallowed {
                    add_binding_raw(&mut add, &key, Target::Nothing, name, &mut targets);
                }
            }
            let binds_escape = config.bindings.iter().any(|b| {
                b.mode.as_ref() == Some(name) && b.keys.first().is_some_and(|k| k == "escape")
            });
            if !binds_escape {
                add_binding_raw(&mut add, "escape", Target::ModeExit, name, &mut targets);
            }
        }
        for removal in config
            .removals
            .iter()
            .filter(|r| r.mode.is_some() && r.action.is_none())
        {
            let keys: Vec<String> = removal
                .key
                .split_once('/')
                .map(|(_, k)| k)
                .unwrap_or(&removal.key)
                .split('>')
                .map(str::to_string)
                .collect();
            if let (Ok(variants), Some(mode)) =
                (lua_config::sequence_variants(&keys), removal.mode.as_ref())
            {
                for v in variants {
                    add_binding_raw(&mut add, &v, Target::Nothing, mode, &mut targets);
                }
            }
        }
        for (b, t) in resolved.iter().filter(|(b, _)| b.mode.is_some()) {
            add_sequence(&mut add, b, t, &mut problems, &mut targets);
        }

        // Keys taken away from the app's own shortcuts.
        let mut cleared = Vec::new();
        let drop_defaults = config
            .settings
            .get("keys.defaults")
            .and_then(|v| v.as_bool())
            == Some(false);
        let removals: Vec<(Vec<Vec<Keystroke>>, Option<String>)> = config
            .removals
            .iter()
            .filter(|r| r.mode.is_none())
            .filter_map(|r| {
                let keys: Vec<String> = r.key.split('>').map(str::to_string).collect();
                let variants = lua_config::sequence_variants(&keys).ok()?;
                let parsed = variants
                    .iter()
                    .filter_map(|v| {
                        v.split_whitespace()
                            .map(Keystroke::parse)
                            .collect::<Result<Vec<_>, _>>()
                            .ok()
                    })
                    .collect();
                let only = match r
                    .action
                    .as_deref()
                    .map(|a| lua_config::app_action(a, &serde_json::Value::Null))
                {
                    Some(Ok(Target::App(name))) => Some(name),
                    Some(_) => return None,
                    None => None,
                };
                Some((parsed, only))
            })
            .collect();
        for lens in ctx.editable_bindings() {
            let Trigger::Keystrokes(keys) = lens.trigger else {
                continue;
            };
            if lens.name.starts_with("swarm_lua:") {
                continue;
            }
            let hit = drop_defaults
                || removals.iter().any(|(variants, only)| {
                    only.as_ref().is_none_or(|n| n == lens.name)
                        && variants.iter().any(|v| v == keys)
                });
            if hit {
                cleared.push(lens.name.to_string());
            }
        }
        for name in &cleared {
            ctx.set_custom_trigger(name.clone(), Trigger::Empty);
        }

        // The last load's keys go: only this load's are matched (and kept in memory).
        ctx.remove_priority_bindings_in_group(BINDING_GROUP);
        ctx.register_priority_bindings(bindings);

        // Custom actions in the command palette.
        let mut palette = Vec::new();
        if let Ok(mut known) = lua_config::IN_PALETTE.lock() {
            for action in config.actions.values().filter(|a| !a.hidden) {
                if known.contains(&action.name) {
                    continue;
                }
                known.push(action.name.clone());
                let name = lua_config::leak(format!("swarm_lua:{}", action.name));
                palette.push(
                    EditableBinding::new(
                        name,
                        BindingDescription::new_preserve_case(action.title.clone()),
                        WorkspaceAction::SwarmRunLuaAction(action.name.clone()),
                    )
                    .with_context_predicate(id!("Workspace")),
                );
            }
        }
        if !palette.is_empty() {
            ctx.register_editable_bindings(palette);
        }

        if let Some(prefix) = config.settings.get("keys.prefix").and_then(|v| v.as_str()) {
            use settings::Setting as _;
            let prefix = prefix.to_string();
            crate::settings::swarm_keys::SwarmKeySettings::handle(ctx).update(
                ctx,
                |settings, ctx| {
                    if *settings.prefix != prefix {
                        if let Err(e) = settings.prefix.set_value(prefix, ctx) {
                            log::warn!("swarm: couldn't set the prefix key from init.lua: {e:#}");
                        }
                    }
                },
            );
        }

        lua_config::set_links(&config.links);
        lua_config::set_segments(&config.segments);
        lua_config::set_ports(&config.ports);
        notify::set_rules(notify::Rules::from_settings(&config.settings));
        if let Some(v) = config.settings.get("notify.long_command") {
            swarm_long_command_notifications(v, ctx);
        }
        let bound = config.bindings.len();
        let actions = config.actions.values().filter(|a| !a.hidden).count();
        let exists = config.exists;
        if let Ok(mut current) = lua_config::CURRENT.lock() {
            let exclusive = config
                .modes
                .iter()
                .filter(|(_, m)| m.exclusive)
                .map(|(n, _)| n.clone())
                .collect();
            *current = Some(Loaded {
                generation,
                flag,
                mode_flags,
                exclusive,
                targets,
                actions: config.actions.keys().cloned().collect(),
                cleared,
                path: path.clone(),
                modified,
            });
        }
        self.swarm_sync_mode(ctx);
        ctx.notify();
        self.swarm_report_keymap(bound, problems.len());
        log::info!(
            "swarm: loaded {}: {bound} key binding{}, {actions} action{}, {} problem{}",
            path.display(),
            plural(bound),
            plural(actions),
            problems.len(),
            plural(problems.len())
        );

        if !problems.is_empty() {
            let shown: Vec<&String> = problems.iter().take(8).collect();
            let more = if problems.len() > shown.len() {
                format!("\n…and {} more", problems.len() - shown.len())
            } else {
                String::new()
            };
            let text = format!(
                "{}\n\n{}{more}\n\nThe rest of the file is in use. `swarmctl config check` shows every problem.",
                path.display(),
                shown
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            self.swarm_alert("init.lua has problems", text, ctx);
        } else if force {
            let text = if exists {
                format!(
                    "{}: {bound} key binding{}, {actions} action{}.",
                    path.display(),
                    plural(bound),
                    plural(actions)
                )
            } else {
                format!(
                    "There's no {} yet. Swarm loads it as soon as you create it.",
                    path.display()
                )
            };
            self.swarm_alert("Configuration loaded", text, ctx);
        }
    }

    /// A key from init.lua was pressed.
    pub(super) fn swarm_lua_key(&mut self, index: usize, ctx: &mut ViewContext<Self>) {
        let Some((target, mode)) = lua_config::target(index) else {
            return;
        };
        let window = ctx.window_id();
        let focused = ctx.focused_view_id(window).unwrap_or_else(|| ctx.view_id());
        let leaves_once = !matches!(target, Target::ModeEnter { .. });
        self.swarm_run_target(target, focused, "key", ctx);
        if leaves_once {
            if let Some(mode) = mode {
                lua_config::after_key_in(&mode);
                self.swarm_sync_mode(ctx);
            }
        }
        ctx.notify();
    }

    /// Shows the active mode, and makes an exclusive one take every key it doesn't bind,
    /// the app's own shortcuts included (except quitting).
    fn swarm_sync_mode(&mut self, ctx: &mut ViewContext<Self>) {
        let mode = lua_config::current_mode();
        let swallow = match &mode {
            Some((_, true)) => Some(
                lua_config::EXCLUSIVE_LETS_THROUGH
                    .iter()
                    .filter_map(|k| Keystroke::parse(k).ok())
                    .collect(),
            ),
            _ => None,
        };
        ctx.set_swallow_unbound_keys(swallow);

        let name = mode.map(|(name, _)| name);
        let Ok(mut shown) = SHOWN_MODE.lock() else {
            return;
        };
        if *shown == name {
            return;
        }
        *shown = name.clone();
        drop(shown);
        log::info!("swarm: key mode {}", name.as_deref().unwrap_or("(none)"));
        self.toast_stack.update(ctx, |toasts, ctx| {
            toasts.dismiss_older_toasts(MODE_TOAST, ctx);
            if let Some(name) = name {
                toasts.add_persistent_toast(
                    DismissibleToast::default(format!("{name} mode · Esc leaves it"))
                        .with_object_id(MODE_TOAST.to_string()),
                    ctx,
                );
            }
        });
    }

    /// Does what a key (or a script's request) names, on view `focused`.
    fn swarm_run_target(&mut self, target: Target, focused: warpui::EntityId, origin: &str, ctx: &mut ViewContext<Self>) {
        let window = ctx.window_id();
        match target {
            Target::App(name) => {
                if let Some(action) = ctx.get_binding_by_name(&name).map(|b| Arc::clone(b.action)) {
                    ctx.dispatch_shared_action_deferred(window, focused, action);
                }
            }
            Target::ModeEnter { name, once } => {
                lua_config::enter_mode(&name, once);
                self.swarm_sync_mode(ctx);
            }
            Target::ModeExit => {
                lua_config::exit_mode(false);
                self.swarm_sync_mode(ctx);
            }
            Target::ModeExitAll => {
                lua_config::exit_mode(true);
                self.swarm_sync_mode(ctx);
            }
            Target::SendBytes(bytes) => {
                ctx.dispatch_shared_action_deferred(
                    window,
                    focused,
                    Arc::new(TerminalAction::SwarmSendBytes(bytes)),
                );
            }
            Target::Custom { name, args, key } => self.swarm_run_lua_action_with(name, args, origin, key, ctx),
            Target::Nothing => {}
        }
    }

    /// Runs a custom action from the command palette.
    /// A clicked `swarm.link` match: its action, with the match as arguments.
    pub(super) fn swarm_run_lua_link(&mut self, name: String, args: &str, ctx: &mut ViewContext<Self>) {
        let args = serde_json::from_str(args).unwrap_or_else(|_| serde_json::json!({}));
        self.swarm_run_lua_action_with(name, args, "link", None, ctx);
    }

    pub(super) fn swarm_run_lua_action(&mut self, name: String, ctx: &mut ViewContext<Self>) {
        self.swarm_run_lua_action_with(name, serde_json::json!({}), "palette", None, ctx);
    }

    /// Runs a custom action with `swarmctl do`, on the focused session, with
    /// `args` (a binding's). The action learns who ran it (`ctx.origin`, and
    /// `ctx.keybinding` for a key) and what it asks of the app comes back to
    /// this app instance.
    fn swarm_run_lua_action_with(
        &mut self,
        name: String,
        args: serde_json::Value,
        origin: &str,
        key: Option<String>,
        ctx: &mut ViewContext<Self>,
    ) {
        // The palette keeps an action that a later edit of init.lua took out.
        if !lua_config::has_action(&name) {
            self.swarm_alert(
                format!("No action {name}"),
                format!(
                    "{} no longer defines {name}.",
                    lua_config::config_path().display()
                ),
                ctx,
            );
            return;
        }
        let focused = self.swarm_focused_session(ctx);
        let host = focused.as_ref().and_then(|(h, _)| h.clone());
        let Some(mut command) = swarmctl_command(host.as_deref()) else {
            self.swarm_alert(
                "Can't run actions",
                "This copy of Swarm has no swarmctl.",
                ctx,
            );
            return;
        };
        command.args(["do", &name, "--origin", origin]);
        if args.as_object().is_some_and(|o| !o.is_empty()) {
            command.arg("--args").arg(args.to_string());
        }
        if let Some(key) = &key {
            command.arg("--key").arg(key);
        }
        if let Some((_, session)) = &focused {
            command.args(["-s", &session.id]);
        }
        command.env("SWARM_APP_ID", daemon::app_id());
        let Some(daemons) = daemon::daemons() else {
            return;
        };
        let rx = daemons.run(async move {
            let output = tokio::process::Command::from(command).output().await?;
            if !output.status.success() {
                anyhow::bail!(
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                        .trim()
                        .trim_start_matches("swarmctl: ")
                );
            }
            anyhow::Ok(())
        });
        let _ = ctx.spawn(async move { rx.recv().await }, move |me, result, ctx| {
            if let Ok(Err(e)) = result {
                me.swarm_alert(format!("{name} failed"), format!("{e:#}"), ctx);
            }
        });
    }

    /// A script asked the app to do something (`swarm.app.perform`, `swarm.split`).
    /// The window that shows the session does it; when no window shows it, the
    /// front window does.
    pub(super) fn swarm_app_action(&mut self, host: Host, msg: daemon::AppMsg, ctx: &mut ViewContext<Self>) {
        self.swarm_app_action_try(host, msg, 0, ctx);
    }

    fn swarm_app_action_try(&mut self, host: Host, msg: daemon::AppMsg, tries: u32, ctx: &mut ViewContext<Self>) {
        let args: serde_json::Value = serde_json::from_str(&msg.args).unwrap_or_else(|_| serde_json::json!({}));
        let front = self.swarm_is_front_window(ctx);
        let request = match lua_config::app_request(&msg.name, &args) {
            Ok(r) => r,
            Err(e) => {
                if front {
                    log::warn!("swarm: a script asked the app for {}: {e}", msg.name);
                }
                return;
            }
        };
        // Not about a pane of this window.
        match request {
            AppRequest::ReportTabs { reply } => return self.swarm_report_tabs(host, &reply, ctx),
            AppRequest::Panel { name, panel } => {
                let new = panels::set(host, name, panel);
                // A new panel shows even where an earlier one was hidden.
                self.show_swarm_panels |= new;
                self.swarm_panels.update(ctx, |_, ctx| ctx.notify());
                ctx.notify();
                return;
            }
            AppRequest::Notify { title, body, urgent } => {
                if front {
                    self.swarm_script_notification(title, body, urgent, msg.session.as_deref(), ctx);
                }
                return;
            }
            _ => {}
        }
        let find = |id: &String, ctx: &warpui::AppContext| {
            SwarmSessions::as_ref(ctx).sessions_on(host.as_deref()).iter().find(|s| &s.id == id).cloned()
        };
        let session = msg.session.as_ref().and_then(|id| find(id, ctx));
        // A session a script just started can reach the app before the app's
        // list of sessions does: look again shortly.
        if msg.session.is_some() && session.is_none() {
            if tries < 25 {
                let _ = ctx.spawn(
                    async move { warpui::r#async::Timer::after(Duration::from_millis(200)).await },
                    move |me, _, ctx| me.swarm_app_action_try(host, msg, tries + 1, ctx),
                );
            }
            return;
        }
        let shown = session.as_ref().and_then(|s| self.swarm_session_pane(s, ctx));
        let beside_session = match &request {
            AppRequest::OpenPane { beside: Some(id), .. } => find(id, ctx),
            _ => None,
        };
        let beside = beside_session.as_ref().and_then(|s| self.swarm_session_pane(s, ctx));
        // Shown somewhere else (another window, or another copy of the app): that one acts.
        let elsewhere = |s: &Option<DaemonSession>| s.as_ref().is_some_and(daemon::is_open);
        let acts = shown.is_some()
            || beside.is_some()
            || (front && !elsewhere(&session) && !elsewhere(&beside_session));
        if !acts {
            return;
        }
        match request {
            AppRequest::OpenPane { direction, focus, .. } => {
                let Some(session) = session else { return };
                if let Some((index, view)) = shown {
                    if focus {
                        self.activate_tab(index, ctx);
                        ctx.focus(&view);
                    }
                    return;
                }
                let (tab, base) = match &beside {
                    Some((index, view)) => {
                        let base = self.tabs[*index].pane_group.as_ref(ctx).find_pane_id_for_terminal_view(view.id(), ctx);
                        (*index, base)
                    }
                    None => {
                        let index = self.active_tab_index;
                        (index, Some(self.tabs[index].pane_group.as_ref(ctx).focused_pane_id(ctx)))
                    }
                };
                let before = self.swarm_focus_point(ctx);
                let target_group = self.tabs[tab].pane_group.id();
                self.add_swarm_tab(&crate::swarm::ReattachTab::for_session(host.as_deref(), &session), ctx);
                let source = self.active_tab_index;
                let Some(target) = self.tabs.iter().position(|t| t.pane_group.id() == target_group) else { return };
                self.activate_tab_internal(target, ctx);
                let direction = match direction {
                    "left" => crate::pane_group::Direction::Left,
                    "up" => crate::pane_group::Direction::Up,
                    "down" => crate::pane_group::Direction::Down,
                    _ => crate::pane_group::Direction::Right,
                };
                self.swarm_split_with_tab(source, direction, base, ctx);
                if !focus {
                    self.swarm_restore_focus(before, ctx);
                }
            }
            AppRequest::OpenTab { focus } => {
                let Some(session) = session else { return };
                if let Some((index, view)) = shown {
                    if focus {
                        self.activate_tab(index, ctx);
                        ctx.focus(&view);
                    }
                    return;
                }
                let before = self.swarm_focus_point(ctx);
                self.add_swarm_tab(&crate::swarm::ReattachTab::for_session(host.as_deref(), &session), ctx);
                if !focus {
                    self.swarm_restore_focus(before, ctx);
                }
            }
            AppRequest::Review { path, base } => {
                match (shown, session) {
                    (Some((index, view)), _) => {
                        self.activate_tab(index, ctx);
                        ctx.focus(&view);
                    }
                    (None, Some(session)) => {
                        self.add_swarm_tab(&crate::swarm::ReattachTab::for_session(host.as_deref(), &session), ctx);
                    }
                    (None, None) => {}
                }
                self.swarm_review(path, base, ctx);
            }
            AppRequest::Focus => match (shown, session) {
                (Some((index, view)), _) => {
                    self.activate_tab(index, ctx);
                    ctx.focus(&view);
                }
                (None, Some(session)) => {
                    self.add_swarm_tab(&crate::swarm::ReattachTab::for_session(host.as_deref(), &session), ctx);
                }
                (None, None) => {}
            },
            AppRequest::ReportTabs { .. } | AppRequest::Panel { .. } | AppRequest::Notify { .. } => {}
            AppRequest::Run(target) => {
                // On the session's pane, or the focused one when the script named none.
                let view_id = match &shown {
                    Some((index, view)) => {
                        self.activate_tab(*index, ctx);
                        ctx.focus(view);
                        view.id()
                    }
                    None if msg.session.is_some() => return,
                    None => ctx.focused_view_id(ctx.window_id()).unwrap_or_else(|| ctx.view_id()),
                };
                self.swarm_run_target(target, view_id, "app", ctx);
            }
        }
        ctx.notify();
    }

    /// Answers `swarm.app.tabs()` with this window's tabs and panes, as a `tabs` event.
    fn swarm_report_tabs(&self, to: Host, reply: &str, ctx: &mut ViewContext<Self>) {
        let windows = ctx.window_ids().filter(|w| ctx.views_of_type::<Workspace>(*w).is_some_and(|v| !v.is_empty())).count();
        let sessions = SwarmSessions::as_ref(ctx);
        let tabs: Vec<serde_json::Value> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, tab)| {
                let group = tab.pane_group.as_ref(ctx);
                let panes: Vec<serde_json::Value> = group
                    .visible_panes_split_down()
                    .into_iter()
                    .filter_map(|(pane, down)| {
                        let id = group.terminal_view_from_pane_id(pane, ctx)?.as_ref(ctx).active_block_session_id()?.as_u64();
                        let (host, s) = sessions.session_for(id)?;
                        let split = if down { "down" } else { "right" };
                        Some(serde_json::json!({ "host": host, "session": s.id, "name": s.name, "split": split }))
                    })
                    .collect();
                serde_json::json!({ "active": i == self.active_tab_index, "panes": panes })
            })
            .filter(|t| t["panes"].as_array().is_some_and(|p| !p.is_empty()))
            .collect();
        let front = self.swarm_is_front_window(ctx);
        daemon::send_app_event(to, "tabs", None, serde_json::json!({ "reply": reply, "windows": windows, "front": front, "tabs": tabs }));
    }

    /// A script's `swarm.notify`: a click on it opens the session it's about.
    fn swarm_script_notification(&mut self, title: String, body: String, urgent: bool, session: Option<&str>, ctx: &mut ViewContext<Self>) {
        let on_screen = ctx.windows().active_window() == Some(ctx.window_id())
            && session.is_some_and(|id| {
                let here = SwarmSessions::as_ref(ctx);
                let Some(host) = here.host_of(id) else { return false };
                let Some(s) = here.sessions_on(host.as_deref()).iter().find(|s| s.id == id) else { return false };
                self.swarm_session_pane(s, ctx).is_some_and(|(tab, _)| tab == self.active_tab_index)
            });
        let data = session.and_then(|id| Self::swarm_notification_data(id, ctx));
        self.notify_swarm_attention(title, body, data, notify::About { urgent, on_screen, ..Default::default() }, ctx);
    }

    /// Sums up the notifications that were held back, once they may be shown.
    fn swarm_show_held_notifications(&mut self, ctx: &mut ViewContext<Self>) {
        if !self.swarm_is_front_window(ctx) {
            return;
        }
        let away = ctx.windows().active_window().is_none();
        let Some((title, body)) = notify::take_summary(away) else { return };
        if away {
            self.notify_swarm_attention(title, body, None, notify::About { urgent: true, ..Default::default() }, ctx);
        } else {
            let text = format!("{title}\n{body}");
            self.toast_stack.update(ctx, |toasts, ctx| toasts.add_persistent_toast(DismissibleToast::default(text), ctx));
        }
    }

    /// Opens code review in the active tab on the repository at `path`, against `base`.
    fn swarm_review(&mut self, path: std::path::PathBuf, base: String, ctx: &mut ViewContext<Self>) {
        let repo = LocalOrRemotePath::Local(path.canonicalize().unwrap_or(path));
        let model = self
            .working_directories_model
            .update(ctx, |model, ctx| model.get_or_create_diff_state_model(repo.clone(), None, ctx));
        let Some(model) = model else {
            self.swarm_alert("Nothing to review", "That folder isn't a git repository any more.", ctx);
            return;
        };
        // Always against the local branch: "main" as a mode of its own is the one on origin.
        model.update(ctx, |model, ctx| model.set_diff_mode(DiffMode::OtherBranch(base), false, true, None, ctx));
        let context = CodeReviewPaneContext { repo_path: Some(repo), diff_state_model: model };
        let pane_group = self.active_tab_pane_group().clone();
        self.open_right_panel(&context, &pane_group, CodeReviewPaneEntrypoint::RightPanel, None, ctx);
    }

    pub(super) fn swarm_turn_board_on(&mut self, ctx: &mut ViewContext<Self>) {
        board::turn_on();
        self.swarm_keep_board_up(ctx);
        self.show_swarm_panels = true;
    }

    fn swarm_keep_board_up(&self, ctx: &mut ViewContext<Self>) {
        let hosts = SwarmSessions::as_ref(ctx).hosts_with_reports();
        board::keep_up(hosts, |host| {
            let mut command = swarmctl_command(host)?;
            command.env_remove("SWARM_SESSION_ID");
            Some(command)
        });
    }

    /// View → Agent Board. A board that a script of the user's shows is only shown or hidden.
    pub(super) fn swarm_toggle_agent_board(&mut self, ctx: &mut ViewContext<Self>) {
        match (board::is_on(), panels::has(board::PANEL)) {
            // It's in the column already, which is hidden in this window.
            (_, true) if !self.show_swarm_panels => self.show_swarm_panels = true,
            (true, _) => {
                board::turn_off();
                panels::remove_everywhere(board::PANEL);
                self.show_swarm_panels &= panels::any();
            }
            (false, true) => self.show_swarm_panels = false,
            (false, false) => {
                self.swarm_turn_board_on(ctx);
            }
        }
        self.swarm_panels.update(ctx, |_, ctx| ctx.notify());
        ctx.notify();
    }

    pub(super) fn swarm_toggle_panels(&mut self, ctx: &mut ViewContext<Self>) {
        if !panels::any() {
            self.swarm_alert("No script panels", "A script shows one with swarm.panel; View → Agent Board lists the agents that are running.", ctx);
            return;
        }
        self.show_swarm_panels = !self.show_swarm_panels;
        ctx.notify();
    }

    pub(super) fn build_swarm_panels(ctx: &mut ViewContext<Self>) -> warpui::ViewHandle<panels::PanelsView> {
        let view = ctx.add_typed_action_view(panels::PanelsView::new);
        ctx.subscribe_to_view(&view, |me, _, event, ctx| match event {
            panels::PanelsEvent::Hide => {
                // Nothing else is in the column: hiding it turns the board off.
                if board::is_on() && panels::only(board::PANEL) {
                    board::turn_off();
                }
                me.show_swarm_panels = false;
                ctx.notify();
            }
            panels::PanelsEvent::Answered => me.focus_active_tab(ctx),
            panels::PanelsEvent::ShowSession { host, id } => {
                let msg = daemon::AppMsg {
                    kind: daemon::AppMsgKind::Action,
                    name: "pane.focus".into(),
                    session: Some(id.clone()),
                    app: None,
                    args: "{}".into(),
                };
                me.swarm_app_action(host.clone(), msg, ctx);
            }
        });
        view
    }

    fn swarm_is_front_window(&self, ctx: &ViewContext<Self>) -> bool {
        let front = ctx.windows().active_window().or_else(|| ctx.windows().frontmost_window_id());
        front.is_none_or(|w| w == ctx.window_id())
    }

    /// The tab and terminal showing daemon session `session` in this window.
    fn swarm_session_pane(
        &self,
        session: &DaemonSession,
        ctx: &warpui::AppContext,
    ) -> Option<(usize, warpui::ViewHandle<crate::terminal::TerminalView>)> {
        let warp_id = daemon::warp_session_id(session)?;
        self.tabs.iter().enumerate().find_map(|(index, tab)| {
            let view = tab
                .pane_group
                .as_ref(ctx)
                .terminal_views(ctx)
                .into_iter()
                .find(|v| v.as_ref(ctx).active_block_session_id().map(|id| id.as_u64()) == Some(warp_id))?;
            Some((index, view))
        })
    }

    /// The focused tab (by its pane group) and pane, to come back to.
    fn swarm_focus_point(&self, ctx: &warpui::AppContext) -> (warpui::EntityId, crate::pane_group::PaneId) {
        let group = &self.tabs[self.active_tab_index].pane_group;
        (group.id(), group.as_ref(ctx).focused_pane_id(ctx))
    }

    fn swarm_restore_focus(&mut self, (group, pane): (warpui::EntityId, crate::pane_group::PaneId), ctx: &mut ViewContext<Self>) {
        let Some(index) = self.tabs.iter().position(|t| t.pane_group.id() == group) else { return };
        self.activate_tab_internal(index, ctx);
        self.tabs[index].pane_group.clone().update(ctx, |g, ctx| g.focus_pane_by_id(pane, ctx));
    }

    /// Tells scripts what init.lua now binds (the `keymap` event).
    fn swarm_report_keymap(&self, bindings: usize, problems: usize) {
        daemon::send_app_event(
            None,
            "keymap",
            None,
            serde_json::json!({ "bindings": bindings, "problems": problems }),
        );
    }
}

/// `notify.long_command`: the app's own notification for a command that took
/// longer than this many seconds and ended out of sight; `false` turns it off.
fn swarm_long_command_notifications(value: &serde_json::Value, ctx: &mut ViewContext<Workspace>) {
    use settings::Setting as _;
    use crate::terminal::session_settings::{NotificationsSettings, SessionSettings};
    let seconds = value.as_f64().filter(|s| (1.0..1e7).contains(s));
    SessionSettings::handle(ctx).update(ctx, |s, ctx| {
        let now = s.notifications.value().clone();
        let wanted = NotificationsSettings {
            is_long_running_enabled: seconds.is_some(),
            long_running_threshold: seconds.map_or(now.long_running_threshold, Duration::from_secs_f64),
            ..now.clone()
        };
        if wanted != now {
            if let Err(e) = s.notifications.set_value(wanted, ctx) {
                log::warn!("swarm: couldn't set notify.long_command: {e:#}");
            }
        }
    });
}

fn add_sequence(
    add: &mut impl FnMut(&str, Target, Option<&String>, &mut Vec<(Target, Option<String>)>),
    b: &lua_config::Binding,
    target: &Target,
    problems: &mut Vec<String>,
    targets: &mut Vec<(Target, Option<String>)>,
) {
    match lua_config::sequence_variants(&b.keys) {
        Ok(variants) => {
            for v in variants {
                add(&v, target.clone(), b.mode.as_ref(), targets);
            }
        }
        Err(e) => problems.push(format!("{}: {}: {e}", b.source, b.key)),
    }
}

fn add_binding_raw(
    add: &mut impl FnMut(&str, Target, Option<&String>, &mut Vec<(Target, Option<String>)>),
    keys: &str,
    target: Target,
    mode: &String,
    targets: &mut Vec<(Target, Option<String>)>,
) {
    add(keys, target, Some(mode), targets);
}

fn empty_load(path: std::path::PathBuf, modified: Option<std::time::SystemTime>) -> Loaded {
    Loaded {
        generation: 0,
        flag: "SwarmLuaNone",
        mode_flags: HashMap::new(),
        exclusive: Vec::new(),
        targets: Vec::new(),
        actions: Vec::new(),
        cleared: Vec::new(),
        path,
        modified,
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}
