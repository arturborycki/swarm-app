//! The daemons' sessions as an app-wide model, kept current by background
//! watchers so the title bar, sidebar and session menus can render them. The
//! local daemon is always watched; a remote host once the user connects to it.

use std::collections::{BTreeMap, BTreeSet};

use warp_terminal::local_tty::daemon::{self, DaemonSession};
use warpui::accessibility::{AccessibilityContent, WarpA11yRole};
use warpui::{Entity, ModelContext, SingletonEntity};

type Host = Option<String>;

pub struct SwarmSessions {
    by_host: BTreeMap<Host, Vec<DaemonSession>>,
    /// Hosts whose daemon has reported its sessions at least once.
    loaded: BTreeSet<Host>,
    /// Things the user should look at (sessions that failed, connections that
    /// were lost), by (host, session id): what to tell them.
    attention: BTreeMap<(Host, String), String>,
    /// Daemon session ids whose tab is reconnecting, as last announced.
    reconnecting: BTreeSet<String>,
    /// An announcement of reconnecting tabs is scheduled.
    link_announcement_due: bool,
    tx: async_channel::Sender<(Host, Vec<DaemonSession>)>,
    /// What the programs in each session report about themselves (OSC 7501),
    /// by (host, session id), as each host's daemon last said.
    statuses: BTreeMap<(Host, String), daemon::ProgramStatus>,
    /// Hosts whose statuses have arrived once: what was already there when
    /// the app started isn't news.
    status_loaded: BTreeSet<Host>,
    status_tx: async_channel::Sender<(Host, Vec<(String, daemon::ProgramStatus)>)>,
    /// `swarmctl up` runs (host, token) already seen, so each opens once.
    layouts_seen: BTreeSet<(Host, String)>,
    /// When each session last made a notification, by (host, session id):
    /// a busy agent session would otherwise notify about every step.
    last_notified: BTreeMap<(Host, String), u64>,
    /// Actions scripts ask of the app, from each host's daemon.
    app_tx: async_channel::Sender<(Host, daemon::AppMsg)>,
}

/// A session notifies at most once in this long, except when it needs the
/// user (a permission, a question, a login).
const NOTIFY_QUIET_MS: u64 = 60_000;

/// A session's state as tabs and the sidebar show it: each has its own shape
/// as well as a color, so it reads without color too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionMark {
    /// The shell is waiting at a prompt (●).
    Idle,
    /// A command is running in the foreground (◐).
    Busy,
    /// It ended with an error, or its connection was lost for good (!).
    Attention,
    /// The session's process has ended (○).
    Exited,
    /// The tab lost its connection to the daemon and is retrying (⟳).
    Reconnecting,
    /// Its program waits for the user: a permission, an answer or a login (✋).
    Blocked,
    /// Its program reported finishing, and the user hasn't looked yet (✓).
    Done,
}

impl SessionMark {
    /// The mark's shape and color, as tabs and sidebar rows draw it.
    /// Idle and running sessions wear their host's color (see `host_fill`).
    pub fn icon(
        self,
        theme: &warp_core::ui::theme::WarpTheme,
        host: Option<&str>,
    ) -> (warp_core::ui::Icon, warp_core::ui::theme::Fill) {
        use warp_core::ui::Icon;
        let colors = theme.terminal_colors().normal;
        match self {
            SessionMark::Idle => (Icon::CircleFilled, super::host_fill(theme, host)),
            SessionMark::Busy => (Icon::CircleHalf, super::host_fill(theme, host)),
            SessionMark::Attention => (Icon::AlertCircle, colors.red.into()),
            SessionMark::Exited => (Icon::CircleRing, theme.disabled_ui_text_color()),
            SessionMark::Reconnecting => (Icon::Refresh, colors.yellow.into()),
            SessionMark::Blocked => (Icon::Hand, colors.yellow.into()),
            SessionMark::Done => (Icon::Check, colors.green.into()),
        }
    }
}

/// What a tab shows for its daemon session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionStatus {
    pub mark: SessionMark,
    /// Another client (another window, `swarmctl attach`) is attached too.
    pub elsewhere: bool,
    /// The remote host; `None` on this Mac.
    pub host: Option<String>,
    /// The foreground command, while one runs.
    pub command: Option<String>,
    /// The session's shell (its program's name).
    pub shell: Option<String>,
    /// Its working directory, `~`-relative on this Mac.
    pub cwd: Option<String>,
    /// Columns × rows.
    pub size: (u16, u16),
    /// The other clients attached to it ("Swarm on mini-2", "swarmctl").
    pub others: Vec<String>,
    /// It printed something since its tab was last shown.
    pub unseen: bool,
    /// The name the user gave it.
    pub name: Option<String>,
    /// When it last printed, was typed into, or exited (ms since the epoch).
    pub last_activity_ms: u64,
    /// How it ended ("exit 101", "killed by signal 9"), once it has.
    pub ended: Option<String>,
    /// What its program reports, in a few words ("Needs you: Run npm
    /// install?", "Working 40%"), while it reports something.
    pub program: Option<String>,
    /// The user muted it: no notifications, not counted in the Dock badge.
    pub muted: bool,
    /// The user marked it unread: it shows as having news until opened.
    pub marked_unread: bool,
    /// Text a script put on it (`swarm.badge`), shown after its name.
    pub badge: Option<String>,
    /// Status segments scripts set (`swarm.segment`), for the pane header.
    pub segments: Vec<String>,
}

/// The session's badge (`swarm.badge` sets the `badge` metadata), shortened for a tab.
pub fn badge_of(session: &DaemonSession) -> Option<String> {
    let b = session.ui.get("badge")?.trim();
    if b.is_empty() {
        return None;
    }
    let mut out: String = b.chars().filter(|c| !c.is_control()).take(24).collect();
    if b.chars().count() > 24 {
        out.push('…');
    }
    Some(out)
}

