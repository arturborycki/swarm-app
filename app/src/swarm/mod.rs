//! swarm-term: behavior and branding of the Swarm app built on Warp's engine.
//!
//! Swarm uses Warp's terminal model, blocks, input editor and renderer, but is
//! its own product: its own name, first-run flow and session UI (see
//! `docs/DESIGN.md` §9b in the swarm-term repo). Fork-specific switches live
//! here so the diff against upstream stays easy to find.

#[cfg(unix)]
pub mod board;
#[cfg(unix)]
pub mod connect;
pub mod hints;

/// The focused pane's session (its Warp session id and name) for Go to Anything's "Rename pane
/// to …" row. Set when Rename Pane… opens the palette.
pub static PANE_RENAME_TARGET: std::sync::Mutex<Option<(u64, String)>> = std::sync::Mutex::new(None);

/// The focused pane's session (its Warp session id and host) for Go to Anything's "cd …" rows.
/// Set when Go to Directory… opens the palette.
pub static CD_TARGET: std::sync::Mutex<Option<(u64, Option<String>)>> = std::sync::Mutex::new(None);

/// Tabs the focused pane can move to, as (pane group, title), for Go to Anything's
/// "Move pane to …" rows. Set when the palette opens.
pub static PANE_MOVE_TARGETS: std::sync::Mutex<Vec<(warpui::EntityId, String)>> = std::sync::Mutex::new(Vec::new());
/// Text searched for in sessions' output. Actions are logged with their `Debug` text, and
/// this may be a token or a password: it isn't shown there.
#[derive(Clone, PartialEq, Eq)]
pub struct SearchText(pub String);

impl std::fmt::Debug for SearchText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SearchText(…{} characters)", self.0.chars().count())
    }
}

/// The last Find in All Sessions, for Go to Anything's "find …" rows.
#[cfg(unix)]
pub static FIND_RESULTS: std::sync::Mutex<Option<FindResults>> = std::sync::Mutex::new(None);

/// Counts searches, so the answer to an older one is dropped.
#[cfg(unix)]
pub static FIND_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How long the last search's lines are kept: output moves on, and they may hold secrets.
#[cfg(unix)]
pub const FIND_RESULTS_KEPT: std::time::Duration = std::time::Duration::from_secs(5 * 60);

#[cfg(unix)]
pub struct FindResults {
    pub text: String,
    pub at: std::time::Instant,
    /// Per session (its host, `None` for this Mac), the matching lines.
    pub found: Vec<FoundIn>,
    /// Hosts and sessions that weren't searched, as words for the user.
    pub not_searched: Vec<String>,
}

/// The last search's results for `text`, if they're recent; older ones are dropped.
#[cfg(unix)]
pub fn recent_find_results<T>(text: Option<&str>, read: impl FnOnce(&FindResults) -> T) -> Option<T> {
    let mut results = FIND_RESULTS.lock().unwrap_or_else(|e| e.into_inner());
    if results.as_ref().is_some_and(|r| r.at.elapsed() > FIND_RESULTS_KEPT) {
        *results = None;
    }
    results.as_ref().filter(|r| text.is_none_or(|t| r.text == t)).map(read)
}

/// A session's matching lines and its host (`None`: this Mac).
#[cfg(unix)]
pub type FoundIn = (Option<String>, warp_terminal::local_tty::daemon::SessionHits);

pub mod copy_motion;
pub mod theme_import;
#[cfg(unix)]
pub mod debug_info;
#[cfg(target_os = "macos")]
pub mod install;
pub mod look;
#[cfg(unix)]
pub mod new_agent;
#[cfg(unix)]
pub mod notify;
#[cfg(unix)]
pub mod panels;
#[cfg(unix)]
pub mod picker;
#[cfg(unix)]
pub mod sessions;
pub mod updates;
#[cfg(unix)]
pub mod lua_config;
#[cfg(unix)]
pub mod widgets;

/// Swarm's own window chrome (title bar, session menus) instead of Warp's.
pub const SWARM_CHROME: bool = true;

