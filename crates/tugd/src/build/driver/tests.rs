use super::*;

fn req(dockerfile: &str) -> BuildRequest {
    BuildRequest { dockerfile: dockerfile.into(), dockerfile_name: "Dockerfile".into(), ..Default::default() }
}

fn plan_of(r: &BuildRequest) -> Result<Plan, ApiError> {
    let root = tempfile::tempdir().unwrap();
    plan(&Daemon::for_tests(root.path()), r)
}

#[test]
fn steps_count_meta_args_and_stages_up_to_the_target() {
    let text = "ARG A=1\nFROM scratch AS one\nENV X=1\nFROM one AS two\nCMD [\"x\"]\nLABEL a=b\nFROM two\nENV Y=2\n";
    let p = plan_of(&req(text)).unwrap();
    assert_eq!((p.target, p.total_steps), (2, 1 + 2 + 3 + 2));
    let p = plan_of(&BuildRequest { target: Some("ONE".into()), ..req(text) }).unwrap();
    assert_eq!((p.target, p.total_steps), (0, 1 + 2));
}

#[test]
fn tags_are_normalized() {
    let p =
        plan_of(&BuildRequest { tags: vec!["demo".into(), "ghcr.io/o/r:v1".into()], ..req("FROM scratch") }).unwrap();
    let tags: Vec<String> = p.tags.iter().map(|t| t.to_string()).collect();
    assert_eq!(tags, ["docker.io/library/demo:latest", "ghcr.io/o/r:v1"]);
}

#[test]
fn errors_have_dockers_text() {
    let cases = [
        (req("FROM scratch\nFOO bar\n"), "Dockerfile parse error line 2: unknown instruction: FOO"),
        (req(""), "the Dockerfile cannot be empty"),
        (
            BuildRequest { tags: vec!["Bad/UPPER".into()], ..req("FROM scratch") },
            "invalid argument \"Bad/UPPER\" for \"-t, --tag\" flag: invalid reference format: repository name \
             (UPPER) must be lowercase",
        ),
        (
            BuildRequest { tags: vec!["Upper".into()], ..req("FROM scratch") },
            "invalid argument \"Upper\" for \"-t, --tag\" flag: invalid reference format: repository name \
             (library/Upper) must be lowercase",
        ),
        (
            BuildRequest { tags: vec!["docker.io/Foo".into()], ..req("FROM scratch") },
            "invalid argument \"docker.io/Foo\" for \"-t, --tag\" flag: invalid reference format: repository name \
             (library/Foo) must be lowercase",
        ),
        (
            BuildRequest { tags: vec!["a:b:c".into()], ..req("FROM scratch") },
            "invalid argument \"a:b:c\" for \"-t, --tag\" flag: invalid reference format",
        ),
        (
            BuildRequest { tags: vec![format!("a@sha256:{}", "0".repeat(64))], ..req("FROM scratch") },
            &format!(
                "invalid argument \"a@sha256:{}\" for \"-t, --tag\" flag: invalid reference format",
                "0".repeat(64)
            ),
        ),
        (BuildRequest { network: Some("host".into()), ..req("FROM scratch") }, "network mode \"host\" not supported"),
        (
            BuildRequest { target: Some("nope".into()), ..req("FROM scratch AS a") },
            "failed to reach build target nope in Dockerfile",
        ),
    ];
    for (r, want) in cases {
        let e = plan_of(&r).unwrap_err();
        assert_eq!(e.code, tug_api::ErrorCode::Invalid, "{want}");
        assert_eq!(e.message, want);
    }
}

#[test]
fn network_settings() {
    let net = |n: Option<&str>| plan_of(&BuildRequest { network: n.map(Into::into), ..req("FROM scratch") });
    // The test daemon's default network is none.
    for n in [None, Some("default"), Some("bridge"), Some("none")] {
        assert_eq!(net(n).unwrap().network, NetworkSetting::None, "{n:?}");
    }
}

// ---- execute (Task 10b) ----

mod execute {
    use std::collections::BTreeMap;

