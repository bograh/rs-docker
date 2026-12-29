//! The terminal interface behind `tug tui`.

pub mod app;
pub mod logbuf;
pub mod tasks;
mod term;
#[cfg(feature = "test-support")]
pub mod testing;
pub mod view;

use std::io::{self, IsTerminal, Stdout, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crossterm::event::Event;
use futures::FutureExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until, timeout};
use tug_api::system::VersionInfo;
use tug_client::client::{Client, ClientError};
use tug_client::format::now_ns;

use crate::app::{Effect, Message, State, update};
use crate::tasks::{CHANNEL_CAPACITY, Tasks};
use crate::term::{Input, Settings};

/// Longest wait for the daemon before the screen is taken over.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Shortest time between two drawings.
const FRAME: Duration = Duration::from_millis(33);
/// Longest a shell gets to restore the terminal after being asked to end.
const CHILD_GRACE: Duration = Duration::from_secs(2);
/// Longest wait for the rest of a shell's stderr once it has ended.
const STDERR_GRACE: Duration = Duration::from_millis(200);
/// How much of the end of a shell's stderr is kept.
const STDERR_TAIL: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error("tug tui needs a terminal")]
    NotATerminal,
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("terminal: {0}")]
    Terminal(#[from] io::Error),
    #[error("internal error: {0}")]
    Internal(String),
}

/// Runs until the user quits. Returns the process exit code: 0, or 128 + signal.
///
/// `tug_exe` is run to open a shell. Must be called within a tokio runtime. A thread may still be
/// reading the terminal when this returns, so the process should exit soon.
pub async fn run(client: Client, tug_exe: PathBuf) -> Result<i32, TuiError> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(TuiError::NotATerminal);
    }
    match timeout(CONNECT_TIMEOUT, client.get::<VersionInfo>("/version")).await {
        Ok(version) => version?,
        Err(_) => return Err(ClientError::Http("the daemon did not answer in time".into()).into()),
    };

    let signals = Signals::new()?;
    let settings = Settings::save(libc::STDIN_FILENO)?;
    term::install_panic_hook();
    let guard = term::Guard;
    term::enter()?;
    let (cols, rows) = crossterm::terminal::size()?;
    let color = std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    let (tx, messages) = mpsc::channel(CHANNEL_CAPACITY);
    let mut ui = Ui {
        state: State::new(cols, rows, color),
        tasks: Tasks::new(client, tx),
        messages,
        input: Input::start()?,
        signals,
        settings,
        terminal: new_terminal()?,
        tug_exe,
    };
    let result = ui.main_loop().await;
    drop(guard);
    // Dropping a screen that could not show its cursor again prints to stderr, which panics if
    // the terminal has hung up.
    if ui.terminal.show_cursor().is_err() {
        std::mem::forget(ui.terminal);
    }
    let code = result?;
    if let Some(image) = ui.state.pull_running() {
        // The terminal may be gone, so a failure is ignored.
        let _ = writeln!(io::stdout(), "Still pulling {image} in the background.");
    }
    Ok(code)
}

type Screen = Terminal<CrosstermBackend<Stdout>>;

fn new_terminal() -> io::Result<Screen> {
    Terminal::new(CrosstermBackend::new(io::stdout()))
}

struct Signals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
}