/// Hide Warp features that need Warp's servers (session sharing, Warp Drive). Off in unit
/// tests, which still cover those features.
pub const HIDE_WARP_SERVICES: bool = SWARM_CHROME && !cfg!(test);

/// Swarm's own URL scheme (`swarm://launch/<config>.yaml`, ...), declared in
/// the bundle's Info.plist. Incoming URLs may also use the channel's scheme
/// (`warposs`), which the NSServices provider still builds.
pub const URL_SCHEME: &str = "swarm";

/// Whether `scheme` is one this app handles: Swarm's own or the channel's.
pub fn is_app_url_scheme(scheme: &str) -> bool {
    (SWARM_CHROME && scheme == URL_SCHEME)
        || scheme == warp_core::channel::ChannelState::url_scheme()
}

/// The product name shown in menus and titles.
pub const APP_NAME: &str = "Swarm";

/// Where Swarm's source, docs and issues live (the Help menu).
pub const REPO_URL: &str = "https://github.com/arturborycki/swarm-term";

/// Swarm opens straight into a terminal: no Warp welcome, onboarding or login
/// screen. Warp's cloud sign-in stays available but opt-in.
pub const SKIP_WARP_ONBOARDING: bool = true;

/// Warp features that need Warp's servers, never turned on in Swarm.
pub const DISABLED_WARP_FEATURES: &[crate::features::FeatureFlag] =
    &[crate::features::FeatureFlag::CreatingSharedSessions];

#[cfg(unix)]
impl LayoutSlot {
    fn of(session: &warp_terminal::local_tty::daemon::DaemonSession) -> Option<Self> {
        use warp_terminal::local_tty::daemon::{META_LAYOUT, META_LAYOUT_PANE, META_LAYOUT_SPLIT, META_LAYOUT_TAB};
        let layout = session.ui.get(META_LAYOUT)?;
        let tab = session.ui.get(META_LAYOUT_TAB)?;
        let run = session.ui.get(warp_terminal::local_tty::daemon::META_LAYOUT_RUN).cloned().unwrap_or_default();
        Some(LayoutSlot {
            tab: format!("{layout}\u{0}{run}\u{0}{tab}"),
            pane: session.ui.get(META_LAYOUT_PANE).and_then(|p| p.parse().ok()).unwrap_or(0),
            split_down: session.ui.get(META_LAYOUT_SPLIT).map(String::as_str) == Some("down"),
        })
    }
}

/// A running daemon session to open as a tab at launch.
#[derive(Debug, Clone)]
pub struct ReattachTab {
    pub session_id: String,
    /// The shell's Warp session id, when it already has Warp's integration.
    pub warp_session_id: Option<u64>,
    /// For an idle shell without it: the shell to set Warp's integration up in.
    pub warpify_shell: Option<String>,
    /// The session's name, shown as the tab title.
    pub name: Option<String>,
    /// The ssh host alias the session lives on; `None` for this Mac.
    pub host: Option<String>,
    /// The tab group to put the tab in (`META_GROUP`).
    pub group: Option<String>,
    /// Watch only: no typing, no resizing, and nothing about the session changes.
    pub readonly: bool,
    /// Where a layout (`swarmctl up`) puts the session.
    pub layout: Option<LayoutSlot>,
}

/// A session's place in a layout: sessions with the same `tab` open as one
/// tab, `pane` 0 first and each next one split beside the last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutSlot {
    /// The layout and tab, plus the `swarmctl up` run (sessions of two runs
    /// of the same layout are different tabs).
    pub tab: String,
    pub pane: usize,
    pub split_down: bool,
}

