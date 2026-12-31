use std::collections::HashMap;

use super::*;

fn args(sources: &[&str], dest: &str) -> CopyArgs {
    CopyArgs { sources: sources.iter().map(|s| s.to_string()).collect(), dest: dest.into(), ..Default::default() }
}

fn expand(a: &CopyArgs, kind: CopyKind) -> Result<Expanded, String> {
    let vars = HashMap::from([("D", "/dst"), ("U", "1000"), ("M", "0640"), ("F", "f.txt")]);
    expand_args(a, kind, '\\', &|n| vars.get(n).map(|v| v.to_string()))
}

#[test]
fn arguments_are_expanded_and_cleaned() {
    let a = CopyArgs { chown: Some("$U:$U".into()), chmod: Some("$M".into()), ..args(&["./a/../$F", "b*"], "$D/") };
    let x = expand(&a, CopyKind::Copy).unwrap();
    assert_eq!(x.sources, ["./a/../f.txt", "b*"]);
    assert_eq!(x.cleaned, ["f.txt", "b*"]);
    assert_eq!(x.dest, "/dst/");
    assert_eq!(x.chown.as_deref(), Some("1000:1000"));
    assert_eq!(x.chmod, Some(0o640));
    assert_eq!(x.history(CopyKind::Copy), "COPY ./a/../f.txt b* in /dst/");
    assert_eq!(expand(&args(&["a"], "."), CopyKind::Add).unwrap().history(CopyKind::Add), "ADD a in .");
}

#[test]
fn flag_and_source_errors() {
    let cases = [
        (CopyArgs { chmod: Some("u+x".into()), ..args(&["a"], "/") }, CopyKind::Copy, "invalid --chmod value"),
        (CopyArgs { chmod: Some("17777".into()), ..args(&["a"], "/") }, CopyKind::Copy, "invalid --chmod value"),
        (args(&["http://x/y"], "/"), CopyKind::Add, "ADD from a URL is not supported yet"),
        (args(&["https://x/y"], "/"), CopyKind::Add, "ADD from a URL is not supported yet"),
        (args(&["git@github.com:o/r.git"], "/"), CopyKind::Add, "ADD from a URL is not supported yet"),
        (args(&["https://x/y"], "/"), CopyKind::Copy, "source can't be a URL for COPY"),
        (args(&["../x"], "/"), CopyKind::Copy, "forbidden path outside the build context: ../x"),
    ];
    for (a, kind, want) in cases {
        assert_eq!(expand(&a, kind).unwrap_err(), want, "{a:?}");
    }
    // A git@ source is a path for COPY.
    assert!(expand(&args(&["git@x"], "/"), CopyKind::Copy).is_ok());
    // Several sources onto a file are checked by the number of matches (`copypath::plan`), as
    // BuildKit does: `b*` may match nothing.
    assert!(expand(&args(&["a", "b*"], "/x"), CopyKind::Copy).is_ok());
}

#[test]
fn flags_the_parser_refuses() {
    let cases = [
        ("COPY --parents a /", "COPY --parents is not supported yet"),
        ("COPY --exclude=x a /", "COPY --exclude is not supported yet"),
        ("ADD --checksum=sha256:00 a /", "ADD --checksum is not supported yet"),
        ("ADD --keep-git-dir a /", "ADD --keep-git-dir is not supported yet"),
        ("COPY --nope a /", "Unknown flag: nope"),
        ("ADD --from=x a /", "Unknown flag: from"),
    ];
    for (line, want) in cases {
        let e = tug_dockerfile::parse(&format!("FROM scratch\n{line}\n")).unwrap_err();
        assert_eq!(e.message, want, "{line}");
    }
}

