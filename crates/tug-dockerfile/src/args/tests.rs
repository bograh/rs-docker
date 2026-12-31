use super::*;
use crate::expand::word;

fn host() -> PlatformArgs {
    PlatformArgs { os: "linux".into(), arch: "amd64".into(), variant: None }
}

fn build(given: &[(&str, &str)]) -> BuildArgs {
    BuildArgs::new(given.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), &host())
}

fn some(s: &str) -> Option<String> {
    Some(s.into())
}

fn env(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn image() -> StageScope {
    StageScope::from_image(&[])
}

#[test]
fn meta_args_are_for_from_until_redeclared() {
    let mut args = build(&[]);
    args.declare_meta("TAG", some("3.20"));
    args.declare_meta("EMPTY", None);
    assert_eq!(args.meta_lookup("TAG"), some("3.20"));
    assert_eq!(args.meta_lookup("EMPTY"), None);
    assert_eq!(word("alpine:${TAG}", '\\', &|n| args.meta_lookup(n)).unwrap(), "alpine:3.20");

    let mut stage = image();
    assert_eq!(stage.get("TAG"), None);
    assert!(stage.run_env(&args).is_empty());
    stage.declare(&mut args, "TAG", None);
    assert_eq!(stage.get("TAG"), Some("3.20"));

    // A stage's own default beats the meta one, and scopes don't leak between stages FROM images.
    let mut other = image();
    assert_eq!(other.get("TAG"), None);
    other.declare(&mut args, "TAG", some("edge"));
    assert_eq!(other.get("TAG"), Some("edge"));
    // A stage ARG is not visible to a later FROM.
    other.declare(&mut args, "LOCAL", some("1"));
    assert_eq!(args.meta_lookup("LOCAL"), None);
}

#[test]
fn build_args_beat_defaults() {
    let mut args = build(&[("M", "given-m"), ("S", "given-s"), ("E", ""), ("LATE", "x")]);
    // Given but not declared: invisible.
    assert_eq!(args.meta_lookup("M"), None);
    args.declare_meta("M", some("default"));
    assert_eq!(args.meta_lookup("M"), some("given-m"));

    let mut stage = image();
    assert_eq!(stage.get("S"), None);
    stage.declare(&mut args, "S", some("default"));
    stage.declare(&mut args, "E", some("default"));
    stage.declare(&mut args, "M", some("stage-default"));
    assert_eq!(stage.get("S"), Some("given-s"));
    assert_eq!(stage.get("E"), Some(""));
    assert_eq!(stage.get("M"), Some("given-m"));
    assert_eq!(args.unconsumed(), ["LATE"]);
}

#[test]
fn redeclaring_keeps_the_value() {
    let mut args = build(&[]);
    let mut stage = image();
    stage.declare(&mut args, "B", some("2"));
    stage.declare(&mut args, "A", None);
    assert_eq!(stage.get("A"), None);
    // A valueless ARG is still listed, empty; the prefix is sorted by name.
    assert_eq!(stage.history_prefix(), some("|2 A= B=2"));
    stage.declare(&mut args, "B", None);
    assert_eq!(stage.get("B"), Some("2"));
    stage.declare(&mut args, "A", some("1"));
    assert_eq!(stage.history_prefix(), some("|2 A=1 B=2"));
    assert_eq!(stage.run_env(&args), ["B=2", "A=1"]);
}

/// ENV and ARG write the same state env, so the last write wins (BuildKit's dispatchArg).
#[test]
fn the_last_write_wins() {
    let mut args = build(&[]);
    // ENV V=env, then ARG V=arg: RUN echo $V gives `arg`.
    let mut stage = image();
    stage.set_env("V", "env");
    stage.declare(&mut args, "V", some("arg"));
    assert_eq!(word("$V", '\\', &|n| stage.lookup(n)).unwrap(), "arg");
    assert_eq!(stage.run_env(&args), ["V=arg"]);
    assert_eq!(stage.history_prefix(), some("|1 V=arg"));

    // ARG then ENV: the ENV's value, also in the history prefix.
    let mut stage = image();
    stage.declare(&mut args, "V", some("arg"));
    stage.set_env("V", "env");
    assert_eq!(stage.lookup("V"), some("env"));
    assert_eq!(stage.run_env(&args), ["V=env"]);
    assert_eq!(stage.history_prefix(), some("|1 V=env"));

    // An ARG without a value leaves an ENV alone.
    let mut stage = image();
    stage.set_env("V", "env");
    stage.declare(&mut args, "V", None);
    assert_eq!(stage.lookup("V"), some("env"));
    assert_eq!(stage.history_prefix(), some("|1 V=env"));
}

#[test]
fn the_state_env_starts_with_the_image_env() {
    let mut args = build(&[("A", "arg")]);
    let mut stage = StageScope::from_image(&env(&["PATH=/bin", "C=c=d", "A=img"]));
    assert_eq!(stage.lookup("C"), some("c=d"));
    assert_eq!(stage.lookup("A"), some("img"));
    stage.declare(&mut args, "A", None);
    stage.declare(&mut args, "AB", some("ab"));
    stage.set_env("PATH", "/usr/bin");
    assert_eq!(word("${A} ${AB:-no} ${D:-no} \\$A", '\\', &|n| stage.lookup(n)).unwrap(), "arg ab no $A");
    assert_eq!(stage.run_env(&args), ["PATH=/usr/bin", "C=c=d", "A=arg", "AB=ab"]);
    assert_eq!(stage.history_prefix(), some("|2 A=arg AB=ab"));
}

/// `FROM <earlier stage>` inherits that stage's ARGs and their values (BuildKit's convert.go).
#[test]
fn a_stage_from_a_stage_inherits_its_args() {
    let mut args = build(&[("G", "given")]);
    args.declare_meta("M", some("meta"));
    let mut base = StageScope::from_image(&env(&["PATH=/bin"]));
    base.declare(&mut args, "A", some("1"));
    base.declare(&mut args, "G", None);
    base.declare(&mut args, "N", None);
    base.set_env("E", "e");

    let mut child = StageScope::from_stage(&base);
    assert_eq!(child.lookup("A"), some("1"));
    assert_eq!(child.lookup("G"), some("given"));
    assert_eq!(child.lookup("E"), some("e"));
    assert_eq!(child.history_prefix(), some("|3 A=1 G=given N="));
    // The meta-ARG still needs its own declaration, and the child's changes don't reach the parent.
    assert_eq!(child.lookup("M"), None);
    child.declare(&mut args, "M", None);
    child.declare(&mut args, "A", some("2"));
    assert_eq!(child.lookup("M"), some("meta"));
    assert_eq!(base.lookup("A"), some("1"));
    assert_eq!(base.lookup("M"), None);
    // A stage FROM an image starts empty.
    assert_eq!(image().history_prefix(), None);
}

#[test]
fn proxy_args() {
    let mut args = build(&[("HTTP_PROXY", "http://p"), ("no_proxy", "local")]);
    let mut stage = image();
    assert_eq!(stage.lookup("HTTP_PROXY"), None);
    assert_eq!(stage.run_env(&args), ["HTTP_PROXY=http://p", "no_proxy=local"]);
    assert_eq!(stage.history_prefix(), None);
    let mut shadowed = image();
    shadowed.set_env("HTTP_PROXY", "e");
    assert_eq!(shadowed.run_env(&args), ["HTTP_PROXY=e", "no_proxy=local"]);
    assert!(args.unconsumed().is_empty());

    stage.declare(&mut args, "no_proxy", None);
    assert_eq!(stage.run_env(&args), ["no_proxy=local", "HTTP_PROXY=http://p"]);
    assert_eq!(stage.history_prefix(), some("|1 no_proxy=local"));
}

#[test]
fn platform_args() {
    let mut args = build(&[]);
    assert_eq!(args.meta_lookup("BUILDPLATFORM"), some("linux/amd64"));
    assert_eq!(args.meta_lookup("TARGETVARIANT"), some(""));
    let mut stage = image();
    assert_eq!(stage.get("TARGETARCH"), None);
    for name in ["TARGETPLATFORM", "TARGETOS", "TARGETARCH", "BUILDARCH"] {
        stage.declare(&mut args, name, None);
    }
    assert_eq!(
        stage.history_prefix().unwrap(),
        "|4 BUILDARCH=amd64 TARGETARCH=amd64 TARGETOS=linux TARGETPLATFORM=linux/amd64"
    );

    let arm = PlatformArgs { os: "linux".into(), arch: "arm".into(), variant: some("v7") };
    let args = BuildArgs::new(BTreeMap::new(), &arm);
    assert_eq!(args.meta_lookup("TARGETPLATFORM"), some("linux/arm/v7"));
    assert_eq!(args.meta_lookup("BUILDVARIANT"), some("v7"));

    // Overridden without an ARG, and not reported as unused.
    let args = build(&[("TARGETARCH", "arm64")]);
    assert_eq!(args.meta_lookup("TARGETARCH"), some("arm64"));
    assert!(args.unconsumed().is_empty());
}

#[test]
fn unconsumed_is_sorted() {
    let mut args = build(&[("Z", "1"), ("B", "2"), ("A", "3"), ("https_proxy", "p")]);
    assert_eq!(args.unconsumed(), ["A", "B", "Z"]);
    args.declare_meta("B", None);
    assert_eq!(args.unconsumed(), ["A", "Z"]);
}
