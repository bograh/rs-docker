//! `tug tui`, the real binary, on a pseudo-terminal against a fake daemon.
//!
//! Waiting on the terminal blocks the test's thread; the daemon runs on the runtime's workers.

use std::path::Path;
use std::process::{Command, Stdio};

use tug_api::ApiError;
use tug_api::container::{ContainerState, ContainerStatus, ContainerSummary, PortMapping};
use tug_tui::testing::{FakeDaemon, Pty};

const TUG: &str = env!("CARGO_BIN_EXE_tug");
const ID: &str = "0123456789abcdef0123456789abcdef";
const UP: &str = "\x1b[?1049h";

fn web() -> ContainerSummary {
    ContainerSummary {
        id: ID.into(),
        name: "web".into(),
        image: "nginx:latest".into(),
        image_id: "sha256:abc".into(),
        command: "nginx".into(),
        created: 0,
        state: ContainerState {
            status: ContainerStatus::Running,
            pid: Some(1),
            started_at: Some(0),
            finished_at: None,
            exit_code: None,
            signal: None,
            oom_killed: false,
            error: None,
            ip_address: None,
            restart_count: 0,
            manually_stopped: false,
            health: None,
        },
        ports: vec!["8080:80".parse::<PortMapping>().unwrap()],
    }
}

fn daemon() -> FakeDaemon {
    let daemon = FakeDaemon::new().unwrap();
    daemon.set_containers(vec![web()]);
    daemon
}

fn command(daemon: &FakeDaemon) -> Command {
    let mut command = Command::new(TUG);
    command.arg("tui").env("TUG_HOST", daemon.socket()).env("TERM", "xterm").env_remove("NO_COLOR");
    command
}

/// The interface, running and showing the container.
fn start(daemon: &FakeDaemon) -> Pty {
    let pty = Pty::spawn(command(daemon), 80, 24).unwrap();
    pty.wait_for("● connected");
    pty.wait_for("nginx:latest");
    pty
}

/// The program has ended, and the terminal is as it was before it started.
fn assert_restored(pty: &mut Pty, code: i32) {
    let status = pty.wait();
    assert_eq!(status.code(), Some(code), "screen:\n{}", pty.contents());
    assert_eq!(pty.settings(), pty.initial_settings());
    assert!(!pty.alternate_screen(), "still on the alternate screen");
    assert!(!pty.cursor_hidden(), "the cursor is still hidden");
}

/// What the program has written since `from`.
fn since(pty: &Pty, from: usize) -> String {
    String::from_utf8_lossy(&pty.output()[from..]).into_owned()
}

/// Opens a shell with `e` and waits for its prompt. Returns where its output began.
fn open_shell(pty: &mut Pty) -> usize {
    let from = pty.output().len();
    pty.send("e");
    pty.wait_until("the prompt", |pty| since(pty, from).contains("sh$ "));
    assert!(!pty.alternate_screen());
    from
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lists_containers_and_quits() {
    let daemon = daemon();
    let mut pty = start(&daemon);
    assert!(pty.alternate_screen());
    pty.send("q");
    assert_restored(&mut pty, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_quits() {
    let daemon = daemon();
    let mut pty = start(&daemon);
    pty.send("\x03");
    assert_restored(&mut pty, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_round_trip_loses_no_keys() {
    let daemon = daemon();
    let mut pty = start(&daemon);
    for round in 0..20 {
        open_shell(&mut pty);
        let word = format!("word-{round}-end");
        pty.send(&format!("{word}\r"));
        // The echo, then the next prompt below it.
        pty.wait_until("the echo", |pty| pty.contents().contains(&format!("{word}\nsh$")));
        assert_eq!(pty.contents().matches(&word).count(), 1, "screen:\n{}", pty.contents());
        let back = pty.output().len();
        pty.send("exit\r");
        pty.wait_until("the interface", |pty| since(pty, back).contains(UP) && pty.contents().contains("nginx:latest"));
        // The very next key is the interface's.
        pty.send("?");
        pty.wait_for("this help");
        pty.send("x");
        pty.wait_until("the list", |pty| pty.contents().contains("nginx:latest"));
    }
    pty.send("q");
    assert_restored(&mut pty, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keys_typed_with_the_shell_key_do_not_act_later() {
    let daemon = daemon();
    let mut pty = start(&daemon);
    // Sent together with `e`, the `?` is most likely read before the shell has the terminal.
    let from = pty.output().len();
    pty.send("e?");
    pty.wait_until("the prompt", |pty| since(pty, from).contains("sh$ "));
    let back = pty.output().len();
    pty.send("exit\r");
    pty.wait_until("the interface", |pty| since(pty, back).contains(UP) && pty.contents().contains("nginx:latest"));
    // Had the `?` opened the help, `2` would only close it again.
    pty.send("2");
    pty.wait_for("REPOSITORY");
    pty.send("q");
    assert_restored(&mut pty, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_error_is_shown() {
    let daemon = daemon();
    let error = ApiError::invalid("sh: not found in the image").with_exit_code(127);
    daemon.fail(&format!("POST /containers/{ID}/exec"), error);
    let mut pty = start(&daemon);
    pty.send("e");
    pty.wait_for("sh: not found in the image");
    assert!(pty.alternate_screen());
    assert!(!pty.contents().contains("Error:"), "screen:\n{}", pty.contents());
    pty.send("q");
    assert_restored(&mut pty, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_restores_terminal() {
    let daemon = daemon();
    let mut pty = start(&daemon);
    pty.signal(libc::SIGTERM);
    assert_restored(&mut pty, 143);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_during_a_shell_restores_terminal() {
    let daemon = daemon();
    let mut pty = start(&daemon);
    open_shell(&mut pty);
    assert_ne!(pty.settings(), pty.initial_settings(), "the shell is in raw mode");
    pty.signal(libc::SIGTERM);
    assert_restored(&mut pty, 143);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resize_redraws() {
    let daemon = daemon();
    let mut pty = start(&daemon);
    pty.wait_for("PORTS");
    pty.resize(30, 8);
    pty.wait_for("Window too small");
    pty.resize(120, 40);
    pty.wait_for("PORTS");
    pty.wait_for("? help");
    pty.send("q");
    assert_restored(&mut pty, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn not_a_terminal_fails() {
    let daemon = daemon();
    let mut command = command(&daemon);
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&output.stderr), "Error: tug tui needs a terminal\n");
    assert!(output.stdout.is_empty());
}

#[test]
fn daemon_down_fails_before_full_screen() {
    // Nothing creates a socket here.
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let mut command = Command::new(TUG);
    command.arg("tui").env("TUG_HOST", dir.join("nothing.sock"));
    let mut pty = Pty::spawn(command, 200, 24).unwrap();
    let status = pty.wait();
    assert_eq!(status.code(), Some(1));
    let output = String::from_utf8_lossy(&pty.output()).into_owned();
    assert!(output.starts_with("Error: cannot connect to the tug daemon at "), "{output:?}");
    assert!(!output.contains('\x1b'), "{output:?}");
    assert_eq!(pty.settings(), pty.initial_settings());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quitting_during_a_pull_says_so() {
    let daemon = daemon();
    let mut pty = start(&daemon);
    pty.send("2");
    pty.wait_for("REPOSITORY");
    pty.send("p");
    pty.wait_for("Pull image:");
    pty.send("alpine\r");
    pty.wait_for("Pulling alpine");
    pty.send("q");
    assert_restored(&mut pty, 0);
    assert!(pty.contents().contains("Still pulling alpine in the background."), "screen:\n{}", pty.contents());
}
