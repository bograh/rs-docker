//! `tug build`, the real binary, against a fake daemon that answers one build.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tug_api::build::BuildRequest;

const TUG: &str = env!("CARGO_BIN_EXE_tug");

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("tug-build-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("ctx")).unwrap();
        fs::write(path.join("ctx/Dockerfile"), "FROM a\n").unwrap();
        fs::write(path.join("ctx/hello.txt"), "hi\n").unwrap();
        fs::write(path.join("ctx/skip.log"), "no\n").unwrap();
        fs::write(path.join("ctx/.dockerignore"), "*.log\n").unwrap();
        Self(path)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(TUG);
        command.arg("build").args(args).current_dir(&self.0).env("TUG_HOST", self.0.join("tug.sock"));
        command
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// One accepted `POST /v1/build`: the request, the context tar, and the connection to answer on.
struct Build {
    head: String,
    request: BuildRequest,
    tar: Vec<u8>,
    conn: UnixStream,
}

/// The chunked request body.
fn read_body(reader: &mut BufReader<UnixStream>) -> Vec<u8> {
    let mut body = Vec::new();
    loop {
        let mut size = String::new();
        reader.read_line(&mut size).unwrap();
        let size = usize::from_str_radix(size.trim(), 16).unwrap();
        let mut chunk = vec![0; size + 2];
        reader.read_exact(&mut chunk).unwrap();
        if size == 0 {
            return body;
        }
        body.extend_from_slice(&chunk[..size]);
    }
}

fn accept(listener: &UnixListener) -> Build {
    let (conn, _) = listener.accept().unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut reader = BufReader::new(conn.try_clone().unwrap());
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut head).unwrap(), 0, "the request ended early: {head}");
    }
    let body = read_body(&mut reader);
    let len = u32::from_be_bytes(body[..4].try_into().unwrap()) as usize;
    let request = serde_json::from_slice(&body[4..4 + len]).unwrap();
    Build { head, request, tar: body[4 + len..].to_vec(), conn }
}

fn listen(dir: &Path) -> UnixListener {
    UnixListener::bind(dir.join("tug.sock")).unwrap()
}

/// Answers one build with `status` and `body`, and hands back what was asked.
fn serve(dir: &TempDir, status: &'static str, body: &'static str) -> JoinHandle<Build> {
    let listener = listen(&dir.0);
    thread::spawn(move || {
        let mut build = accept(&listener);
        let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        build.conn.write_all(head.as_bytes()).unwrap();
        build.conn.write_all(body.as_bytes()).unwrap();
        build
    })
}

fn text(output: &Output) -> (Option<i32>, String, String) {
    let utf8 = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
    (output.status.code(), utf8(&output.stdout), utf8(&output.stderr))
}

#[test]
fn builds_and_prints_the_progress() {
    let dir = TempDir::new("ok");
    let daemon = serve(
        &dir,
        "200 OK",
        concat!(
            "{\"type\":\"status\",\"text\":\"Step 1/1 : FROM a\\n\"}\n",
            "\n",
            "{\"type\":\"done\",\"image_id\":\"sha256:ab\",\"tags\":[\"x:latest\"]}\n",
        ),
    );
    let output = dir.command(&["-t", "x", "--build-arg", "FROM_ENV", "ctx"]).env("FROM_ENV", "v").output().unwrap();
    let build = daemon.join().unwrap();
    assert!(build.head.starts_with("POST /v1/build HTTP/1.1\r\n"), "{}", build.head);
    assert!(build.head.contains("content-type: application/vnd.tug.build\r\n"), "{}", build.head);
    assert_eq!(build.request.dockerfile, "FROM a\n");
    assert_eq!(build.request.dockerfile_name, "Dockerfile");
    assert_eq!(build.request.tags, ["x"]);
    assert_eq!(build.request.build_args["FROM_ENV"], "v");
    let has = |name: &str| build.tar.windows(name.len()).any(|w| w == name.as_bytes());
    assert!(has("hello.txt") && !has("skip.log"));
    // The tar is under 10 kB here, so the size is exact to the byte.
    let size = format!("{:.3}", build.tar.len() as f64 / 1000.0);
    let size = size.trim_end_matches('0').trim_end_matches('.');
    let stdout = format!("Sending build context to tug daemon  {size}kB\nStep 1/1 : FROM a\n");
    assert_eq!(text(&output), (Some(0), stdout, String::new()));
}

#[test]
fn a_failed_run_gives_its_exit_code() {
    let dir = TempDir::new("fail");
    let daemon = serve(
        &dir,
        "200 OK",
        concat!(
            "{\"type\":\"output\",\"text\":\"oh\\n\"}\n",
            "{\"type\":\"error\",\"message\":\"The command failed\",\"code\":7}\n",
        ),
    );
    let output = dir.command(&["-q", "ctx"]).output().unwrap();
    daemon.join().unwrap();
    assert_eq!(text(&output), (Some(7), String::new(), "oh\nThe command failed\n".into()));
}

#[test]
fn a_stream_without_an_end_fails() {
    let dir = TempDir::new("cut");
    let daemon = serve(&dir, "200 OK", "\n");
    let output = dir.command(&["-q", "ctx"]).output().unwrap();
    daemon.join().unwrap();
    assert_eq!(text(&output), (Some(1), String::new(), "Error: the build ended without a final status\n".into()));
}

#[test]
fn an_http_error_exits_1() {
    let dir = TempDir::new("http");
    let daemon = serve(&dir, "400 Bad Request", "{\"code\":\"invalid\",\"message\":\"dockerfile parse error\"}");
    let output = dir.command(&["ctx"]).output().unwrap();
    daemon.join().unwrap();
    assert_eq!(text(&output), (Some(1), String::new(), "Error: dockerfile parse error\n".into()));
}

#[test]
fn local_errors_need_no_daemon() {
    let dir = TempDir::new("local");
    let output = dir.command(&["https://example.com/r.git"]).output().unwrap();
    let want = "tug build: building from stdin or a URL is not supported yet\n";
    assert_eq!(text(&output), (Some(1), String::new(), want.into()));
}

#[test]
fn ctrl_c_closes_the_connection() {
    let dir = TempDir::new("int");
    let listener = listen(&dir.0);
    let child = dir.command(&["ctx"]).stdout(Stdio::piped()).spawn().unwrap();
    let mut build = accept(&listener);
    build.conn.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
    let mut child = child;
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    assert!(line.starts_with("Sending build context"), "{line}");
    // SAFETY: kill only sends a signal, to the child this test spawned and has not yet reaped.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) }, 0);
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGINT));
    assert_eq!(build.conn.read(&mut [0; 1]).unwrap(), 0);
}
