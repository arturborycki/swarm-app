//! swarm-term: `~/.config/swarm/init.lua` in the app.
//!
//! `swarmctl config check --json` loads the file (Lua lives in swarmctl) and
//! describes what it sets up; the app turns that into key bindings:
//!
//! - every binding becomes a priority binding at the workspace, so a key in
//!   init.lua wins over the app's own shortcuts and the terminal's input;
//! - a key sequence is a binding with several keystrokes;
//! - a key in a mode only matches while the mode is active (a keymap context
//!   flag set from [`MODES`]);
//! - an action with a `:` is the app's own (an editable binding's name, the
//!   names Settings → Keyboard Shortcuts uses); a dotted one is a short name
//!   for one of those ([`app_action`]); any other is a custom action, run with
//!   `swarmctl do`.
//!
//! Each load replaces the last one's bindings (they share a keymap group),
//! and has its own generation flag, so an index from an older load is never
//! matched against this load's targets.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Deserialize;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub exists: bool,
    #[serde(default)]
    pub bindings: Vec<Binding>,
    #[serde(default)]
    pub removals: Vec<Removal>,
    #[serde(default)]
    pub modes: BTreeMap<String, Mode>,
    #[serde(default)]
    pub actions: BTreeMap<String, Action>,
    #[serde(default)]
    pub settings: BTreeMap<String, serde_json::Value>,
    /// `swarm.link` rules: output that matches becomes a link.
    #[serde(default)]
    pub links: Vec<LinkRule>,
    /// `swarm.port` declarations: what development servers are called.
    #[serde(default)]
    pub ports: Vec<PortDef>,
    /// `swarm.segment` declarations: text shown in a session's pane header.
    #[serde(default)]
    pub segments: Vec<SegmentDef>,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct LinkRule {
    pub pattern: String,
    /// `file`, `url` or `action`.
    pub open: String,
    #[serde(default)]
    pub target: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct PortDef {
    pub port: u16,
    #[serde(default)]
    pub name: Option<String>,
    /// The page to open, from `/`.
    #[serde(default)]
    pub path: String,
}

static PORTS: Mutex<Vec<PortDef>> = Mutex::new(Vec::new());

pub fn set_ports(defs: &[PortDef]) {
    if let Ok(mut p) = PORTS.lock() {
        *p = defs.to_vec();
    }
}

/// What init.lua says about `port`.
pub fn port(port: u16) -> Option<PortDef> {
    PORTS.lock().ok()?.iter().find(|p| p.port == port).cloned()
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct SegmentDef {
    pub name: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default = "right")]
    pub align: String,
}

fn right() -> String {
    "right".into()
}

/// What clicking a `swarm.link` match does.
#[derive(Clone, Debug, PartialEq)]
pub enum LinkTarget {
    Url(String),
    File {
        path: PathBuf,
        line: Option<usize>,
        column: Option<usize>,
    },
    Action {
        name: String,
        args: serde_json::Value,
    },
}

/// The current load's link rules, compiled (cleared by a load without any).
static LINKS: Mutex<Vec<(regex::Regex, LinkRule)>> = Mutex::new(Vec::new());

/// Compiles and keeps `rules` for the terminal views. Bad patterns are
/// skipped (swarmctl reported them already).
pub fn set_links(rules: &[LinkRule]) {
    let compiled = rules
        .iter()
        .filter_map(|r| regex::Regex::new(&r.pattern).ok().map(|re| (re, r.clone())))
        .collect();
    if let Ok(mut l) = LINKS.lock() {
        *l = compiled;
    }
}

/// The link patterns, in rule order (cheap clones).
pub fn link_patterns() -> Vec<regex::Regex> {
    LINKS
        .lock()
        .map(|l| l.iter().map(|(re, _)| re.clone()).collect())
        .unwrap_or_default()
}

/// `$0`…`$9` in `template` replaced by the match's groups.
pub fn expand_groups(template: &str, groups: &[Option<String>]) -> String {
    let mut out = String::new();
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '$' {
            if let Some(d) = chars.peek().and_then(|d| d.to_digit(10)) {
                chars.next();
                if let Some(Some(g)) = groups.get(d as usize) {
                    out.push_str(g);
                }
                continue;
            }
        }
        out.push(c);
    }
    out
}

