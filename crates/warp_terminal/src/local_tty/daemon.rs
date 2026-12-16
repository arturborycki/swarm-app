//! swarm-term: shells owned by the `swarmd` daemon instead of this process.
//!
//! The daemon keeps each session's PTY and process alive after the app quits.
//! To the rest of Warp a daemon session looks like any other PTY: the spawner
//! returns one end of a socket pair as the "leader fd", and a bridge task moves
//! bytes between the other end and the daemon attachment. Resizes go through
//! [`PtyHandle::resize`], the child's exit is reported through
//! [`PtyHandle::process_termination_status`] plus a `SIGCHLD` to ourselves,
//! and [`PtyHandle::kill`] only detaches: closing a tab leaves the session
//! running. Set `SWARM_DAEMON=0` to spawn shells directly as upstream Warp does.
//!
//! A session lives on a host: `None` is the local daemon, `Some(alias)` a
//! remote one reached through `ssh <alias> swarmd bridge`. [`Daemons`] keeps
//! one connection per host for the spawner and the UI.

use std::collections::{BTreeMap, HashMap};
use std::os::fd::IntoRawFd;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use instant::Instant;
pub use swarm_client::swarm_proto::VERSION;
use swarm_client::swarm_proto::{AttachMode, CreateOpts, SessionInfo, Size};
use swarm_client::{Attachment, ForgedTimeFilter, ReplyFilter, Client, StreamEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use super::shell::ShellStarter;
use super::spawner::PtyHandle;
use super::unix::{build_host_shell_command, PtySpawnResult};
use super::PtyOptions;
use crate::event::ObservedExitStatus;
use crate::SizeInfo;

/// After replayed output, terminal answers to replayed queries are dropped
/// for this long (they would otherwise be typed into the live shell).
const REPLAY_RESPONSE_GUARD: Duration = Duration::from_millis(250);

/// UI metadata keys this app stores on daemon sessions.
pub const META_CREATED_BY: &str = "created_by";
pub const META_SESSION_ID: &str = "warp.session_id";
pub const META_SHELL: &str = "warp.shell";
pub const META_AUTO_ATTACH: &str = "auto_attach";
pub const META_TAB_ORDER: &str = "tab_order";
/// The tab group a session's tab is in: its name, or `#<id>` for an unnamed one.
pub const META_GROUP: &str = "group";
/// "1" when the user muted the session: its program's news sends no
/// notification and doesn't count in the Dock badge.
pub const META_MUTED: &str = "muted";
/// "1" for a session that only notifies when its program needs the user or fails
/// (`quiet` in `swarm.agent.start`): whoever started it follows the rest.
pub const META_QUIET: &str = "quiet";
/// A command to run again when the session is recreated after a reboot.
pub const META_RESTART: &str = swarm_client::swarm_proto::META_RESTART;
/// Set by `swarmctl up` (layouts): the layout's name, the session's tab and
/// pane in it, how the pane is split ("right" or "down"), and, until a
/// window has opened them, the `swarmctl up` run that started them.
pub const META_LAYOUT: &str = "layout";
pub const META_LAYOUT_TAB: &str = "layout.tab";
pub const META_LAYOUT_PANE: &str = "layout.pane";
pub const META_LAYOUT_SPLIT: &str = "layout.split";
pub const META_LAYOUT_RUN: &str = "layout.run";
pub const META_LAYOUT_OPEN: &str = "layout.open";

/// Warp session ids of shells this app re-attached to. Their shell setup
/// already ran, so a replayed `InitShell` hook must not run it again.
static REATTACHED: std::sync::LazyLock<Mutex<std::collections::HashSet<u64>>> =
    std::sync::LazyLock::new(Default::default);

pub fn mark_reattached(warp_session_id: u64) {
    REATTACHED.lock().unwrap().insert(warp_session_id);
}

/// The Warp session id of the tab showing each daemon session that has no id
/// of its own, by daemon session id (see [`REATTACH_UNMANAGED_ID_ENV`]).
static UNMANAGED: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);

/// The Warp session id `session` is shown under: its shell's, or the one its tab
/// here gave it if Warp's integration isn't set up in it.
pub fn warp_session_id(session: &SessionInfo) -> Option<u64> {
    let own = session.ui.get(META_SESSION_ID).and_then(|v| v.parse().ok());
    own.or_else(|| UNMANAGED.lock().unwrap().get(&session.id).copied())
}

/// Where each daemon-backed Warp session lives (true: a remote host). Warp
/// otherwise guesses from the shell's hostname, which changes as a Mac moves
/// between networks, so long-lived local sessions would turn "remote".
static SESSION_IS_REMOTE: LazyLock<Mutex<HashMap<u64, bool>>> = LazyLock::new(Default::default);

pub fn set_session_locality(warp_session_id: u64, is_remote: bool) {
    SESSION_IS_REMOTE.lock().unwrap().insert(warp_session_id, is_remote);
}

/// `Some(true)` if the session is on a remote host, `Some(false)` if on this
/// Mac's daemon, `None` if it isn't a daemon session this app knows.
pub fn session_is_remote(warp_session_id: u64) -> Option<bool> {
    SESSION_IS_REMOTE.lock().unwrap().get(&warp_session_id).copied()
}


pub fn is_reattached(warp_session_id: u64) -> bool {
    REATTACHED.lock().unwrap().contains(&warp_session_id)
}

/// Daemon connections shared by the spawner and the UI.
pub struct Daemons {
    rt: tokio::runtime::Runtime,
    clients: tokio::sync::Mutex<HashMap<Option<String>, Client>>,
    /// Held while connecting to a host (the key), so tabs opening together
    /// share one connection, and only tabs for that host wait.
    connecting: Mutex<HashMap<Option<String>, Arc<tokio::sync::Mutex<()>>>>,
}

static DAEMONS: LazyLock<Option<Daemons>> = LazyLock::new(|| {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("swarm-daemon")
        .enable_all()
        .build();
    match rt {
        Ok(rt) => Some(Daemons { rt, clients: Default::default(), connecting: Default::default() }),
        Err(e) => {
            log::warn!("swarm: can't start the daemon client runtime: {e}");
            None
        }
    }
});

/// How this app appears in a session's client list: "Swarm on <this host>".
pub fn client_name() -> String {
    let host = gethostname::gethostname().to_string_lossy().into_owned();
    let host = host.strip_suffix(".local").unwrap_or(&host).to_string();
    format!("Swarm on {host}")
}

async fn connect(host: Option<&str>) -> Result<Client> {
    match host {
        None => Client::connect_local(&client_name()).await.context("connect to swarmd"),
        Some(h) => Client::connect_ssh(h, &client_name()).await.with_context(|| format!("connect to swarmd on {h}")),
    }
}

/// Whether daemon version `theirs` is older than `ours` (`0.1.9` < `0.1.13`).
/// Only an older daemon is replaced: a newer one (installed by a newer copy
/// of the app on another Mac, or by hand) stays, so two Macs on different
/// builds don't take turns restarting a shared host's daemon.
fn is_older(theirs: &str, ours: &str) -> bool {
    let parse = |v: &str| -> Vec<u64> {
        v.split(['-', '+']).next().unwrap_or("").split('.').map(|n| n.parse().unwrap_or(0)).collect()
    };
    parse(theirs) < parse(ours)
}

/// Hosts (`None`: this Mac) whose daemon this app has tried to bring up to
/// its own build; tried once per run, so a failed update doesn't loop.
static UPGRADE_TRIED: LazyLock<Mutex<std::collections::HashSet<Option<String>>>> = LazyLock::new(Default::default);

/// Replaces `host`'s daemon, which runs an older build than this app, with
/// this app's: on a remote host the binaries are copied over first, then the
/// daemon is restarted in place. Sessions keep running (their shims are
/// untouched and re-adopted). If that can't be done, `old` stays in use.
async fn upgrade_daemon(host: Option<&str>, old: Client) -> Result<Client> {
    let place = host.unwrap_or("this Mac");
    log::info!("swarm: {place} runs swarmd {}, this app has {VERSION}; updating it", old.daemon().version);
    if let Some(h) = host
        && let Err(e) = update_remote_binaries(h).await
    {
        log::warn!("swarm: not updating swarmd on {h}: {e:#}");
        return Ok(old);
    }
    if let Err(e) = old.shutdown_daemon().await {
        log::warn!("swarm: couldn't stop swarmd on {place}: {e:#}");
        return Ok(old);
    }
    drop(old);
    let mut last = Err(anyhow::anyhow!("the daemon didn't come back"));
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        match connect(host).await {
            Ok(c) if c.daemon().version == VERSION => {
                log::info!("swarm: {place} now runs swarmd {VERSION}");
                return Ok(c);
            }
            // The old daemon may still answer for a moment while it stops.
            Ok(c) => last = Ok(c),
            Err(e) if last.is_err() => last = Err(e),
            Err(_) => {}
        }
    }
    if let Ok(c) = &last {
        log::warn!("swarm: {place} still runs swarmd {}", c.daemon().version);
    }
    last
}

