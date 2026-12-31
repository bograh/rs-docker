use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::time::{Duration, SystemTime};

use super::*;

fn tree(files: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for file in files {
        let path = dir.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, file).unwrap();
    }
    dir
}

fn names(ctx: &Context) -> Vec<&str> {
    ctx.entries.iter().map(|e| e.path.as_str()).collect()
}

async fn collect(req: &BuildRequest, ctx: Context) -> (io::Result<Vec<u8>>, u64) {
    let (stream, sent) = body(req, ctx);
    let chunks: io::Result<Vec<Bytes>> = stream.try_collect().await;
    (chunks.map(|c| c.concat()), sent.load(Ordering::Relaxed))
}

struct Member {
    path: String,
    kind: tar::EntryType,
    link: Option<String>,
    mode: u32,
    mtime: u64,
    data: Vec<u8>,
}

fn members(tar: &[u8]) -> Vec<Member> {
    let mut archive = tar::Archive::new(tar);
    archive
        .entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let head = entry.header();
            assert_eq!((head.uid().unwrap(), head.gid().unwrap()), (0, 0));
            assert_eq!(head.username().unwrap(), Some(""));
            assert_eq!(head.groupname().unwrap(), Some(""));
            let (kind, mode, mtime) = (head.entry_type(), head.mode().unwrap(), head.mtime().unwrap());
            let path = entry.path().unwrap().to_str().unwrap().to_string();
            let link = entry.link_name_bytes().map(|l| String::from_utf8(l.into_owned()).unwrap());
            let mut data = Vec::new();
            entry.read_to_end(&mut data).unwrap();
            Member { path, kind, link, mode, mtime, data }
        })
        .collect()
}

#[tokio::test]
async fn body_is_the_frame_and_the_filtered_tar() {
    let dir = tree(&["Dockerfile", "a.log", "keep.log", "secret/key", "sub/big", "sub/run.sh"]);
    let root = dir.path();
    fs::write(root.join(".dockerignore"), "*.log\n!keep.log\nsecret/\n").unwrap();
    fs::write(root.join("sub/big"), vec![7u8; 3 * CHUNK + 5]).unwrap();
    fs::set_permissions(root.join("sub/run.sh"), fs::Permissions::from_mode(0o751)).unwrap();
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    File::options().write(true).open(root.join("sub/run.sh")).unwrap().set_modified(mtime).unwrap();
    fs::hard_link(root.join("sub/run.sh"), root.join("sub/same")).unwrap();
    symlink("./../../etc//passwd", root.join("out")).unwrap();
    let long = format!("/{}", "x".repeat(150));
    symlink(&long, root.join("far")).unwrap();
    symlink("/etc", root.join("etc")).unwrap();

    let ignore = read_ignore(root, &root.join("Dockerfile")).unwrap();
    let ctx = walk(root, &ignore).unwrap();
    assert!(ctx.warnings.is_empty());
    let req =
        BuildRequest { dockerfile: "FROM a\n".into(), dockerfile_name: "Dockerfile".into(), ..Default::default() };
    let (bytes, sent) = collect(&req, ctx).await;
    let bytes = bytes.unwrap();

    let len = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
    assert_eq!(serde_json::from_slice::<BuildRequest>(&bytes[4..4 + len]).unwrap(), req);
    let tar = &bytes[4 + len..];
    assert_eq!(sent, tar.len() as u64);

    let members = members(tar);
    let paths: Vec<&str> = members.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(
        paths,
        [".dockerignore", "Dockerfile", "etc", "far", "keep.log", "out", "sub", "sub/big", "sub/run.sh", "sub/same"]
    );
    let get = |path: &str| members.iter().find(|m| m.path == path).unwrap();
    assert_eq!(get("sub").kind, tar::EntryType::Directory);
    assert_eq!(get("sub/big").data, vec![7u8; 3 * CHUNK + 5]);
    let run = get("sub/run.sh");
    assert_eq!((run.mode, run.mtime, run.data.as_slice()), (0o751, 1_000_000, &b"sub/run.sh"[..]));
    let same = get("sub/same");
    assert_eq!((same.kind, same.link.as_deref()), (tar::EntryType::Link, Some("sub/run.sh")));
    for (path, target) in [("out", "./../../etc//passwd"), ("far", &long), ("etc", "/etc")] {
        let link = get(path);
        assert_eq!((link.kind, link.link.as_deref()), (tar::EntryType::Symlink, Some(target)), "{path}");
    }
}

