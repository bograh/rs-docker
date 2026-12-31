use super::*;
use tug_api::container::HealthConfig;
use tug_dockerfile::args::PlatformArgs;

const CREATED: &str = "2026-12-31T12:00:00Z";

fn digest(c: char) -> Digest {
    Digest::parse(&format!("sha256:{}", c.to_string().repeat(64))).unwrap()
}

fn base_raw() -> Vec<u8> {
    let raw = format!(
        r#"{{"architecture":"amd64","os":"linux","created":"2020-01-01T00:00:00Z","container":"abc","docker_version":"20.10.1","container_config":{{"Cmd":["x"]}},"moby.buildkit.buildinfo.v1":"keep","variant":"v1","config":{{"Env":["PATH=/bin"],"Cmd":["sh"],"ArgsEscaped":true}},"rootfs":{{"type":"layers","diff_ids":["{a}","{b}"]}},"history":[{{"created_by":"base"}}]}}"#,
        a = digest('a'),
        b = digest('b'),
    );
    raw.into_bytes()
}

/// A base whose chain IDs, as the fixture's, are not derived from its diff IDs.
fn base() -> StageState {
    let raw = base_raw();
    StageState::from_image(Digest::of(&raw), raw, vec![digest('a'), digest('b')]).unwrap()
}

fn args(given: &[(&str, &str)]) -> BuildArgs {
    let given = given.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    BuildArgs::new(given, &PlatformArgs { os: "linux".into(), arch: "amd64".into(), variant: None })
}

fn ins(line: &str) -> Instruction {
    let file = tug_dockerfile::parse(&format!("FROM scratch\n{line}\n")).unwrap();
    file.stages[0].instructions[0].clone()
}

fn apply(state: &mut StageState, args: &mut BuildArgs, line: &str) -> Result<String, String> {
    let mut warnings = Vec::new();
    state.apply_metadata(&ins(line), &mut EvalCtx { args, escape: '\\', warnings: &mut warnings })
}

fn run(state: &mut StageState, args: &mut BuildArgs, lines: &[&str]) {
    for line in lines {
        apply(state, args, line).unwrap();
    }
}