#[cfg(unix)]
impl ReattachTab {
    /// The tab for a daemon session. Sessions this app started already have
    /// Warp's integration; an idle zsh, bash or fish started elsewhere gets it
    /// set up; anything else (a running program) opens without it.
    pub fn for_session(host: Option<&str>, session: &warp_terminal::local_tty::daemon::DaemonSession) -> Self {
        use warp_terminal::local_tty::daemon::META_SESSION_ID;
        let warp_session_id = session.ui.get(META_SESSION_ID).and_then(|v| v.parse().ok());
        let program = session
            .command
            .first()
            .map(|argv0| argv0.rsplit('/').next().unwrap_or(argv0).trim_start_matches('-').to_string());
        let warpify_shell = program
            .filter(|p| matches!(p.as_str(), "zsh" | "bash" | "fish"))
            .filter(|_| warp_session_id.is_none() && session.foreground.is_none());
        ReattachTab {
            session_id: session.id.clone(),
            warp_session_id,
            warpify_shell,
            name: session.name.clone(),
            host: host.map(str::to_string),
            group: session.ui.get(warp_terminal::local_tty::daemon::META_GROUP).filter(|g| !g.is_empty()).cloned(),
            readonly: false,
            layout: LayoutSlot::of(session),
        }
    }

    /// A tab that watches `session` without typing into it. It shows the
    /// raw output (no Warp blocks: setting those up means typing).
    pub fn watching(host: Option<&str>, session: &warp_terminal::local_tty::daemon::DaemonSession) -> Self {
        let name = session.name.clone().unwrap_or_else(|| session.title.clone());
        ReattachTab {
            warp_session_id: None,
            warpify_shell: None,
            name: Some(format!("{} (watching)", warp_terminal::local_tty::daemon::clean_text(&name))),
            readonly: true,
            layout: None,
            ..ReattachTab::for_session(host, session)
        }
    }

    /// The tab's title: the session's name, else the host alias for a remote
    /// session (its shell's title is unreliable after a replay), else the
    /// shell's own title.
    pub fn title(&self) -> Option<String> {
        self.name.clone().or_else(|| self.host.clone())
    }

    /// Whether the tab will show Warp blocks (otherwise it shows raw output).
    pub fn has_warp_integration(&self) -> bool {
        self.warp_session_id.is_some() || self.warpify_shell.is_some()
    }
}

thread_local! {
    /// The group each session was last stored under, so only changes go out.
    static STORED_GROUPS: std::cell::RefCell<std::collections::HashMap<u64, String>> = Default::default();
}

/// Stores every open tab's group on its daemon sessions, sending only what
/// changed since the last call. Runs whenever the app saves its state.
pub fn sync_session_groups(ctx: &warpui::AppContext) {
    use warpui::SingletonEntity as _;
    if !use_daemon_sessions() {
        return;
    }
    let mut current = std::collections::HashMap::new();
    for (_, workspace) in crate::workspace::WorkspaceRegistry::as_ref(ctx).all_workspaces(ctx) {
        workspace.as_ref(ctx).swarm_session_groups(&mut current, ctx);
    }
    let mut changed: std::collections::BTreeMap<String, Vec<u64>> = Default::default();
    STORED_GROUPS.with(|stored| {
        let mut stored = stored.borrow_mut();
        for (id, group) in current {
            let previous = stored.get(&id).map(String::as_str).unwrap_or("");
            if previous != group {
                changed.entry(group.clone()).or_default().push(id);
                stored.insert(id, group);
            }
        }
    });
    #[cfg(unix)]
    for (group, ids) in changed {
        warp_terminal::local_tty::daemon::group_sessions(ids, group);
    }
}

/// The tab color for sessions on `host`: always the same for a host name.
pub fn host_color(host: &str) -> warp_core::ui::theme::AnsiColorIdentifier {
    use warp_core::ui::theme::AnsiColorIdentifier::*;
    // No red: it reads as an error.
    const COLORS: [warp_core::ui::theme::AnsiColorIdentifier; 5] = [Cyan, Magenta, Yellow, Green, Blue];
    let hash = host.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
    COLORS[hash as usize % COLORS.len()]
}

/// The color that stands for `host` (`None`: this Mac) in marks and swatches:
/// the system accent color for this Mac, the host's own color otherwise.
pub fn host_fill(theme: &warp_core::ui::theme::WarpTheme, host: Option<&str>) -> warp_core::ui::theme::Fill {
    match host {
        Some(host) => host_color(host).to_ansi_color(&theme.terminal_colors().normal).into(),
        None => theme.accent(),
    }
}