/// What rule `index`'s match (with `groups`) opens; relative files are under `cwd`.
pub fn link_target(rule: &LinkRule, groups: &[Option<String>], cwd: Option<&Path>) -> Option<LinkTarget> {
    let group = |i: usize| groups.get(i).cloned().flatten();
    match rule.open.as_str() {
        "url" => {
            let url = expand_groups(rule.target.as_deref()?, groups);
            (url.starts_with("https://") || url.starts_with("http://")).then_some(LinkTarget::Url(url))
        }
        "action" => {
            let named: serde_json::Map<String, serde_json::Value> = groups
                .iter()
                .enumerate()
                .map(|(i, g)| (i.to_string(), g.clone().map(serde_json::Value::String).unwrap_or_default()))
                .collect();
            Some(LinkTarget::Action {
                name: rule.target.clone()?,
                args: serde_json::json!({ "match": group(0), "groups": named }),
            })
        }
        _ => {
            // `$1` is the file (the whole match without groups), `$2` the line, `$3` the column.
            let file = group(1).or_else(|| group(0))?;
            let file = if let Some(rest) = file.strip_prefix("~/") {
                dirs::home_dir()?.join(rest)
            } else {
                PathBuf::from(&file)
            };
            let path = if file.is_absolute() {
                file
            } else {
                cwd?.join(file)
            };
            Some(LinkTarget::File {
                path,
                line: group(2).and_then(|l| l.parse().ok()),
                column: group(3).and_then(|c| c.parse().ok()),
            })
        }
    }
}

/// The target behind rule `index` of the current load.
pub fn current_link_target(index: usize, groups: &[Option<String>], cwd: Option<&Path>) -> Option<LinkTarget> {
    let rule = LINKS.lock().ok()?.get(index)?.1.clone();
    link_target(&rule, groups, cwd)
}

/// The segments to show in the pane header of a session with `meta`: the
/// left-aligned ones first, then the rest, each in declaration order. A
/// segment a script set without declaring it comes last.
pub fn segments_for(meta: &BTreeMap<String, String>) -> Vec<String> {
    let declared: Vec<SegmentDef> = SEGMENTS.lock().map(|s| s.clone()).unwrap_or_default();
    let clean = |t: &str| -> String {
        let t: String = t.chars().filter(|c| !c.is_control()).collect();
        let mut short: String = t.trim().chars().take(40).collect();
        if t.trim().chars().count() > 40 {
            short.push('…');
        }
        short
    };
    let mut left = Vec::new();
    let mut right = Vec::new();
    for d in &declared {
        let Some(text) = meta.get(&format!("segment.{}", d.name)).map(|t| clean(t)).filter(|t| !t.is_empty()) else {
            continue;
        };
        let shown = match &d.label {
            Some(l) => format!("{l} {text}"),
            None => text,
        };
        if d.align == "left" {
            left.push(shown);
        } else {
            right.push(shown);
        }
    }
    for (k, v) in meta {
        let Some(name) = k.strip_prefix("segment.") else { continue };
        if name.contains('.') || declared.iter().any(|d| d.name == name) {
            continue;
        }
        let v = clean(v);
        if !v.is_empty() {
            right.push(v);
        }
    }
    left.extend(right);
    left
}

static SEGMENTS: Mutex<Vec<SegmentDef>> = Mutex::new(Vec::new());