impl SessionStatus {
    /// What the session is called in tabs and the sidebar: the name it was
    /// given, else its folder's name ("api" for ~/src/api), else its shell.
    pub fn display_name(&self) -> String {
        if let Some(name) = self.name.as_deref().filter(|name| !name.is_empty()) {
            return name.to_string();
        }
        let folder = self.cwd.as_deref().and_then(|cwd| match cwd.trim_end_matches('/') {
            "" | "~" => None,
            cwd => cwd.rsplit('/').next().map(str::to_string),
        });
        folder
            .or_else(|| self.shell.clone())
            .unwrap_or_else(|| "session".to_string())
    }

    /// The line under the name: what it runs, how it ended (after
    /// `last_command`, when known), or where it is.
    pub fn detail(&self, last_command: Option<String>) -> String {
        let mut detail = self.base_detail(last_command);
        // What the user set on it, so it can be seen at a glance.
        for (on, what) in [(self.marked_unread, "marked unread"), (self.muted, "muted")] {
            if on {
                if !detail.is_empty() {
                    detail.push_str(" · ");
                }
                detail.push_str(what);
            }
        }
        detail
    }

    fn base_detail(&self, last_command: Option<String>) -> String {
        if let Some(program) = &self.program {
            return program.clone();
        }
        match (&self.ended, &self.command) {
            (Some(ended), _) => match last_command {
                Some(command) => format!("{command} · {ended}"),
                None => ended.clone(),
            },
            (None, Some(command)) => command.clone(),
            (None, None) => self.cwd.clone().unwrap_or_default(),
        }
    }

    /// The status in words, for VoiceOver: "devbox, running psql, also open elsewhere".
    pub fn spoken(&self) -> String {
        let mut text = self.host.clone().unwrap_or_else(|| "This Mac".to_string());
        text.push_str(", ");
        match (self.mark, &self.command) {
            (SessionMark::Busy, Some(command)) => text.push_str(&format!("running {command}")),
            (SessionMark::Busy, None) => text.push_str("running a command"),
            (SessionMark::Idle, _) => text.push_str("idle"),
            (SessionMark::Attention, _) => text.push_str("needs attention"),
            (SessionMark::Exited, _) => text.push_str("ended"),
            (SessionMark::Reconnecting, _) => text.push_str("reconnecting"),
            (SessionMark::Blocked, _) => text.push_str("needs you"),
            (SessionMark::Done, _) => text.push_str("finished"),
        }
        if let Some(program) = &self.program {
            text.push_str(", ");
            text.push_str(program);
        }
        if self.elsewhere {
            text.push_str(", also open elsewhere");
        }
        if self.muted {
            text.push_str(", muted");
        }
        if self.marked_unread {
            text.push_str(", marked unread");
        }
        text
    }
}

pub enum SwarmSessionsEvent {
    Changed,
    /// Something needs the user's attention: (title, body) for a notification.
    Attention { title: String, body: String },
    /// A session printed output nobody has seen yet: the window showing it
    /// marks it seen, others show its tab as having news.
    Output { daemon_id: String, warp_session_id: u64 },
    /// A session's program needs the user, finished, failed or asked for a
    /// notification: the window showing it marks it seen; otherwise the user
    /// is told (title, body).
    Program { daemon_id: String, warp_session_id: Option<u64>, title: String, body: String, needs_user: bool },
    /// `swarmctl up` started these sessions (a layout): the front window
    /// opens them as tabs, in layout order.
    OpenLayout { host: Host, sessions: Vec<DaemonSession> },
    /// A script asked the app to do something (`swarm.app.perform`,
    /// `swarm.split`): the window showing the session does it, or the front
    /// window when no window shows it.
    AppAction { host: Host, msg: daemon::AppMsg },
}

impl SwarmSessions {
    pub fn new(ctx: &mut ModelContext<Self>) -> Self {
        let (tx, rx) = async_channel::unbounded();
        let _ = ctx.spawn_stream_local(rx, Self::on_sessions, |_, _| {});
        // Tabs losing and regaining their connection.
        let (link_tx, link_rx) = async_channel::unbounded::<()>();
        daemon::on_link_change(move || {
            let _ = link_tx.try_send(());
        });
        let _ = ctx.spawn_stream_local(link_rx, |me, _, ctx| me.on_link_change(ctx), |_, _| {});
        // Tabs that gave up reconnecting.
        let (lost_tx, lost_rx) = async_channel::unbounded::<(Host, String)>();
        daemon::on_link_lost(move |host, id| {
            let _ = lost_tx.try_send((host, id));
        });
        let _ = ctx.spawn_stream_local(lost_rx, Self::on_link_lost, |_, _| {});
        // Sessions printing while their tab is in the background.
        let (output_tx, output_rx) = async_channel::unbounded::<String>();
        daemon::on_unseen_output(move |id| {
            let _ = output_tx.try_send(id);
        });
        let _ = ctx.spawn_stream_local(output_rx, Self::on_unseen_output, |_, _| {});
        // What programs report about themselves.
        let (status_tx, status_rx) = async_channel::unbounded();
        let _ = ctx.spawn_stream_local(status_rx, Self::on_statuses, |_, _| {});
        // What scripts ask the app to do.
        let (app_tx, app_rx) = async_channel::unbounded::<(Host, daemon::AppMsg)>();
        let _ = ctx.spawn_stream_local(
            app_rx,
            |_, (host, msg), ctx| ctx.emit(SwarmSessionsEvent::AppAction { host, msg }),
            |_, _| {},
        );
        let me = SwarmSessions {
            by_host: BTreeMap::new(),
            loaded: BTreeSet::new(),
            attention: BTreeMap::new(),
            reconnecting: BTreeSet::new(),
            link_announcement_due: false,
            tx,
            statuses: BTreeMap::new(),
            status_loaded: BTreeSet::new(),
            status_tx,
            layouts_seen: BTreeSet::new(),
            last_notified: BTreeMap::new(),
            app_tx,
        };
        if super::use_daemon_sessions() {
            me.start_watching(None);
        }
        me
    }