/// Whether a tab holds a remote daemon session. Those can't be dragged out to
/// a new window: their in-band command channel stays with the old window.
pub fn pane_group_is_remote(pane_group: &crate::pane_group::PaneGroup, app: &warpui::AppContext) -> bool {
    #[cfg(unix)]
    return pane_group.terminal_views(app).iter().any(|view| {
        view.as_ref(app)
            .active_block_session_id()
            .and_then(|id| warp_terminal::local_tty::daemon::session_is_remote(id.as_u64()))
            == Some(true)
    });
    #[cfg(not(unix))]
    {
        let _ = (pane_group, app);
        false
    }
}

/// The name of the sidebar group that holds the sessions on this Mac.
pub const THIS_MAC_GROUP: &str = "This Mac";

/// Whether a tab is known to hold only sessions on this Mac. Unlike
/// `!pane_group_is_remote`, a session whose host isn't known yet (still
/// connecting) doesn't count.
pub fn pane_group_is_local(pane_group: &crate::pane_group::PaneGroup, app: &warpui::AppContext) -> bool {
    #[cfg(unix)]
    {
        let views = pane_group.terminal_views(app);
        !views.is_empty()
            && views.iter().all(|view| {
                view.as_ref(app)
                    .active_block_session_id()
                    .and_then(|id| warp_terminal::local_tty::daemon::session_is_remote(id.as_u64()))
                    == Some(false)
            })
    }
    #[cfg(not(unix))]
    {
        let _ = (pane_group, app);
        false
    }
}

/// The remote hosts Swarm has connected to: their tab groups are named after them.
pub fn remote_host_names() -> Vec<String> {
    #[cfg(unix)]
    return warp_terminal::local_tty::daemon::known_hosts();
    #[cfg(not(unix))]
    Vec::new()
}

/// How the daemon session behind a terminal ended ("exit 1", "signal 9"),
/// when it ended with an error that the user didn't cause by terminating it:
/// its tab then stays open, showing that with Restart and Close.
#[cfg(unix)]
pub fn session_ended_with_error(
    warp_session_id: u64,
    reason: &warp_terminal::event::ExitReason,
    app: &warpui::AppContext,
) -> Option<String> {
    use warp_terminal::event::{ExitReason, ObservedExitStatus};
    use warpui::SingletonEntity as _;
    let detail = match reason {
        ExitReason::ShellProcessExited { status: ObservedExitStatus::Code(code) } if *code != 0 => {
            format!("exit {code}")
        }
        ExitReason::ShellProcessExited { status: ObservedExitStatus::Signal(signal) } => format!("signal {signal}"),
        _ => return None,
    };
    let swarm_sessions = sessions::SwarmSessions::as_ref(app);
    let id = swarm_sessions.daemon_id_for(warp_session_id)?;
    // A shell ends with the status of the last command it ran, not an error of its own.
    let shell_exit = matches!(reason, ExitReason::ShellProcessExited { status: ObservedExitStatus::Code(_) })
        && swarm_sessions.session_runs_a_shell(&id);
    (!shell_exit && !warp_terminal::local_tty::daemon::was_terminated(&id)).then_some(detail)
}

#[cfg(not(unix))]
pub fn session_ended_with_error(
    _warp_session_id: u64,
    _reason: &warp_terminal::event::ExitReason,
    _app: &warpui::AppContext,
) -> Option<String> {
    None
}

/// The `META_GROUP` value for a tab group.
pub fn group_key(group: &crate::workspace::tab_group::TabGroup) -> String {
    group.name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| format!("#{}", group.id.0))
}

/// True the first time Swarm runs (for this state dir), and only once: the
/// first-run sheet is shown then. Records that it ran.
pub fn claim_first_run() -> bool {
    #[cfg(unix)]
    {
        let marker = swarm_client_state_dir().join("first-run-done");
        if marker.exists() {
            return false;
        }
        let _ = std::fs::create_dir_all(swarm_client_state_dir());
        std::fs::write(&marker, b"").is_ok()
    }
    #[cfg(not(unix))]
    false
}

