//! swarm-term: key bindings, modes and actions from `~/.config/swarm/init.lua`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use warp_terminal::local_tty::daemon;
use warpui::keymap::macros::*;
use warpui::keymap::{BindingDescription, EditableBinding, FixedBinding, Keystroke, Trigger};
use warpui::{SingletonEntity, ViewContext};

use super::Workspace;
use super::swarm_tools::swarmctl_command;
use crate::swarm::lua_config::{self, Config, Loaded, Target};
use crate::terminal::view::TerminalAction;
use crate::workspace::WorkspaceAction;

/// How often init.lua (and the files beside it) is checked for changes.
const POLL: Duration = Duration::from_secs(2);

/// The group of the keys init.lua binds, replaced as a whole on every load.
const BINDING_GROUP: &str = "swarm_lua";

/// A load is running: windows don't start a second one.
static LOADING: AtomicBool = AtomicBool::new(false);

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
        let _ = ctx.spawn(
            async move { warpui::r#async::Timer::after(POLL).await },
            |me, _, ctx| {
                me.schedule_swarm_lua_poll(ctx);
            },
        );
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
                    Ok(Target::Custom(name)) if !config.actions.contains_key(&name) => None,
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
        ctx.notify();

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
        let mut leaves_once = true;
        match target {
            Target::App(name) => {
                if let Some(action) = ctx.get_binding_by_name(&name).map(|b| Arc::clone(b.action)) {
                    ctx.dispatch_shared_action_deferred(window, focused, action);
                }
            }
            Target::ModeEnter { name, once } => {
                lua_config::enter_mode(&name, once);
                leaves_once = false;
            }
            Target::ModeExit => lua_config::exit_mode(false),
            Target::ModeExitAll => lua_config::exit_mode(true),
            Target::SendBytes(bytes) => {
                ctx.dispatch_shared_action_deferred(
                    window,
                    focused,
                    Arc::new(TerminalAction::SwarmSendBytes(bytes)),
                );
            }
            Target::Custom(name) => self.swarm_run_lua_action(name, ctx),
            Target::Nothing => {}
        }
        if leaves_once {
            if let Some(mode) = mode {
                lua_config::after_key_in(&mode);
            }
        }
        ctx.notify();
    }

    /// Runs a custom action with `swarmctl do`, on the focused session.
    pub(super) fn swarm_run_lua_action(&mut self, name: String, ctx: &mut ViewContext<Self>) {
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
        command.args(["do", &name]);
        if let Some((_, session)) = &focused {
            command.args(["-s", &session.id]);
        }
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