pub fn set_segments(defs: &[SegmentDef]) {
    if let Ok(mut s) = SEGMENTS.lock() {
        *s = defs.to_vec();
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct Binding {
    pub key: String,
    #[serde(default)]
    pub mode: Option<String>,
    pub keys: Vec<String>,
    pub action: String,
    #[serde(default)]
    pub args: serde_json::Value,
    #[serde(default)]
    pub source: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Removal {
    pub key: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Mode {
    #[serde(default)]
    pub exclusive: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Action {
    pub name: String,
    pub title: String,
    #[serde(default)]
    pub hidden: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Diagnostic {
    pub level: String,
    #[serde(default)]
    pub source: String,
    pub message: String,
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.source.is_empty() {
            write!(f, "{}", self.message)
        } else {
            write!(f, "{}: {}", self.source, self.message)
        }
    }
}

impl Config {
    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics.iter().filter(|d| d.level == "error")
    }
}

/// What a bound key does, worked out when the file loads.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    /// One of the app's editable bindings, by name.
    App(String),
    ModeEnter {
        name: String,
        once: bool,
    },
    ModeExit,
    ModeExitAll,
    /// Bytes for the focused terminal (`pane.send_key`).
    SendBytes(Vec<u8>),
    /// A custom action from init.lua, run by swarmctl with the binding's arguments.
    Custom {
        name: String,
        args: serde_json::Value,
        /// The key as init.lua wrote it, for the action's `ctx.keybinding`.
        key: Option<String>,
    },
    /// A key blocked in a mode, or an exclusive mode's other keys.
    Nothing,
}

/// The loaded configuration, as the bindings registered for it refer to it.
pub struct Loaded {
    pub generation: u64,
    pub flag: &'static str,
    pub mode_flags: HashMap<String, &'static str>,
    /// Modes whose keys are the only ones that apply while they're active.
    pub exclusive: Vec<String>,
    /// By binding index (the number in `WorkspaceAction::SwarmLuaKey`).
    pub targets: Vec<(Target, Option<String>)>,
    /// The custom actions defined, hidden ones included.
    pub actions: Vec<String>,
    /// Editable bindings whose keys this load took away (restored on the next load).
    pub cleared: Vec<String>,
    pub path: PathBuf,
    pub modified: Option<std::time::SystemTime>,
}

pub static CURRENT: Mutex<Option<Loaded>> = Mutex::new(None);

/// Active modes, innermost last: (name, leave after one key).
pub static MODES: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());

/// Custom actions already in the command palette (they can't be taken out again).
pub static IN_PALETTE: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The keymap context flag every binding of the current load needs.
pub const IN_MODE_FLAG: &str = "SwarmLuaInMode";

/// Set while the innermost mode is exclusive: keys outside modes don't apply.
pub const EXCLUSIVE_FLAG: &str = "SwarmLuaExclusive";

/// `$SWARM_CONFIG`, else `$XDG_CONFIG_HOME/swarm/init.lua`, else `~/.config/swarm/init.lua`
/// (as swarmctl finds it).
pub fn config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("SWARM_CONFIG").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".config"));
    base.join("swarm").join("init.lua")
}

/// What a new init.lua says: nothing is set, so it changes nothing.
const STARTER: &str = r#"-- Swarm's configuration. Changes apply when you save; Swarm tells you about mistakes.
-- Every function, with examples: https://swarm-term.com/docs/lua/
-- To try things out live, run: swarmctl repl

-- Remove the dashes to use an example.

-- A key sequence: Ctrl-G, then N, opens a tab.
-- swarm.bind("ctrl+g>n", "tab.new")

-- A command of your own, in the command palette and as `swarmctl do dev`.
-- swarm.action{ name = "dev", title = "Start Dev Server", run = function()
--   swarm.new{ name = "dev", cwd = "~/src/app", run = "npm run dev" }
-- end }
"#;

/// Makes the file, with a few examples in comments, if it isn't there.
pub fn create_if_missing(path: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    match std::fs::OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => file.write_all(STARTER.as_bytes()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// The newest change to init.lua or a Lua file beside it (`require`d ones).
pub fn modified(path: &Path) -> Option<std::time::SystemTime> {
    let own = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    let dir = path.parent()?;
    let mut newest = own;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if e.path().extension().is_some_and(|x| x == "lua") {
                if let Ok(t) = e.metadata().and_then(|m| m.modified()) {
                    newest = newest.max(t);
                }
            }
        }
    }
    Some(newest)
}

/// Parses `swarmctl config check --json` output.
pub fn parse(json: &[u8]) -> anyhow::Result<Config> {
    Ok(serde_json::from_slice(json)?)
}