#[cfg(unix)]
fn swarm_client_state_dir() -> std::path::PathBuf {
    warp_terminal::local_tty::daemon::state_dir()
}

static REMOTE_TABS_CLAIMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True only for the first caller in this run: remote sessions are reopened
/// once, in the first window.
pub fn claim_remote_tab_reopen() -> bool {
    !REMOTE_TABS_CLAIMED.swap(true, std::sync::atomic::Ordering::SeqCst)
}

/// Settings pages for what Swarm itself does (no Warp account, AI, cloud,
/// teams, referrals or Drive).
pub fn shows_settings_section(section: crate::settings_view::SettingsSection) -> bool {
    use crate::settings_view::SettingsSection::*;
    matches!(section, Sessions | Daemon | Hosts | Appearance | Features | Keybindings | Warpify | EditorAndCodeReview | Privacy | About)
}

/// Whether shells live in `swarmd` sessions. Then Warp's own window/tab
/// restore is off: the daemon's sessions are the tabs to bring back.
pub fn use_daemon_sessions() -> bool {
    // Unit tests drive Warp's own terminals, not daemon sessions.
    #[cfg(test)]
    return false;
    #[cfg(all(unix, not(test)))]
    return warp_terminal::local_tty::daemon::enabled();
    #[cfg(not(unix))]
    false
}

/// The file extension for a pasted image, so agents recognize the file.
pub fn image_extension(mime_type: &str) -> &'static str {
    match mime_type {
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "image/tiff" => "tiff",
        _ => "png",
    }
}