impl Signals {
    fn new() -> io::Result<Self> {
        Ok(Signals {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }
}

/// What the main loop has to do after a message.
enum Next {
    Go,
    /// Open a shell in the container with this ID.
    Shell(String),
    Quit,
}

/// How a shell came to an end.
enum ShellEnd {
    /// By itself; with what it complained about, if it failed.
    Done(Option<String>),
    /// We were told to end, with this signal.
    Signal(i32),
}

struct Ui {
    state: State,
    tasks: Tasks,
    messages: mpsc::Receiver<Message>,
    input: Input,
    signals: Signals,
    settings: Settings,
    terminal: Screen,
    tug_exe: PathBuf,
}

impl Ui {
    async fn main_loop(&mut self) -> Result<i32, TuiError> {
        let mut tick = interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut dirty = true;
        let mut drawn: Option<Instant> = None;
        loop {
            // A panic in any task leaves the screen, and then there is no going on.
            if !term::active() {
                return Err(TuiError::Internal("a task panicked".into()));
            }
            let due = drawn.map_or_else(Instant::now, |at| at + FRAME);
            if dirty && Instant::now() >= due {
                let now = now_ns();
                self.terminal.draw(|frame| view::draw(&self.state, frame, now))?;
                drawn = Some(Instant::now());
                dirty = false;
            }
            // In this order, so that a flood of messages delays neither keys nor signals.
            let next = tokio::select! {
                biased;
                event = self.input.recv() => self.event(event)?,
                _ = self.signals.interrupt.recv() => return Ok(128 + libc::SIGINT),
                _ = self.signals.terminate.recv() => return Ok(128 + libc::SIGTERM),
                _ = self.signals.hangup.recv() => return Ok(128 + libc::SIGHUP),
                error = self.tasks.failed() => return Err(TuiError::Internal(error.to_string())),
                Some(message) = self.messages.recv() => self.apply(message),
                _ = tick.tick() => self.apply(Message::Tick),
                () = sleep_until(due), if dirty => continue,
            };
            dirty = true;
            match self.drain(next)? {
                Next::Go => {}
                Next::Quit => return Ok(0),
                Next::Shell(id) => {
                    if let Some(code) = self.shell(&id).await? {
                        return Ok(code);
                    }
                    drawn = None;
                }
            }
        }
    }

    /// Applies everything already waiting, keys first. Nothing more is taken once a shell is to
    /// be opened or the interface left.
    fn drain(&mut self, mut next: Next) -> Result<Next, TuiError> {
        while matches!(next, Next::Go) {
            let Some(event) = self.input.try_recv() else { break };
            next = self.event(Some(event))?;
        }
        // Bounded, so that a container that never stops talking can't hold up the drawing.
        for _ in 0..CHANNEL_CAPACITY {
            if !matches!(next, Next::Go) {
                break;
            }
            let Ok(message) = self.messages.try_recv() else { break };
            next = self.apply(message);
        }
        Ok(next)
    }

    fn event(&mut self, event: Option<io::Result<Event>>) -> Result<Next, TuiError> {
        let Some(event) = event else { return Err(TuiError::Internal("the input thread stopped".into())) };
        Ok(match event? {
            Event::Key(key) => self.apply(Message::Key(key)),
            Event::Resize(cols, rows) => self.apply(Message::Resize { cols, rows }),
            _ => Next::Go,
        })
    }

    /// Updates the state and starts what that asks for.
    fn apply(&mut self, message: Message) -> Next {
        let mut next = Next::Go;
        for effect in update(&mut self.state, message, now_ns()) {
            match effect {
                Effect::Shell { id, .. } => next = Next::Shell(id),
                Effect::Quit => next = Next::Quit,
                effect => self.tasks.start(effect),
            }
        }
        next
    }

    /// Hands the terminal to a shell and takes it back. Returns an exit code if a signal arrived
    /// meanwhile; the screen then stays left.
    async fn shell(&mut self, id: &str) -> Result<Option<i32>, TuiError> {
        self.input.pause().await;
        // Keys typed before the shell opened must not act on the interface when it closes.
        self.input.discard();
        term::leave();
        let end = self.run_shell(id).await;
        // A shell that was killed leaves the terminal raw.
        self.settings.restore();
        let error = match end? {
            ShellEnd::Signal(signal) => return Ok(Some(128 + signal)),
            ShellEnd::Done(error) => error,
        };
        // A new one draws everything again. `Terminal::clear` would ask the terminal for the
        // cursor position, and wait for an answer. The old one is dropped before `enter`,
        // because dropping it shows the cursor that `enter` hides.
        let fresh = new_terminal()?;
        drop(std::mem::replace(&mut self.terminal, fresh));
        term::enter()?;
        self.input.resume();
        // No effect of these two can be another shell or quitting.
        self.apply(Message::ShellEnded { error });
        let (cols, rows) = crossterm::terminal::size()?;
        self.apply(Message::Resize { cols, rows });
        Ok(None)
    }

    async fn run_shell(&mut self, id: &str) -> Result<ShellEnd, TuiError> {
        let spawned = shell_command(&self.tug_exe, id).spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                return Ok(ShellEnd::Done(Some(format!("cannot run {}: {error}", self.tug_exe.display()))));
            }
        };
        let mut stderr = child.stderr.take();
        let mut tail = Vec::new();
        let status = loop {
            tokio::select! {
                status = child.wait() => break status,
                open = keep_tail(&mut stderr, &mut tail), if stderr.is_some() => {
                    if !open {
                        stderr = None;
                    }
                }
                // Ctrl-C is for the shell.
                _ = self.signals.interrupt.recv() => {}
                _ = self.signals.terminate.recv() => {
                    end_child(&mut child).await;
                    return Ok(ShellEnd::Signal(libc::SIGTERM));
                }
                _ = self.signals.hangup.recv() => {
                    end_child(&mut child).await;
                    return Ok(ShellEnd::Signal(libc::SIGHUP));
                }
                error = self.tasks.failed() => {
                    end_child(&mut child).await;
                    return Err(TuiError::Internal(error.to_string()));
                }
                Some(message) = self.messages.recv() => {
                    self.apply(message);
                }
            }
        };
        while self.signals.interrupt.recv().now_or_never().flatten().is_some() {}
        // Something the shell started may still hold the pipe, so the wait is bounded.
        let _ = timeout(STDERR_GRACE, async { while keep_tail(&mut stderr, &mut tail).await {} }).await;
        let error = match status {
            Ok(status) if status.success() => None,
            Ok(_) => complaint(&tail),
            Err(error) => Some(format!("waiting for the shell: {error}")),
        };
        Ok(ShellEnd::Done(error))
    }
}