/// Turns one of init.lua's keys (`shift+cmd+d`, `ctrl+[KeyA]`) into the keymap's keystroke
/// strings (`shift-cmd-D`). A shifted key is matched by the character it types on a US
/// layout and by the key itself, as the app's own tmux bindings do.
pub fn keystroke_variants(key: &str) -> Result<Vec<String>, String> {
    let mut parts: Vec<&str> = key.split('+').collect();
    let name = parts.pop().unwrap_or_default();
    let mut mods = String::new();
    let mut shift = false;
    for m in parts {
        match m {
            "ctrl" | "alt" | "cmd" => {
                mods.push_str(m);
                mods.push('-');
            }
            "shift" => shift = true,
            other => return Err(format!("unknown modifier {other}")),
        }
    }
    let name = match name.strip_prefix('[').and_then(|n| n.strip_suffix(']')) {
        Some(code) => physical_key(code)
            .ok_or_else(|| format!("the app can't bind the physical key [{code}] yet"))?,
        None => name.to_string(),
    };
    let base = match name.as_str() {
        "space" | "enter" | "escape" | "tab" | "backspace" | "delete" | "insert" | "left"
        | "right" | "up" | "down" | "home" | "end" | "pageup" | "pagedown" => name.clone(),
        f if f.starts_with('f') && f.len() > 1 && f[1..].parse::<u8>().is_ok() => {
            let n: u8 = f[1..].parse().unwrap_or(0);
            if n > 20 {
                return Err(format!("the app has no {f} key"));
            }
            name.clone()
        }
        c if c.chars().count() == 1 => c.to_string(),
        other => return Err(format!("unknown key {other}")),
    };
    if !shift {
        // Without shift a letter is lowercase (`cmd-Y` would never match).
        let base = if base.chars().count() == 1 { base.to_ascii_lowercase() } else { base };
        return Ok(vec![format!("{mods}{base}")]);
    }
    let mut out = Vec::new();
    let ch = base.chars().next().filter(|_| base.chars().count() == 1);
    match ch {
        // Shift with a letter only ever arrives uppercase (the keymap refuses
        // `shift-y`, and panics on it in debug builds).
        Some(c) if c.is_ascii_alphabetic() => {
            out.push(format!("shift-{mods}{}", c.to_ascii_uppercase()));
        }
        Some(c) => {
            if let Some(shifted) = us_shifted(c) {
                out.push(format!("shift-{mods}{shifted}"));
                out.push(format!("{mods}{shifted}"));
            }
            out.push(format!("shift-{mods}{c}"));
        }
        None => out.push(format!("shift-{mods}{base}")),
    }
    // The keymap writes modifiers before `shift` too; both parse the same.
    Ok(out)
}

fn us_shifted(c: char) -> Option<char> {
    let from = "1234567890-=[]\\;',./`";
    let to = "!@#$%^&*()_+{}|:\"<>?~";
    from.chars()
        .position(|f| f == c)
        .and_then(|i| to.chars().nth(i))
}

fn physical_key(code: &str) -> Option<String> {
    if let Some(l) = code.strip_prefix("Key").filter(|l| l.len() == 1) {
        return Some(l.to_ascii_lowercase());
    }
    if let Some(d) = code.strip_prefix("Digit").filter(|d| d.len() == 1) {
        return Some(d.to_string());
    }
    let named = match code {
        "Minus" => "-",
        "Equal" => "=",
        "BracketLeft" => "[",
        "BracketRight" => "]",
        "Backslash" => "\\",
        "Semicolon" => ";",
        "Quote" => "'",
        "Comma" => ",",
        "Period" => ".",
        "Slash" => "/",
        "Backquote" => "`",
        "Space" => "space",
        "Enter" => "enter",
        "Escape" => "escape",
        "Tab" => "tab",
        "Backspace" => "backspace",
        "ArrowLeft" => "left",
        "ArrowRight" => "right",
        "ArrowUp" => "up",
        "ArrowDown" => "down",
        _ => return None,
    };
    Some(named.to_string())
}

/// Every combination of a sequence's keys' variants, as keymap trigger strings
/// (`ctrl-b shift-%`). Capped, since each key may have up to three spellings.
pub fn sequence_variants(keys: &[String]) -> Result<Vec<String>, String> {
    let mut out = vec![String::new()];
    for k in keys {
        let variants = keystroke_variants(k)?;
        let mut next = Vec::new();
        for prefix in &out {
            for v in &variants {
                next.push(if prefix.is_empty() {
                    v.clone()
                } else {
                    format!("{prefix} {v}")
                });
            }
        }
        out = next;
        out.truncate(27);
    }
    Ok(out)
}

