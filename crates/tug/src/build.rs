//! `tug build`: reading the Dockerfile and context, uploading them, and printing the build's progress.
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use clap::Args;
use futures::StreamExt;
use tug_api::build::{BuildEvent, BuildRequest, CONTENT_TYPE};
use tug_client::build as context;
use tug_client::client::{Client, ndjson};

use super::{fail, print_err};

const UNSUPPORTED_SOURCE: &str = "tug build: building from stdin or a URL is not supported yet";

#[derive(Debug, Clone, Args)]
pub struct BuildArgs {
    /// Name the image (`name[:tag]`), repeatable.
    #[arg(short = 't', long = "tag", value_name = "NAME[:TAG]")]
    pub tag: Vec<String>,
    /// The Dockerfile (default `PATH/Dockerfile`).
    #[arg(short = 'f', long = "file", value_name = "FILE")]
    pub file: Option<PathBuf>,
    /// Set a build argument (`KEY=VALUE`, or `KEY` to copy it from this shell), repeatable.
    #[arg(long = "build-arg", value_name = "KEY[=VALUE]")]
    pub build_arg: Vec<String>,
    /// Stop at this build stage.
    #[arg(long, value_name = "STAGE")]
    pub target: Option<String>,
    /// Do not use the build cache.
    #[arg(long)]
    pub no_cache: bool,
    /// Print only the image ID, and the build's output if it fails.
    #[arg(short, long)]
    pub quiet: bool,
    /// Network for RUN steps: bridge or none.
    #[arg(long, value_name = "MODE")]
    pub network: Option<String>,
    /// The directory holding the files to build from.
    #[arg(value_name = "PATH")]
    pub path: String,
}

impl BuildArgs {
    fn check_source(&self) -> Result<(), String> {
        let url = ["http://", "https://", "git@", "github.com/"].iter().any(|p| self.path.starts_with(p));
        let stdin = self.path == "-" || self.file.as_deref() == Some(Path::new("-"));
        if url || stdin { Err(UNSUPPORTED_SOURCE.to_string()) } else { Ok(()) }
    }

    /// `-f`, relative to the current directory, else `PATH/Dockerfile`.
    fn dockerfile(&self) -> PathBuf {
        self.file.clone().unwrap_or_else(|| Path::new(&self.path).join("Dockerfile"))
    }

    /// The `--build-arg` flags. `KEY` alone takes its value from `env`, and is dropped if it has none.
    fn build_args(&self, env: impl Fn(&str) -> Option<OsString>) -> Result<BTreeMap<String, String>, String> {
        let mut out = BTreeMap::new();
        for arg in &self.build_arg {
            if arg.is_empty() || arg.starts_with('=') {
                return Err(format!("invalid build argument: {arg:?}"));
            }
            match arg.split_once('=') {
                Some((key, value)) => {
                    out.insert(key.to_string(), value.to_string());
                }
                None => {
                    if let Some(value) = env(arg) {
                        out.insert(arg.clone(), value.to_string_lossy().into_owned());
                    }
                }
            }
        }
        Ok(out)
    }
}

/// Everything that is read before the upload starts. Blocking.
fn prepare(args: &BuildArgs) -> Result<(BuildRequest, context::Context), String> {
    args.check_source()?;
    let build_args = args.build_args(|k| std::env::var_os(k))?;
    let root = Path::new(&args.path);
    if !root.is_dir() {
        return Err(format!("unable to prepare context: path \"{}\" not found", args.path));
    }
    let path = args.dockerfile();
    let dockerfile = fs::read_to_string(&path).map_err(|e| {
        let abs = std::path::absolute(&path).unwrap_or_else(|_| path.clone());
        let abs = abs.display();
        if e.kind() == io::ErrorKind::NotFound {
            format!(
                "unable to prepare context: unable to evaluate symlinks in Dockerfile path: \
                 lstat {abs}: no such file or directory"
            )
        } else {
            format!("unable to prepare context: reading {abs}: {e}")
        }
    })?;
    let ignore = context::read_ignore(root, &path).map_err(|e| e.to_string())?;
    let ctx = context::walk(root, &ignore).map_err(|e| e.to_string())?;
    let req = BuildRequest {
        dockerfile,
        dockerfile_name: path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned(),
        tags: args.tag.clone(),
        build_args,
        target: args.target.clone(),
        no_cache: args.no_cache,
        network: args.network.clone(),
    };
    Ok((req, ctx))
}