    /// Starts following `host`'s sessions (no-op if already followed).
    pub fn watch_host(&mut self, host: String, ctx: &mut ModelContext<Self>) {
        let key = Some(host);
        if self.by_host.contains_key(&key) {
            return;
        }
        self.by_host.insert(key.clone(), Vec::new());
        self.start_watching(key);
        ctx.emit(SwarmSessionsEvent::Changed);
    }

    fn start_watching(&self, host: Host) {
        let tx = self.tx.clone();
        let key = host.clone();
        daemon::watch_sessions(host.clone(), move |sessions| tx.try_send((key.clone(), sessions)).is_ok());
        let status_tx = self.status_tx.clone();
        let key = host.clone();
        daemon::watch_status(host.clone(), move |statuses| status_tx.try_send((key.clone(), statuses)).is_ok());
        let app_tx = self.app_tx.clone();
        let key = host.clone();
        daemon::watch_app_actions(host, move |msg| app_tx.try_send((key.clone(), msg)).is_ok());
    }

    fn on_statuses(&mut self, (host, statuses): (Host, Vec<(String, daemon::ProgramStatus)>), ctx: &mut ModelContext<Self>) {
        let first = self.status_loaded.insert(host.clone());
        let mut news = Vec::new();
        for (id, status) in &statuses {
            let key = (host.clone(), id.clone());
            let old = self.statuses.get(&key);
            let session = self.sessions_on(host.as_deref()).iter().find(|s| &s.id == id);
            let (muted, quiet) = session.map_or((false, false), |s| (is_muted(s), is_quiet(s)));
            if !first && !muted && old != Some(status) {
                let mut program = self.program_news(host.as_deref(), id, old, status);
                if quiet {
                    let state = status.headline().map(|r| r.state);
                    program.retain(|(_, _, _, needs_user)| tells_when_quiet(*needs_user, state));
                }
                news.extend(program);
            }
        }
        let changed = self.statuses.iter().filter(|((h, _), _)| *h == host).count() != statuses.len()
            || statuses.iter().any(|(id, st)| self.statuses.get(&(host.clone(), id.clone())) != Some(st));
        self.statuses.retain(|(h, _), _| *h != host);
        for (id, status) in statuses {
            // Sessions that reported nothing aren't kept.
            if status != daemon::ProgramStatus::default() {
                self.statuses.insert((host.clone(), id), status);
            }
        }
        let now = swarm_now_ms();
        news.retain(|(id, _, _, urgent)| {
            may_notify(self.last_notified.entry((host.clone(), id.clone())).or_insert(0), now, *urgent)
        });
        for (daemon_id, title, body, needs_user) in news {
            announce(format!("{title}: {body}"), ctx);
            let warp_session_id = self
                .sessions_on(host.as_deref())
                .iter()
                .find(|s| s.id == daemon_id)
                .and_then(daemon::warp_session_id);
            ctx.emit(SwarmSessionsEvent::Program { daemon_id, warp_session_id, title, body, needs_user });
        }
        if changed {
            ctx.emit(SwarmSessionsEvent::Changed);
        }
    }