/// Copies this app's `swarmd` to `host` if the one there is the copy this app
/// installed and the app has the current build for `host`'s platform.
async fn update_remote_binaries(host: &str) -> Result<()> {
    let ours = ssh(host, &format!(r#"[ -x "$HOME/{REMOTE_BIN_DIR}/swarmd" ]"#)).await?;
    if !ours.status.success() {
        bail!("its swarmd wasn't installed by Swarm");
    }
    let uname = ssh(host, "uname -sm").await?;
    let platform = platform_from_uname(&String::from_utf8_lossy(&uname.stdout));
    let dir = bundled_swarmd_dir(&platform).with_context(|| format!("this app has no swarmd for {platform}"))?;
    let bundled = std::fs::read(dir.join("swarmd")).context("read the bundled swarmd")?;
    if !bundled.windows(VERSION.len()).any(|w| w == VERSION.as_bytes()) {
        bail!("this app's swarmd for {platform} is from another build than the app");
    }
    install_swarmd(host).await
}

/// The shared connections, if daemon sessions are on.
pub fn daemons() -> Option<&'static Daemons> {
    if enabled() {
        DAEMONS.as_ref()
    } else {
        None
    }
}

impl Daemons {
    /// The connection to `host`'s daemon (`None`: local), reconnecting, and
    /// starting the local daemon, as needed.
    pub async fn client(&self, host: Option<&str>) -> Result<Client> {
        let key = host.map(str::to_string);
        // One connect at a time per host, and none of them holds up the
        // others: a host that doesn't answer mustn't stall a local tab.
        let gate = self.connecting.lock().unwrap().entry(key.clone()).or_default().clone();
        let _connecting = gate.lock().await;
        let cached = self.clients.lock().await.get(&key).cloned();
        if let Some(c) = cached {
            if tokio::time::timeout(Duration::from_secs(5), c.ping()).await.is_ok_and(|r| r.is_ok()) {
                return Ok(c);
            }
            self.clients.lock().await.remove(&key);
        }
        let mut c = connect(host).await?;
        if is_older(&c.daemon().version, VERSION) && UPGRADE_TRIED.lock().unwrap().insert(key.clone()) {
            c = upgrade_daemon(host, c).await?;
        }
        self.clients.lock().await.insert(key, c.clone());
        Ok(c)
    }

    /// Hosts with an open connection (always including the local daemon).
    async fn connected_hosts(&self) -> Vec<Option<String>> {
        let mut hosts: Vec<_> = self.clients.lock().await.keys().cloned().collect();
        if !hosts.contains(&None) {
            hosts.push(None);
        }
        hosts
    }

    pub fn block_on<F: std::future::Future>(&self, f: F) -> F::Output {
        self.rt.block_on(f)
    }

    /// Pings every remote daemon and drops the connections that don't answer
    /// quickly, so their tabs reconnect now instead of when ssh notices (half
    /// a minute later). Tabs already retrying try again at once. For after
    /// sleep or a network change, when links are often dead but look open.
    pub fn check_links(&'static self) {
        log::info!("swarm: checking remote links");
        LINKS_CHANGED.notify_waiters();
        self.rt.spawn(async move {
            let remotes: Vec<(String, Client)> = self
                .clients
                .lock()
                .await
                .iter()
                .filter_map(|(host, c)| Some((host.clone()?, c.clone())))
                .collect();
            for (host, client) in remotes {
                tokio::spawn(async move {
                    let alive = tokio::time::timeout(LINK_CHECK_TIMEOUT, client.ping()).await.is_ok_and(|r| r.is_ok());
                    if !alive {
                        log::info!("swarm: link to {host} is dead; reconnecting");
                        client.close();
                    }
                });
            }
        });
    }

    /// Runs `f` on the daemon runtime and returns a receiver for its result,
    /// so UI code can await it without a tokio context.
    pub fn run<T: Send + 'static>(
        &'static self,
        f: impl std::future::Future<Output = T> + Send + 'static,
    ) -> async_channel::Receiver<T> {
        let (tx, rx) = async_channel::bounded(1);
        self.rt.spawn(async move {
            let _ = tx.send(f.await).await;
        });
        rx
    }
}

/// Set in a new tab's env vars to re-attach it to a running daemon session
/// instead of starting a shell; never reaches the shell's environment.
pub const REATTACH_SESSION_ENV: &str = "SWARM_REATTACH_SESSION_ID";
/// Set in a new tab's env vars for a throwaway terminal (e.g. a window's
/// placeholder tab, replaced right away): a plain local shell, no daemon
/// session that would outlive it.
pub const NO_DAEMON_ENV: &str = "SWARM_NO_DAEMON_SESSION";
/// The re-attached shell's Warp session id, which the model must register.
pub const REATTACH_WARP_ID_ENV: &str = "SWARM_REATTACH_WARP_SESSION_ID";
/// Set on a session without Warp shell integration that is an idle shell of
/// this type (`zsh`, `bash`, `fish`): Warp's setup script is typed into it.
pub const REATTACH_WARPIFY_SHELL_ENV: &str = "SWARM_REATTACH_WARPIFY_SHELL";
/// Set on a session that gets no Warp shell integration (a program is running in
/// it, or it's only watched): the Warp session id the tab shows it under.
pub const REATTACH_UNMANAGED_ID_ENV: &str = "SWARM_REATTACH_UNMANAGED_ID";
/// The ssh host alias of a remote session; absent for the local daemon.
pub const REATTACH_HOST_ENV: &str = "SWARM_REATTACH_HOST";
/// Set to watch the session without typing into or resizing it.
pub const REATTACH_READONLY_ENV: &str = "SWARM_REATTACH_READONLY";

/// What a tab re-attaching to a daemon session needs to do.
#[derive(Debug, Clone)]
pub struct ReattachRequest {
    /// The shell's existing Warp session id, if it already has Warp's integration.
    pub warp_session_id: Option<u64>,
    /// Set up Warp's integration in this idle shell.
    pub warpify_shell: Option<String>,
    /// The session's host; `None` for this Mac's daemon.
    pub host: Option<String>,
}

/// The re-attach request carried by a new tab's env vars, if any. A known Warp
/// session id is recorded so the replayed `InitShell` hook doesn't re-run setup.
pub fn reattach_request(env: &std::collections::HashMap<std::ffi::OsString, std::ffi::OsString>) -> Option<ReattachRequest> {
    let get = |key: &str| env.get(std::ffi::OsStr::new(key)).and_then(|v| v.to_str()).map(str::to_string);
    get(REATTACH_SESSION_ENV)?;
    let warp_session_id = get(REATTACH_WARP_ID_ENV).and_then(|v| v.parse().ok());
    if let Some(id) = warp_session_id {
        mark_reattached(id);
    }
    Some(ReattachRequest {
        warp_session_id,
        warpify_shell: get(REATTACH_WARPIFY_SHELL_ENV),
        host: get(REATTACH_HOST_ENV),
    })
}

/// `env` without the re-attach keys (for shell recovery, which must start fresh).
pub fn without_reattach_keys(
    env: &std::collections::HashMap<std::ffi::OsString, std::ffi::OsString>,
) -> std::collections::HashMap<std::ffi::OsString, std::ffi::OsString> {
    let mut env = env.clone();
    env.remove(std::ffi::OsStr::new(REATTACH_SESSION_ENV));
    env.remove(std::ffi::OsStr::new(REATTACH_WARP_ID_ENV));
    env.remove(std::ffi::OsStr::new(REATTACH_WARPIFY_SHELL_ENV));
    env.remove(std::ffi::OsStr::new(REATTACH_UNMANAGED_ID_ENV));
    env.remove(std::ffi::OsStr::new(REATTACH_HOST_ENV));
    env
}

/// The shell hooks that put a fresh terminal model into "`command` is running",
/// sent ahead of the output of a session without Warp's integration. Such a
/// session sends none itself, and until they come the model takes all output
/// for a starting shell's and keeps it hidden. They are what a shell with the
/// integration sends from its start to the moment a command runs.
pub fn running_program_hooks(warp_session_id: u64, shell: &str, command: &str, cwd: &str, home: &str, host: Option<&str>) -> Vec<u8> {
    // What the prompt shows for a remote session: as much as its ssh destination says.
    let (user, hostname) = host.map_or(("", ""), |h| h.rsplit_once('@').unwrap_or(("", h)));
    use serde_json::json;
    let id = warp_session_id;
    let block = |n: u8| format!("precmd-{id}-{n}");
    let finished = |n: u8| json!({ "hook": "CommandFinished", "value": { "exit_code": 0, "next_block_id": block(n), "session_id": id } });
    let precmd = |n: u8| {
        json!({ "hook": "Precmd", "value": {
            "exit_code": 0, "next_block_id": block(n), "pwd": cwd, "ps1": "", "honor_ps1": false, "session_id": id,
        } })
    };
    let dcs = |hook: &serde_json::Value| format!("\x1bP$d{}\x1b\\", hex::encode(hook.to_string()));
    let ready = [
        json!({ "hook": "InitShell", "value": { "session_id": id, "shell": shell, "user": user, "hostname": hostname } }),
        finished(0),
        precmd(0),
        // What isn't known is empty; the hook isn't accepted without these fields.
        json!({ "hook": "Bootstrapped", "value": {
            "session_id": id, "shell": shell, "home_dir": home, "histfile": "", "path": "", "aliases": "", "abbreviations": "",
            "function_names": "", "env_var_names": "", "builtins": "", "keywords": "", "shell_version": "",
        } }),
        finished(1),
        precmd(1),
    ];
    let run = json!({ "hook": "Preexec", "value": { "command": command, "session_id": id } });
    // The shell echoes the command line before it runs it.
    [ready.iter().map(dcs).collect(), command.to_string(), dcs(&run)].concat().into_bytes()
}

/// [`running_program_hooks`] for `session`, as far as the daemon knows what runs in it.
fn unmanaged_hooks(warp_session_id: u64, session: &SessionInfo, host: Option<&str>) -> Vec<u8> {
    let argv0 = session.command.first().map(|p| p.rsplit('/').next().unwrap_or(p).trim_start_matches('-'));
    let shell = argv0.filter(|p| matches!(*p, "zsh" | "bash" | "fish"));
    let command = match (&session.foreground, shell) {
        (Some(program), _) => session.ui.get(META_RESTART).unwrap_or(program).clone(),
        (None, Some(shell)) => shell.to_string(),
        (None, None) => session.command.join(" "),
    };
    let home = if host.is_some() { String::new() } else { std::env::var("HOME").unwrap_or_default() };
    running_program_hooks(warp_session_id, shell.unwrap_or("zsh"), &clean_text(&command), session.cwd.as_deref().unwrap_or(""), &home, host)
}

pub use swarm_client::swarm_proto::SessionInfo as DaemonSession;
pub use swarm_client::swarm_proto::SessionState;

/// The client name swarmctl's output triggers watch sessions with: not a person
/// attached elsewhere.
pub const WATCH_CLIENT: &str = "swarm-watch";

/// Whether someone has `session` open: this app, another one, or `swarmctl attach`.
pub fn is_open(session: &DaemonSession) -> bool {
    session.clients.iter().any(|c| c.name != WATCH_CLIENT)
}