    use axum::http::{Method, StatusCode};
    use tug_api::build::BuildEvent;
    use tug_image::oci::ImageConfigFile;
    use tug_image::{Digest, ImageRecord, LayerMeta, Platform, Store};

    use super::super::*;
    use super::req;
    use crate::api::containers::tests::put_image;
    use crate::api::tests::call;
    use crate::build::{BuildDir, cleanup};

    /// The chain ID `put_image` gives its images, committed as a real (one-file) layer.
    fn base_layer(store: &Store) -> Digest {
        let chain_id = Digest::of(b"layer");
        if !store.has_layer(&chain_id) {
            let staged = store.temp_dir().unwrap().keep();
            std::fs::write(staged.join("f"), "x").unwrap();
            let meta = LayerMeta { chain_id: chain_id.clone(), diff_id: chain_id.clone(), parent: None, size: 7 };
            store.commit_layer(&staged, &meta).unwrap();
        }
        chain_id
    }

    /// `put_image` with its layer in the store.
    fn base(store: &Store, reference: &str) -> Digest {
        base_layer(store);
        put_image(store, reference)
    }

    /// An image whose config is `config`, on `put_image`'s layer.
    fn base_with(store: &Store, reference: &str, config: &str) -> Digest {
        let chain = base_layer(store);
        let config_digest = store.put_blob(config.as_bytes()).unwrap();
        let manifest_digest = store.put_blob(format!("manifest {reference}").as_bytes()).unwrap();
        let rec = ImageRecord {
            reference: reference.to_string(),
            manifest_digest,
            config_digest: config_digest.clone(),
            chain_ids: vec![chain],
            size: 7,
            created: None,
        };
        store.put_image(rec).unwrap();
        config_digest
    }

    struct Built {
        result: Result<Digest, RunError>,
        events: Vec<BuildEvent>,
    }

    impl Built {
        fn statuses(&self) -> Vec<String> {
            self.events
                .iter()
                .filter_map(|e| match e {
                    BuildEvent::Status { text } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        }

        fn warnings(&self) -> Vec<String> {
            self.events
                .iter()
                .filter_map(|e| match e {
                    BuildEvent::Warning { message } => Some(message.clone()),
                    _ => None,
                })
                .collect()
        }

        /// The IDs of the ` ---> ` lines.
        fn ids(&self) -> Vec<String> {
            self.statuses().iter().filter_map(|s| s.strip_prefix(" ---> ").map(|id| id.trim().to_string())).collect()
        }
    }

    async fn run_build(d: &AppState, r: BuildRequest) -> Built {
        let plan = plan(d, &r).unwrap();
        let root = d.config.root.clone();
        let dir = BuildDir::create(&root).unwrap();
        let (out, mut rx) = mpsc::channel(1024);
        let result = execute(d, &dir, plan, r.build_args.clone(), out).await;
        cleanup(d, &dir);
        let mut events = Vec::new();
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }
        Built { result, events }
    }

    fn config_of(d: &AppState, id: &Digest) -> ImageConfigFile {
        let blob = d.store.get_blob(id).unwrap();
        assert_eq!(Digest::of(&blob), *id);
        serde_json::from_slice(&blob).unwrap()
    }