    /// What's worth telling the user about a status change: the program now
    /// needs them, finished or failed, or asked for a notification.
    fn program_news(
        &self,
        host: Option<&str>,
        id: &str,
        old: Option<&daemon::ProgramStatus>,
        new: &daemon::ProgramStatus,
    ) -> Vec<(String, String, String, bool)> {
        let name = self
            .sessions_on(host)
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.name.clone().filter(|n| !n.is_empty()).unwrap_or_else(|| s.display_name().to_string()))
            .unwrap_or_else(|| "A session".to_string());
        let name = match host {
            Some(h) => format!("{name} on {h}"),
            None => name,
        };
        let mut news = Vec::new();
        let headline = |st: Option<&daemon::ProgramStatus>| {
            st.and_then(|st| st.headline()).map(|r| (r.id.clone(), r.state, r.kind, r.msg.clone()))
        };
        if headline(old) != headline(Some(new))
            && let Some(r) = new.headline()
        {
            let app = new.app_of(r).map(app_name);
            let what = match r.state {
                daemon::StatusState::Blocked => Some(format!("{name} needs you")),
                daemon::StatusState::Done => Some(format!("{name} finished")),
                daemon::StatusState::Error => Some(format!("{name} failed")),
                _ => None,
            };
            if let Some(title) = what {
                let body = r.msg.clone().or_else(|| r.title.clone()).unwrap_or_else(|| match (r.state, r.kind) {
                    (daemon::StatusState::Blocked, Some(daemon::BlockedKind::Permission)) => "Waiting for your approval".into(),
                    (daemon::StatusState::Blocked, Some(daemon::BlockedKind::Question)) => "Waiting for your answer".into(),
                    (daemon::StatusState::Blocked, Some(daemon::BlockedKind::Auth)) => "Waiting for you to sign in".into(),
                    (daemon::StatusState::Blocked, None) => "Waiting for you".into(),
                    _ => app.clone().unwrap_or_default(),
                });
                news.push((id.to_string(), title, body, r.state == daemon::StatusState::Blocked));
            }
        }
        if let Some(n) = new_notification(old, new) {
            let title = if n.title.is_empty() { name.clone() } else { format!("{} · {name}", n.title) };
            news.push((id.to_string(), title, n.body.clone(), false));
        }
        news
    }

    /// The user is looking at daemon session `id`: its finished and failed
    /// reports, and its last notification, have been seen.
    pub fn mark_program_seen(&self, id: &str) {
        let Some(((host, _), status)) = self.statuses.iter().find(|((_, sid), _)| sid == id) else { return };
        let seen = status.notification.is_some()
            || status.records.iter().any(|r| matches!(r.state, daemon::StatusState::Done | daemon::StatusState::Error));
        if seen {
            daemon::clear_status(host.clone(), id.to_string());
        }
    }

    fn on_sessions(&mut self, (host, sessions): (Host, Vec<DaemonSession>), ctx: &mut ModelContext<Self>) {
        if self.loaded.insert(host.clone()) {
            ctx.emit(SwarmSessionsEvent::Changed);
        }
        if self.by_host.get(&host) == Some(&sessions) {
            return;
        }
        let place = host.clone().unwrap_or_else(|| "this Mac".to_string());
        let previous = self.by_host.get(&host).cloned().unwrap_or_default();
        let mut news = Vec::new();
        for s in &sessions {
            let was_running = previous.iter().any(|p| p.id == s.id && p.is_running()) && !daemon::was_terminated(&s.id);
            if let (true, daemon::SessionState::Exited { code, signal, .. }) = (was_running, &s.state) {
                let failed = match (code, signal) {
                    // A shell ends with the status of the last command it ran, so its code says
                    // nothing about the session.
                    (Some(_), _) if runs_a_shell(&s.command) => None,
                    (Some(c), _) => (*c != 0).then(|| format!("exited with code {c}")),
                    (None, Some(sig)) => Some(format!("was killed by signal {sig}")),
                    _ => None,
                };
                if let Some(how) = failed {
                    let name = s.name.clone().unwrap_or_else(|| s.title.clone());
                    let body = format!("{name} on {place} {how}.");
                    log::info!("swarm: needs attention: {body}");
                    self.attention.insert((host.clone(), s.id.clone()), body.clone());
                    if !is_muted(s) {
                        news.push(("Session ended".to_string(), body));
                    }
                }
            }
        }
        // Attention ends when the session is gone, or (a lost connection) when
        // a client is attached to it again.
        self.attention.retain(|(h, id), _| {
            *h != host || sessions.iter().any(|s| &s.id == id && (!s.is_running() || !daemon::is_open(s)))
        });
        // Sessions a layout just started: opened together once they're all
        // there (`swarmctl up` makes them one after another).
        for token in sessions.iter().filter_map(|s| s.ui.get(daemon::META_LAYOUT_OPEN)) {
            if self.layouts_seen.insert((host.clone(), token.clone())) {
                let (host, token) = (host.clone(), token.clone());
                let _ = ctx.spawn(
                    async { warpui::r#async::Timer::after(std::time::Duration::from_millis(1500)).await },
                    move |me, _, ctx| me.open_layout(host, token, ctx),
                );
            }
        }
        self.by_host.insert(host, sessions);
        for (title, body) in news {
            announce(format!("{title}: {body}"), ctx);
            ctx.emit(SwarmSessionsEvent::Attention { title, body });
        }
        ctx.emit(SwarmSessionsEvent::Changed);
    }

    fn open_layout(&mut self, host: Host, token: String, ctx: &mut ModelContext<Self>) {
        let mut sessions: Vec<DaemonSession> = self
            .sessions_on(host.as_deref())
            .iter()
            .filter(|s| s.ui.get(daemon::META_LAYOUT_OPEN) == Some(&token))
            .cloned()
            .collect();
        for s in &sessions {
            let ui = std::collections::BTreeMap::from([(daemon::META_LAYOUT_OPEN.to_string(), String::new())]);
            daemon::set_session_meta(host.clone(), s.id.clone(), ui);
        }
        // Already open (reattached at launch, or in another window): left alone.
        sessions.retain(|s| s.is_running() && !daemon::is_open(s));
        let order = |s: &DaemonSession, key: &str| s.ui.get(key).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
        sessions.sort_by_key(|s| (order(s, daemon::META_LAYOUT_TAB), order(s, daemon::META_LAYOUT_PANE)));
        if !sessions.is_empty() {
            ctx.emit(SwarmSessionsEvent::OpenLayout { host, sessions });
        }
    }

    fn on_link_lost(&mut self, (host, id): (Host, String), ctx: &mut ModelContext<Self>) {
        let place = host.clone().unwrap_or_else(|| "this Mac".to_string());
        let name = self
            .sessions_on(host.as_deref())
            .iter()
            .find(|s| s.id == id)
            .and_then(|s| s.name.clone())
            .unwrap_or_else(|| "A session".to_string());
        let body = format!("{name} on {place}: couldn't reconnect. It may still be running there.");
        self.attention.insert((host, id), body.clone());
        announce(format!("Connection lost: {body}"), ctx);
        ctx.emit(SwarmSessionsEvent::Attention { title: "Connection lost".to_string(), body });
        ctx.emit(SwarmSessionsEvent::Changed);
    }

    /// Tabs started or stopped reconnecting. A dropped link takes all of a
    /// host's tabs with it, each noticing a moment apart, so VoiceOver is told
    /// a little later, once per host.
    fn on_link_change(&mut self, ctx: &mut ModelContext<Self>) {
        ctx.emit(SwarmSessionsEvent::Changed);
        if std::mem::replace(&mut self.link_announcement_due, true) {
            return;
        }
        let _ = ctx.spawn(
            async { warpui::r#async::Timer::after(std::time::Duration::from_millis(600)).await },
            |me, _, ctx| me.announce_link_changes(ctx),
        );
    }

    fn announce_link_changes(&mut self, ctx: &mut ModelContext<Self>) {
        self.link_announcement_due = false;
        let now: BTreeSet<String> = daemon::reconnecting_sessions().into_iter().collect();
        let lost: Vec<&String> = now.difference(&self.reconnecting).collect();
        for text in self.spoken_groups(&lost, "lost its connection; reconnecting", "lost their connection; reconnecting") {
            announce(text, ctx);
        }
        // A tab that gave up is announced as a lost connection instead.
        let back: Vec<&String> = self
            .reconnecting
            .difference(&now)
            .filter(|id| !self.attention.keys().any(|(_, a)| a == *id))
            .collect();
        for text in self.spoken_groups(&back, "reconnected", "reconnected") {
            announce(text, ctx);
        }
        self.reconnecting = now;
    }

    /// One sentence per host for `ids`: "build on orb {one}" for a single
    /// session, "3 sessions on orb {many}" for more.
    fn spoken_groups(&self, ids: &[&String], one: &str, many: &str) -> Vec<String> {
        let mut by_host: BTreeMap<Option<String>, Vec<&String>> = BTreeMap::new();
        for id in ids {
            let host = self.by_host.iter().find(|(_, list)| list.iter().any(|s| &&s.id == id)).and_then(|(h, _)| h.clone());
            by_host.entry(host).or_default().push(id);
        }
        by_host
            .into_iter()
            .map(|(host, ids)| match ids.as_slice() {
                [id] => format!("{} {one}", self.spoken_name(id)),
                _ => format!("{} sessions on {} {many}", ids.len(), host.as_deref().unwrap_or("this Mac")),
            })
            .collect()
    }

    fn spoken_name(&self, id: &str) -> String {
        self.by_host
            .iter()
            .find_map(|(host, sessions)| {
                let s = sessions.iter().find(|s| s.id == id)?;
                let name = s.name.clone().unwrap_or_else(|| s.title.clone());
                Some(match host {
                    Some(h) => format!("{name} on {h}"),
                    None => name,
                })
            })
            .unwrap_or_else(|| "A session".to_string())
    }

    /// How many things need the user's attention (the Dock badge): failures,
    /// lost connections, and programs waiting for the user.
    pub fn attention_count(&self) -> usize {
        self.attention.keys().filter(|(host, id)| !self.muted(host, id)).count() + self.blocked().count()
    }

    /// Whether the user muted daemon session `id` on `host`.
    fn muted(&self, host: &Host, id: &str) -> bool {
        self.sessions_on(host.as_deref()).iter().any(|s| s.id == id && is_muted(s))
    }

    /// Whether every daemon session behind these Warp session ids is muted
    /// (`None` when none of them is a session this app follows).
    pub fn all_muted(&self, warp_session_ids: &[u64]) -> Option<bool> {
        let mut found = false;
        for id in warp_session_ids {
            if let Some((_, s)) = self.session_for(*id) {
                found = true;
                if !is_muted(s) {
                    return Some(false);
                }
            }
        }
        found.then_some(true)
    }

    /// Sessions whose program waits for the user, with what it says.
    fn blocked(&self) -> impl Iterator<Item = (&Host, &String, &daemon::StatusRecord)> {
        self.statuses.iter().filter_map(|((host, id), st)| {
            let r = st.headline().filter(|r| r.state == daemon::StatusState::Blocked)?;
            let counted = !self.attention.contains_key(&(host.clone(), id.clone())) && !self.muted(host, id);
            counted.then_some((host, id, r))
        })
    }

    /// What needs the user's attention, as the Dock menu lists it: the
    /// session's tab, and what happened to it.
    pub fn needing_attention(&self) -> Vec<(super::ReattachTab, String)> {
        let blocked = self.blocked().map(|(host, id, r)| ((host, id), record_text(r)));
        self.attention
            .iter()
            .filter(|((host, id), _)| !self.muted(host, id))
            .map(|(key, body)| ((&key.0, &key.1), body.trim_end_matches('.').to_string()))
            .chain(blocked)
            .filter_map(|((host, id), what)| {
                let session = self.sessions_on(host.as_deref()).iter().find(|s| &s.id == id)?;
                let tab = super::ReattachTab::for_session(host.as_deref(), session);
                Some((tab, what))
            })
            .collect()
    }

    /// Daemon session `id`'s host, if this app follows it.
    pub fn host_of(&self, id: &str) -> Option<Host> {
        self.by_host.iter().find(|(_, sessions)| sessions.iter().any(|s| s.id == id)).map(|(h, _)| h.clone())
    }

    /// The key that says yes, this once, to the coding agent in session `id` on `host`, if it
    /// waits for permission to do something: then a notification can answer ("Allow Once").
    pub fn allow_once_key(&self, host: &Host, id: &str) -> Option<&'static [u8]> {
        allow_once_key(self.statuses.get(&(host.clone(), id.to_string()))?)
    }

    /// `host`'s sessions to show in lists: not shells that were exited, which the
    /// daemon keeps a while for their output.
    pub fn listed_on(&self, host: Option<&str>) -> impl Iterator<Item = &DaemonSession> {
        self.sessions_on(host).iter().filter(|s| !is_exited_shell(s))
    }

    /// Running local sessions no client is attached to, oldest first.
    pub fn detached(&self) -> impl Iterator<Item = &DaemonSession> {
        self.sessions_on(None).iter().filter(|s| s.is_running() && !daemon::is_open(s))
    }

    /// The status of the session behind a terminal, by its Warp session id;
    /// `None` for a terminal that isn't a session this app follows.
    pub fn status_for(&self, warp_session_id: u64) -> Option<SessionStatus> {
        let (host, session) = self.by_host.iter().find_map(|(host, sessions)| {
            let s = sessions.iter().find(|s| daemon::warp_session_id(s) == Some(warp_session_id))?;
            Some((host, s))
        })?;
        let needs_attention = self.attention.contains_key(&(host.clone(), session.id.clone()));
        let program = self.statuses.get(&(host.clone(), session.id.clone()));
        let headline = program.and_then(|st| st.headline()).filter(|r| r.state != daemon::StatusState::Idle);
        let mark = if daemon::is_reconnecting(&session.id) {
            SessionMark::Reconnecting
        } else if needs_attention {
            SessionMark::Attention
        } else if let Some(r) = headline {
            match r.state {
                daemon::StatusState::Blocked => SessionMark::Blocked,
                daemon::StatusState::Error => SessionMark::Attention,
                daemon::StatusState::Done => SessionMark::Done,
                _ => SessionMark::Busy,
            }
        } else if !session.is_running() {
            SessionMark::Exited
        } else if session.foreground.is_some() {
            SessionMark::Busy
        } else {
            SessionMark::Idle
        };
        // This app is one client of the session; any other is someone else.
        let me = daemon::client_name();
        let mut others: Vec<String> = session.clients.iter().filter(|c| c.name != daemon::WATCH_CLIENT).map(|c| c.name.clone()).collect();
        if let Some(i) = others.iter().position(|n| *n == me) {
            others.remove(i);
        }
        let cwd = session.cwd.clone().map(|cwd| match host {
            None => super::home_relative(&cwd),
            Some(_) => super::remote_home_relative(&cwd),
        });
        let shell = session.command.first().map(|program| {
            let name = program.rsplit('/').next().unwrap_or(program);
            name.trim_start_matches('-').to_string()
        });
        Some(SessionStatus {
            mark,
            elsewhere: session.is_running() && !others.is_empty(),
            host: host.clone(),
            command: session.foreground.clone(),
            shell,
            cwd,
            size: (session.size.cols, session.size.rows),
            others,
            unseen: daemon::has_unseen_output(&session.id),
            name: session.name.clone(),
            last_activity_ms: last_activity_ms(session),
            ended: ended_label(session),
            program: headline.map(record_text),
            muted: is_muted(session),
            marked_unread: daemon::is_marked_unread(&session.id),
            badge: badge_of(session),
            segments: crate::swarm::lua_config::segments_for(&session.ui),
        })
    }

    /// The session behind a terminal and its host, by Warp session id.
    pub fn session_for(&self, warp_session_id: u64) -> Option<(Host, &DaemonSession)> {
        self.by_host.iter().find_map(|(host, sessions)| {
            let s = sessions.iter().find(|s| daemon::warp_session_id(s) == Some(warp_session_id))?;
            Some((host.clone(), s))
        })
    }

    /// The daemon's id for the session behind a terminal, by Warp session id.
    pub fn daemon_id_for(&self, warp_session_id: u64) -> Option<String> {
        self.by_host
            .values()
            .flatten()
            .find(|s| daemon::warp_session_id(s) == Some(warp_session_id))
            .map(|s| s.id.clone())
    }

    /// Whether the daemon session `daemon_id` is an interactive shell (see [`runs_a_shell`]).
    pub fn session_runs_a_shell(&self, daemon_id: &str) -> bool {
        self.by_host.values().flatten().find(|s| s.id == daemon_id).is_some_and(|s| runs_a_shell(&s.command))
    }

    fn on_unseen_output(&mut self, daemon_id: String, ctx: &mut ModelContext<Self>) {
        let warp_session_id = self
            .by_host
            .values()
            .flatten()
            .find(|s| s.id == daemon_id)
            .and_then(daemon::warp_session_id);
        if let Some(warp_session_id) = warp_session_id {
            ctx.emit(SwarmSessionsEvent::Output { daemon_id, warp_session_id });
        }
    }

    /// The daemon's name for the session behind a terminal, by Warp session id.
    pub fn name_for(&self, warp_session_id: u64) -> Option<String> {
        self.by_host
            .values()
            .flatten()
            .find(|s| daemon::warp_session_id(s) == Some(warp_session_id))?
            .name
            .clone()
    }

    /// The followed hosts where a session's program reports its state, as coding agents do.
    pub fn hosts_with_reports(&self) -> Vec<String> {
        let hosts: BTreeSet<&String> = self.statuses.iter().filter(|(_, st)| st.headline().is_some()).filter_map(|((host, _), _)| host.as_ref()).collect();
        hosts.into_iter().cloned().collect()
    }

    /// The remote hosts being followed, in name order.
    pub fn followed_hosts(&self) -> Vec<String> {
        self.by_host.keys().flatten().cloned().collect()
    }

    /// `host`'s sessions as last seen (`None`: the local daemon).
    /// Whether `host`'s list is real yet, rather than empty because nothing has arrived.
    pub fn is_loaded(&self, host: Option<&str>) -> bool {
        self.loaded.contains(&host.map(str::to_string))
    }

    pub fn sessions_on(&self, host: Option<&str>) -> &[DaemonSession] {
        self.by_host.get(&host.map(str::to_string)).map(Vec::as_slice).unwrap_or(&[])
    }
}