#[test]
fn an_excluded_dockerfile_and_dockerignore_are_left_out() {
    let dir = tree(&["Dockerfile", "a"]);
    fs::write(dir.path().join(".dockerignore"), "Dockerfile\n.dockerignore\n").unwrap();
    let ignore = read_ignore(dir.path(), &dir.path().join("Dockerfile")).unwrap();
    assert_eq!(names(&walk(dir.path(), &ignore).unwrap()), ["a"]);
}

#[test]
fn the_dockerfiles_own_ignore_file_wins() {
    let dir = tree(&["a", "b"]);
    let other = tree(&["x.Dockerfile"]);
    let dockerfile = other.path().join("x.Dockerfile");
    let sent = |ignore: Ignore| ["a", "b"].into_iter().filter(|n| !ignore.excluded(n)).collect::<Vec<_>>();
    assert_eq!(sent(read_ignore(dir.path(), &dockerfile).unwrap()), ["a", "b"]);
    fs::write(dir.path().join(".dockerignore"), "a\n").unwrap();
    assert_eq!(sent(read_ignore(dir.path(), &dockerfile).unwrap()), ["b"]);
    fs::write(other.path().join("x.Dockerfile.dockerignore"), "b\n").unwrap();
    assert_eq!(sent(read_ignore(dir.path(), &dockerfile).unwrap()), ["a"]);
    fs::write(other.path().join("x.Dockerfile.dockerignore"), "[\n").unwrap();
    assert!(read_ignore(dir.path(), &dockerfile).is_err());
}

#[test]
fn an_excluded_directory_is_sent_only_for_what_it_holds() {
    let dir = tree(&["d/e/keep", "d/e/drop", "d/f/drop", "g/drop"]);
    let ignore = Ignore::parse("d\ng\n!d/*/keep\n").unwrap();
    assert_eq!(names(&walk(dir.path(), &ignore).unwrap()), ["d", "d/e", "d/e/keep"]);
}

#[test]
fn special_files_are_skipped_with_a_warning() {
    let dir = tree(&["a"]);
    let _socket = UnixListener::bind(dir.path().join("sock")).unwrap();
    let fifo = std::ffi::CString::new(dir.path().join("fifo").as_os_str().as_bytes()).unwrap();
    // SAFETY: `fifo` is a NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let ctx = walk(dir.path(), &Ignore::default()).unwrap();
    assert_eq!(names(&ctx), ["a"]);
    assert_eq!(ctx.warnings.len(), 2);
    assert!(ctx.warnings[0].contains("fifo") && ctx.warnings[1].contains("sock"), "{:?}", ctx.warnings);
    assert!(walk(dir.path(), &Ignore::parse("fifo\nsock").unwrap()).unwrap().warnings.is_empty());
}

#[test]
fn bad_names_and_unreadable_files_are_errors_unless_excluded() {
    let dir = tree(&["a"]);
    let bad = dir.path().join(std::ffi::OsStr::from_bytes(b"bad\xff"));
    fs::write(&bad, "x").unwrap();
    let err = walk(dir.path(), &Ignore::default()).unwrap_err().to_string();
    assert!(err.contains("not valid UTF-8") && err.contains("bad"), "{err}");
    assert_eq!(names(&walk(dir.path(), &Ignore::parse("bad*").unwrap()).unwrap()), ["a"]);
    fs::remove_file(bad).unwrap();

    fs::set_permissions(dir.path().join("a"), fs::Permissions::from_mode(0o0)).unwrap();
    // SAFETY: `geteuid` has no preconditions. Root can read a file of any mode.
    if unsafe { libc::geteuid() } != 0 {
        let err = walk(dir.path(), &Ignore::default()).unwrap_err().to_string();
        assert!(err.starts_with("error checking context: no permission to read from '"), "{err}");
    }
    assert!(walk(dir.path(), &Ignore::parse("a").unwrap()).unwrap().entries.is_empty());
}

#[tokio::test]
async fn a_file_that_changes_after_the_walk_fails_the_body() {
    let dir = tree(&["a"]);
    let ctx = walk(dir.path(), &Ignore::default()).unwrap();
    fs::remove_file(dir.path().join("a")).unwrap();
    symlink("/etc/hostname", dir.path().join("a")).unwrap();
    let (bytes, _) = collect(&BuildRequest::default(), ctx).await;
    let err = bytes.unwrap_err().to_string();
    assert!(err.starts_with("error checking context: '"), "{err}");
}