fn arg_str<'a>(args: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

/// The app's actions under short names: the editable binding each one runs.
/// Names with a `:` are editable bindings already.
pub fn app_action(name: &str, args: &serde_json::Value) -> Result<Target, String> {
    if name.contains(':') {
        return Ok(Target::App(name.to_string()));
    }
    let dir = || -> Result<&str, String> {
        match arg_str(args, "direction").unwrap_or("right") {
            d @ ("left" | "right" | "up" | "down") => Ok(d),
            d => Err(format!(
                "{name}: direction must be left, right, up or down, not {d:?}"
            )),
        }
    };
    let app = |n: String| Ok(Target::App(n));
    match name {
        "client.mode.enter" => {
            let Some(mode) = arg_str(args, "name") else {
                return Err("client.mode.enter needs name".into());
            };
            let once = args.get("once").and_then(|v| v.as_bool()).unwrap_or(false);
            Ok(Target::ModeEnter {
                name: mode.to_string(),
                once,
            })
        }
        "client.mode.exit" => Ok(Target::ModeExit),
        "client.mode.exit_all" => Ok(Target::ModeExitAll),
        "pane.send_key" => {
            let Some(key) = arg_str(args, "key") else {
                return Err("pane.send_key needs key".into());
            };
            key_bytes(key).map(Target::SendBytes)
        }
        "pane.split" => app(format!("pane_group:add_{}", dir()?)),
        "pane.focus" | "pane.navigate" => app(format!("pane_group:navigate_{}", dir()?)),
        "pane.next" => app("pane_group:navigate_next".into()),
        "pane.previous" | "pane.prev" => app("pane_group:navigate_prev".into()),
        "pane.resize" => app(format!("pane_group:resize_{}", dir()?)),
        "pane.close" => app("pane_group:close_current_session".into()),
        "pane.zoom" => app("pane_group:toggle_maximize_pane".into()),
        "config.reload" => app("swarm:reload_config".into()),
        "panel.toggle" => app("swarm:toggle_panels".into()),
        "panel.set" | "tabs.report" | "notify" | "review.open" => Err(format!("{name} is for scripts; a key can't run it")),
        "pane.open" | "tab.open" => Err(format!(
            "{name} shows a session a script started (swarm.split, swarm.app.perform); a key can't name the session"
        )),
        "pane.rename" => app("workspace:rename_active_pane".into()),
        "pane.find" => app("terminal:find".into()),
        "pane.hints" => app("swarm:hints".into()),
        "pane.clear" => app("terminal:clear_blocks".into()),
        "client.tab.new" | "tab.new" => app("workspace:new_tab".into()),
        "client.tab.next" | "tab.next" => app("workspace:activate_next_tab".into()),
        "client.tab.previous" | "tab.previous" | "tab.prev" => {
            app("workspace:activate_prev_tab".into())
        }
        "client.tab.close" | "tab.close" => app("workspace:close_active_tab".into()),
        "tab.rename" => app("workspace:rename_active_tab".into()),
        "client.tab.goto" | "tab.goto" => {
            let index = args
                .get("index")
                .and_then(|v| v.as_i64())
                .ok_or("tab.goto needs index")?;
            let ord = [
                "first", "second", "third", "fourth", "fifth", "sixth", "seventh", "eighth",
            ];
            match index {
                1..=8 => app(format!(
                    "workspace:activate_{}_tab",
                    ord[(index - 1) as usize]
                )),
                -1 | 9 => app("workspace:activate_last_tab".into()),
                _ => Err(format!(
                    "tab.goto: index {index} (1 to 8, or -1 for the last)"
                )),
            }
        }
        "window.new" | "client.window.new" => app("workspace:new_window".into()),
        "window.close" => app("workspace:close_window".into()),
        "session.new" => app("swarm:new_session".into()),
        "session.switch" | "session.open" => app("swarm:open_session".into()),
        "host.connect" => app("swarm:connect_host".into()),
        "settings.open" => app("workspace:show_settings".into()),
        "font.bigger" => app("workspace:increase_font_size".into()),
        "font.smaller" => app("workspace:decrease_font_size".into()),
        "font.reset" => app("workspace:reset_font_size".into()),
        other if other.contains('.') => Err(format!("the app has no action {other:?}")),
        other => Ok(Target::Custom {
            name: other.to_string(),
            args: if args.is_null() { serde_json::json!({}) } else { args.clone() },
            key: None,
        }),
    }
}

