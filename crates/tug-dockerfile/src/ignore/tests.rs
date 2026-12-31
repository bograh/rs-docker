use super::*;

/// Checks `(path, excluded)` pairs against a `.dockerignore`.
fn check(text: &str, cases: &[(&str, bool)]) {
    let ignore = Ignore::parse(text).expect("parse");
    for &(path, want) in cases {
        assert_eq!(ignore.excluded(path), want, "{text:?}: excluded({path:?})");
    }
}

#[test]
fn stars_stop_at_slashes() {
    check("*.log", &[("a.log", true), ("d/a.log", false), ("a.logs", false), (".log", true)]);
    check("*/temp*", &[("a/temp", true), ("a/temporary.txt", true), ("temp", false), ("a/b/temp", false)]);
    check("*/*/temp*", &[("a/b/temp", true), ("a/temp", false)]);
    check("temp?", &[("tempa", true), ("temp", false), ("tempab", false)]);
}

#[test]
fn double_star_in_any_position() {
    check("**/*.tmp", &[("a.tmp", true), ("d/a.tmp", true), ("d/e/a.tmp", true), ("a.tmpx", false)]);
    check("a/**/b", &[("a/b", true), ("a/x/b", true), ("a/x/y/b", true), ("a/x/b/c", true), ("x/a/b", false)]);
    check("a/**", &[("a/b", true), ("a/b/c", true), ("a", false), ("ab/c", false)]);
    check("**", &[("a", true), ("a/b", true)]);
    check("**/node_modules/**", &[("node_modules/x", true), ("p/node_modules/x/y", true), ("node_modules", false)]);
    check("**/a/**/b/**/c", &[("a/b/c", true), ("x/a/y/b/z/c", true), ("a/c/b", false)]);
    check("**/", &[("a", true)]);
    // Not a whole segment: it acts as `*`.
    check("a**", &[("abc", true), ("x/abc", false)]);
}

#[test]
fn paths_are_cleaned() {
    for text in ["dir", "dir/", "/dir", "./dir", "  dir  ", "dir//", "/./dir", "x/../dir", "\u{feff}dir", "dir\r\n"] {
        check(text, &[("dir", true), ("dir/f", true), ("other", false), ("a/dir", false)]);
    }
    check("! /a/\n", &[("a", false)]);
    check("*\n!./keep\n!/also/", &[("keep", false), ("also", false), ("gone", true)]);
    assert_eq!(clean("../../a"), "../../a");
    assert_eq!(clean("/../a"), "/a");
    assert_eq!(clean("a/.."), ".");
}

#[test]
fn comments_blank_lines_and_dot() {
    check("# a\n\n   \n#b", &[("a", false), ("# a", false), ("b", false)]);
    // Docker only treats a `#` in the first column as a comment.
    check(" #x", &[("#x", true)]);
    check(".\n./\n/", &[("a", false), ("a/b", false)]);
}

#[test]
fn parents_match() {
    check("node_modules", &[("node_modules", true), ("node_modules/a/b", true), ("src/node_modules/a", false)]);
    check("a/*", &[("a", false), ("a/b", true), ("a/b/c", true)]);
}

#[test]
fn last_match_wins() {
    check("*.log\n!keep.log", &[("a.log", true), ("keep.log", false)]);
    check("!keep.log\n*.log", &[("keep.log", true)]);
    check("*.md\n!README*.md\nREADME-secret.md", &[("x.md", true), ("README.md", false), ("README-secret.md", true)]);
    check("dir\n!dir/keep", &[("dir", true), ("dir/x", true), ("dir/keep", false), ("dir/keep/y", false)]);
    check("!dir/keep\ndir", &[("dir/keep", true)]);
    check("*\n!src\nsrc/**/*.o", &[("src/a.c", false), ("src/a.o", true), ("src/d/a.o", true), ("x", true)]);
}

/// The ignore rules don't special-case these: the build gets the Dockerfile and the patterns outside the tar.
#[test]
fn dockerfile_and_dockerignore_follow_the_patterns() {
    check("*.log", &[("Dockerfile", false), (".dockerignore", false)]);
    check("Dockerfile\n.dockerignore", &[("Dockerfile", true), (".dockerignore", true)]);
    check("*\n!Dockerfile", &[("Dockerfile", false), (".dockerignore", true)]);
}

#[test]
fn may_include_under() {
    let under = |text: &str, dir: &str| Ignore::parse(text).expect("parse").may_include_under(dir);
    assert!(under("build\n!build/keep", "build"));
    assert!(!under("build", "build"));
    assert!(!under("build\n!other/keep", "build"));
    assert!(!under("build\n!builds/keep", "build"));
    assert!(under("a\n!a/b/c", "a"));
    assert!(under("a\n!a/b/c", "a/b"));
    assert!(!under("a\n!a/b/c", "a/x"));
    assert!(under("a\n!a/b", "a/b/deeper"));
    assert!(under("a\n!a/*.txt", "a"));
    assert!(under("*\n!*/keep", "a"));
    assert!(under("a\n!**/keep", "a/x/y"));
    assert!(!under("node_modules\n!*.md", "node_modules"));
}

#[test]
fn bad_patterns() {
    assert!(Ignore::parse("!").is_err());
    assert!(Ignore::parse("!  ").is_err());
    assert!(Ignore::parse("[").is_err());
    assert!(Ignore::parse("a/[b").is_err());
    assert!(Ignore::parse("a\\").is_err());
    assert!(Ignore::parse("[a/").is_err());
}

/// The pattern is checked whole, as Go's `filepath.Match` does, so a `/` inside a class is fine; it can only stand
/// for itself, which no path component contains.
#[test]
fn a_slash_inside_a_class() {
    check("[a/b]", &[("a", true), ("b", true), ("a/b", true), ("c", false)]);
    check("d/[x/y]/z", &[("d/x/z", true), ("d/y/z/w", true), ("d/z", false)]);
    assert_eq!(segments("a/[b/c]/\\/d"), ["a", "[b/c]", "\\/d"]);
}
