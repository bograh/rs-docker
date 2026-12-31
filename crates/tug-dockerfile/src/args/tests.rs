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

#[test]
fn meta_args_are_for_from_until_redeclared() {
    let mut args = build(&[]);
    args.declare_meta("TAG", some("3.20"));
    args.declare_meta("EMPTY", None);
    assert_eq!(args.meta_lookup("TAG"), some("3.20"));
    assert_eq!(args.meta_lookup("EMPTY"), None);
    assert_eq!(word("alpine:${TAG}", '\\', &|n| args.meta_lookup(n)).unwrap(), "alpine:3.20");

    let mut stage = args.new_stage();
    assert_eq!(stage.get("TAG"), None);
    assert!(stage.run_env(&args, &[]).is_empty());
    stage.declare(&mut args, "TAG", None);
    assert_eq!(stage.get("TAG"), Some("3.20"));

    // A stage's own default beats the meta one, and scopes don't leak between stages.
    let mut other = args.new_stage();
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

    let mut stage = args.new_stage();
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
    let mut stage = args.new_stage();
    stage.declare(&mut args, "A", None);
    stage.declare(&mut args, "B", some("2"));
    assert_eq!(stage.get("A"), None);
    stage.declare(&mut args, "B", None);
    assert_eq!(stage.get("B"), Some("2"));
    stage.declare(&mut args, "A", some("1"));
    assert_eq!(stage.history_prefix(&[]), some("|2 A=1 B=2"));
}

#[test]
fn env_beats_arg() {
    let mut args = build(&[("A", "arg")]);
    let mut stage = args.new_stage();
    stage.declare(&mut args, "A", None);
    stage.declare(&mut args, "AB", some("ab"));
    let env = env(&["A=env", "C=c=d"]);
    let lookup = lookup_env_then_args(&env, &stage);
    assert_eq!(lookup("A"), some("env"));
    assert_eq!(lookup("AB"), some("ab"));
    assert_eq!(lookup("C"), some("c=d"));
    assert_eq!(lookup("D"), None);
    assert_eq!(word("${A} ${AB:-no} ${D:-no} \\$A", '\\', &lookup).unwrap(), "env ab no $A");
    assert_eq!(stage.run_env(&args, &env), ["AB=ab"]);
    assert_eq!(stage.history_prefix(&env), some("|1 AB=ab"));
}

#[test]
fn proxy_args() {
    let mut args = build(&[("HTTP_PROXY", "http://p"), ("no_proxy", "local")]);
    let mut stage = args.new_stage();
    let lookup = lookup_env_then_args(&[], &stage);
    assert_eq!(lookup("HTTP_PROXY"), None);
    drop(lookup);
    assert_eq!(stage.run_env(&args, &[]), ["HTTP_PROXY=http://p", "no_proxy=local"]);
    assert_eq!(stage.history_prefix(&[]), None);
    assert_eq!(stage.run_env(&args, &env(&["HTTP_PROXY=e"])), ["no_proxy=local"]);
    assert!(args.unconsumed().is_empty());

    stage.declare(&mut args, "no_proxy", None);
    assert_eq!(stage.run_env(&args, &[]), ["no_proxy=local", "HTTP_PROXY=http://p"]);
    assert_eq!(stage.history_prefix(&[]), some("|1 no_proxy=local"));
}

#[test]
fn platform_args() {
    let mut args = build(&[]);
    assert_eq!(args.meta_lookup("BUILDPLATFORM"), some("linux/amd64"));
    assert_eq!(args.meta_lookup("TARGETVARIANT"), some(""));
    let mut stage = args.new_stage();
    assert_eq!(stage.get("TARGETARCH"), None);
    for name in ["TARGETPLATFORM", "TARGETOS", "TARGETARCH", "BUILDARCH"] {
        stage.declare(&mut args, name, None);
    }
    assert_eq!(
        stage.history_prefix(&[]).unwrap(),
        "|4 TARGETPLATFORM=linux/amd64 TARGETOS=linux TARGETARCH=amd64 BUILDARCH=amd64"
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
