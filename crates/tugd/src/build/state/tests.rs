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
    assert_eq!(by, "/bin/sh -c #(nop)  SHELL [/bin/bash -eo pipefail -c]");
    let by = apply(&mut s, &mut a, "CMD echo hi").unwrap();
    assert_eq!(s.config.config.cmd, Some(strings(&["/bin/bash", "-eo", "pipefail", "-c", "echo hi"])));
    assert_eq!(by, r#"/bin/bash -eo pipefail -c #(nop)  CMD ["/bin/bash" "-eo" "pipefail" "-c" "echo hi"]"#);
    assert_eq!(s.run_args(&CmdLine::Exec(strings(&["a"]))), strings(&["a"]));
}

#[test]
fn expose_ranges_and_protocols() {
    let mut a = args(&[]);
    let mut s = base();
    apply(&mut s, &mut a, "ARG P=443").unwrap();
    let by = apply(&mut s, &mut a, "EXPOSE 80 53/UDP 8000-8002/tcp $P").unwrap();
    // BuildKit's history lists the parsed ports.
    assert_eq!(by, "/bin/sh -c #(nop)  EXPOSE 80/tcp 53/udp 8000/tcp 8001/tcp 8002/tcp 443/tcp");
    let ports: Vec<&String> = s.config.config.exposed_ports.as_ref().unwrap().keys().collect();
    assert_eq!(ports, ["443/tcp", "53/udp", "80/tcp", "8000/tcp", "8001/tcp", "8002/tcp"]);
    assert_eq!(apply(&mut s, &mut a, "EXPOSE x").unwrap_err(), "invalid containerPort: x");
    assert_eq!(apply(&mut s, &mut a, "EXPOSE 70000").unwrap_err(), "invalid containerPort: 70000");
    assert_eq!(apply(&mut s, &mut a, "EXPOSE 9-8").unwrap_err(), "invalid containerPort: 9-8");
    assert_eq!(apply(&mut s, &mut a, "EXPOSE 80/icmp").unwrap_err(), "invalid port: \"80/icmp\": invalid proto: icmp");
    assert_eq!(apply(&mut s, &mut a, "EXPOSE /tcp").unwrap_err(), "invalid port: \"/tcp\": no port specified");

    // Host-port forms, as `nat.ParsePortSpecs`: only the container port is exposed.
    let mut s = base();
    let by = apply(&mut s, &mut a, "EXPOSE 8080:80 127.0.0.1:81:81/udp [::1]:9000-9001:90-91").unwrap();
    assert_eq!(by, "/bin/sh -c #(nop)  EXPOSE 80/tcp 81/udp 90/tcp 91/tcp");
    let ports: Vec<&String> = s.config.config.exposed_ports.as_ref().unwrap().keys().collect();
    assert_eq!(ports, ["80/tcp", "81/udp", "90/tcp", "91/tcp"]);
    run(&mut s, &mut a, &["EXPOSE 8000-8009:80"]);
    assert_eq!(apply(&mut s, &mut a, "EXPOSE x:80").unwrap_err(), "invalid hostPort: x");
    assert_eq!(apply(&mut s, &mut a, "EXPOSE nope:1:80").unwrap_err(), "invalid IP address: nope");
    assert_eq!(
        apply(&mut s, &mut a, "EXPOSE 1-3:80-81").unwrap_err(),
        "invalid ranges specified for container and host Ports: 80-81 and 1-3"
    );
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

    // Empty flags are unset, as in BuildKit.
    run(&mut s, &mut a, &["HEALTHCHECK --interval= --retries= CMD x"]);
    let h = s.config.config.healthcheck.clone().unwrap();
    assert_eq!((h.interval, h.retries), (0, 0));

    run(&mut s, &mut a, &["HEALTHCHECK NONE"]);
    assert_eq!(s.config.config.healthcheck.as_ref().unwrap().test, Some(strings(&["NONE"])));

    let err = |line| apply(&mut base(), &mut args(&[]), line).unwrap_err();
    assert_eq!(err("HEALTHCHECK --interval=10us CMD x"), "Interval \"interval\" cannot be less than 1ms");
    assert_eq!(err("HEALTHCHECK --start-period=1ns CMD x"), "Interval \"start-period\" cannot be less than 1ms");
    assert_eq!(
        err("HEALTHCHECK --retries=2147483648 CMD x"),
        "strconv.ParseInt: parsing \"2147483648\": value out of range"
    );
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
    assert_eq!(apply(&mut s, &mut a, "STOPSIGNAL SIGNOPE").unwrap_err(), "invalid signal: SIGNOPE");
    for sig in ["SIGRTMIN+3", "SIGABRT", "SIGALRM", "SIGPIPE", "RTMAX-1"] {
        apply(&mut s, &mut a, &format!("STOPSIGNAL {sig}")).unwrap();
        assert_eq!(s.config.config.stop_signal.as_deref(), Some(sig));
    }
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
        serde_json::json!({"architecture": "arm64", "os": "linux", "variant": "v8",
                           "config": {"Env": [format!("PATH={DEFAULT_PATH}")], "WorkingDir": "/"},
                           "rootfs": {"type": "layers", "diff_ids": []}})
    );
    assert_eq!(s.id, Digest::of(&s.bytes));
    assert!(s.chain_ids.is_empty() && s.base_on_build.is_empty());
    assert_eq!(s.scope.run_env(&args(&[])), [format!("PATH={DEFAULT_PATH}")]);
    assert_eq!(s.shell(), strings(&["/bin/sh", "-c"]));
}