/// Docker's `units.HumanSize`: decimal units, four significant digits (`2.048kB`).
fn context_size(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "kB", "MB", "GB", "TB", "PB", "EB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    let decimals = match value {
        v if v >= 1000.0 => 0,
        v if v >= 100.0 => 1,
        v if v >= 10.0 => 2,
        _ => 3,
    };
    let mut text = format!("{value:.decimals$}");
    if text.contains('.') {
        text.truncate(text.trim_end_matches('0').trim_end_matches('.').len());
    }
    format!("{text}{}", UNITS[unit])
}

/// Prints the build's events. With `quiet`, everything but the image ID is held back, and written to
/// stderr only if the build fails.
struct Renderer<'a> {
    quiet: bool,
    held: String,
    out: &'a mut dyn Write,
    err: &'a mut dyn Write,
}

impl<'a> Renderer<'a> {
    fn new(quiet: bool, out: &'a mut dyn Write, err: &'a mut dyn Write) -> Self {
        Self { quiet, held: String::new(), out, err }
    }

    /// Builder output. A closed stdout (`| head`) is ignored: the build goes on, so that the exit
    /// code still says how it went.
    fn text(&mut self, text: &str) {
        if self.quiet {
            self.held.push_str(text);
        } else {
            let _ = self.out.write_all(text.as_bytes()).and_then(|()| self.out.flush());
        }
    }

    /// The exit code, once `event` is the last one.
    fn event(&mut self, event: BuildEvent) -> Option<i32> {
        match event {
            BuildEvent::Status { text } | BuildEvent::Output { text } => self.text(&text),
            BuildEvent::Warning { message } => self.text(&format!("[Warning] {message}\n")),
            BuildEvent::Done { image_id, .. } => {
                if self.quiet
                    && let Err(e) = writeln!(self.out, "{image_id}").and_then(|()| self.out.flush())
                    && e.kind() != io::ErrorKind::BrokenPipe
                {
                    let _ = writeln!(self.err, "Error: writing to stdout: {e}");
                    return Some(1);
                }
                return Some(0);
            }
            BuildEvent::Error { message, code } => {
                // `main` keeps the low byte, which must not read as success.
                return Some(self.failed(&message, code.filter(|c| c & 0xff != 0).unwrap_or(1)));
            }
        }
        None
    }

    fn failed(&mut self, message: &str, code: i32) -> i32 {
        let _ = self.err.write_all(self.held.as_bytes());
        let _ = writeln!(self.err, "{message}");
        let _ = self.err.flush();
        code
    }
}

