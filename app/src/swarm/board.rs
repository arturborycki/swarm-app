//! View → Agent Board: the panels of coding agents that `swarm.agent.board()` draws, kept up by
//! the app. The app runs `swarmctl board` for this Mac, and for each host with agents, for as
//! long as it's on, and has it on again at the next launch.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use warp_terminal::local_tty::daemon;

/// The panel `swarm.agent.board()` draws.
pub const PANEL: &str = "agents";
/// How long after a start a board that ended is started again (the daemon restarted, say). A
/// host's gets longer, as each start is an ssh connection.
const RETRY: Duration = Duration::from_secs(10);
const RETRY_HOST: Duration = Duration::from_secs(60);

/// `None`: this Mac.
type Host = Option<String>;

#[derive(Default)]
struct Running {
    child: Option<Child>,
    started: Option<Instant>,
}

struct Board {
    /// Whether it's on; `None` until the last launch's choice is read.
    on: Option<bool>,
    /// One per machine: this Mac, and the hosts that have agents.
    running: BTreeMap<Host, Running>,
}

static BOARD: Mutex<Board> = Mutex::new(Board { on: None, running: BTreeMap::new() });

/// There while the board is on.
fn marker() -> PathBuf {
    daemon::state_dir().join("agent-board")
}

impl Running {
    /// Whether to start it: it isn't running, and wasn't started just now.
    fn due(&mut self, now: Instant, retry: Duration) -> bool {
        let running = self.child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
        !running && self.started.is_none_or(|at| now.duration_since(at) >= retry)
    }
}

pub fn is_on() -> bool {
    BOARD.lock().is_ok_and(|mut b| *b.on.get_or_insert_with(|| marker().exists()))
}

/// Starts the boards that should run and don't: this Mac's, and those of `hosts`. `swarmctl`
/// gives the command for a host.
pub fn keep_up(hosts: Vec<String>, swarmctl: impl Fn(Option<&str>) -> Option<Command>) {
    if !is_on() {
        return;
    }
    let Ok(mut board) = BOARD.lock() else { return };
    for host in std::iter::once(None).chain(hosts.into_iter().map(Some)) {
        let running = board.running.entry(host.clone()).or_default();
        if !running.due(Instant::now(), if host.is_some() { RETRY_HOST } else { RETRY }) {
            continue;
        }
        running.started = Some(Instant::now());
        let Some(mut command) = swarmctl(host.as_deref()) else { continue };
        command.args(["board", "--with-parent"]).env("SWARM_APP_ID", daemon::app_id());
        if host.is_some() {
            command.arg("--hide-empty");
        }
        match command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
            Ok(child) => running.child = Some(child),
            Err(e) => log::warn!("swarm: couldn't start the agent board for {host:?}: {e}"),
        }
    }
}

pub fn turn_on() {
    if let Ok(mut board) = BOARD.lock() {
        board.on = Some(true);
        board.running.clear();
    }
    if let Err(e) = std::fs::write(marker(), "") {
        log::warn!("swarm: couldn't remember that the agent board is on: {e}");
    }
}

pub fn turn_off() {
    let _ = std::fs::remove_file(marker());
    let Ok(mut board) = BOARD.lock() else { return };
    board.on = Some(false);
    for mut child in std::mem::take(&mut board.running).into_values().filter_map(|r| r.child) {
        // As Ctrl-C: it takes its panel away before it ends.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
        std::thread::spawn(move || child.wait());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_started_again_but_not_over_and_over() {
        let now = Instant::now();
        let mut board = Running::default();
        assert!(board.due(now, RETRY));
        // One that ended at once (an ssh or daemon problem) is given time.
        board.started = Some(now);
        let mut ended = Command::new("/usr/bin/true").spawn().unwrap();
        ended.wait().unwrap();
        board.child = Some(ended);
        assert!(!board.due(now + RETRY / 2, RETRY));
        assert!(board.due(now + RETRY, RETRY));
        assert!(!board.due(now + RETRY, RETRY_HOST));

        let mut running = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = running.id();
        assert!(matches!(running.try_wait(), Ok(None)));
        board.child = Some(running);
        assert!(!board.due(now + RETRY_HOST, RETRY_HOST));
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        board.child.take().unwrap().wait().unwrap();
    }
}