#[test]
fn scratch_config_bytes_are_pinned() {
    let mut s = StageState::scratch(&Platform::new("linux", "amd64", None)).unwrap();
    let mut a = args(&[]);
    let by = apply(&mut s, &mut a, "ENV A=1").unwrap();
    s.push_history(CREATED, by, true);
    s.finish_step(CREATED).unwrap();
    let expected = concat!(
        r#"{"architecture":"amd64","os":"linux","created":"2026-12-31T12:00:00Z","#,
        r#""config":{"Env":["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin","A=1"],"#,
        r#""WorkingDir":"/"},"rootfs":{"type":"layers","diff_ids":[]},"#,
        r#""history":[{"created":"2026-12-31T12:00:00Z","created_by":"/bin/sh -c #(nop)  ENV A=1","empty_layer":true}]}"#,
    );
    assert_eq!(String::from_utf8(s.bytes.clone()).unwrap(), expected);
}

#[test]
fn a_base_without_path_gets_the_default() {
    let raw =
        br#"{"architecture":"amd64","os":"linux","config":{"Env":["A=1"]},"rootfs":{"type":"layers","diff_ids":[]}}"#;
    let s = StageState::from_image(Digest::of(raw), raw.to_vec(), vec![]).unwrap();
    assert_eq!(env(&s), strings(&["A=1", &format!("PATH={DEFAULT_PATH}")]));
    assert_eq!(s.scope.lookup("PATH").as_deref(), Some(DEFAULT_PATH));
    // The base's bytes and ID are untouched until the first step.
    assert_eq!(s.bytes, raw.to_vec());

    let raw = br#"{"architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[]}}"#;
    let s = StageState::from_image(Digest::of(raw), raw.to_vec(), vec![]).unwrap();
    assert_eq!(env(&s), [format!("PATH={DEFAULT_PATH}")]);
}

#[test]
fn inherited_onbuild_triggers_are_cleared_but_kept_aside() {
    let raw = br#"{"architecture":"amd64","os":"linux","config":{"Env":["PATH=/bin"],"OnBuild":["RUN make","COPY . /x"]},"rootfs":{"type":"layers","diff_ids":[]}}"#;
    let mut s = StageState::from_image(Digest::of(raw), raw.to_vec(), vec![]).unwrap();
    assert_eq!(s.base_on_build, strings(&["RUN make", "COPY . /x"]));
    assert_eq!(s.config.config.on_build, None);
    s.finish_step(CREATED).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&s.bytes).unwrap();
    assert!(v["config"].get("OnBuild").is_none());

    // A stage's own ONBUILD is recorded, and a child stage clears it the same way.
    let mut a = args(&[]);
    run(&mut s, &mut a, &["ONBUILD RUN test"]);
    assert_eq!(s.config.config.on_build, Some(strings(&["RUN test"])));
    let child = StageState::from_stage(&s);
    assert_eq!(child.base_on_build, strings(&["RUN test"]));
    assert_eq!(child.config.config.on_build, None);
}

#[test]
fn a_child_stage_inherits_shell_and_its_entrypoint_clears_the_parent_cmd() {
    let mut a = args(&[]);
    let mut parent = base();
    run(&mut parent, &mut a, &[r#"SHELL ["/bin/bash", "-c"]"#, "CMD serve"]);
    assert!(parent.cmd_set);
    let mut child = StageState::from_stage(&parent);
    assert_eq!(child.shell(), strings(&["/bin/bash", "-c"]));
    let by = apply(&mut child, &mut a, "ENTRYPOINT app").unwrap();
    assert_eq!(by, r#"/bin/bash -c #(nop)  ENTRYPOINT ["/bin/bash" "-c" "app"]"#);
    assert_eq!(child.config.config.cmd, None);
    assert_eq!(child.config.config.entrypoint, Some(strings(&["/bin/bash", "-c", "app"])));
}

#[test]
fn arg_defaults_on_one_line_expand_one_after_another() {
    let mut a = args(&[("A", "given")]);
    let mut s = base();
    let by = apply(&mut s, &mut a, "ARG A=1 B=$A C=${B}x").unwrap();
    assert_eq!(by, "/bin/sh -c #(nop)  ARG A=1 B=given C=givenx");
    assert_eq!(s.scope.lookup("C").as_deref(), Some("givenx"));
}

#[test]
fn an_empty_workdir_keeps_the_current_one() {
    // BuildKit's NormalizeWorkdir uses the current directory; "cannot normalize nothing" is the classic builder's.
    let mut a = args(&[]);
    let mut s = base();
    run(&mut s, &mut a, &["WORKDIR /srv"]);
    assert_eq!(apply(&mut s, &mut a, "WORKDIR $NOPE").unwrap(), "/bin/sh -c #(nop)  WORKDIR /srv");
    assert_eq!(s.config.config.working_dir.as_deref(), Some("/srv"));
    let mut s = base();
    run(&mut s, &mut a, &["WORKDIR $NOPE"]);
    assert_eq!(s.config.config.working_dir.as_deref(), Some("/"));
}

#[test]
fn next_chain_matches_chain_ids_from_the_bottom() {
    let diffs = vec![digest('a'), digest('b'), digest('c')];
    let mut last: Option<Digest> = None;
    let mut ours = Vec::new();
    for d in &diffs {
        let c = next_chain(last.as_ref(), d);
        ours.push(c.clone());
        last = Some(c);
    }
    assert_eq!(ours, tug_image::chain_ids(&diffs));
}