/// When `session` last printed, was typed into, or exited.
fn last_activity_ms(session: &DaemonSession) -> u64 {
    let ended = match session.state {
        daemon::SessionState::Exited { at_ms, .. } => at_ms,
        _ => 0,
    };
    session.last_output_ms.max(session.last_input_ms).max(ended).max(session.created_ms)
}

/// Whether a quiet session's news is shown: its program needs the user, or failed.
fn tells_when_quiet(needs_user: bool, state: Option<daemon::StatusState>) -> bool {
    needs_user || state == Some(daemon::StatusState::Error)
}

/// Whether `session` only notifies when it needs the user or fails (see [`daemon::META_QUIET`]).
fn is_quiet(session: &DaemonSession) -> bool {
    session.ui.get(daemon::META_QUIET).is_some_and(|v| v == "1")
}

/// Whether the user muted `session` (see [`daemon::META_MUTED`]).
fn is_muted(session: &DaemonSession) -> bool {
    session.ui.get(daemon::META_MUTED).is_some_and(|v| v == "1")
}

/// A status record in a few words: "Needs you: Run npm install?",
/// "Working 40%", "Done: 12 packages".
fn record_text(r: &daemon::StatusRecord) -> String {
    let mut text = match r.state {
        daemon::StatusState::Blocked => "Needs you".to_string(),
        daemon::StatusState::Working => "Working".to_string(),
        daemon::StatusState::Done => "Done".to_string(),
        daemon::StatusState::Error => "Failed".to_string(),
        daemon::StatusState::Idle => "Idle".to_string(),
    };
    if let Some(p) = r.progress {
        text.push_str(&format!(" {p}%"));
    }
    if let Some(m) = r.msg.as_deref().or(r.title.as_deref()).filter(|m| !m.is_empty()) {
        text.push_str(": ");
        text.push_str(m);
    }
    text
}

