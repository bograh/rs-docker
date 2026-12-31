//! `tug volume`: create, list, inspect, remove and prune volumes.
use std::io::{self, BufRead};

use clap::Subcommand;
use tug_api::volume::{Volume, VolumeCreate, VolumePrune, VolumePruneResponse};
use tug_client::client::{Client, encode_segment};
use tug_client::format::{human_size, table};

use crate::{emit, fail, for_each, print_err, print_json};

#[derive(Debug, Subcommand)]
pub enum VolumeCommand {
    /// Create a volume and print its name.
    Create {
        /// Leave out for an anonymous volume.
        name: Option<String>,
    },
    /// List volumes.
    Ls {
        /// Only show volume names.
        #[arg(short, long)]
        quiet: bool,
    },
    /// Show low-level information on volumes, as a JSON array.
    Inspect {
        #[arg(required = true)]
        volumes: Vec<String>,
    },
    /// Remove volumes that no container uses.
    Rm {
        #[arg(required = true)]
        volumes: Vec<String>,
    },
    /// Remove unused anonymous volumes.
    Prune {
        /// Remove unused named volumes too.
        #[arg(short, long)]
        all: bool,
        /// Don't ask for confirmation.
        #[arg(short, long)]
        force: bool,
    },
}

fn volume_path(name: &str) -> String {
    format!("/volumes/{}", encode_segment(name))
}

pub async fn run(client: &Client, command: VolumeCommand) -> i32 {
    match command {
        VolumeCommand::Create { name } => {
            match client.post::<_, Volume>("/volumes", Some(&VolumeCreate { name })).await {
                Ok(v) => {
                    outln!("{}", v.name);
                    0
                }
                Err(e) => fail(&e, false),
            }
        }
        VolumeCommand::Ls { quiet } => match client.get::<Vec<Volume>>("/volumes").await {
            Ok(volumes) => {
                out!("{}", ls_output(&volumes, quiet));
                0
            }
            Err(e) => fail(&e, false),
        },
        VolumeCommand::Inspect { volumes } => inspect(client, &volumes).await,
        VolumeCommand::Rm { volumes } => {
            for_each(&volumes, |v| async move {
                client.delete::<()>(&volume_path(&v)).await?;
                Ok(v)
            })
            .await
        }
        VolumeCommand::Prune { all, force } => prune(client, all, force).await,
    }
}

async fn inspect(client: &Client, names: &[String]) -> i32 {
    let mut found = Vec::new();
    let mut failed = false;
    for name in names {
        match client.get::<serde_json::Value>(&volume_path(name)).await {
            Ok(v) => found.push(v),
            Err(e) => {
                print_err(&e);
                failed = true;
            }
        }
    }
    let code = print_json(&found);
    if failed { 1 } else { code }
}

fn ls_output(volumes: &[Volume], quiet: bool) -> String {
    if quiet {
        return volumes.iter().map(|v| format!("{}\n", v.name)).collect();
    }
    let rows: Vec<Vec<String>> = volumes.iter().map(|v| vec!["local".to_string(), v.name.clone()]).collect();
    table(&["DRIVER", "VOLUME NAME"], &rows)
}

async fn prune(client: &Client, all: bool, force: bool) -> i32 {
    if !force {
        out!("{}", prune_prompt(all));
        if !confirmed(&mut io::stdin().lock()) {
            return 0;
        }
    }
    match client.post::<_, VolumePruneResponse>("/volumes/prune", Some(&VolumePrune { all })).await {
        Ok(done) => {
            out!("{}", prune_output(&done));
            0
        }
        Err(e) => fail(&e, false),
    }
}

fn prune_prompt(all: bool) -> String {
    let which = if all { "all" } else { "anonymous" };
    format!(
        "WARNING! This will remove {which} local volumes not used by at least one container.\n\
         Are you sure you want to continue? [y/N] "
    )
}

/// Whether the next line of `input` says yes. No input (or an unreadable one) means no; then
/// a newline is printed, so the shell prompt doesn't follow `[y/N]` on its line.
fn confirmed(input: &mut impl BufRead) -> bool {
    let mut answer = String::new();
    match input.read_line(&mut answer) {
        Ok(n) if n > 0 => matches!(answer.trim(), "y" | "Y" | "yes"),
        _ => {
            outln!();
            false
        }
    }
}