/// Ctrl-C needs no handling: SIGINT kills the CLI, and the daemon cancels the build when the
/// connection closes.
pub async fn run(client: &Client, args: BuildArgs) -> i32 {
    let quiet = args.quiet;
    let (req, ctx) = match tokio::task::spawn_blocking(move || prepare(&args)).await {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(e)) => {
            eprintln!("{e}");
            return 1;
        }
        Err(e) => {
            print_err(&format!("reading the build context: {e}"));
            return 1;
        }
    };
    let (mut out, mut err) = (io::stdout(), io::stderr());
    let mut render = Renderer::new(quiet, &mut out, &mut err);
    for message in &ctx.warnings {
        render.event(BuildEvent::Warning { message: message.clone() });
    }
    let (body, sent) = context::body(&req, ctx);
    let reply = match client.post_stream("/build", CONTENT_TYPE, body).await {
        Ok(reply) => reply,
        Err(e) => return fail(&e, false),
    };
    // The daemon answers once it has read the whole context, so the count is complete.
    if !quiet {
        let size = context_size(sent.load(Ordering::Relaxed));
        render.text(&format!("Sending build context to tug daemon  {size}\n"));
    }
    let mut events = Box::pin(ndjson::<BuildEvent, _>(reply));
    while let Some(event) = events.next().await {
        match event {
            Ok(event) => {
                if let Some(code) = render.event(event) {
                    return code;
                }
            }
            Err(e) => return render.failed(&format!("Error: {e}"), 1),
        }
    }
    render.failed("Error: the build ended without a final status", 1)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::{Cli, Command};

    fn args(argv: &[&str]) -> BuildArgs {
        match Cli::try_parse_from([&["tug", "build"], argv].concat()).unwrap().command {
            Command::Build(a) => a,
            other => panic!("expected build, got {other:?}"),
        }
    }

    #[test]
    fn flags_parse() {
        let a = args(&[
            "-t",
            "a",
            "--tag",
            "b:1",
            "-f",
            "x/Dockerfile.dev",
            "--build-arg",
            "A=1=2",
            "--build-arg",
            "B",
            "--build-arg",
            "UNSET",
            "--build-arg",
            "C=",
            "--target",
            "build",
            "--no-cache",
            "-q",
            "--network",
            "none",
            "ctx",
        ]);
        assert_eq!(a.tag, ["a", "b:1"]);
        assert_eq!(a.file.as_deref(), Some(Path::new("x/Dockerfile.dev")));
        assert_eq!(a.target.as_deref(), Some("build"));
        assert!(a.no_cache && a.quiet);
        assert_eq!(a.network.as_deref(), Some("none"));
        assert_eq!(a.path, "ctx");
        let built = a.build_args(|k| (k == "B").then(|| "from-env".into())).unwrap();
        let want = [("A", "1=2"), ("B", "from-env"), ("C", "")].map(|(k, v)| (k.to_string(), v.to_string()));
        assert_eq!(built, BTreeMap::from(want));

        let a = args(&["."]);
        assert!(a.tag.is_empty() && !a.quiet && !a.no_cache && a.network.is_none());
        assert!(args(&["--build-arg", "=v", "."]).build_args(|_| None).is_err());
        assert!(Cli::try_parse_from(["tug", "build"]).is_err());
    }

    #[test]
    fn stdin_and_urls_are_refused() {
        for path in ["-", "http://x/y.git", "https://x/y", "git@github.com:a/b", "github.com/a/b"] {
            let a = BuildArgs { path: path.into(), ..args(&["."]) };
            assert_eq!(a.check_source(), Err(UNSUPPORTED_SOURCE.to_string()), "{path}");
        }
        assert!(args(&["-f", "-", "."]).check_source().is_err());
        assert_eq!(args(&["./github.com"]).check_source(), Ok(()));
    }

    #[test]
    fn dockerfile_path() {
        assert_eq!(args(&["some/dir"]).dockerfile(), Path::new("some/dir/Dockerfile"));
        // `-f` is relative to the current directory, not to PATH.
        assert_eq!(args(&["-f", "other/D", "some/dir"]).dockerfile(), Path::new("other/D"));
    }

    #[test]
    fn missing_context_and_dockerfile() {
        let e = prepare(&args(&["/no/such/dir"])).unwrap_err();
        assert_eq!(e, "unable to prepare context: path \"/no/such/dir\" not found");
        let e = prepare(&args(&["-f", "/no/such/Dockerfile", "."])).unwrap_err();
        assert_eq!(
            e,
            "unable to prepare context: unable to evaluate symlinks in Dockerfile path: \
             lstat /no/such/Dockerfile: no such file or directory"
        );
    }

    fn render(quiet: bool, events: Vec<BuildEvent>) -> (String, String, Option<i32>) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut r = Renderer::new(quiet, &mut out, &mut err);
        let code = events.into_iter().find_map(|e| r.event(e));
        (String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap(), code)
    }

    fn status(text: &str) -> BuildEvent {
        BuildEvent::Status { text: text.into() }
    }

    fn recorded(last: BuildEvent) -> Vec<BuildEvent> {
        vec![
            BuildEvent::Warning { message: "careful".into() },
            status("Step 1/2 : FROM a\n"),
            status(" ---> 1a2b3c4d5e6f\n"),
            status("Step 2/2 : RUN x\n"),
            BuildEvent::Output { text: "par".into() },
            BuildEvent::Output { text: "tial\n".into() },
            last,
        ]
    }

    const PRINTED: &str = "[Warning] careful\nStep 1/2 : FROM a\n ---> 1a2b3c4d5e6f\nStep 2/2 : RUN x\npartial\n";

    fn done() -> BuildEvent {
        BuildEvent::Done { image_id: "sha256:ab".into(), tags: vec![] }
    }

    fn error(code: Option<i32>) -> BuildEvent {
        BuildEvent::Error { message: "boom".into(), code }
    }

    #[test]
    fn rendering() {
        assert_eq!(render(false, recorded(done())), (PRINTED.into(), String::new(), Some(0)));
        assert_eq!(render(false, recorded(error(Some(3)))), (PRINTED.into(), "boom\n".into(), Some(3)));
        assert_eq!(render(false, recorded(error(None))).2, Some(1));
        assert_eq!(render(false, recorded(error(Some(256)))).2, Some(1));
    }

    #[test]
    fn quiet_rendering() {
        assert_eq!(render(true, recorded(done())), ("sha256:ab\n".into(), String::new(), Some(0)));
        let failed = (String::new(), format!("{PRINTED}boom\n"), Some(3));
        assert_eq!(render(true, recorded(error(Some(3)))), failed);
    }

    #[test]
    fn context_sizes() {
        assert_eq!(context_size(0), "0B");
        assert_eq!(context_size(999), "999B");
        assert_eq!(context_size(2048), "2.048kB");
        assert_eq!(context_size(1_500_000), "1.5MB");
        assert_eq!(context_size(123_456_789), "123.5MB");
        assert_eq!(context_size(100_000), "100kB");
    }
}
