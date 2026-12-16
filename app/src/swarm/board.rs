//! View → Agent Board: the panel of coding agents that `swarm.agent.board()` draws, kept up by
//! the app. The app runs `swarmctl board` for as long as it's on, and has it on again at the
//! next launch.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use warp_terminal::local_tty::daemon;

/// The panel `swarm.agent.board()` draws.
pub const PANEL: &str = "agents";
/// How long after a start a board that ended is started again (the daemon restarted, say).
const RETRY: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Board {
    /// Whether it's on; `None` until the last launch's choice is read.
    on: Option<bool>,
    child: Option<Child>,
    started: Option<Instant>,
}

static BOARD: Mutex<Board> = Mutex::new(Board { on: None, child: None, started: None });

/// There while the board is on.
fn marker() -> PathBuf {
    daemon::state_dir().join("agent-board")
}

impl Board {
    fn is_on(&mut self, last: impl FnOnce() -> bool) -> bool {
        *self.on.get_or_insert_with(last)
    }

    /// Whether it should be started: it's on, it isn't running, and wasn't started just now.
    fn due(&mut self, now: Instant) -> bool {
        let running = self.child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
        self.on == Some(true) && !running && self.started.is_none_or(|at| now.duration_since(at) >= RETRY)
    }
}

pub fn is_on() -> bool {
    BOARD.lock().is_ok_and(|mut b| b.is_on(|| marker().exists()))
}

/// Starts the board if it's on and not running. `swarmctl`: the command to run it with.
pub fn keep_up(swarmctl: impl FnOnce() -> Option<Command>) {
    let Ok(mut board) = BOARD.lock() else { return };
    board.is_on(|| marker().exists());
    if !board.due(Instant::now()) {
        return;
    }
    board.started = Some(Instant::now());
    let Some(mut command) = swarmctl() else { return };
    command.args(["board", "--with-parent"]).env("SWARM_APP_ID", daemon::app_id());
    match command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        Ok(child) => board.child = Some(child),
        Err(e) => log::warn!("swarm: couldn't start the agent board: {e}"),
    }
}

pub fn turn_on(swarmctl: impl FnOnce() -> Option<Command>) {
    if let Ok(mut board) = BOARD.lock() {
        board.on = Some(true);
        board.started = None;
    }
    if let Err(e) = std::fs::write(marker(), "") {
        log::warn!("swarm: couldn't remember that the agent board is on: {e}");
    }
    keep_up(swarmctl);
}

pub fn turn_off() {
    let _ = std::fs::remove_file(marker());
    let Ok(mut board) = BOARD.lock() else { return };
    board.on = Some(false);
    if let Some(mut child) = board.child.take() {
        // As Ctrl-C: it takes its panel away before it ends.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
        std::thread::spawn(move || child.wait());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_started_while_on_and_not_over_and_over() {
        let now = Instant::now();
        let mut board = Board::default();
        assert!(!board.due(now), "not before the last choice is read");
        assert!(!board.is_on(|| false));
        assert!(!board.due(now));

        board.on = Some(true);
        assert!(board.due(now));
        // One that ended at once (an ssh or daemon problem) is given time.
        board.started = Some(now);
        let mut ended = Command::new("/usr/bin/true").spawn().unwrap();
        ended.wait().unwrap();
        board.child = Some(ended);
        assert!(!board.due(now + RETRY / 2));
        assert!(board.due(now + RETRY));

        let mut running = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = running.id();
        assert!(matches!(running.try_wait(), Ok(None)));
        board.child = Some(running);
        assert!(!board.due(now + RETRY));
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        board.child.take().unwrap().wait().unwrap();
    }
}