/// What a script asked the app to do (an action on the daemon's app bus).
#[derive(Clone, Debug, PartialEq)]
pub enum AppRequest {
    /// Show the message's session in a pane split off `beside`'s (or the focused one).
    OpenPane {
        direction: &'static str,
        focus: bool,
        beside: Option<String>,
    },
    /// Show the message's session in a tab of its own.
    OpenTab { focus: bool },
    /// Bring the message's session's pane to the front.
    Focus,
    /// Show a desktop notification, about the message's session if any.
    Notify { title: String, body: String, urgent: bool },
    /// Say which tabs and panes are open, as a `tabs` event with this `reply`.
    ReportTabs { reply: String },
    /// Show, update or (`None`) remove a script's panel.
    Panel { name: String, panel: Option<super::panels::Panel> },
    /// Show the changes in the repository at `path` since it left `base`, beside the message's session.
    Review { path: PathBuf, base: String },
    /// Anything a key could do, on the message's session's pane.
    Run(Target),
}

pub fn app_request(name: &str, args: &serde_json::Value) -> Result<AppRequest, String> {
    let focus = args.get("focus").and_then(|v| v.as_bool()).unwrap_or(true);
    match name {
        "pane.open" => {
            let direction = match arg_str(args, "direction").unwrap_or("right") {
                "left" => "left",
                "right" => "right",
                "up" => "up",
                "down" => "down",
                d => return Err(format!("pane.open: direction must be left, right, up or down, not {d:?}")),
            };
            Ok(AppRequest::OpenPane { direction, focus, beside: arg_str(args, "beside").map(str::to_string) })
        }
        "tab.open" => Ok(AppRequest::OpenTab { focus }),
        "notify" => Ok(AppRequest::Notify {
            title: arg_str(args, "title").unwrap_or("Swarm").to_string(),
            body: arg_str(args, "body").unwrap_or_default().to_string(),
            urgent: args.get("urgent").and_then(|v| v.as_bool()).unwrap_or(false),
        }),
        "review.open" => match (arg_str(args, "path"), arg_str(args, "base")) {
            (Some(path), Some(base)) => Ok(AppRequest::Review { path: PathBuf::from(path), base: base.to_string() }),
            _ => Err("review.open needs path and base".into()),
        },
        "tabs.report" => Ok(AppRequest::ReportTabs { reply: arg_str(args, "reply").unwrap_or_default().to_string() }),
        "panel.set" => super::panels::parse(args).map(|(name, panel)| AppRequest::Panel { name, panel }),
        "pane.focus" if args.get("direction").is_none() => Ok(AppRequest::Focus),
        "session.open" | "session.switch" if args.get("direction").is_none() => Ok(AppRequest::Focus),
        // Custom actions run through swarmctl, not the app.
        _ => match app_action(name, args)? {
            Target::Custom { name, .. } => Err(format!("the app has no action {name:?}")),
            t => Ok(AppRequest::Run(t)),
        },
    }
}