/// Calls `on_change` with `host`'s full session list, now and after every
/// change, reconnecting as needed. Stops once `on_change` returns `false`.
pub fn watch_sessions(host: Option<String>, on_change: impl Fn(Vec<DaemonSession>) -> bool + Send + Sync + 'static) {
    let Some(daemons) = daemons() else { return };
    daemons.rt.spawn(async move {
        loop {
            match watch_once(daemons, host.as_deref(), &on_change).await {
                Ok(false) => return,
                Ok(true) => {}
                Err(e) => log::debug!("swarm: session watch ({host:?}): {e:#}"),
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
}

/// One connection's worth of watching. `Ok(false)`: the consumer is gone.
async fn watch_once(
    daemons: &Daemons,
    host: Option<&str>,
    on_change: &impl Fn(Vec<DaemonSession>) -> bool,
) -> Result<bool> {
    let client = daemons.client(host).await?;
    let mut events = client.subscribe().await?;
    loop {
        if !on_change(client.list().await?) {
            return Ok(false);
        }
        // Wake on the next event, or every few seconds so a dead daemon is
        // noticed (the next `list` fails and we reconnect).
        if let Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) =
            tokio::time::timeout(Duration::from_secs(5), events.recv()).await
        {
            return Ok(true);
        }
        // Coalesce bursts (several sessions producing output) into one refresh.
        tokio::time::sleep(Duration::from_millis(150)).await;
        while events.try_recv().is_ok() {}
    }
}

pub use swarm_client::swarm_proto::{
    check_restart_command, clean_text, is_unsafe_char, BlockedKind, Notification, ProgramStatus, SearchHit, SessionHits, StatusRecord, StatusState,
};

/// Calls `on_change` with what the programs in `host`'s sessions report about
/// themselves (OSC 7501 status, notifications, bells), now and after every
/// change, reconnecting as needed. Only daemons of this app's own build are
/// asked: an older one drops the connection on the request, and the app
/// brings daemons up to its build as it connects anyway. Stops once
/// `on_change` returns `false`.
pub fn watch_status(
    host: Option<String>,
    on_change: impl Fn(Vec<(String, ProgramStatus)>) -> bool + Send + Sync + 'static,
) {
    let Some(daemons) = daemons() else { return };
    daemons.rt.spawn(async move {
        loop {
            let wait = match watch_status_once(daemons, host.as_deref(), &on_change).await {
                Ok(Some(false)) => return,
                Ok(Some(true)) => Duration::from_secs(2),
                // Another build: look again soon; the app updates the daemon
                // as it connects, and that check is only a version compare.
                Ok(None) => Duration::from_secs(5),
                Err(e) => {
                    log::debug!("swarm: status watch ({host:?}): {e:#}");
                    Duration::from_secs(2)
                }
            };
            tokio::time::sleep(wait).await;
        }
    });
}

/// One connection's worth. `Ok(None)`: the daemon is an older build.
async fn watch_status_once(
    daemons: &Daemons,
    host: Option<&str>,
    on_change: &impl Fn(Vec<(String, ProgramStatus)>) -> bool,
) -> Result<Option<bool>> {
    let client = daemons.client(host).await?;
    if is_older(&client.daemon().version, VERSION) {
        return Ok(None);
    }
    let mut changes = client.subscribe_status().await?;
    loop {
        if !on_change(client.status().await?) {
            return Ok(Some(false));
        }
        if let Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) =
            tokio::time::timeout(Duration::from_secs(5), changes.recv()).await
        {
            return Ok(Some(true));
        }
        // Coalesce bursts (a progress bar) into one refresh.
        tokio::time::sleep(Duration::from_millis(100)).await;
        while changes.try_recv().is_ok() {}
    }
}

pub use swarm_client::swarm_proto::{AppMsg, AppMsgKind};

/// This app process's id on the daemons' app bus: scripts the app runs get it
/// as `SWARM_APP_ID`, so what they ask of the app comes back to this one.
pub fn app_id() -> &'static str {
    static ID: LazyLock<String> = LazyLock::new(|| format!("swarm-app-{}", std::process::id()));
    &ID
}

/// Calls `on_action` with each action scripts ask of this app (`swarm.app.perform`,
/// `swarm.split`) through `host`'s daemon, reconnecting as needed. Actions meant
/// for another app instance are left out. Stops once `on_action` returns `false`.
pub fn watch_app_actions(host: Option<String>, on_action: impl Fn(AppMsg) -> bool + Send + Sync + 'static) {
    let Some(daemons) = daemons() else { return };
    daemons.rt.spawn(async move {
        loop {
            let wait = match watch_app_once(daemons, host.as_deref(), &on_action).await {
                Ok(Some(false)) => return,
                Ok(Some(true)) => Duration::from_secs(2),
                Ok(None) => Duration::from_secs(5),
                Err(e) => {
                    log::debug!("swarm: app actions ({host:?}): {e:#}");
                    Duration::from_secs(2)
                }
            };
            tokio::time::sleep(wait).await;
        }
    });
}

/// One connection's worth. `Ok(None)`: the daemon is an older build, without the app bus.
async fn watch_app_once(daemons: &Daemons, host: Option<&str>, on_action: &impl Fn(AppMsg) -> bool) -> Result<Option<bool>> {
    let client = daemons.client(host).await?;
    if is_older(&client.daemon().version, VERSION) {
        return Ok(None);
    }
    let mut actions = client.subscribe_app(true, false).await?;
    // Scripts that draw in the app (`swarm.panel`) send it what they have.
    let started = AppMsg { kind: AppMsgKind::Event, name: "started".into(), session: None, app: Some(app_id().to_string()), args: "{}".into() };
    let _ = client.send_app(started).await;
    loop {
        match tokio::time::timeout(Duration::from_secs(5), actions.recv()).await {
            Ok(Ok(msg)) => {
                if msg.kind != AppMsgKind::Action || msg.app.as_deref().is_some_and(|a| a != app_id()) {
                    continue;
                }
                if !on_action(msg) {
                    return Ok(Some(false));
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(n))) => {
                log::warn!("swarm: dropped {n} app actions from scripts");
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return Ok(Some(true)),
            // A dead connection only shows when it's used.
            Err(_) => client.ping().await?,
        }
    }
}

/// Tells scripts listening on `host`'s daemon that `name` happened in the app
/// (`focus`, `keymap`), about `session` if any, in the background.
pub fn send_app_event(host: Option<String>, name: &str, session: Option<String>, fields: serde_json::Value) {
    let Some(daemons) = daemons() else { return };
    let msg = AppMsg {
        kind: AppMsgKind::Event,
        name: name.to_string(),
        session,
        app: Some(app_id().to_string()),
        args: fields.to_string(),
    };
    daemons.rt.spawn(async move {
        let result = async {
            let client = daemons.client(host.as_deref()).await?;
            if is_older(&client.daemon().version, VERSION) {
                return Ok(0);
            }
            client.send_app(msg).await
        };
        if let Err(e) = result.await {
            log::debug!("swarm: app event for {host:?}: {e:#}");
        }
    });
}

/// The user has seen daemon session `id` on `host`: its `done` and `error`
/// reports and last notification are dropped, in the background.
pub fn clear_status(host: Option<String>, id: String) {
    let Some(daemons) = daemons() else { return };
    daemons.rt.spawn(async move {
        let result = async {
            let client = daemons.client(host.as_deref()).await?;
            if is_older(&client.daemon().version, VERSION) {
                return Ok(());
            }
            client.clear_status(&id).await
        };
        if let Err(e) = result.await {
            log::debug!("swarm: clearing status of {id}: {e:#}");
        }
    });
}

/// Marks the daemon sessions behind these Warp session ids as not reopening
/// (`auto_attach=false`), in the background: the user closed their tabs.
pub fn forget_sessions(warp_session_ids: Vec<u64>) {
    let mut ui = BTreeMap::new();
    ui.insert(META_AUTO_ATTACH.to_string(), "false".to_string());
    update_sessions(warp_session_ids, swarm_client::swarm_proto::MetaUpdate { name: None, ui });
}

/// Names (or, with `None`, un-names) the daemon sessions behind these Warp
/// session ids, in the background: the user renamed their tab.
pub fn name_sessions(warp_session_ids: Vec<u64>, name: Option<String>) {
    let update = swarm_client::swarm_proto::MetaUpdate { name: Some(name), ui: BTreeMap::new() };
    update_sessions(warp_session_ids, update);
}

/// Puts the daemon sessions behind these Warp session ids in the tab group
/// `group` (empty: in none), in the background, so reattaching regroups them.
pub fn group_sessions(warp_session_ids: Vec<u64>, group: String) {
    let mut ui = BTreeMap::new();
    ui.insert(META_GROUP.to_string(), group);
    update_sessions(warp_session_ids, swarm_client::swarm_proto::MetaUpdate { name: None, ui });
}

/// Mutes (or unmutes) the daemon sessions behind these Warp session ids, in
/// the background. Kept by the daemon, so every window and the next launch
/// see it.
pub fn mute_sessions(warp_session_ids: Vec<u64>, muted: bool) {
    let mut ui = BTreeMap::new();
    // An empty value removes the key.
    ui.insert(META_MUTED.to_string(), if muted { "1".to_string() } else { String::new() });
    update_sessions(warp_session_ids, swarm_client::swarm_proto::MetaUpdate { name: None, ui });
}

/// Types `data` into daemon session `id` on `host`, in the background.
pub fn write_to_session(host: Option<String>, id: String, data: Vec<u8>) {
    let Some(daemons) = daemons() else { return };
    daemons.rt.spawn(async move {
        let result = async { daemons.client(host.as_deref()).await?.write(&id, data).await }.await;
        if let Err(e) = result {
            log::warn!("swarm: couldn't type into session {id} on {host:?}: {e:#}");
        }
    });
}

/// Sets UI metadata keys (an empty value removes one) on daemon session
/// `id` on `host`, in the background.
pub fn set_session_meta(host: Option<String>, id: String, ui: BTreeMap<String, String>) {
    let Some(daemons) = daemons() else { return };
    daemons.rt.spawn(async move {
        let result = async {
            let client = daemons.client(host.as_deref()).await?;
            client.set_meta(&id, swarm_client::swarm_proto::MetaUpdate { name: None, ui }).await
        }
        .await;
        if let Err(e) = result {
            log::warn!("swarm: couldn't update session {id} on {host:?}: {e:#}");
        }
    });
}

fn update_sessions(warp_session_ids: Vec<u64>, update: swarm_client::swarm_proto::MetaUpdate) {
    let Some(daemons) = daemons() else { return };
    if warp_session_ids.is_empty() {
        return;
    }
    daemons.rt.spawn(async move {
        for host in daemons.connected_hosts().await {
            let result = async {
                let client = daemons.client(host.as_deref()).await?;
                for session in client.list().await? {
                    let id = warp_session_id(&session);
                    if id.is_some_and(|id| warp_session_ids.contains(&id)) {
                        client.set_meta(&session.id, update.clone()).await?;
                    }
                }
                anyhow::Ok(())
            }
            .await;
            if let Err(e) = result {
                log::warn!("swarm: couldn't update sessions on {host:?}: {e:#}");
            }
        }
    });
}

/// Running sessions marked to reopen (`auto_attach=true`) that no client is
/// attached to, in tab order. Starts the daemon if needed; empty if
/// the daemon is unavailable.
pub fn reattachable_sessions() -> Vec<DaemonSession> {
    let Some(daemons) = daemons() else { return Vec::new() };
    let sessions = daemons.block_on(async { daemons.client(None).await?.list().await });
    let mut sessions = match sessions {
        Ok(s) => s,
        Err(e) => {
            log::warn!("swarm: can't list daemon sessions: {e:#}");
            return Vec::new();
        }
    };
    sessions.retain(|s| {
        s.is_running() && !is_open(s) && s.ui.get(META_AUTO_ATTACH).map(String::as_str) == Some("true")
    });
    sessions.sort_by_key(|s| (s.ui.get(META_TAB_ORDER).and_then(|v| v.parse::<u64>().ok()).unwrap_or(u64::MAX), s.created_ms));
    sessions
}

pub fn enabled() -> bool {
    std::env::var("SWARM_DAEMON").map(|v| v != "0").unwrap_or(true)
}

pub struct DaemonSpawner {
    daemons: &'static Daemons,
}

enum Ctl {
    Resize(Size),
    Detach,
}

impl DaemonSpawner {
    pub fn new() -> Result<Self> {
        let daemons = daemons().context("daemon sessions are off")?;
        Ok(DaemonSpawner { daemons })
    }

    /// Creates a daemon session running the shell described by `options`.
    pub fn spawn(&self, options: PtyOptions) -> Result<(PtySpawnResult, Box<dyn PtyHandle>)> {
        let PtyOptions {
            size,
            window_id,
            shell_starter,
            start_dir,
            mut env_vars,
            enable_ssh_wrapper,
            reuse_ssh_control_master,
            shell_debug_mode,
            honor_ps1,
            node_version_chip_enabled,
            close_fds: _,
        } = options;
        let reattach = env_vars.remove(std::ffi::OsStr::new(REATTACH_SESSION_ENV));
        let warp_id = env_vars.remove(std::ffi::OsStr::new(REATTACH_WARP_ID_ENV));
        let warpify = env_vars.remove(std::ffi::OsStr::new(REATTACH_WARPIFY_SHELL_ENV));
        let unmanaged_id = env_vars
            .remove(std::ffi::OsStr::new(REATTACH_UNMANAGED_ID_ENV))
            .and_then(|v| v.to_str()?.parse::<u64>().ok());
        let host = env_vars.remove(std::ffi::OsStr::new(REATTACH_HOST_ENV)).map(|h| h.to_string_lossy().into_owned());
        let readonly = env_vars.remove(std::ffi::OsStr::new(REATTACH_READONLY_ENV)).is_some();
        if let Some(id) = reattach {
            let id = id.to_string_lossy().into_owned();
            let (client, info, att) = self.daemons.block_on(async {
                let client = self.daemons.client(host.as_deref()).await?;
                let att = client.attach(&id, AttachMode::Full, Some(to_size(&size)), readonly).await?;
                // Watching changes nothing about the session.
                if readonly {
                    return anyhow::Ok((client, att.info.clone(), att));
                }
                // Open as a tab again: reopen it at the next launch too.
                let mut ui = BTreeMap::new();
                ui.insert(META_AUTO_ATTACH.to_string(), "true".to_string());
                // A shell being set up for Warp now has a Warp session id; later
                // re-attaches take the normal path.
                if let (Some(shell), Some(warp_id)) = (&warpify, &warp_id) {
                    ui.insert(META_SESSION_ID.to_string(), warp_id.to_string_lossy().into_owned());
                    ui.insert(META_SHELL.to_string(), shell.to_string_lossy().into_owned());
                    ui.insert(META_CREATED_BY.to_string(), "warp".to_string());
                }
                let update = swarm_client::swarm_proto::MetaUpdate { name: None, ui };
                let info = client.set_meta(&id, update).await.unwrap_or_else(|_| att.info.clone());
                anyhow::Ok((client, info, att))
            })?;
            log::info!("swarm: re-attached to daemon session {id} on {host:?} (pid {}, read-only: {readonly})", info.pid);
            // A watching tab isn't the session's own: another may have it open.
            if let Some(id) = unmanaged_id.filter(|_| !readonly) {
                UNMANAGED.lock().unwrap().insert(info.id.clone(), id);
            }
            let hooks = unmanaged_id.map(|id| unmanaged_hooks(id, &info, host.as_deref())).unwrap_or_default();
            return self.bridge(host, client, info, att, hooks, true);
        }

        let session_id = shell_starter.session_id();
        set_session_locality(session_id.as_u64(), false);
        let shell_type = shell_starter.shell_type();
        let ShellStarter::Direct(starter) = shell_starter else {
            bail!("only direct shells run in the daemon");
        };

        // Build exactly the command upstream Warp would spawn, then hand its
        // program, args, env and cwd to the daemon.
        let command = build_host_shell_command(
            starter,
            window_id,
            env_vars,
            start_dir,
            enable_ssh_wrapper,
            reuse_ssh_control_master,
            shell_debug_mode,
            honor_ps1,
            node_version_chip_enabled,
        );
        let mut argv = vec![command.get_program().to_string_lossy().into_owned()];
        argv.extend(command.get_args().map(|a| a.to_string_lossy().into_owned()));
        let env = command
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned())))
            .collect();
        let cwd = command.get_current_dir().map(|d| d.display().to_string());

        let mut ui = BTreeMap::new();
        ui.insert(META_CREATED_BY.to_string(), "warp".to_string());
        ui.insert(META_SESSION_ID.to_string(), session_id.as_u64().to_string());
        ui.insert(META_SHELL.to_string(), format!("{shell_type:?}"));
        ui.insert(META_AUTO_ATTACH.to_string(), "true".to_string());
        let opts = CreateOpts { command: argv, cwd, env, size: to_size(&size), name: None, ui };

        let (client, info, att) = self.daemons.block_on(async {
            let client = self.daemons.client(None).await?;
            let info = client.create(opts).await.context("create session")?;
            let att = client.attach(&info.id, AttachMode::Full, Some(to_size(&size)), false).await?;
            anyhow::Ok((client, info, att))
        })?;
        log::info!("swarm: created daemon session {} (pid {})", info.id, info.pid);
        self.bridge(None, client, info, att, Vec::new(), false)
    }

    fn bridge(
        &self,
        host: Option<String>,
        client: Client,
        info: SessionInfo,
        att: Attachment,
        first: Vec<u8>,
        guard_replay: bool,
    ) -> Result<(PtySpawnResult, Box<dyn PtyHandle>)> {
        let (ours, theirs) = StdUnixStream::pair()?;
        ours.set_nonblocking(true)?;
        let status = Arc::new(Mutex::new(None));
        let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
        // A remote shell's pid means nothing here and could name an unrelated
        // local process; report launchd's, which nothing here can signal.
        let pid = if host.is_some() { 1 } else { info.pid };
        self.daemons.rt.spawn(run_bridge(self.daemons, host, client, att, ours, first, ctl_rx, status.clone(), guard_replay));
        let handle = DaemonPtyHandle { pid, status, ctl: ctl_tx };
        Ok((PtySpawnResult { pid, leader_fd: theirs.into_raw_fd() }, Box::new(handle)))
    }
}

