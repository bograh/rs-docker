use std::collections::HashMap;

use tug_image::Platform;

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
        (
            args(&["a", "b*"], "/x"),
            CopyKind::Copy,
            "When using COPY with more than one source file, the destination must be a directory and end with a /",
        ),
        (args(&["../x"], "/"), CopyKind::Copy, "forbidden path outside the build context: ../x"),
    ];
    for (a, kind, want) in cases {
        assert_eq!(expand(&a, kind).unwrap_err(), want, "{a:?}");
    }
    // A git@ source is a path for COPY.
    assert!(expand(&args(&["git@x"], "/"), CopyKind::Copy).is_ok());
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

fn stage(name: Option<&str>) -> StageState {
    let mut s = StageState::scratch(&Platform::host()).unwrap();
    s.name = name.map(Into::into);
    s
}

#[test]
fn from_names_an_earlier_stage_or_else_an_image() {
    let built = [stage(Some("build")), stage(None)];
    assert_eq!(source_of(None, &built), Source::Context);
    assert_eq!(source_of(Some("build"), &built), Source::Stage(0));
    assert_eq!(source_of(Some("BUILD"), &built), Source::Stage(0));
    assert_eq!(source_of(Some("1"), &built), Source::Stage(1));
    // The current stage and later ones aren't built yet: their names and indexes are images.
    assert_eq!(source_of(Some("2"), &built), Source::Image("2"));
    assert_eq!(source_of(Some("later"), &built), Source::Image("later"));
    assert_eq!(source_of(Some("+1"), &built), Source::Image("+1"));
    assert_eq!(source_of(Some("alpine:3"), &built), Source::Image("alpine:3"));
}