/// What a terminal receives for a key (`ctrl+c`, `enter`, `alt+b`, `x`).
pub fn key_bytes(key: &str) -> Result<Vec<u8>, String> {
    let mut parts: Vec<&str> = key.split('+').collect();
    let name = parts.pop().unwrap_or_default().to_ascii_lowercase();
    let (mut ctrl, mut alt, mut shift) = (false, false, false);
    for m in parts {
        match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => ctrl = true,
            "alt" | "opt" | "option" | "meta" => alt = true,
            "shift" => shift = true,
            other => return Err(format!("pane.send_key: unknown modifier {other}")),
        }
    }
    let mut out = Vec::new();
    if alt {
        out.push(0x1b);
    }
    let named: Option<&[u8]> = match name.as_str() {
        "enter" | "return" => Some(b"\r"),
        "tab" if shift => Some(b"\x1b[Z"),
        "tab" => Some(b"\t"),
        "escape" | "esc" => Some(b"\x1b"),
        "backspace" => Some(b"\x7f"),
        "delete" => Some(b"\x1b[3~"),
        "space" => Some(if ctrl { b"\0" } else { b" " }),
        "up" => Some(b"\x1b[A"),
        "down" => Some(b"\x1b[B"),
        "right" => Some(b"\x1b[C"),
        "left" => Some(b"\x1b[D"),
        "home" => Some(b"\x1b[H"),
        "end" => Some(b"\x1b[F"),
        "pageup" => Some(b"\x1b[5~"),
        "pagedown" => Some(b"\x1b[6~"),
        _ => None,
    };
    if let Some(b) = named {
        out.extend_from_slice(b);
        return Ok(out);
    }
    let mut chars = name.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return Err(format!("pane.send_key: unknown key {name:?}"));
    };
    if ctrl {
        let b = match c {
            'a'..='z' => c as u8 - b'a' + 1,
            '@' | '2' => 0,
            '[' | '3' => 0x1b,
            '\\' | '4' => 0x1c,
            ']' | '5' => 0x1d,
            '^' | '6' => 0x1e,
            '_' | '-' | '7' => 0x1f,
            '?' | '8' => 0x7f,
            _ => return Err(format!("pane.send_key: no control code for ctrl+{c}")),
        };
        out.push(b);
        return Ok(out);
    }
    let c = if shift { c.to_ascii_uppercase() } else { c };
    let mut buf = [0u8; 4];
    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    Ok(out)
}

/// The binding (target and, for a mode's key, the mode) behind `WorkspaceAction::SwarmLuaKey(i)`.
/// Whether the loaded configuration defines custom action `name`.
pub fn has_action(name: &str) -> bool {
    CURRENT
        .lock()
        .ok()
        .and_then(|c| c.as_ref().map(|l| l.actions.iter().any(|a| a == name)))
        .unwrap_or(false)
}

pub fn target(index: usize) -> Option<(Target, Option<String>)> {
    CURRENT.lock().ok()?.as_ref()?.targets.get(index).cloned()
}

/// The keymap context flags to set now: the current load's, and the active modes'.
pub fn context_flags() -> Vec<&'static str> {
    let Ok(current) = CURRENT.lock() else {
        return Vec::new();
    };
    let Some(loaded) = current.as_ref() else {
        return Vec::new();
    };
    let mut out = vec![loaded.flag];
    let modes = MODES.lock().map(|m| m.clone()).unwrap_or_default();
    // Only the innermost mode's keys apply (a key it
    // doesn't bind falls through to what it does outside modes).
    if let Some((m, _)) = modes.last() {
        if let Some(f) = loaded.mode_flags.get(m) {
            out.push(f);
            out.push(IN_MODE_FLAG);
            if loaded.exclusive.contains(m) {
                out.push(EXCLUSIVE_FLAG);
            }
        }
    }
    out
}

/// The innermost active mode, and whether it is exclusive.
pub fn current_mode() -> Option<(String, bool)> {
    let (name, _) = MODES.lock().ok()?.last()?.clone();
    let exclusive = CURRENT
        .lock()
        .ok()
        .and_then(|c| c.as_ref().map(|l| l.exclusive.contains(&name)))
        .unwrap_or(false);
    Some((name, exclusive))
}

/// Keys an exclusive mode still lets through to the app.
pub const EXCLUSIVE_LETS_THROUGH: &[&str] = &["cmd-q"];

pub fn enter_mode(name: &str, once: bool) {
    if let Ok(mut m) = MODES.lock() {
        m.push((name.to_string(), once));
    }
}

pub fn exit_mode(all: bool) {
    if let Ok(mut m) = MODES.lock() {
        if all {
            m.clear();
        } else {
            m.pop();
        }
    }
}

/// After a key in `mode` ran: leave it if it was entered for one key.
pub fn after_key_in(mode: &str) {
    if let Ok(mut m) = MODES.lock() {
        if m.last().is_some_and(|(name, once)| name == mode && *once) {
            m.pop();
        }
    }
}

/// A short, leaked flag name for the keymap (bounded: one set per load).
pub fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

#[cfg(test)]
#[path = "lua_config_tests.rs"]
mod tests;