fn shell_command(tug_exe: &Path, id: &str) -> Command {
    let mut command = Command::new(tug_exe);
    command.args(["exec", "-it", id, "sh"]).stderr(Stdio::piped()).kill_on_drop(true);
    command
}

/// Reads some of `pipe` into `tail`, keeping its end. False once there is nothing more to read.
/// Cancelling it loses nothing.
async fn keep_tail<R: AsyncRead + Unpin>(pipe: &mut Option<R>, tail: &mut Vec<u8>) -> bool {
    let Some(pipe) = pipe else { return false };
    let mut chunk = [0; 1024];
    match pipe.read(&mut chunk).await {
        Ok(0) | Err(_) => false,
        Ok(n) => {
            tail.extend_from_slice(&chunk[..n]);
            tail.drain(..tail.len().saturating_sub(STDERR_TAIL));
            true
        }
    }
}

/// What a failed shell wrote, without the prefix the CLI puts on its errors.
fn complaint(stderr: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    let text = text.strip_prefix("Error: ").unwrap_or(text);
    (!text.is_empty()).then(|| text.to_string())
}

/// Asks the child to end, so that it restores the terminal; kills it if it doesn't.
async fn end_child(child: &mut Child) {
    if let Some(pid) = child.id().and_then(|pid| libc::pid_t::try_from(pid).ok()) {
        // SAFETY: the child has not been waited for, so the PID is still its own.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    if timeout(CHILD_GRACE, child.wait()).await.is_err() {
        // Fails only if the child has ended meanwhile.
        let _ = child.kill().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complaint_drops_the_prefix_and_blank_output() {
        assert_eq!(complaint(b"Error: no sh\n").as_deref(), Some("no sh"));
        assert_eq!(complaint(b"odd\n").as_deref(), Some("odd"));
        assert_eq!(complaint(b" \n"), None);
    }

    #[tokio::test]
    async fn keep_tail_keeps_the_end() {
        let data = [vec![b'a'; STDERR_TAIL], b"end".to_vec()].concat();
        let mut pipe = Some(data.as_slice());
        let mut tail = Vec::new();
        while keep_tail(&mut pipe, &mut tail).await {}
        assert_eq!(tail.len(), STDERR_TAIL);
        assert!(tail.ends_with(b"aend"));
    }
}