fn env(state: &StageState) -> Vec<String> {
    state.config.config.env.clone().unwrap_or_default()
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn env_then_arg_gives_the_arg_to_run_but_not_the_config() {
    let mut a = args(&[]);
    let mut s = base();
    run(&mut s, &mut a, &["ENV V=env", "ARG V=arg"]);
    assert_eq!(env(&s), strings(&["PATH=/bin", "V=env"]));
    assert!(s.scope.run_env(&a).contains(&"V=arg".to_string()));
    assert_eq!(s.created_by(&ins("RUN echo $V"), ""), "|1 V=arg /bin/sh -c echo $V");

    let mut a = args(&[]);
    let mut s = base();
    run(&mut s, &mut a, &["ARG V=arg", "ENV V=env"]);
    assert_eq!(env(&s), strings(&["PATH=/bin", "V=env"]));
    assert!(s.scope.run_env(&a).contains(&"V=env".to_string()));
    assert_eq!(s.created_by(&ins("RUN echo"), ""), "|1 V=env /bin/sh -c echo");
}

#[test]
fn a_stage_from_a_stage_sees_its_args() {
    let mut a = args(&[("A", "given")]);
    let mut parent = base();
    run(&mut parent, &mut a, &["ARG A=1", "CMD x"]);
    parent.name = Some("p".into());
    let child = StageState::from_stage(&parent);
    assert_eq!(child.scope.lookup("A").as_deref(), Some("given"));
    assert_eq!(child.created_by(&ins("RUN true"), ""), "|1 A=given /bin/sh -c true");
    assert!(!child.cmd_set);
    assert_eq!(child.name, None);
    assert_eq!(child.id, parent.id);
}

#[test]
fn env_replaces_in_place_appends_and_expands_against_the_old_env() {
    let mut a = args(&[]);
    let mut s = base();
    run(&mut s, &mut a, &["ENV A=0", "ENV PATH=/usr/bin:$PATH", "ENV A=1 B=$A", "ENV C two words"]);
    assert_eq!(env(&s), strings(&["PATH=/usr/bin:/bin", "A=1", "B=0", "C=two words"]));
    assert_eq!(s.scope.lookup("B").as_deref(), Some("0"));
    assert_eq!(apply(&mut s, &mut a, "ENV ${A}X=y").unwrap(), "/bin/sh -c #(nop)  ENV 1X=y");
    assert_eq!(apply(&mut s, &mut a, "ENV $NOPE=y").unwrap_err(), "ENV names can not be blank");
}

#[test]
fn entrypoint_clears_an_inherited_cmd_only() {
    let mut a = args(&[]);
    let mut s = base();
    run(&mut s, &mut a, &["ENTRYPOINT [\"/bin/app\"]"]);
    assert_eq!(s.config.config.cmd, None);
    assert_eq!(s.config.config.entrypoint, Some(strings(&["/bin/app"])));

    let mut s = base();
    run(&mut s, &mut a, &["CMD [\"--help\"]", "ENTRYPOINT app"]);
    assert_eq!(s.config.config.cmd, Some(strings(&["--help"])));
    assert_eq!(s.config.config.entrypoint, Some(strings(&["/bin/sh", "-c", "app"])));

    run(&mut s, &mut a, &["CMD []", "ENTRYPOINT []"]);
    assert_eq!(s.config.config.cmd, Some(vec![]));
    assert_eq!(s.config.config.entrypoint, Some(vec![]));
}

#[test]
fn shell_changes_the_shell_form() {
    let mut a = args(&[]);
    let mut s = base();
    let by = apply(&mut s, &mut a, r#"SHELL ["/bin/bash", "-eo", "pipefail", "-c"]"#).unwrap();
    assert_eq!(by, r#"/bin/sh -c #(nop)  SHELL ["/bin/bash" "-eo" "pipefail" "-c"]"#);
    let by = apply(&mut s, &mut a, "CMD echo hi").unwrap();
    assert_eq!(s.config.config.cmd, Some(strings(&["/bin/bash", "-eo", "pipefail", "-c", "echo hi"])));
    assert_eq!(by, r#"/bin/bash -eo pipefail -c #(nop)  CMD ["/bin/bash" "-eo" "pipefail" "-c" "echo hi"]"#);
    assert_eq!(s.run_args(&CmdLine::Exec(strings(&["a"]))), strings(&["a"]));
}

#[test]
fn expose_ranges_and_protocols() {
    let mut a = args(&[]);
    let mut s = base();
    run(&mut s, &mut a, &["ARG P=443", "EXPOSE 80 53/UDP 8000-8002/tcp $P"]);
    let ports: Vec<&String> = s.config.config.exposed_ports.as_ref().unwrap().keys().collect();
    assert_eq!(ports, ["443/tcp", "53/udp", "80/tcp", "8000/tcp", "8001/tcp", "8002/tcp"]);
    assert_eq!(apply(&mut s, &mut a, "EXPOSE x").unwrap_err(), "Invalid containerPort: x");
    assert_eq!(apply(&mut s, &mut a, "EXPOSE 70000").unwrap_err(), "Invalid containerPort: 70000");
    assert_eq!(apply(&mut s, &mut a, "EXPOSE 9-8").unwrap_err(), "Invalid range format for --expose: 9-8");
    assert_eq!(apply(&mut s, &mut a, "EXPOSE 80/icmp").unwrap_err(), "Invalid proto: icmp");
}

#[test]
fn healthcheck_maps_cmd_and_durations() {
    let mut a = args(&[]);
    let mut s = base();
    let by = apply(&mut s, &mut a, "healthcheck --interval=30s --timeout=1m30s --retries=3 CMD curl -f x || exit 1")
        .unwrap();
    assert_eq!(by, "/bin/sh -c #(nop)  HEALTHCHECK --interval=30s --timeout=1m30s --retries=3 CMD curl -f x || exit 1");
    let h = s.config.config.healthcheck.clone().unwrap();
    assert_eq!(h.test, Some(strings(&["CMD-SHELL", "curl -f x || exit 1"])));
    assert_eq!(
        (h.interval, h.timeout, h.start_period, h.start_interval, h.retries),
        (30_000_000_000, 90_000_000_000, 0, 0, 3)
    );
    let api = HealthConfig::from(&h);
    assert_eq!((api.interval, api.timeout, api.retries), (30_000_000_000, 90_000_000_000, 3));
    assert_eq!(api.test, strings(&["CMD-SHELL", "curl -f x || exit 1"]));

    run(&mut s, &mut a, &[r#"HEALTHCHECK --start-period=1ms CMD ["/bin/check", "-q"]"#]);
    let h = s.config.config.healthcheck.clone().unwrap();
    assert_eq!(h.test, Some(strings(&["CMD", "/bin/check", "-q"])));
    assert_eq!((h.interval, h.start_period), (0, 1_000_000));

    run(&mut s, &mut a, &["HEALTHCHECK NONE"]);
    assert_eq!(s.config.config.healthcheck.as_ref().unwrap().test, Some(strings(&["NONE"])));

    let err = |line| apply(&mut base(), &mut args(&[]), line).unwrap_err();
    assert_eq!(err("HEALTHCHECK --interval=10us CMD x"), "Interval \"--interval\" cannot be less than 1ms");
    assert_eq!(err("HEALTHCHECK --timeout=5 CMD x"), "time: missing unit in duration \"5\"");
    assert_eq!(err("HEALTHCHECK --retries=-1 CMD x"), "--retries cannot be negative (-1)");
    assert_eq!(err("HEALTHCHECK --retries=x CMD x"), "strconv.ParseInt: parsing \"x\": invalid syntax");
}

#[test]
fn onbuild_maintainer_and_the_rest() {
    let mut a = args(&[]);
    let mut s = base();
    run(
        &mut s,
        &mut a,
        &[
            "onbuild run make",
            "MAINTAINER Jo <jo@x>",
            "ARG U=app",
            "USER $U",
            "LABEL a=1 \"b c\"=\"$U\"",
            "WORKDIR /srv",
            "WORKDIR app/../web",
            "VOLUME [\"/data\", \"/$U\"]",
            "STOPSIGNAL SIGQUIT",
        ],
    );
    let c = &s.config.config;
    assert_eq!(c.on_build, Some(strings(&["RUN make"])));
    assert_eq!(s.config.author.as_deref(), Some("Jo <jo@x>"));
    assert_eq!(c.user.as_deref(), Some("app"));
    let labels = c.labels.clone().unwrap();
    assert_eq!((labels["a"].as_str(), labels["b c"].as_str()), ("1", "app"));
    assert_eq!(c.working_dir.as_deref(), Some("/srv/web"));
    assert_eq!(c.volumes.as_ref().unwrap().keys().collect::<Vec<_>>(), ["/app", "/data"]);
    assert_eq!(c.stop_signal.as_deref(), Some("SIGQUIT"));

    assert_eq!(apply(&mut s, &mut a, "VOLUME $NOPE").unwrap_err(), "VOLUME specified can not be an empty string");
    assert_eq!(apply(&mut s, &mut a, "STOPSIGNAL SIGNOPE").unwrap_err(), "invalid signal \"SIGNOPE\"");
    assert!(apply(&mut s, &mut a, "RUN x").is_err());
}

#[test]
fn created_by_strings() {
    let mut a = args(&[("B", "given")]);
    let mut s = base();
    assert_eq!(s.created_by(&ins("RUN apk add x"), ""), "/bin/sh -c apk add x");
    assert_eq!(s.created_by(&ins(r#"RUN ["/bin/echo", "a b"]"#), ""), "/bin/echo a b");
    assert_eq!(apply(&mut s, &mut a, "ARG B=2 Z").unwrap(), "/bin/sh -c #(nop)  ARG B=2 Z");
    assert_eq!(apply(&mut s, &mut a, "ARG A=1").unwrap(), "/bin/sh -c #(nop)  ARG A=1");
    assert_eq!(s.created_by(&ins("RUN make"), ""), "|3 A=1 B=given Z= /bin/sh -c make");
    assert_eq!(apply(&mut s, &mut a, "ENV A=b").unwrap(), "/bin/sh -c #(nop)  ENV A=b");
    assert_eq!(apply(&mut s, &mut a, "CMD [\"cat\", \"/out\"]").unwrap(), r#"/bin/sh -c #(nop)  CMD ["cat" "/out"]"#);
    assert_eq!(apply(&mut s, &mut a, "WORKDIR /w").unwrap(), "/bin/sh -c #(nop)  WORKDIR /w");
    assert_eq!(s.created_by(&ins("COPY a b /x/"), "COPY a b in /x/"), "/bin/sh -c #(nop) COPY a b in /x/ ");
    assert_eq!(s.created_by(&ins("ADD a.tar /x"), "ADD a.tar in /x"), "/bin/sh -c #(nop) ADD a.tar in /x ");
}

#[test]
fn from_image_keeps_the_base_bytes_and_id_until_the_first_step() {
    let raw = base_raw();
    let s = base();
    assert_eq!(s.bytes, raw);
    assert_eq!(s.id, Digest::of(&raw));
    assert_eq!(s.diff_ids, vec![digest('a'), digest('b')]);
    assert_eq!(s.scope.lookup("PATH").as_deref(), Some("/bin"));
    assert!(!s.config.extra.contains_key("container"));
}

#[test]
fn finish_step_sets_created_bytes_and_id() {
    let mut a = args(&[]);
    let mut s = base();
    let by = apply(&mut s, &mut a, "ENV A=1").unwrap();
    s.push_history(CREATED, by, true);
    let id = s.finish_step(CREATED).unwrap();
    assert_eq!(id, s.id);
    assert_eq!(s.id, Digest::of(&s.bytes));
    assert_ne!(s.id, Digest::of(&base_raw()));
    assert_eq!(s.config.created.as_deref(), Some(CREATED));
    let last = s.config.history.last().unwrap();
    assert_eq!(last.created.as_deref(), Some(CREATED));
    assert_eq!(last.empty_layer, Some(true));
    assert_eq!(s.config.history.len(), 2);

    // The bytes are the config: re-reading them gives the same state, and equal configs give equal IDs.
    let parsed: ImageConfigFile = serde_json::from_slice(&s.bytes).unwrap();
    assert_eq!(parsed, s.config);
    let mut t = base();
    let by = apply(&mut t, &mut a, "ENV A=1").unwrap();
    t.push_history(CREATED, by, true);
    assert_eq!(t.finish_step(CREATED).unwrap(), id);
    t.push_history(CREATED, "x".into(), false);
    assert_ne!(t.finish_step(CREATED).unwrap(), id);
    assert_eq!(t.config.history.last().unwrap().empty_layer, None);
}

#[test]
fn unknown_keys_survive_and_stale_keys_go_after_the_first_step() {
    let mut s = base();
    let raw = String::from_utf8(s.bytes.clone()).unwrap();
    assert!(raw.contains("\"container\"") && raw.contains("docker_version"));
    s.finish_step(CREATED).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&s.bytes).unwrap();
    for key in STALE_KEYS {
        assert!(v.get(key).is_none(), "{key}");
    }
    assert_eq!(v["moby.buildkit.buildinfo.v1"], "keep");
    assert_eq!(v["variant"], "v1");
    assert_eq!(v["config"]["ArgsEscaped"], true);
    assert_eq!(v["history"][0]["created_by"], "base");
}

#[test]
fn push_layer_extends_the_stored_chain_ids() {
    let mut s = base();
    let diff = digest('c');
    let chain = s.push_layer(diff.clone());
    let expected = Digest::of(format!("{} {}", digest('b'), diff).as_bytes());
    assert_eq!(chain, expected);
    assert_ne!(Some(&chain), tug_image::chain_ids(&s.diff_ids).last());
    assert_eq!(s.chain_ids, vec![digest('a'), digest('b'), expected]);
    assert_eq!(s.diff_ids, vec![digest('a'), digest('b'), diff.clone()]);
    assert_eq!(s.config.rootfs.diff_ids, s.diff_ids);

    assert_eq!(next_chain(None, &diff), diff);
    let mut scratch = StageState::scratch(&Platform::new("linux", "amd64", None)).unwrap();
    assert_eq!(scratch.push_layer(diff.clone()), diff);
}

#[test]
fn scratch_is_the_platform_and_nothing_else() {
    let s = StageState::scratch(&Platform::new("linux", "arm64", Some("v8"))).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&s.bytes).unwrap();
    assert_eq!(
        v,
        serde_json::json!({"architecture": "arm64", "os": "linux", "variant": "v8", "config": {},
                           "rootfs": {"type": "layers", "diff_ids": []}})
    );
    assert_eq!(s.id, Digest::of(&s.bytes));
    assert!(s.chain_ids.is_empty() && s.scope.run_env(&args(&[])).is_empty());
    assert_eq!(s.shell(), strings(&["/bin/sh", "-c"]));
}