/// See [`SwarmSessions::allow_once_key`]. The same keys are in `swarmctl` (`lua/extras.rs`).
fn allow_once_key(status: &daemon::ProgramStatus) -> Option<&'static [u8]> {
    let r = status.headline()?;
    if r.state != daemon::StatusState::Blocked || r.kind != Some(daemon::BlockedKind::Permission) {
        return None;
    }
    match status.app_of(r)? {
        "claude-code" | "opencode" => Some(b"\r"),
        // Not Codex: it doesn't say what for, and nobody should allow what they can't see.
        _ => None,
    }
}

/// A program's app id as people say it: `claude-code` → "Claude Code".
fn app_name(app: &str) -> String {
    if app == "opencode" {
        return "OpenCode".into();
    }
    app.split(['-', '_'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_uppercase().chain(c).collect::<String>()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// How `session` ended, in a few words; `None` while it runs.
fn ended_label(session: &DaemonSession) -> Option<String> {
    match session.state {
        daemon::SessionState::Exited { code: Some(code), .. } => Some(format!("exit {code}")),
        daemon::SessionState::Exited { signal: Some(signal), .. } => {
            Some(format!("killed by signal {signal}"))
        }
        daemon::SessionState::Exited { .. } => Some("ended".to_string()),
        _ => None,
    }
}

impl Entity for SwarmSessions {
    type Event = SwarmSessionsEvent;
}

impl SingletonEntity for SwarmSessions {}

/// Has VoiceOver read `text` out (a no-op when no screen reader is running).
fn announce(text: String, ctx: &mut ModelContext<SwarmSessions>) {
    ctx.emit_a11y_content(AccessibilityContent::new_without_help(text, WarpA11yRole::UserAction));
}

#[cfg(test)]
mod tests {
    use super::{is_muted, is_quiet, may_notify, new_notification, runs_a_shell, SessionMark, SessionStatus, tells_when_quiet};
    use warp_terminal::local_tty::daemon;

    #[test]
    fn shells_are_told_from_commands() {
        let cmd = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert!(runs_a_shell(&[]));
        assert!(runs_a_shell(&cmd(&["/bin/zsh", "-c", "exec -a -zsh '/bin/zsh' -g --no-rcs"])));
        assert!(runs_a_shell(&cmd(&["/bin/bash", "-c", "exec -a bash '/opt/homebrew/bin/bash' --rcfile <(echo x)"])));
        assert!(runs_a_shell(&cmd(&["/opt/homebrew/bin/fish", "--no-config", "-c", "exec '/opt/homebrew/bin/fish' --login"])));
        assert!(runs_a_shell(&cmd(&["pwsh", "-NoLogo", "-NoExit", "-Command", "init"])));
        assert!(runs_a_shell(&cmd(&["-zsh"])));
        assert!(runs_a_shell(&cmd(&["/bin/bash", "-l"])));
        assert!(!runs_a_shell(&cmd(&["cargo", "build"])));
        assert!(!runs_a_shell(&cmd(&["/bin/sh", "-c", "make test"])));
        assert!(!runs_a_shell(&cmd(&["/bin/zsh", "-c", "exec npm run dev"])));
    }

    #[test]
    fn noisy_notifications_are_left_out() {
        let note = |title: &str, at_ms| daemon::Notification { title: title.into(), body: "{}".into(), at_ms };
        let mut st = daemon::ProgramStatus { notification: Some(note("Build", 1)), ..Default::default() };
        assert!(new_notification(None, &st).is_some());
        assert!(new_notification(Some(&st.clone()), &st).is_none(), "seen already");
        st.notification = Some(note("warp://cli-agent", 2));
        assert!(new_notification(None, &st).is_none(), "meant for a program");
        let mut last = 0;
        assert!(may_notify(&mut last, 100_000, false));
        assert!(!may_notify(&mut last, 130_000, false), "within a minute");
        assert!(may_notify(&mut last, 131_000, true), "needs the user");
        assert!(may_notify(&mut last, 200_000, false));
    }

    /// A running shell, open in the app.
    fn session() -> daemon::DaemonSession {
        serde_json::from_value(serde_json::json!({
            "id": "01", "name": null, "title": "", "cwd": null, "command": ["/bin/zsh"], "pid": 1, "foreground": null,
            "state": "Running", "created_ms": 0, "last_output_ms": 0, "last_input_ms": 0, "size": { "cols": 80, "rows": 24 },
            "clients": [{ "client_id": "1", "name": "swarm-app", "readonly": false }], "ui": {}, "buffer_start": 0,
            "buffer_end": 0, "alt_screen": false,
        }))
        .unwrap()
    }

    #[test]
    fn exited_shells_and_watchers_dont_count() {
        use daemon::{DaemonSession, SessionState};
        let ended = |command: &[&str], code, signal| DaemonSession {
            command: command.iter().map(|a| a.to_string()).collect(),
            state: SessionState::Exited { code, signal, at_ms: 1 },
            ..session()
        };
        assert!(super::is_exited_shell(&ended(&["/bin/zsh"], Some(0), None)));
        assert!(super::is_exited_shell(&ended(&["/bin/zsh"], Some(1), None)));
        assert!(!super::is_exited_shell(&ended(&["/bin/zsh"], None, Some(9))), "killed");
        assert!(!super::is_exited_shell(&ended(&["make"], Some(0), None)), "a command's result");
        assert!(!super::is_exited_shell(&session()), "running");

        let client = |name: &str| {
            let mut c = session().clients[0].clone();
            c.name = name.to_string();
            c
        };
        let mut s = session();
        assert!(daemon::is_open(&s));
        s.clients = vec![client(daemon::WATCH_CLIENT)];
        assert!(!daemon::is_open(&s), "a script watching its output");
        s.clients.push(client("swarm-app"));
        assert!(daemon::is_open(&s));
    }

    #[test]
    fn a_quiet_session_is_marked_in_its_metadata() {
        let mut s = session();
        assert!(!is_quiet(&s));
        s.ui.insert(daemon::META_QUIET.into(), "1".into());
        assert!(is_quiet(&s) && !is_muted(&s));
        assert!(tells_when_quiet(true, Some(daemon::StatusState::Blocked)));
        assert!(tells_when_quiet(false, Some(daemon::StatusState::Error)));
        assert!(!tells_when_quiet(false, Some(daemon::StatusState::Done)));
    }

    fn status(name: Option<&str>, cwd: Option<&str>) -> SessionStatus {
        SessionStatus {
            mark: SessionMark::Idle,
            elsewhere: false,
            host: None,
            command: None,
            shell: Some("zsh".to_string()),
            cwd: cwd.map(str::to_string),
            size: (80, 24),
            others: Vec::new(),
            unseen: false,
            name: name.map(str::to_string),
            last_activity_ms: 0,
            ended: None,
            program: None,
            muted: false,
            marked_unread: false,
            badge: None,
            segments: Vec::new(),
        }
    }

    #[test]
    fn program_status_wins_the_detail_line() {
        let mut s = status(None, Some("~/src/app"));
        s.command = Some("claude".to_string());
        s.program = Some("Needs you: Run npm install?".to_string());
        assert_eq!(s.detail(None), "Needs you: Run npm install?");
        s.muted = true;
        s.marked_unread = true;
        assert_eq!(s.detail(None), "Needs you: Run npm install? · marked unread · muted");
    }

    #[test]
    fn records_and_app_names_in_words() {
        use warp_terminal::local_tty::daemon::{StatusRecord, StatusState};
        let r = StatusRecord {
            id: String::new(),
            state: StatusState::Working,
            kind: None,
            progress: Some(40),
            app: None,
            title: None,
            msg: Some("Building".to_string()),
            updated_ms: 0,
        };
        assert_eq!(super::record_text(&r), "Working 40%: Building");
        assert_eq!(super::app_name("claude-code"), "Claude Code");
        assert_eq!(super::app_name("opencode"), "OpenCode");
    }

    #[test]
    fn allow_once_is_for_agents_whose_key_is_known() {
        use warp_terminal::local_tty::daemon::{BlockedKind, ProgramStatus, StatusRecord, StatusState};
        let key = |app: &str, kind| {
            let r = StatusRecord { id: String::new(), state: StatusState::Blocked, kind: Some(kind), progress: None, app: Some(app.into()), title: None, msg: None, updated_ms: 0 };
            super::allow_once_key(&ProgramStatus { records: vec![r], ..Default::default() })
        };
        assert_eq!(key("claude-code", BlockedKind::Permission), Some(&b"\r"[..]));
        assert_eq!(key("opencode", BlockedKind::Permission), Some(&b"\r"[..]));
        assert_eq!(key("codex", BlockedKind::Permission), None);
        assert_eq!(key("opencode", BlockedKind::Question), None);
        assert_eq!(key("pi", BlockedKind::Permission), None);
    }

    #[test]
    fn display_name_prefers_name_then_folder_then_shell() {
        assert_eq!(status(Some("logs"), Some("~/src/api")).display_name(), "logs");
        assert_eq!(status(None, Some("~/src/api")).display_name(), "api");
        assert_eq!(status(None, Some("~")).display_name(), "zsh");
        assert_eq!(status(Some(""), None).display_name(), "zsh");
    }

    #[test]
    fn detail_shows_command_ending_or_folder() {
        let mut s = status(None, Some("~/src/app"));
        assert_eq!(s.detail(None), "~/src/app");
        s.command = Some("cargo".to_string());
        assert_eq!(s.detail(None), "cargo");
        s.ended = Some("exit 101".to_string());
        assert_eq!(s.detail(Some("cargo build".to_string())), "cargo build · exit 101");
        assert_eq!(s.detail(None), "exit 101");
    }
}

/// The program's own new notification (OSC 9, 777, 99) worth passing on:
/// not one meant for another terminal (`warp://…`, which a daemon older
/// than this app may pass on), and none while the program reports its state
/// to Swarm, which already says when it needs the user or finished.
fn new_notification<'a>(old: Option<&daemon::ProgramStatus>, new: &'a daemon::ProgramStatus) -> Option<&'a daemon::Notification> {
    let n = new.notification.as_ref()?;
    if old.and_then(|o| o.notification.as_ref()).map(|o| o.at_ms) == Some(n.at_ms) {
        return None;
    }
    let reports_state = new.records.iter().any(|r| r.app.is_some());
    (!reports_state && !is_machine_message(&n.title)).then_some(n)
}

/// Whether a session that last notified at `*last` may notify now, and if
/// so, notes that it did. `urgent` (it needs the user) always may.
fn may_notify(last: &mut u64, now: u64, urgent: bool) -> bool {
    if !urgent && now.saturating_sub(*last) < NOTIFY_QUIET_MS {
        return false;
    }
    *last = now;
    true
}

/// A notification meant for a program, not a person: Claude Code's Warp
/// plugin, for one, sends its events as `warp://cli-agent` notifications.
fn is_machine_message(title: &str) -> bool {
    title.starts_with("warp://")
}

/// A shell that ended by itself (`exit`, Ctrl-D) rather than by a signal.
fn is_exited_shell(session: &DaemonSession) -> bool {
    matches!(session.state, daemon::SessionState::Exited { code: Some(_), .. }) && runs_a_shell(&session.command)
}

/// Whether a session's command is an interactive shell rather than a program
/// run in one: the login shell (no command), a shell given no `-c`, or the
/// `<shell> -c "exec … <shell> …"` the app starts terminals with.
fn runs_a_shell(command: &[String]) -> bool {
    const SHELLS: &[&str] = &["sh", "bash", "zsh", "fish", "dash", "ksh", "mksh", "tcsh", "csh", "nu", "pwsh", "elvish", "xonsh"];
    let is_shell = |word: &str| {
        let word = word.trim_matches(|c| c == '\'' || c == '"');
        let name = word.rsplit('/').next().unwrap_or(word).trim_start_matches('-');
        SHELLS.contains(&name)
    };
    let Some(program) = command.first() else { return true };
    if !is_shell(program) {
        return false;
    }
    if command.iter().any(|a| a == "-NoExit") {
        return true;
    }
    let Some(at) = command.iter().position(|a| a == "-c") else { return true };
    let Some(script) = command.get(at + 1).and_then(|s| s.strip_prefix("exec ")) else { return false };
    let mut words = script.split_whitespace();
    while let Some(word) = words.next() {
        match word {
            "-a" => {
                words.next();
            }
            _ => return is_shell(word),
        }
    }
    false
}

fn swarm_now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}