fn to_size(size: &SizeInfo) -> Size {
    Size { cols: size.columns().clamp(1, u16::MAX as usize) as u16, rows: size.rows().clamp(1, u16::MAX as usize) as u16 }
}

#[allow(clippy::too_many_arguments)]
/// Ends the output times that replayed hooks carry (`OSC 1337 ; SwarmTime=`).
const OUTPUT_TIME_NOW: &[u8] = b"\x1b]1337;SwarmTime=\x07";

#[allow(clippy::too_many_arguments)]
async fn run_bridge(
    daemons: &'static Daemons,
    host: Option<String>,
    mut client: Client,
    mut att: Attachment,
    sock: StdUnixStream,
    first: Vec<u8>,
    mut ctl: mpsc::UnboundedReceiver<Ctl>,
    status: Arc<Mutex<Option<ObservedExitStatus>>>,
    guard_replay: bool,
) {
    let sock = match tokio::net::UnixStream::from_std(sock) {
        Ok(s) => s,
        Err(e) => {
            log::error!("swarm: bridge socket: {e}");
            return;
        }
    };
    let (mut rd, mut wr) = sock.into_split();
    let id = att.info.id.clone();
    let mut last_offset = att.replay_from;
    // A session made by this tab replays only its first output, which the
    // shell is waiting to have answered. After a dropped connection, what
    // replays is old: its queries were answered long ago.
    let mut guard_replay = guard_replay;
    let mut guard_until: Option<Instant> = None;
    let mut replies = ReplyFilter::default();
    // A shim from before 0.1.14 doesn't rename a program's own SwarmTime.
    let mut forged = ForgedTimeFilter::default();
    let mut eol_marks = swarm_client::EolMarkFilter::default();
    // Replayed hooks carry the time they were written; live output is "now".
    let mut timed = false;
    let mut buf = vec![0u8; 64 * 1024];
    quiet_output(&id, ATTACH_GRACE);
    // If the tab is already gone, the loop's first write or read ends it.
    if !first.is_empty() {
        let _ = wr.write_all(&first).await;
    }

    loop {
        tokio::select! {
            ev = att.recv() => match ev {
                Some(StreamEvent::Output { offset, data, replay }) => {
                    let end = offset + data.len() as u64;
                    // Replayed output may go to a narrower screen than it was
                    // written for; zsh's partial-line marks would show there.
                    let mut out = if replay {
                        timed = true;
                        let mut out = forged.finish();
                        out.extend(eol_marks.push(&data));
                        if end >= att.live_from {
                            out.extend(eol_marks.finish());
                        }
                        out
                    } else {
                        let mut out = eol_marks.finish();
                        if std::mem::take(&mut timed) {
                            out.extend_from_slice(OUTPUT_TIME_NOW);
                        }
                        out.extend(forged.push(&data));
                        out
                    };
                    if replay && end >= att.live_from {
                        timed = false;
                        out.extend_from_slice(OUTPUT_TIME_NOW);
                    }
                    if wr.write_all(&out).await.is_err() {
                        break;
                    }
                    last_offset = end;
                    if !replay && !data.is_empty() {
                        note_output(&id);
                    }
                    if replay && guard_replay {
                        guard_until = Some(Instant::now() + REPLAY_RESPONSE_GUARD);
                    }
                }
                Some(StreamEvent::Exited { code, signal }) => {
                    let observed = match (code, signal) {
                        (Some(c), _) => ObservedExitStatus::Code(c),
                        (None, Some(s)) => ObservedExitStatus::Signal(s),
                        _ => ObservedExitStatus::Unavailable,
                    };
                    *status.lock().unwrap() = Some(observed);
                    // Warp notices child exits through SIGCHLD; this one isn't our child.
                    unsafe {
                        libc::kill(libc::getpid(), libc::SIGCHLD);
                    }
                }
                Some(StreamEvent::Lagged { resume_at }) => {
                    let from = resume_at.min(last_offset);
                    match client.attach(&id, AttachMode::ResumeFrom(from), None, false).await {
                        Ok(a) => att = a,
                        Err(e) => {
                            log::warn!("swarm: re-attach to {id} failed: {e:#}");
                            break;
                        }
                    }
                }
                Some(StreamEvent::Closed { reason }) => {
                    log::info!("swarm: session {id} stream closed: {reason}");
                    // Resuming starts after what was received, held back or not.
                    let mut held = eol_marks.finish();
                    held.extend(forged.finish());
                    if !held.is_empty() && wr.write_all(&held).await.is_err() {
                        break;
                    }
                    // A dropped connection (sleep, network change, ssh died)
                    // resumes exactly where it stopped; a removed session doesn't.
                    match reconnect(daemons, host.as_deref(), &id, last_offset, &mut ctl).await {
                        Some((c, a)) => {
                            client = c;
                            att = a;
                            guard_replay = true;
                        }
                        None => break,
                    }
                }
                None => break,
            },
            n = rd.read(&mut buf) => match n {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut data = buf[..n].to_vec();
                    if guard_until.is_some_and(|t| Instant::now() < t) {
                        data = replies.push(&data);
                    } else if replies.is_holding() {
                        data = [replies.flush(), data].concat();
                    }
                    if !data.is_empty() && att.input(data).await.is_err() {
                        break;
                    }
                }
            },
            // The guard ended with a reply's start held: it was typing.
            _ = tokio::time::sleep_until(guard_until.unwrap_or_else(Instant::now).into()), if replies.is_holding() => {
                if att.input(replies.flush()).await.is_err() {
                    break;
                }
            }
            c = ctl.recv() => match c {
                Some(Ctl::Resize(size)) => {
                    quiet_output(&id, SEEN_GRACE);
                    let _ = att.resize(size).await;
                }
                Some(Ctl::Detach) => break,
                None => break,
            },
        }
    }
    // Dropping the attachment detaches; the session keeps running.
    drop(att);
    forget_output(&id);
}