#[test]
fn from_names_an_earlier_stage_scratch_or_an_image() {
    let names = [Some("build".to_string()), None, Some("app".to_string()), None];
    let of = |from: Option<&'static str>, current| source_of(from, &names, current);
    assert_eq!(of(None, 2), Ok(Source::Context));
    assert_eq!(of(Some("build"), 2), Ok(Source::Stage(0)));
    assert_eq!(of(Some("BUILD"), 2), Ok(Source::Stage(0)));
    assert_eq!(of(Some("1"), 2), Ok(Source::Stage(1)));
    // Go's Atoi: a sign is allowed.
    assert_eq!(of(Some("+1"), 2), Ok(Source::Stage(1)));
    assert_eq!(of(Some("alpine:3"), 2), Ok(Source::Image("alpine:3")));
    assert_eq!(of(Some("scratch"), 2), Ok(Source::Scratch));
    assert_eq!(of(Some("Scratch"), 2), Ok(Source::Scratch));
    // Indexes count every stage of the Dockerfile.
    assert_eq!(of(Some("4"), 2).unwrap_err(), "invalid stage index 4");
    assert_eq!(of(Some("-1"), 2).unwrap_err(), "invalid stage index -1");
    // The current stage, and later ones, by name or index.
    assert_eq!(of(Some("app"), 2).unwrap_err(), "circular dependency detected on stage: app");
    assert_eq!(of(Some("1"), 1).unwrap_err(), "circular dependency detected on stage: stage-1");
    assert_eq!(
        of(Some("App"), 1).unwrap_err(),
        "cannot copy from stage \"App\", it needs to be defined before current stage \"stage-1\""
    );
    assert_eq!(
        of(Some("3"), 2).unwrap_err(),
        "cannot copy from stage \"3\", it needs to be defined before current stage \"app\""
    );
}

#[test]
fn workdir_owner_follows_buildkit() {
    let passwd = "root:x:0:0::/root:/bin/sh\nnobody:x:65534:65534::/:/bin/false\napp:x:1000:1001::/app:/bin/sh\n";
    let group = "root:x:0:\nnogroup:x:65534:\nstaff:x:50:\n";
    let o = |uid, gid| Owner { uid, gid };
    let owner = |spec| workdir_owner(spec, Some(passwd), Some(group));
    assert_eq!(owner("1000"), o(1000, 1000));
    assert_eq!(owner("root"), o(0, 0));
    assert_eq!(owner("app"), o(1000, 1001));
    assert_eq!(owner("nobody"), o(65534, 65534));
    assert_eq!(owner("app:staff"), o(1000, 50));
    assert_eq!(owner("app:7"), o(1000, 7));
    assert_eq!(owner("5:staff"), o(5, 50));
    // Missing names, or files, leave the ids as they were.
    assert_eq!(owner("ghost"), o(0, 0));
    assert_eq!(owner("ghost:staff"), o(0, 50));
    assert_eq!(owner("app:ghost"), o(1000, 1001));
    assert_eq!(owner("5:ghost"), o(5, 5));
    assert_eq!(workdir_owner("app", None, None), o(0, 0));
    assert_eq!(workdir_owner("app:staff", Some(passwd), None), o(1000, 1001));
}

#[test]
fn user_owner_reads_the_files_only_for_names() {
    let dir = tempfile::tempdir().unwrap();
    let root = fsops::open_root(dir.path()).unwrap();
    // No /etc at all: a name is 0:0, as BuildKit's missing passwd.
    assert_eq!(user_owner(root.as_fd(), "app:staff").unwrap(), Owner::ROOT);
    assert_eq!(user_owner(root.as_fd(), "7:8").unwrap(), Owner { uid: 7, gid: 8 });
    // A passwd that can't be read as a file is only an error when a name needs it.
    std::fs::create_dir_all(dir.path().join("etc/passwd")).unwrap();
    assert_eq!(user_owner(root.as_fd(), "7").unwrap(), Owner { uid: 7, gid: 7 });
    assert!(user_owner(root.as_fd(), "app").is_err());
}

#[test]
fn matching_is_cancellable_and_add_skips_non_regular_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"x").unwrap();
    let fifo = std::ffi::CString::new(dir.path().join("p.fifo").into_os_string().into_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
    let go = AtomicBool::new(false);
    let sources = ["a.txt".to_string(), "p.fifo".to_string()];
    let found = match_sources(dir.path(), &sources, false, CopyKind::Add, &go).unwrap();
    assert_eq!(found.iter().map(|m| m.path.as_str()).collect::<Vec<_>>(), ["a.txt", "p.fifo"]);
    let stop = AtomicBool::new(true);
    let e = match_sources(dir.path(), &sources, false, CopyKind::Copy, &stop).unwrap_err();
    assert_eq!(e.to_string(), RunError::cancelled().to_string());
    // A missing source names its instruction.
    let e = match_sources(dir.path(), &["nope".to_string()], false, CopyKind::Add, &go).unwrap_err();
    assert_eq!(
        e.to_string(),
        "ADD failed: file not found in build context or excluded by .dockerignore: stat nope: file does not exist"
    );
}