/// "3m ago" for a time in ms since the epoch.
pub fn ago(ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(ms);
    let s = now.saturating_sub(ms) / 1000;
    match s {
        0..=59 => "now".to_string(),
        60..=3599 => format!("{}m ago", s / 60),
        3600..=86399 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

/// A remote `path` with the usual home folders (`/home/<user>`,
/// `/Users/<user>`, `/root`) shown as `~`. The remote user's actual home
/// isn't known here, so other layouts stay as they are.
pub fn remote_home_relative(path: &str) -> String {
    let rest = if let Some(rest) = path.strip_prefix("/root") {
        Some(rest)
    } else {
        ["/home/", "/Users/"].iter().find_map(|base| {
            let after = path.strip_prefix(base)?;
            let user_end = after.find('/').unwrap_or(after.len());
            (user_end > 0).then(|| &after[user_end..])
        })
    };
    match rest {
        Some("") | Some("/") => "~".to_string(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

/// `path` with this Mac's home folder shown as `~`.
pub fn home_relative(path: &str) -> String {
    match dirs::home_dir().and_then(|home| std::path::Path::new(path).strip_prefix(home).ok().map(|r| r.display().to_string())) {
        Some(rest) if rest.is_empty() => "~".to_string(),
        Some(rest) => format!("~/{rest}"),
        None => path.to_string(),
    }
}

/// After a wake or a network change: remote tabs whose link died reconnect
/// now rather than when ssh notices.
pub fn check_daemon_links() {
    #[cfg(unix)]
    if let Some(daemons) = warp_terminal::local_tty::daemon::daemons() {
        daemons.check_links();
    }
}

/// Sessions that were open as tabs when the app last quit, in tab order.
pub fn reattachable_tabs() -> Vec<ReattachTab> {
    #[cfg(unix)]
    return warp_terminal::local_tty::daemon::reattachable_sessions()
        .into_iter()
        .map(|s| ReattachTab::for_session(None, &s))
        .collect();
    #[cfg(not(unix))]
    Vec::new()
}

/// Options for a tab that attaches to `tab`'s session instead of starting a
/// shell. The keys are consumed before anything reaches a shell.
pub fn reattach_terminal_options(tab: &ReattachTab) -> crate::pane_group::NewTerminalOptions {
    let mut options = crate::pane_group::NewTerminalOptions { hide_homepage: true, ..Default::default() };
    #[cfg(unix)]
    {
        use warp_terminal::local_tty::daemon::{REATTACH_SESSION_ENV, REATTACH_WARP_ID_ENV};
        use warp_terminal::local_tty::daemon::REATTACH_WARPIFY_SHELL_ENV;
        options.env_vars.insert(REATTACH_SESSION_ENV.into(), tab.session_id.clone().into());
        if let Some(id) = tab.warp_session_id {
            options.env_vars.insert(REATTACH_WARP_ID_ENV.into(), id.to_string().into());
        }
        if let Some(shell) = &tab.warpify_shell {
            options.env_vars.insert(REATTACH_WARPIFY_SHELL_ENV.into(), shell.clone().into());
        }
        if let Some(host) = &tab.host {
            options.env_vars.insert(warp_terminal::local_tty::daemon::REATTACH_HOST_ENV.into(), host.clone().into());
        }
        if tab.readonly {
            options.env_vars.insert(warp_terminal::local_tty::daemon::REATTACH_READONLY_ENV.into(), "1".into());
        }
    }
    options
}

#[cfg(test)]
mod tests {
    use super::remote_home_relative;

    #[test]
    fn remote_home_folders_read_as_tilde() {
        assert_eq!(remote_home_relative("/home/naotar"), "~");
        assert_eq!(remote_home_relative("/home/naotar/src/api"), "~/src/api");
        assert_eq!(remote_home_relative("/Users/ana/"), "~");
        assert_eq!(remote_home_relative("/root/ml"), "~/ml");
        assert_eq!(remote_home_relative("/rootfs"), "/rootfs");
        assert_eq!(remote_home_relative("/home/"), "/home/");
        assert_eq!(remote_home_relative("/srv/web"), "/srv/web");
    }
}

/// `text` for a menu item: one line of at most 80 characters, without control
/// characters (it comes from a program's output or a host).
pub fn menu_text(text: &str) -> String {
    let line: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let line = line.trim();
    if line.chars().count() > 80 {
        format!("{}…", line.chars().take(79).collect::<String>())
    } else {
        line.to_string()
    }
}

/// The layouts in `~/.config/swarm/layouts`, by name (`swarmctl up <name>`).
#[cfg(unix)]
pub fn layout_names() -> Vec<String> {
    let Some(home) = std::env::var_os("HOME") else { return Vec::new() };
    let dir = std::path::PathBuf::from(home).join(".config/swarm/layouts");
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_suffix(".toml").map(str::to_string))
        .filter(|n| !n.starts_with('.') && !n.chars().any(warp_terminal::local_tty::daemon::is_unsafe_char))
        .collect();
    names.sort();
    names
}

/// Warp's command-line commands (Oz agents, `login`, cloud runs) need a Warp
/// account, which Swarm doesn't have. Help and version say what this binary
/// is; those commands are refused. Internal, hidden commands the app runs
/// itself go on to Warp's parser.
pub fn handle_command_line() {
    const WARP_COMMANDS: &[&str] = &[
        "agent", "environment", "e", "mcp", "run", "task", "model", "memory-store", "memory-stores", "memory",
        "login", "logout", "whoami", "provider", "integration", "i", "schedule", "secret", "federate", "artifact",
        "api-key", "runner", "completions", "dump-settings-schema",
    ];
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(first) = args.first() else { return };
    let version = env!("CARGO_PKG_VERSION");
    match first.as_str() {
        "-h" | "--help" | "help" => {
            println!(
                "Swarm {version}: a terminal whose sessions keep running, here and over SSH.\n\n\
                 Usage: open -a Swarm\n\n\
                 Manage sessions from a shell with swarmctl (swarmctl --help), which is in\n\
                 Swarm.app/Contents/MacOS. Documentation: https://swarm-term.com/docs/"
            );
            std::process::exit(0);
        }
        "-V" | "--version" => {
            println!("Swarm {version}");
            std::process::exit(0);
        }
        cmd if WARP_COMMANDS.contains(&cmd) => {
            eprintln!("swarm: '{cmd}' isn't a Swarm command. To manage sessions, use swarmctl (swarmctl --help).");
            std::process::exit(2);
        }
        _ => {}
    }
}
