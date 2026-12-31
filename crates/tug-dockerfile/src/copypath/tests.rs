use super::*;

fn file(path: &str) -> Match {
    Match { path: path.into(), is_dir: false, archive: false }
}

fn dir(path: &str) -> Match {
    Match { path: path.into(), is_dir: true, archive: false }
}

fn archive(path: &str) -> Match {
    Match { path: path.into(), is_dir: false, archive: true }
}

/// Plans a COPY or ADD in an image whose only directories are `/` and `/etc`, with WORKDIR `/w`.
fn run(kind: &str, matches: &[Match], to: &str) -> Result<Vec<Target>, String> {
    plan(matches, &dest(to, "/w"), &|p| p == "/" || p == "/etc", kind)
}

fn to_file(p: &str) -> Target {
    Target::File(p.into())
}

fn contents(p: &str) -> Target {
    Target::DirContents(p.into())
}

#[test]
fn sources() {
    for (src, want) in [
        ("a", "a"),
        ("./a/", "a"),
        ("/a//b", "a/b"),
        ("a/../b", "b"),
        ("/", ""),
        (".", ""),
        ("./", ""),
        ("", ""),
        ("a/..", ""),
        ("*.txt", "*.txt"),
        ("..a/b..", "..a/b.."),
    ] {
        assert_eq!(clean_source(src).as_deref(), Ok(want), "{src:?}");
    }
    for src in ["..", "../a", "/..", "a/../../b", "./../a", "*/../../x"] {
        assert_eq!(clean_source(src), Err(format!("forbidden path outside the build context: {src}")));
    }
}

#[test]
fn destinations() {
    for (raw, workdir, path, is_dir) in [
        ("/a", "/w", "/a", false),
        ("/a/", "/w", "/a", true),
        ("a", "/w", "/w/a", false),
        ("a", "", "/a", false),
        (".", "/w", "/w", true),
        ("./", "/w", "/w", true),
        ("./sub/", "/w", "/w/sub", true),
        ("sub/.", "/w", "/w/sub", true),
        ("..", "/w/x", "/w", true),
        ("../../..", "/w", "/", true),
        ("/", "/w", "/", true),
        ("a.", "/", "/a.", false),
        (".env", "/", "/.env", false),
    ] {
        assert_eq!(dest(raw, workdir), Dest { path: path.into(), is_dir }, "{raw:?} in {workdir:?}");
    }
}

#[test]
fn a_file() {
    assert_eq!(run("COPY", &[file("d/f")], "/x/"), Ok(vec![to_file("/x/f")]));
    assert_eq!(run("COPY", &[file("d/f")], "/x"), Ok(vec![to_file("/x")]));
    assert_eq!(run("COPY", &[file("d/f")], "/etc"), Ok(vec![to_file("/etc/f")]));
    assert_eq!(run("COPY", &[file("f")], "/"), Ok(vec![to_file("/f")]));
    assert_eq!(run("COPY", &[file("f")], "."), Ok(vec![to_file("/w/f")]));
    assert_eq!(run("COPY", &[file("f")], "g"), Ok(vec![to_file("/w/g")]));
}

#[test]
fn a_directory_gives_its_contents() {
    assert_eq!(run("COPY", &[dir("d")], "/x"), Ok(vec![contents("/x")]));
    assert_eq!(run("COPY", &[dir("d")], "/x/"), Ok(vec![contents("/x")]));
    assert_eq!(run("COPY", &[dir("d")], "/etc"), Ok(vec![contents("/etc")]));
    assert_eq!(run("COPY", &[dir("")], "."), Ok(vec![contents("/w")]));
}

#[test]
fn several_matches_need_a_directory() {
    assert_eq!(
        run("COPY", &[file("a"), dir("d"), file("e/b")], "/x/"),
        Ok(vec![to_file("/x/a"), contents("/x"), to_file("/x/b")])
    );
    // Even a directory that exists must be written as one.
    for (kind, to) in [("COPY", "/etc"), ("ADD", "/x")] {
        let want = format!(
            "When using {kind} with more than one source file, the destination must be a directory and end with a /"
        );
        assert_eq!(run(kind, &[file("a"), file("b")], to), Err(want.clone()));
        assert_eq!(run(kind, &[dir("a"), dir("b")], to), Err(want));
    }
}

#[test]
fn nothing_matched() {
    // Every source was a wildcard that matched nothing, as `COPY package.json yarn.lock* ./` would give if
    // package.json were a wildcard too: a no-op.
    assert_eq!(run("COPY", &[], "/x/"), Ok(vec![]));
    assert_eq!(run("COPY", &[], "/x"), Ok(vec![]));
    // `yarn.lock*` matched nothing and `package.json` exists: just the one file.
    assert_eq!(run("COPY", &[file("package.json")], "./"), Ok(vec![to_file("/w/package.json")]));
    assert_eq!(
        not_found("COPY", "*.none", false),
        "COPY failed: file not found in build context or excluded by .dockerignore: stat *.none: file does not exist"
    );
    assert_eq!(not_found("COPY", "a", true), "COPY failed: stat a: file does not exist");
    assert_eq!(
        not_found("ADD", "a", false),
        "ADD failed: file not found in build context or excluded by .dockerignore: stat a: file does not exist"
    );
}

#[test]
fn add_extracts_archives() {
    assert_eq!(run("ADD", &[archive("a.tar")], "/x"), Ok(vec![Target::Extract("/x".into())]));
    assert_eq!(run("ADD", &[archive("a.tar")], "/x/"), Ok(vec![Target::Extract("/x".into())]));
    assert_eq!(run("COPY", &[archive("a.tar")], "/x/"), Ok(vec![to_file("/x/a.tar")]));
    assert_eq!(
        run("ADD", &[archive("a.tar"), file("f")], "/x/"),
        Ok(vec![Target::Extract("/x".into()), to_file("/x/f")])
    );
}