/// Re-attaches to `id` on `host` from `offset`, retrying with backoff for a
/// while. `None` if the session is gone, the tab was closed meanwhile, or it
/// keeps failing.
/// Daemon session ids whose tab lost its connection and is retrying.
static RECONNECTING: LazyLock<Mutex<std::collections::HashSet<String>>> = LazyLock::new(Default::default);
/// Woken by [`Daemons::check_links`]: retries skip the rest of their backoff.
static LINKS_CHANGED: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);
/// How long a live link may take to answer a ping after a wake.
const LINK_CHECK_TIMEOUT: Duration = Duration::from_secs(4);
static LINK_LISTENER: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();

type LinkLostListener = Box<dyn Fn(Option<String>, String) + Send + Sync>;
static LINK_LOST_LISTENER: std::sync::OnceLock<LinkLostListener> = std::sync::OnceLock::new();

/// Calls `f(host, session id)` (on a daemon thread) when a tab gives up
/// reconnecting to its session.
pub fn on_link_lost(f: impl Fn(Option<String>, String) + Send + Sync + 'static) {
    let _ = LINK_LOST_LISTENER.set(Box::new(f));
}

/// Calls `f` (on a daemon thread) whenever a session starts or stops reconnecting.
pub fn on_link_change(f: impl Fn() + Send + Sync + 'static) {
    let _ = LINK_LISTENER.set(Box::new(f));
}

/// Whether the tab of daemon session `id` lost its connection and is retrying.
pub fn is_reconnecting(id: &str) -> bool {
    RECONNECTING.lock().unwrap().contains(id)
}

/// Daemon session ids whose tab is reconnecting.
pub fn reconnecting_sessions() -> Vec<String> {
    RECONNECTING.lock().unwrap().iter().cloned().collect()
}

fn set_reconnecting(id: &str, on: bool) {
    let changed = {
        let mut set = RECONNECTING.lock().unwrap();
        if on { set.insert(id.to_string()) } else { set.remove(id) }
    };
    if changed && let Some(listener) = LINK_LISTENER.get() {
        listener();
    }
}

/// Output nobody has looked at yet: daemon session ids that printed something
/// while their tab was in the background.
static UNSEEN: LazyLock<Mutex<UnseenOutput>> = LazyLock::new(Default::default);
static UNSEEN_LISTENER: std::sync::OnceLock<Box<dyn Fn(String) + Send + Sync>> = std::sync::OnceLock::new();
/// Output this soon after a tab is shown, hidden or resized is the shell
/// redrawing, not news.
const SEEN_GRACE: Duration = Duration::from_secs(1);
/// Output this soon after attaching is Warp setting up the shell.
const ATTACH_GRACE: Duration = Duration::from_secs(5);

#[derive(Default)]
struct UnseenOutput {
    sessions: std::collections::HashSet<String>,
    quiet_until: HashMap<String, Instant>,
    /// Marked unread by the user: stays unseen until its tab is opened.
    flagged: std::collections::HashSet<String>,
}

/// Calls `f(session id)` (on a daemon thread) when a session prints output
/// it hadn't yet since it was last marked seen.
pub fn on_unseen_output(f: impl Fn(String) + Send + Sync + 'static) {
    let _ = UNSEEN_LISTENER.set(Box::new(f));
}

/// Whether daemon session `id` printed output since it was last marked seen.
pub fn has_unseen_output(id: &str) -> bool {
    UNSEEN.lock().unwrap().sessions.contains(id)
}

/// The user has seen daemon session `id`'s output (its tab is showing, or was
/// until now); output in the next moment doesn't count as new either.
pub fn mark_output_seen(id: &str) {
    let mut unseen = UNSEEN.lock().unwrap();
    if !unseen.flagged.contains(id) {
        unseen.sessions.remove(id);
    }
    unseen.quiet_until.insert(id.to_string(), Instant::now() + SEEN_GRACE);
}

/// The user opened daemon session `id`'s tab: it's seen, even if it was
/// marked unread.
pub fn mark_output_opened(id: &str) {
    UNSEEN.lock().unwrap().flagged.remove(id);
    mark_output_seen(id);
}

/// The user marked daemon session `id` unread: it shows as having news until
/// its tab is opened again.
pub fn mark_output_unread(id: &str) {
    let mut unseen = UNSEEN.lock().unwrap();
    unseen.flagged.insert(id.to_string());
    unseen.sessions.insert(id.to_string());
}

/// Whether the user marked daemon session `id` unread.
pub fn is_marked_unread(id: &str) -> bool {
    UNSEEN.lock().unwrap().flagged.contains(id)
}

fn quiet_output(id: &str, grace: Duration) {
    let until = Instant::now() + grace;
    let mut unseen = UNSEEN.lock().unwrap();
    let entry = unseen.quiet_until.entry(id.to_string()).or_insert(until);
    *entry = (*entry).max(until);
}

fn note_output(id: &str) {
    let newly_unseen = {
        let mut unseen = UNSEEN.lock().unwrap();
        let quiet = unseen.quiet_until.get(id).is_some_and(|t| Instant::now() < *t);
        !quiet && unseen.sessions.insert(id.to_string())
    };
    if newly_unseen && let Some(listener) = UNSEEN_LISTENER.get() {
        listener(id.to_string());
    }
}

fn forget_output(id: &str) {
    let mut unseen = UNSEEN.lock().unwrap();
    unseen.sessions.remove(id);
    unseen.quiet_until.remove(id);
    unseen.flagged.remove(id);
}

async fn reconnect(
    daemons: &Daemons,
    host: Option<&str>,
    id: &str,
    offset: u64,
    ctl: &mut mpsc::UnboundedReceiver<Ctl>,
) -> Option<(Client, Attachment)> {
    set_reconnecting(id, true);
    let result = try_reconnect(daemons, host, id, offset, ctl).await;
    set_reconnecting(id, false);
    result
}

async fn try_reconnect(
    daemons: &Daemons,
    host: Option<&str>,
    id: &str,
    offset: u64,
    ctl: &mut mpsc::UnboundedReceiver<Ctl>,
) -> Option<(Client, Attachment)> {
    let mut delay = Duration::from_millis(500);
    for attempt in 1..=40 {
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = LINKS_CHANGED.notified() => {}
            c = ctl.recv() => {
                if matches!(c, Some(Ctl::Detach) | None) {
                    return None;
                }
            }
        }
        match daemons.client(host).await {
            Ok(client) => match client.attach(id, AttachMode::ResumeFrom(offset), None, false).await {
                Ok(att) => {
                    log::info!("swarm: reconnected to {id} on {host:?} after {attempt} attempt(s)");
                    return Some((client, att));
                }
                Err(e) if e.to_string().contains("no session") => {
                    log::info!("swarm: session {id} is gone");
                    return None;
                }
                Err(e) => log::debug!("swarm: reconnect to {id}: {e:#}"),
            },
            Err(e) => log::debug!("swarm: reconnect to {host:?}: {e:#}"),
        }
        delay = (delay * 2).min(Duration::from_secs(15));
    }
    log::warn!("swarm: gave up reconnecting to {id} on {host:?}");
    if let Some(listener) = LINK_LOST_LISTENER.get() {
        listener(host.map(str::to_string), id.to_string());
    }
    None
}