fn prune_output(done: &VolumePruneResponse) -> String {
    let mut out = String::new();
    if !done.removed.is_empty() {
        out.push_str("Deleted Volumes:\n");
        for name in &done.removed {
            out.push_str(name);
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str(&format!("Total reclaimed space: {}\n", human_size(done.space_reclaimed)));
    out
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, Read, Write};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;

    use clap::Parser;

    use super::*;
    use crate::{Cli, Command, run_command};

    fn volume(name: &str) -> Volume {
        Volume {
            name: name.into(),
            created: 1,
            anonymous: false,
            mountpoint: format!("/var/lib/tug/volumes/{name}/_data"),
            in_use_by: Vec::new(),
        }
    }

    /// Run `argv` against a fake daemon which gives `reply` to each of `requests` requests.
    /// Returns the exit code and each request as `METHOD path [body]`.
    async fn send(argv: &[&str], requests: usize, status: &str, reply: &str) -> (i32, Vec<String>) {
        let tag = argv.join("-").replace(['/', ' '], "_");
        let sock: PathBuf = std::env::temp_dir().join(format!("tug-{}-{tag}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
            reply.len()
        );
        let server = std::thread::spawn(move || {
            (0..requests)
                .map(|_| {
                    let mut stream = listener.accept().unwrap().0;
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let mut request = line.trim_end().trim_end_matches(" HTTP/1.1").to_string();
                    let mut length = 0;
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).unwrap();
                        if header.trim_end().is_empty() {
                            break;
                        }
                        if let Some(v) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                            length = v.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    if !body.is_empty() {
                        request = format!("{request} {}", String::from_utf8(body).unwrap());
                    }
                    stream.write_all(response.as_bytes()).unwrap();
                    request
                })
                .collect::<Vec<_>>()
        });
        let command: Command = Cli::try_parse_from(argv).unwrap().command;
        let code = run_command(&Client::new(sock.clone()), command).await;
        let seen = server.join().unwrap();
        let _ = std::fs::remove_file(&sock);
        (code, seen)
    }

    #[tokio::test]
    async fn subcommands_build_their_requests() {
        let one = serde_json::to_string(&volume("db")).unwrap();
        let (code, seen) = send(&["tug", "volume", "create", "db"], 1, "200 OK", &one).await;
        assert_eq!((code, seen), (0, vec![r#"POST /v1/volumes {"name":"db"}"#.to_string()]));
        let (_, seen) = send(&["tug", "volume", "create"], 1, "200 OK", &one).await;
        assert_eq!(seen, ["POST /v1/volumes {}"]);
        let (code, seen) = send(&["tug", "volume", "ls", "-q"], 1, "200 OK", "[]").await;
        assert_eq!((code, seen), (0, vec!["GET /v1/volumes".to_string()]));
        let (code, seen) = send(&["tug", "volume", "inspect", "db", "a/b?"], 2, "200 OK", &one).await;
        assert_eq!(code, 0);
        assert_eq!(seen, ["GET /v1/volumes/db", "GET /v1/volumes/a%2Fb%3F"]);
        let (code, seen) = send(&["tug", "volume", "rm", "a", "b"], 2, "204 No Content", "").await;
        assert_eq!(code, 0);
        assert_eq!(seen, ["DELETE /v1/volumes/a", "DELETE /v1/volumes/b"]);
        let empty = r#"{"removed":[],"space_reclaimed":0}"#;
        let (code, seen) = send(&["tug", "volume", "prune", "-f"], 1, "200 OK", empty).await;
        assert_eq!((code, seen), (0, vec![r#"POST /v1/volumes/prune {"all":false}"#.to_string()]));
        let (_, seen) = send(&["tug", "volume", "prune", "-af"], 1, "200 OK", empty).await;
        assert_eq!(seen, [r#"POST /v1/volumes/prune {"all":true}"#]);
    }

    #[tokio::test]
    async fn attached_run_rm_removes_anonymous_volumes() {
        // Every reply is the create response, so `start` fails to decode it: the attached
        // `--rm` path then removes the container, with its anonymous volumes.
        let created = r#"{"id":"abc","name":"x"}"#;
        let (code, seen) = send(&["tug", "run", "--rm", "-v", "/data", "img"], 3, "200 OK", created).await;
        assert_ne!(code, 0);
        assert!(seen[0].starts_with("POST /v1/containers {"), "{seen:?}");
        assert_eq!(seen[1..], ["POST /v1/containers/abc/start", "DELETE /v1/containers/abc?force=true&volumes=true"]);
    }

    #[tokio::test]
    async fn rm_carries_on_after_an_error() {
        let error = serde_json::to_string(&tug_api::ApiError::conflict("volume a is in use")).unwrap();
        let (code, seen) = send(&["tug", "volume", "rm", "a", "c"], 2, "409 Conflict", &error).await;
        assert_eq!(code, 1);
        assert_eq!(seen.len(), 2);
    }

    #[tokio::test]
    async fn container_rm_asks_for_volumes() {
        let (code, seen) = send(&["tug", "rm", "-v", "web"], 1, "204 No Content", "").await;
        assert_eq!((code, seen), (0, vec!["DELETE /v1/containers/web?volumes=true".to_string()]));
    }

    #[test]
    fn subcommands_require_names() {
        assert!(Cli::try_parse_from(["tug", "volume"]).is_err());
        assert!(Cli::try_parse_from(["tug", "volume", "rm"]).is_err());
        assert!(Cli::try_parse_from(["tug", "volume", "inspect"]).is_err());
    }

    #[test]
    fn ls_lists_driver_and_name() {
        let volumes = [volume("cache"), volume("db")];
        assert_eq!(ls_output(&volumes, false), "DRIVER   VOLUME NAME\nlocal    cache\nlocal    db\n");
        assert_eq!(ls_output(&volumes, true), "cache\ndb\n");
        assert_eq!(ls_output(&[], false), "DRIVER   VOLUME NAME\n");
        assert_eq!(ls_output(&[], true), "");
    }

    #[test]
    fn prune_prompt_and_output() {
        assert_eq!(
            prune_prompt(false),
            "WARNING! This will remove anonymous local volumes not used by at least one container.\n\
             Are you sure you want to continue? [y/N] "
        );
        assert!(prune_prompt(true).starts_with("WARNING! This will remove all local volumes not used"));
        let done = VolumePruneResponse { removed: vec!["a".into(), "b".into()], space_reclaimed: 1500 };
        assert_eq!(prune_output(&done), "Deleted Volumes:\na\nb\n\nTotal reclaimed space: 1.5kB\n");
        assert_eq!(prune_output(&VolumePruneResponse::default()), "Total reclaimed space: 0B\n");
    }

    #[test]
    fn only_yes_confirms() {
        for yes in ["y\n", "Y\n", "yes\n", "y", " y \n"] {
            assert!(confirmed(&mut yes.as_bytes()), "{yes:?}");
        }
        for no in ["", "\n", "n\n", "no\n", "yess\n", "\ny\n"] {
            assert!(!confirmed(&mut no.as_bytes()), "{no:?}");
        }
    }
}