    const METADATA: &str = "FROM base:1
ENV A=1 B=$A
LABEL l=\"v 1\"
ARG X=def
USER u:$X
CMD [\"run\"]
ENTRYPOINT [\"/e\"]
EXPOSE 80 90/udp
VOLUME /data
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=5s CMD true
ONBUILD RUN echo hi
MAINTAINER me
";

    #[tokio::test]
    async fn a_metadata_only_build() {
        let root = tempfile::tempdir().unwrap();
        let d = Daemon::for_tests(root.path());
        let base_id = base(&d.store, "docker.io/library/base:1");
        let mut events = d.events.subscribe();
        let r = BuildRequest {
            tags: vec!["x:1".into(), "ghcr.io/o/x:2".into()],
            build_args: BTreeMap::from([("X".to_string(), "given".to_string())]),
            ..req(METADATA)
        };
        let built = run_build(&d, r).await;
        let id = built.result.clone().unwrap();

        // The exact lines, with the IDs checked apart.
        let ids = built.ids();
        assert_eq!(ids.len(), 13);
        assert_eq!(ids[0], base_id.short());
        assert_eq!(ids[12], id.short(), "the final ID is the last ---> ID");
        let mut want = Vec::new();
        for (n, line) in METADATA.lines().enumerate() {
            want.push(format!("Step {}/13 : {line}\n", n + 1));
            want.push(format!(" ---> {}\n", ids[n]));
        }
        want.push(format!("Successfully built {}\n", id.short()));
        want.push("Successfully tagged x:1\n".into());
        want.push("Successfully tagged ghcr.io/o/x:2\n".into());
        assert_eq!(built.statuses(), want);
        assert!(built.warnings().is_empty(), "{:?}", built.warnings());
        // Every step makes a new ID.
        let unique: std::collections::HashSet<_> = ids.iter().collect();
        assert_eq!(unique.len(), 13);

        // The stored image.
        let image = d.store.get_image("x:1").unwrap();
        assert_eq!(image.id, id);
        assert_eq!(image.manifest_digest, None);
        assert_eq!(image.chain_ids, [Digest::of(b"layer")]);
        assert_eq!(image.size, 7);
        assert_eq!(image.repo_tags, ["docker.io/library/x:1".to_string(), "ghcr.io/o/x:2".to_string()]);
        assert_eq!(d.store.get_image("base:1").unwrap().id, base_id, "the base keeps its tag");

        let config = config_of(&d, &id);
        let c = &config.config;
        assert_eq!(c.env.as_deref().unwrap(), ["PATH=/bin", "A=1", "B="]);
        assert_eq!(c.labels.as_ref().unwrap()["l"], "v 1");
        assert_eq!(c.user.as_deref(), Some("u:given"));
        assert_eq!(c.cmd.as_deref().unwrap(), ["run"], "CMD set in the stage stays");
        assert_eq!(c.entrypoint.as_deref().unwrap(), ["/e"]);
        assert_eq!(c.exposed_ports.as_ref().unwrap().keys().collect::<Vec<_>>(), ["80/tcp", "90/udp"]);
        assert!(c.volumes.as_ref().unwrap().contains_key("/data"));
        assert_eq!(c.stop_signal.as_deref(), Some("SIGTERM"));
        let health = c.healthcheck.as_ref().unwrap();
        assert_eq!(health.test.as_deref().unwrap(), ["CMD-SHELL", "true"]);
        assert_eq!(health.interval, 5_000_000_000);
        assert_eq!(c.on_build.as_deref().unwrap(), ["RUN echo hi"]);
        assert_eq!(config.author.as_deref(), Some("me"));
        assert_eq!(config.rootfs.diff_ids, Vec::<Digest>::new(), "put_image's config has no diff IDs");

        // One history entry per step after FROM, all without a layer; `created` is the last one's.
        assert_eq!(config.history.len(), 12);
        assert!(config.history.iter().all(|h| h.empty_layer == Some(true)));
        assert_eq!(config.created, config.history[11].created);
        let by: Vec<&str> = config.history.iter().map(|h| h.created_by.as_deref().unwrap()).collect();
        assert_eq!(by[0], "/bin/sh -c #(nop)  ENV A=1 B=");
        assert_eq!(by[2], "/bin/sh -c #(nop)  ARG X=def");
        assert_eq!(by[11], "/bin/sh -c #(nop)  MAINTAINER me");

        // An `image tag` event per tag.
        let mut tagged = Vec::new();
        while let Ok(ev) = events.try_recv() {
            assert_eq!((ev.r#type, ev.action.as_str(), ev.id.as_str()), (EventType::Image, "tag", &*id.to_string()));
            tagged.push(ev.attrs["name"].clone());
        }
        assert_eq!(tagged, ["x:1", "ghcr.io/o/x:2"]);
    }

    #[tokio::test]
    async fn multi_stage_with_a_target_and_a_meta_arg_base() {
        let root = tempfile::tempdir().unwrap();
        let d = Daemon::for_tests(root.path());
        let base_id = base(&d.store, "docker.io/library/base:1");
        let text =
            "ARG BASE=base:1\nFROM ${BASE} AS one\nENV S=one\nFROM one AS two\nLABEL t=two\nFROM scratch\nENV Z=1\n";
        let built =
            run_build(&d, BuildRequest { target: Some("two".into()), tags: vec!["t:1".into()], ..req(text) }).await;
        let id = built.result.clone().unwrap();
        let steps: Vec<String> = built.statuses().into_iter().filter(|s| s.starts_with("Step ")).collect();
        assert_eq!(
            steps,
            [
                "Step 1/5 : ARG BASE=base:1\n",
                "Step 2/5 : FROM ${BASE} AS one\n",
                "Step 3/5 : ENV S=one\n",
                "Step 4/5 : FROM one AS two\n",
                "Step 5/5 : LABEL t=two\n",
            ]
        );
        // The meta-ARG has no ---> line; FROM one prints stage one's last ID.
        let ids = built.ids();
        assert_eq!(ids.len(), 4);
        assert_eq!(ids[0], base_id.short());
        assert_eq!(ids[2], ids[1]);
        assert_eq!(ids[3], id.short());
        let statuses = built.statuses();
        assert_eq!(statuses[0], "Step 1/5 : ARG BASE=base:1\n");
        assert_eq!(statuses[1], "Step 2/5 : FROM ${BASE} AS one\n");

        let config = config_of(&d, &id);
        assert_eq!(config.config.env.as_deref().unwrap(), ["PATH=/bin", "S=one"], "inherited from stage one");
        assert_eq!(config.config.labels.as_ref().unwrap()["t"], "two");
        assert_eq!(config.history.len(), 2);
        assert_eq!(d.store.get_image("t:1").unwrap().chain_ids, [Digest::of(b"layer")]);
    }

    #[tokio::test]
    async fn a_from_only_build_tags_the_base() {
        let root = tempfile::tempdir().unwrap();
        let d = Daemon::for_tests(root.path());
        let base_id = base(&d.store, "docker.io/library/base:1");
        let built = run_build(&d, BuildRequest { tags: vec!["x:1".into()], ..req("FROM base:1 AS a\nFROM a\n") }).await;
        assert_eq!(built.result.clone().unwrap(), base_id);
        assert_eq!(built.ids(), [base_id.short(), base_id.short()]);
        let image = d.store.get_image("x:1").unwrap();
        assert_eq!(image.id, base_id);
        assert!(image.manifest_digest.is_some(), "the base's entry is kept as it is");
        assert_eq!(image.repo_tags, ["docker.io/library/base:1", "docker.io/library/x:1"]);
    }

    #[tokio::test]
    async fn a_base_removed_mid_build_is_recorded_again() {
        let root = tempfile::tempdir().unwrap();
        let d = Daemon::for_tests(root.path());
        let base_id = base(&d.store, "docker.io/library/base:1");
        let r = BuildRequest { tags: vec!["x:1".into()], ..req("FROM base:1 AS a\nFROM a\n") };
        let plan = plan(&d, &r).unwrap();
        let dir = BuildDir::create(&d.config.root).unwrap();
        let (out, _rx) = mpsc::channel(1024);
        let state = build(&d, &dir, &plan, BTreeMap::new(), &out).await.unwrap();

        // rmi of the base: the config blob goes; the leased layer stays.
        let (status, body) = call(d.clone(), Method::DELETE, "/v1/images/base:1", None).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert!(d.store.get_blob(&base_id).is_err());
        assert!(d.store.has_layer(&Digest::of(b"layer")));

        let id = record(&d, &state, &plan.tags, &out).await.unwrap();
        cleanup(&d, &dir);
        assert_eq!(id, base_id);
        let image = d.store.get_image("x:1").unwrap();
        assert_eq!((image.id.clone(), image.manifest_digest.clone()), (base_id.clone(), None));
        assert_eq!(image.chain_ids, [Digest::of(b"layer")]);
        assert_eq!(Digest::of(&d.store.get_blob(&base_id).unwrap()), base_id);
    }

    #[tokio::test]
    async fn unused_build_args_warn_and_no_tag_is_dangling() {
        let root = tempfile::tempdir().unwrap();
        let d = Daemon::for_tests(root.path());
        base(&d.store, "docker.io/library/base:1");
        let args = BTreeMap::from([
            ("B".to_string(), "1".to_string()),
            ("A".to_string(), "2".to_string()),
            ("USED".to_string(), "3".to_string()),
            ("HTTP_PROXY".to_string(), "p".to_string()),
        ]);
        let built =
            run_build(&d, BuildRequest { build_args: args, ..req("FROM base:1\nARG USED\nENV V=$USED\n") }).await;
        let id = built.result.clone().unwrap();
        assert_eq!(built.warnings(), ["One or more build-args [A B] were not consumed"]);
        // The warning comes before the Successfully lines, as in classic.
        let last: Vec<&BuildEvent> = built.events.iter().rev().take(2).collect();
        assert_eq!(*last[0], BuildEvent::Status { text: format!("Successfully built {}\n", id.short()) });
        assert!(matches!(last[1], BuildEvent::Warning { .. }));
        let image = d.store.list_images().unwrap().into_iter().find(|i| i.id == id).unwrap();
        assert!(image.repo_tags.is_empty(), "dangling");
        assert_eq!(config_of(&d, &id).config.env.as_deref().unwrap(), ["PATH=/bin", "V=3"]);
    }

    #[tokio::test]
    async fn parser_and_onbuild_warnings() {
        let root = tempfile::tempdir().unwrap();
        let d = Daemon::for_tests(root.path());
        let config = r#"{"architecture":"amd64","os":"linux","config":{"OnBuild":["RUN a","RUN b"]},"rootfs":{"type":"layers","diff_ids":[]}}"#;
        base_with(&d.store, "docker.io/library/ob:1", config);
        let built = run_build(&d, req("FROM ob:1\nENV A=1 \\\n\n  B=2\n")).await;
        built.result.clone().unwrap();
        assert_eq!(
            built.warnings(),
            [
                "Empty continuation lines will become errors in a future release".to_string(),
                "ob:1 has 2 ONBUILD triggers; tug does not run them yet".to_string(),
            ]
        );
        // The first event is the parser's warning, before step 1.
        assert!(matches!(&built.events[0], BuildEvent::Warning { .. }));
    }

    #[tokio::test]
    async fn from_scratch_prints_no_id_and_has_the_scratch_config() {
        let root = tempfile::tempdir().unwrap();
        let d = Daemon::for_tests(root.path());
        let built = run_build(&d, req("FROM scratch\nCMD [\"x\"]\n")).await;
        let id = built.result.clone().unwrap();
        assert_eq!(built.ids(), [id.short()]);
        let config = config_of(&d, &id);
        assert_eq!(config.config.cmd.as_deref().unwrap(), ["x"]);
        assert!(d.store.list_images().unwrap().iter().any(|i| i.id == id && i.chain_ids.is_empty()));
    }

    #[tokio::test]
    async fn step_errors_fail_the_build() {
        let root = tempfile::tempdir().unwrap();
        let d = Daemon::for_tests(root.path());
        let built = run_build(&d, req("FROM scratch\nEXPOSE x\n")).await;
        assert_eq!(built.result.unwrap_err(), RunError::new("invalid containerPort: x"));
        let built = run_build(&d, req("FROM scratch\nCOPY a /\n")).await;
        assert_eq!(
            built.result.unwrap_err(),
            RunError::new(
                "COPY failed: file not found in build context or excluded by .dockerignore: stat a: file does not exist"
            )
        );
        let built = run_build(&d, req("FROM scratch\nCOPY --chmod=u+x a /\n")).await;
        assert_eq!(built.result.unwrap_err(), RunError::new("invalid --chmod value"));
        let built = run_build(&d, req("FROM scratch\nADD https://x/y /\n")).await;
        assert_eq!(built.result.unwrap_err(), RunError::new("ADD from a URL is not supported yet"));
        // `--from`: the reserved scratch is empty; a later stage or a bad index is refused.
        let built = run_build(&d, req("FROM scratch\nCOPY --from=scratch a /\n")).await;
        assert_eq!(built.result.unwrap_err(), RunError::new("COPY failed: stat a: file does not exist"));
        let built = run_build(&d, req("FROM scratch\nCOPY --from=next a /\nFROM scratch AS next\n")).await;
        assert_eq!(
            built.result.unwrap_err(),
            RunError::new("cannot copy from stage \"next\", it needs to be defined before current stage \"stage-0\"")
        );
        let built = run_build(&d, req("FROM scratch\nCOPY --from=1 a /\n")).await;
        assert_eq!(built.result.unwrap_err(), RunError::new("invalid stage index 1"));
        let built = run_build(&d, req("ARG B\nFROM $B\n")).await;
        assert_eq!(built.result.unwrap_err(), RunError::new("base name ($B) should not be blank"));
        let built = run_build(&d, req("FROM --platform=linux/s390x scratch\n")).await;
        assert!(
            built.result.unwrap_err().message.starts_with("FROM --platform=linux/s390x: tug builds only for linux/")
        );
        assert!(d.store.list_images().unwrap().is_empty(), "nothing is recorded");
    }

    /// Steps that write nothing need no mount: a COPY whose sources are all wildcards that match
    /// nothing (not even the destination is made), and `WORKDIR /`.
    #[tokio::test]
    async fn empty_copies_and_workdir_root_make_no_layer() {
        let root = tempfile::tempdir().unwrap();
        let d = Daemon::for_tests(root.path());
        let r = BuildRequest { tags: vec!["x:1".into()], ..req("FROM scratch\nCOPY a* b?/c* /dst/\nWORKDIR /\n") };
        let built = run_build(&d, r).await;
        let id = built.result.unwrap();
        let config = config_of(&d, &id);
        assert!(config.rootfs.diff_ids.is_empty());
        let by: Vec<(&str, Option<bool>)> =
            config.history.iter().map(|h| (h.created_by.as_deref().unwrap(), h.empty_layer)).collect();
        assert_eq!(
            by,
            [("/bin/sh -c #(nop) COPY a* b?/c* in /dst/ ", Some(true)), ("/bin/sh -c #(nop)  WORKDIR /", Some(true))]
        );
        assert_eq!(config.created, config.history[1].created);
        assert!(d.store.get_image("x:1").unwrap().chain_ids.is_empty());
    }

    #[tokio::test]
    async fn a_closed_channel_cancels_and_records_nothing() {
        let root = tempfile::tempdir().unwrap();
        let d = Daemon::for_tests(root.path());
        base(&d.store, "docker.io/library/base:1");
        let r = BuildRequest { tags: vec!["x:1".into()], ..req(METADATA) };
        let plan = plan(&d, &r).unwrap();
        let dir = BuildDir::create(&d.config.root).unwrap();
        let (out, rx) = mpsc::channel(1024);
        drop(rx);
        let err = execute(&d, &dir, plan, BTreeMap::new(), out).await.unwrap_err();
        cleanup(&d, &dir);
        assert!(err.is_cancelled(), "{err:?}");
        assert_eq!(d.store.list_images().unwrap().len(), 1, "only the base");
        assert!(d.store.get_image("x:1").is_err());
    }

    #[test]
    fn platforms() {
        let amd = Platform::new("linux", "amd64", None);
        let arm = Platform::new("linux", "arm64", Some("v8"));
        assert!(check_platform("linux/amd64", &amd).is_ok());
        assert!(check_platform("linux/arm64", &arm).is_ok());
        assert!(check_platform("linux/arm64/v8", &arm).is_ok());
        assert_eq!(
            check_platform("linux/amd64/v2", &amd).unwrap_err().message,
            "FROM --platform=linux/amd64/v2: tug builds only for linux/amd64"
        );
        assert_eq!(
            check_platform("linux/amd64", &arm).unwrap_err().message,
            "FROM --platform=linux/amd64: tug builds only for linux/arm64/v8"
        );
    }
}