struct DaemonPtyHandle {
    pid: u32,
    status: Arc<Mutex<Option<ObservedExitStatus>>>,
    ctl: mpsc::UnboundedSender<Ctl>,
}

impl PtyHandle for DaemonPtyHandle {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn process_termination_status(&mut self) -> Result<Option<ObservedExitStatus>> {
        Ok(*self.status.lock().unwrap())
    }

    /// Detaches only: the daemon keeps the session (and whether it reopens).
    fn kill(&mut self) -> Result<()> {
        let _ = self.ctl.send(Ctl::Detach);
        Ok(())
    }

    fn resize(&self, size: &SizeInfo) -> Option<Result<()>> {
        Some(self.ctl.send(Ctl::Resize(to_size(size))).map_err(|_| anyhow::anyhow!("session bridge closed")))
    }
}

// ---------------------------------------------------------------------------
// Remote hosts

/// Host aliases from `~/.ssh/config` and the files it `Include`s, in order,
/// without wildcard patterns.
pub fn ssh_hosts() -> Vec<String> {
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else { return Vec::new() };
    let mut hosts = Vec::new();
    let mut seen_files = std::collections::HashSet::new();
    read_ssh_config(&home.join(".ssh/config"), &home, &mut hosts, &mut seen_files);
    hosts
}

fn read_ssh_config(
    path: &std::path::Path,
    home: &std::path::Path,
    hosts: &mut Vec<String>,
    seen: &mut std::collections::HashSet<std::path::PathBuf>,
) {
    if !seen.insert(path.to_path_buf()) {
        return;
    }
    let Ok(text) = std::fs::read_to_string(path) else { return };
    for line in text.lines() {
        let line = line.trim();
        let mut parts = line.splitn(2, |c: char| c.is_whitespace() || c == '=');
        let (Some(key), Some(rest)) = (parts.next(), parts.next()) else { continue };
        match key.to_ascii_lowercase().as_str() {
            "host" => {
                for alias in rest.split_whitespace() {
                    let alias = alias.trim_matches('"');
                    if !alias.contains(['*', '?', '!']) && !hosts.iter().any(|h| h == alias) {
                        hosts.push(alias.to_string());
                    }
                }
            }
            "include" => {
                for file in ssh_config_args(rest) {
                    let file = match file.strip_prefix("~/") {
                        Some(rest) => home.join(rest),
                        None if file.starts_with('/') => std::path::PathBuf::from(file),
                        None => home.join(".ssh").join(file),
                    };
                    read_ssh_config(&file, home, hosts, seen);
                }
            }
            _ => {}
        }
    }
}

/// Splits an ssh_config argument list, keeping `"quoted paths with spaces"` whole.
fn ssh_config_args(rest: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut chars = rest.trim().chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else if c == '"' {
            chars.next();
            args.push(chars.by_ref().take_while(|&c| c != '"').collect());
        } else {
            let mut arg = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                arg.push(c);
                chars.next();
            }
            args.push(arg);
        }
    }
    args
}

/// What connecting to a host found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCheck {
    /// `swarmd` is installed; sessions can be listed and created.
    Ready,
    /// ssh works but `swarmd` isn't installed. `installable`: the host runs this
    /// Mac's OS and CPU, so the app's own binaries can be copied there.
    NeedsInstall { os: String, installable: bool },
    /// ssh itself failed; ssh's own message.
    Unreachable(String),
}

const REMOTE_BIN_DIR: &str = ".local/share/swarm/bin";

/// Port forwards this app runs: (host, remote port) → (local port, the ssh
/// process). Each ends when the app quits (see [`forward_port`]).
static FORWARDS: LazyLock<Mutex<HashMap<(String, u16), (u16, std::process::Child)>>> = LazyLock::new(Default::default);

/// Whether something answers at the far end of the forward on `local`: ssh
/// accepts the connection here, then closes it within a round trip when
/// nothing listens on the host's port. A server that waits for a request, as
/// web servers do, keeps it open and counts as answering.
pub fn forwarded_port_answers(local: u16) -> bool {
    use std::io::Read;
    let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, local));
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1200)));
    let mut byte = [0u8; 1];
    match stream.read(&mut byte) {
        Ok(0) => false,
        Ok(_) => true,
        Err(e) => matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut),
    }
}

/// Forwards `remote_port` on `host` to a port on this Mac (the same number if
/// it's free, else any free one) with `ssh -N -L`, using the user's own ssh
/// config and keys, and returns the local port. Waits a moment to report a
/// tunnel that fails at once (port in use there, host unreachable). The
/// tunnel ends when the app quits: ssh runs under a shell that kills it once
/// the app's end of its standard input closes.
pub fn forward_port(host: &str, remote_port: u16) -> Result<u16> {
    swarm_client::check_ssh_host(host)?;
    let key = (host.to_string(), remote_port);
    {
        let mut forwards = FORWARDS.lock().unwrap();
        if let Some((local, child)) = forwards.get_mut(&key) {
            if matches!(child.try_wait(), Ok(None)) {
                return Ok(*local);
            }
            forwards.remove(&key);
        }
    }
    let local = free_local_port(remote_port)?;
    let spec = format!("127.0.0.1:{local}:localhost:{remote_port}");
    let mut child = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            // A background job's input is /dev/null in `sh -c`, so the app's
            // pipe goes to the watcher on fd 3. ssh ending on its own ends
            // the shell (and the watcher) at once.
            r#"exec 3<&0; ssh -N -o BatchMode=yes -o ConnectTimeout=10 -o ExitOnForwardFailure=yes -o ControlPath=none -L "$1" -- "$2" </dev/null & p=$!; (read _ <&3; kill $p 2>/dev/null) & r=$!; wait $p; kill $r 2>/dev/null"#,
            "sh",
            &spec,
            host,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("run ssh")?;
    // A tunnel that can't be set up ends within moments.
    for _ in 0..15 {
        std::thread::sleep(Duration::from_millis(100));
        if let Some(status) = child.try_wait().context("check ssh")? {
            let mut err = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                let _ = std::io::Read::read_to_string(&mut stderr, &mut err);
            }
            let err = err.trim();
            bail!("ssh ended ({status}){}", if err.is_empty() { String::new() } else { format!(": {err}") });
        }
    }
    FORWARDS.lock().unwrap().insert(key, (local, child));
    log::info!("swarm: forwarding {host}:{remote_port} to localhost:{local}");
    Ok(local)
}

/// `preferred` if nothing on this Mac listens on it, else a free port.
fn free_local_port(preferred: u16) -> Result<u16> {
    if std::net::TcpListener::bind(("127.0.0.1", preferred)).is_ok() {
        return Ok(preferred);
    }
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).context("find a free port")?;
    Ok(listener.local_addr()?.port())
}

/// The forwards running now: (host, remote port, local port).
pub fn port_forwards() -> Vec<(String, u16, u16)> {
    let mut forwards = FORWARDS.lock().unwrap();
    forwards.retain(|_, (_, child)| matches!(child.try_wait(), Ok(None)));
    let mut list: Vec<_> = forwards.iter().map(|((h, r), (l, _))| (h.clone(), *r, *l)).collect();
    list.sort();
    list
}

/// Listening ports found in each host's sessions (`None` is this Mac), from
/// the last [`refresh_ports`].
type HostPorts = Vec<(String, Vec<swarm_client::swarm_proto::ListeningPort>)>;
static PORTS: LazyLock<Mutex<HashMap<Option<String>, HostPorts>>> = LazyLock::new(Default::default);

/// Asks the daemon on each of `hosts` which ports programs in its sessions
/// listen on, such as a development server, and keeps the answers for
/// [`detected_ports`]. True when anything changed. A daemon from an older build
/// isn't asked: an older one would drop the connection on the request.
pub async fn refresh_ports(daemons: &'static Daemons, hosts: Vec<Option<String>>) -> bool {
    let asks = hosts.into_iter().map(|host| async move {
        let found = async {
            let client = daemons.client(host.as_deref()).await?;
            if is_older(&client.daemon().version, VERSION) {
                return Ok(Vec::new());
            }
            tokio::time::timeout(Duration::from_secs(5), client.ports()).await?
        }
        .await
        .unwrap_or_else(|e: anyhow::Error| {
            log::debug!("swarm: listening ports on {}: {e:#}", host.as_deref().unwrap_or("this Mac"));
            Vec::new()
        });
        (host, found)
    });
    let answers = futures::future::join_all(asks).await;
    let mut ports = PORTS.lock().unwrap();
    let mut changed = false;
    for (host, found) in answers {
        if ports.get(&host) != Some(&found) {
            changed = true;
            ports.insert(host, found);
        }
    }
    changed
}

/// Lines with `text` in the output of sessions on each of `hosts` (`None`:
/// this Mac), searched by each host's daemon, and what wasn't searched, as
/// words for the user. A host whose daemon is from an older build is left out:
/// an older one would drop the connection.
pub async fn search_sessions(
    daemons: &'static Daemons,
    hosts: Vec<Option<String>>,
    text: String,
) -> (Vec<(Option<String>, swarm_client::swarm_proto::SessionHits)>, Vec<String>) {
    let asks = hosts.into_iter().map(|host| {
        let opts = swarm_client::swarm_proto::SearchOpts { text: text.clone(), case_sensitive: None, max_hits: SEARCH_HITS };
        async move {
            let place = host.clone().unwrap_or_else(|| "this Mac".to_string());
            // Connecting is within the time limit too: a host may not answer.
            let searched = tokio::time::timeout(Duration::from_secs(30), async {
                let client = daemons.client(host.as_deref()).await?;
                if is_older(&client.daemon().version, VERSION) {
                    anyhow::bail!("runs an older version of Swarm");
                }
                client.search(opts).await
            })
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("didn't answer in time")));
            match searched {
                Ok(results) => {
                    let mut notes = Vec::new();
                    if !results.skipped.is_empty() {
                        let n = results.skipped.len();
                        notes.push(format!("{n} session{} on {place}", if n == 1 { "" } else { "s" }));
                    }
                    // A host's answer is trusted only so far: a few lines per session.
                    let found = results
                        .found
                        .into_iter()
                        .map(|mut f| {
                            f.hits.truncate(SEARCH_HITS as usize);
                            (host.clone(), f)
                        })
                        .collect::<Vec<_>>();
                    (found, notes)
                }
                Err(e) => {
                    log::debug!("swarm: search on {place}: {e:#}");
                    (Vec::new(), vec![format!("{place} ({e:#})")])
                }
            }
        }
    });
    let mut found = Vec::new();
    let mut not_searched = Vec::new();
    for (f, n) in futures::future::join_all(asks).await {
        found.extend(f);
        not_searched.extend(n);
    }
    (found, not_searched)
}

/// Matching lines asked for per session.
const SEARCH_HITS: u32 = 30;

/// Ports found by the last [`refresh_ports`]: (host, daemon session id, port).
pub fn detected_ports() -> Vec<(Option<String>, String, swarm_client::swarm_proto::ListeningPort)> {
    let ports = PORTS.lock().unwrap();
    let mut list: Vec<_> = ports
        .iter()
        .flat_map(|(host, sessions)| {
            sessions.iter().flat_map(move |(id, list)| list.iter().map(move |p| (host.clone(), id.clone(), p.clone())))
        })
        .collect();
    list.sort_by(|a, b| (&a.0, a.2.port).cmp(&(&b.0, b.2.port)));
    list
}

/// Ends the forward of `remote_port` on `host`.
pub fn stop_port_forward(host: &str, remote_port: u16) {
    if let Some((_, mut child)) = FORWARDS.lock().unwrap().remove(&(host.to_string(), remote_port)) {
        // Closing its input makes the shell end ssh; then reap it.
        drop(child.stdin.take());
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

async fn ssh(host: &str, command: &str) -> Result<std::process::Output> {
    // `--`, and a check, so a host can never be read as an ssh option.
    swarm_client::check_ssh_host(host)?;
    let output = tokio::process::Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--", host, command])
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .context("run ssh")?;
    Ok(output)
}

/// This app's platform, as `swarmd` reports it (`<os>-<arch>`).
pub fn local_platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Platforms `swarmd` is built for. A host's answer is only used to pick
/// one of these: it comes from the remote machine and must never become an
/// arbitrary local path.
const PLATFORMS: [&str; 4] = ["linux-x86_64", "linux-aarch64", "macos-x86_64", "macos-aarch64"];

/// `uname -sm` output as `<os>-<arch>`, the way `swarmd` reports it, with
/// anything but letters, digits, `-` and `_` removed (it's shown to the user;
/// only `bundled_swarmd_dir`, which accepts just `PLATFORMS`, makes a path).
fn platform_from_uname(uname: &str) -> String {
    describe_uname(uname).chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).take(40).collect()
}

fn describe_uname(uname: &str) -> String {
    let mut parts = uname.split_whitespace();
    let os = match parts.next().unwrap_or("") {
        "Darwin" => "macos".to_string(),
        other => other.to_lowercase(),
    };
    let arch = match parts.next().unwrap_or("") {
        "arm64" => "aarch64",
        "amd64" => "x86_64",
        other => other,
    };
    format!("{os}-{arch}")
}

/// Where this app keeps `swarmd`, `swarm-shim` and `swarmctl` for `platform`
/// (`<os>-<arch>`): next to the app's own binary for this Mac's platform,
/// else `Contents/Resources/swarmd/<platform>/` (Linux builds).
pub fn bundled_swarmd_dir(platform: &str) -> Option<std::path::PathBuf> {
    if !PLATFORMS.contains(&platform) {
        return None;
    }
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let dir = if platform == local_platform() {
        exe_dir
    } else {
        exe_dir.parent()?.join("Resources").join("swarmd").join(platform)
    };
    ["swarmd", "swarm-shim", "swarmctl"].iter().all(|b| dir.join(b).exists()).then_some(dir)
}

/// Checks ssh access to `host` and whether `swarmd` is installed there.
pub async fn check_host(host: &str) -> HostCheck {
    let probe = format!(r#"uname -sm; p="$HOME/{REMOTE_BIN_DIR}/swarmd"; [ -x "$p" ] || p=$(command -v swarmd); [ -n "$p" ] && "$p" --version"#);
    let output = match ssh(host, &probe).await {
        Ok(o) => o,
        Err(e) => return HostCheck::Unreachable(format!("{e:#}")),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.code() == Some(255) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return HostCheck::Unreachable(stderr.trim().lines().last().unwrap_or("ssh failed").to_string());
    }
    if stdout.lines().any(|l| l.starts_with("swarmd ")) {
        return HostCheck::Ready;
    }
    let os = platform_from_uname(stdout.lines().next().unwrap_or("unknown"));
    HostCheck::NeedsInstall { installable: bundled_swarmd_dir(&os).is_some(), os }
}

/// Turns lingering on or off for the ssh user on `host` (`loginctl
/// enable-linger`), so systemd keeps their processes, sessions included,
/// after they log out. Some hosts only let an administrator change it.
pub async fn set_linger(host: &str, on: bool) -> Result<()> {
    let verb = if on { "enable-linger" } else { "disable-linger" };
    let output = ssh(host, &format!("loginctl {verb}")).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = stderr.trim().lines().last().unwrap_or("loginctl failed").to_string();
        // 255: ssh itself failed, so `loginctl` never ran.
        if output.status.code() == Some(255) {
            bail!("{message}");
        }
        bail!("{message} (an administrator can run `sudo loginctl {verb} <your user>` there)");
    }
    Ok(())
}

/// `user@hostname` that ssh would use for `alias`, from `ssh -G` (reads the
/// config only; doesn't connect).
pub async fn ssh_destination(alias: &str) -> Option<String> {
    swarm_client::check_ssh_host(alias).ok()?;
    let output = tokio::process::Command::new("ssh").args(["-G", "--", alias]).output().await.ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let field = |key: &str| stdout.lines().find_map(|l| l.strip_prefix(key)).map(str::trim).map(str::to_string);
    let (user, hostname) = (field("user ")?, field("hostname ")?);
    Some(format!("{user}@{hostname}"))
}

/// Copies this app's `swarmd`, `swarm-shim` and `swarmctl` for `host`'s
/// platform to the per-user bin dir there.
pub async fn install_swarmd(host: &str) -> Result<()> {
    let uname = ssh(host, "uname -sm").await?;
    if !uname.status.success() {
        bail!("{}", String::from_utf8_lossy(&uname.stderr).trim());
    }
    let platform = platform_from_uname(&String::from_utf8_lossy(&uname.stdout));
    let dir = bundled_swarmd_dir(&platform).with_context(|| format!("this app has no swarmd for {platform}"))?;
    let bins: Vec<_> = ["swarmd", "swarm-shim", "swarmctl"].iter().map(|b| dir.join(b)).collect();
    // Copied into a staging dir, then renamed into place, so a running
    // daemon's binaries can be replaced.
    let staging = format!("{REMOTE_BIN_DIR}/.staging");
    let mkdir = ssh(host, &format!("mkdir -p \"$HOME/{staging}\"")).await?;
    if !mkdir.status.success() {
        bail!("{}", String::from_utf8_lossy(&mkdir.stderr).trim());
    }
    let status = tokio::process::Command::new("scp")
        .args(["-q", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--"])
        .args(&bins)
        .arg(format!("{host}:{staging}/"))
        .status()
        .await
        .context("run scp")?;
    if !status.success() {
        bail!("copying swarmd to {host} failed ({status})");
    }
    let install = ssh(host, &format!("cd \"$HOME/{REMOTE_BIN_DIR}\" && chmod +x .staging/* && mv -f .staging/* . && rmdir .staging")).await?;
    if !install.status.success() {
        bail!("{}", String::from_utf8_lossy(&install.stderr).trim());
    }
    Ok(())
}

/// Where files sent to a host's sessions go, under the remote home folder.
const REMOTE_UPLOAD_DIR: &str = ".cache/swarm/uploads";

/// Copies `paths` (files or folders on this Mac) to a new folder under `~/.cache/swarm/uploads/`
/// on `host` with the user's own ssh setup, and returns where each one landed there.
pub async fn upload_files(host: &str, paths: &[std::path::PathBuf]) -> Result<Vec<String>> {
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let dir = format!("{REMOTE_UPLOAD_DIR}/{stamp}");
    let mkdir = ssh(host, &format!("mkdir -p \"$HOME/{dir}\" && printf %s \"$HOME\"")).await?;
    if !mkdir.status.success() {
        bail!("{}", String::from_utf8_lossy(&mkdir.stderr).trim());
    }
    let home = String::from_utf8_lossy(&mkdir.stdout).trim().to_string();
    let status = tokio::process::Command::new("scp")
        .args(["-q", "-r", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--"])
        .args(paths)
        .arg(format!("{host}:{dir}/"))
        .stdin(std::process::Stdio::null())
        .status()
        .await
        .context("run scp")?;
    if !status.success() {
        bail!("copying to {host} failed ({status})");
    }
    Ok(paths
        .iter()
        .filter_map(|p| p.file_name())
        .map(|name| format!("{home}/{dir}/{}", name.to_string_lossy()))
        .collect())
}

/// [`upload_files`] for an image that isn't a file yet (a screenshot on the clipboard): it lands
/// as `name`.
pub async fn upload_image(host: &str, name: &str, data: Vec<u8>) -> Result<Vec<String>> {
    // Only this user can read it here, and it's gone once it's sent.
    let dir = tempfile::Builder::new().prefix("swarm-paste").tempdir().context("make a temporary folder")?;
    let path = dir.path().join(name);
    std::fs::write(&path, data).context("write the image")?;
    upload_files(host, &[path]).await
}

/// Swarm's state dir (`SWARM_STATE_DIR` or the platform default).
pub fn state_dir() -> std::path::PathBuf {
    swarm_client::swarm_proto::paths::state_dir()
}

/// Hosts the user has connected to, oldest first, stored in Swarm's state
/// dir so their sessions can be reopened at launch.
fn known_hosts_file() -> std::path::PathBuf {
    swarm_client::swarm_proto::paths::state_dir().join("hosts")
}

/// Writes `text` to `path`, readable only by this user (the hosts you use
/// are nobody else's business).
fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    swarm_client::swarm_proto::paths::write_private(path, text.as_bytes())
}

pub fn known_hosts() -> Vec<String> {
    std::fs::read_to_string(known_hosts_file())
        .map(|s| s.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect())
        .unwrap_or_default()
}

pub fn remember_host(host: &str) {
    let mut hosts = known_hosts();
    if hosts.iter().any(|h| h == host) {
        return;
    }
    hosts.push(host.to_string());
    let path = known_hosts_file();
    let result = std::fs::create_dir_all(path.parent().unwrap_or(&path))
        .and_then(|_| write_private(&path, &(hosts.join("\n") + "\n")));
    if let Err(e) = result {
        log::warn!("swarm: couldn't remember host {host}: {e}");
    }
}

/// Forgets a host: its sessions aren't reopened at launch any more and its
/// connection is closed. Its daemon and sessions keep running.
pub fn forget_host(host: &str) {
    let hosts: Vec<_> = known_hosts().into_iter().filter(|h| h != host).collect();
    let text = if hosts.is_empty() { String::new() } else { hosts.join("\n") + "\n" };
    if let Err(e) = write_private(&known_hosts_file(), &text) {
        log::warn!("swarm: couldn't forget host {host}: {e}");
    }
    if let Some(daemons) = daemons() {
        let key = Some(host.to_string());
        daemons.rt.spawn(async move {
            daemons.clients.lock().await.remove(&key);
        });
    }
}

/// What Settings shows about a daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonStatus {
    pub version: String,
    pub hostname: String,
    pub os: String,
    /// `at-login` start mode (a launchd agent or systemd user unit).
    pub at_login: bool,
    /// Sessions are recreated after a reboot (`swarmd restore on`); `None`
    /// when the daemon predates the feature.
    pub restore_after_reboot: Option<bool>,
    /// Output beyond the in-memory buffer is kept on disk, encrypted
    /// (`swarmd spill on`); `None` when the daemon predates the feature.
    pub spill_to_disk: Option<bool>,
    /// The host keeps the user's processes after logout (`loginctl
    /// enable-linger`); `None` for this Mac and hosts without systemd.
    pub linger: Option<bool>,
    pub sessions: usize,
    pub running: usize,
    pub detached: usize,
}

/// Connects to `host`'s daemon (`None`: this Mac's, started if needed) and
/// reports on it.
pub async fn daemon_status(host: Option<&str>) -> Result<DaemonStatus> {
    let daemons = daemons().context("daemon sessions are off")?;
    let client = tokio::time::timeout(Duration::from_secs(20), daemons.client(host)).await.context("timed out")??;
    let sessions = client.list().await?;
    let info = client.daemon().clone();
    let service = swarmd_command(host, &["service", "status"]).await?;
    let at_login = service.contains("start mode: at-login");
    // `swarmd service status` also says whether lingering is on (systemd hosts).
    let linger = if service.contains("Lingering is on") {
        Some(true)
    } else if service.contains("Lingering is off") {
        Some(false)
    } else {
        None
    };
    let restore_after_reboot =
        swarmd_command(host, &["restore", "status"]).await.ok().map(|out| out.contains("restore after reboot: on"));
    let spill_to_disk =
        swarmd_command(host, &["spill", "status"]).await.ok().map(|out| out.contains("spill to disk: on"));
    Ok(DaemonStatus {
        version: info.version,
        hostname: info.hostname,
        os: info.os,
        at_login,
        restore_after_reboot,
        spill_to_disk,
        linger: host.and(linger),
        sessions: sessions.len(),
        running: sessions.iter().filter(|s| s.is_running()).count(),
        detached: sessions.iter().filter(|s| s.is_running() && !is_open(s)).count(),
    })
}

/// Switches `host`'s daemon between the `at-login` and `with-app` start modes.
pub async fn set_start_at_login(host: Option<&str>, at_login: bool) -> Result<()> {
    let args: &[&str] = if at_login { &["service", "install"] } else { &["service", "uninstall"] };
    swarmd_command(host, args).await.map(|_| ())
}

/// Turns restoring sessions after a reboot on or off for `host`'s daemon.
pub async fn set_restore_after_reboot(host: Option<&str>, on: bool) -> Result<()> {
    swarmd_command(host, &["restore", if on { "on" } else { "off" }]).await.map(|_| ())
}

/// Turns keeping output beyond the in-memory buffer on disk (encrypted) on
/// or off for `host`'s daemon. Off deletes what was kept.
pub async fn set_spill_to_disk(host: Option<&str>, on: bool) -> Result<()> {
    swarmd_command(host, &["spill", if on { "on" } else { "off" }]).await.map(|_| ())
}

/// Stops `host`'s daemon and starts it again. Sessions keep running (the
/// daemon re-adopts them) and open tabs reconnect.
pub async fn restart_daemon(host: Option<&str>) -> Result<()> {
    let daemons = daemons().context("daemon sessions are off")?;
    daemons.client(host).await?.shutdown_daemon().await?;
    daemons.clients.lock().await.remove(&host.map(str::to_string));
    let mut last_error = None;
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        match daemons.client(host).await {
            Ok(_) => return Ok(()),
            Err(e) => last_error = Some(e),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("the daemon didn't come back")))
}

/// Sessions this app terminated: their exit (usually code 1 or SIGHUP)
/// was asked for, so it isn't a failure to report.
static TERMINATED: LazyLock<Mutex<std::collections::HashSet<String>>> = LazyLock::new(Default::default);

/// Whether this app terminated session `id`.
pub fn was_terminated(id: &str) -> bool {
    TERMINATED.lock().unwrap().contains(id)
}

/// Ends session `id` on `host`: SIGHUP to its process, like closing a terminal.
pub async fn terminate_session(host: Option<&str>, id: &str) -> Result<()> {
    let daemons = daemons().context("daemon sessions are off")?;
    TERMINATED.lock().unwrap().insert(id.to_string());
    daemons.client(host).await?.kill(id, libc::SIGHUP).await
}

/// Names session `id` on `host` (`None`: back to its shell's title).
pub async fn rename_session(host: Option<&str>, id: &str, name: Option<String>) -> Result<()> {
    let daemons = daemons().context("daemon sessions are off")?;
    let update = swarm_client::swarm_proto::MetaUpdate { name: Some(name), ui: BTreeMap::new() };
    daemons.client(host).await?.set_meta(id, update).await.map(|_| ())
}

/// Drops session `id` on `host` for good (ending it first if it still runs).
pub async fn remove_session(host: Option<&str>, id: &str) -> Result<()> {
    let daemons = daemons().context("daemon sessions are off")?;
    daemons.client(host).await?.remove(id).await
}

/// Starts a session in place of `old`, which has ended: in its folder, with
/// its name and tab metadata, running its command (a shell this app started
/// gets the default shell, as Warp's own setup goes into it on attach).
/// `old` is then dropped.
pub async fn restart_session(host: Option<&str>, old: &DaemonSession) -> Result<DaemonSession> {
    let daemons = daemons().context("daemon sessions are off")?;
    let mut ui = old.ui.clone();
    ui.remove(META_SESSION_ID);
    ui.insert(META_AUTO_ATTACH.to_string(), "true".to_string());
    let started_here = old.ui.get(META_CREATED_BY).is_some_and(|by| by == "warp");
    let opts = CreateOpts {
        command: if started_here { Vec::new() } else { old.command.clone() },
        cwd: old.cwd.clone(),
        env: Vec::new(),
        size: old.size,
        name: old.name.clone(),
        ui,
    };
    let client = daemons.client(host).await?;
    let new = client.create(opts).await.context("create session")?;
    if let Err(e) = client.remove(&old.id).await {
        log::warn!("swarm: couldn't drop ended session {}: {e:#}", old.id);
    }
    Ok(new)
}

/// Where this Mac's daemon writes its logs.
pub fn daemon_log_dir() -> std::path::PathBuf {
    swarm_client::swarm_proto::paths::log_dir()
}

/// Runs `swarmd <args>` here or, for a host, over ssh; its stdout.
async fn swarmd_command(host: Option<&str>, args: &[&str]) -> Result<String> {
    let output = match host {
        None => tokio::process::Command::new(swarm_client::daemon_exe())
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .context("run swarmd")?,
        Some(h) => ssh(h, &swarm_client::remote_swarmd_command(&args.join(" "))).await?,
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("swarmd {} failed: {}", args.join(" "), stderr.trim().lines().last().unwrap_or("no output"));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// `host`'s running sessions marked to reopen that nothing is attached to, in
/// tab order (what to bring back as tabs at launch).
pub async fn reopenable_sessions(host: &str) -> Result<Vec<DaemonSession>> {
    let mut sessions = tokio::time::timeout(Duration::from_secs(20), list_sessions(Some(host)))
        .await
        .context("timed out")??;
    sessions.retain(|s| {
        s.is_running() && !is_open(s) && s.ui.get(META_AUTO_ATTACH).map(String::as_str) == Some("true")
    });
    sessions.sort_by_key(|s| (s.ui.get(META_TAB_ORDER).and_then(|v| v.parse::<u64>().ok()).unwrap_or(u64::MAX), s.created_ms));
    Ok(sessions)
}

/// Sessions on `host`, oldest first.
pub async fn list_sessions(host: Option<&str>) -> Result<Vec<DaemonSession>> {
    let daemons = daemons().context("daemon sessions are off")?;
    daemons.client(host).await?.list().await
}

/// Starts a login shell on `host`, marked as this app's and to reopen.
pub async fn create_session(host: Option<&str>, cols: u16, rows: u16) -> Result<DaemonSession> {
    create_session_in(host, None, cols, rows).await
}

/// Like [`create_session`], starting in folder `cwd` (on `host`); a folder
/// that doesn't exist there falls back to the home folder.
pub async fn create_session_in(host: Option<&str>, cwd: Option<String>, cols: u16, rows: u16) -> Result<DaemonSession> {
    let daemons = daemons().context("daemon sessions are off")?;
    let mut ui = BTreeMap::new();
    ui.insert(META_CREATED_BY.to_string(), "warp".to_string());
    ui.insert(META_AUTO_ATTACH.to_string(), "true".to_string());
    let opts = CreateOpts {
        command: Vec::new(),
        cwd,
        env: Vec::new(),
        size: Size { cols: cols.max(1), rows: rows.max(1) },
        name: None,
        ui,
    };
    daemons.client(host).await?.create(opts).await
}

#[cfg(test)]
#[path = "daemon_tests.rs"]
mod tests;
