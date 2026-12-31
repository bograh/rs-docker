use super::*;

fn ok(text: &str) -> Dockerfile {
    parse(text).unwrap_or_else(|e| panic!("{text:?}: {e}"))
}

/// The one instruction after `FROM a`.
fn one(line: &str) -> Kind {
    let mut file = ok(&format!("FROM a\n{line}\n"));
    assert_eq!(file.stages[0].instructions.len(), 1, "{line:?}");
    file.stages[0].instructions.remove(0).kind
}

fn err(line: &str) -> String {
    let e = parse(&format!("FROM a\n{line}\n")).expect_err(line);
    assert_eq!(e.line, 2, "{line:?}");
    e.message
}

fn shell(s: &str) -> CmdLine {
    CmdLine::Shell(s.into())
}

fn exec(v: &[&str]) -> CmdLine {
    CmdLine::Exec(strings(v))
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

fn copy(sources: &[&str], dest: &str) -> CopyArgs {
    CopyArgs { sources: strings(sources), dest: dest.into(), ..Default::default() }
}

#[test]
fn escape_directive() {
    let file = ok("# escape=`\nFROM a\nCOPY testfile.txt c:\\\nRUN dir c:\\ `\n  && echo\n");
    assert_eq!(file.escape, '`');
    let ins = &file.stages[0].instructions;
    assert_eq!(ins[0].kind, Kind::Copy(copy(&["testfile.txt"], "c:\\")));
    assert_eq!(ins[1].kind, Kind::Run(shell("dir c:\\   && echo")));
    assert_eq!(ok("#  ESCAPE = `  \nFROM a").escape, '`');
    assert_eq!(ok("\u{feff}# escape=`\r\nFROM a\r\n").escape, '`');
    assert_eq!(ok("# escape=\\\nFROM a").escape, '\\');
}

#[test]
fn directives_only_at_the_top() {
    for text in [
        "# a comment\n# escape=`\nFROM a",
        "\n# escape=`\nFROM a",
        "# unknown=1\n# escape=`\nFROM a",
        "FROM a\n# escape=`",
    ] {
        assert_eq!(ok(text).escape, '\\', "{text:?}");
    }
    assert_eq!(ok("# syntax=docker/dockerfile:1\n# check=skip=all\n# escape=`\nFROM a").escape, '`');
}

#[test]
fn bad_directives() {
    let e = parse("# escape=`\n# escape=`\nFROM a").unwrap_err();
    assert_eq!(e, ParseError { line: 2, message: "only one escape parser directive can be used".into() });
    assert!(parse("# syntax=a\n# syntax=b\nFROM a").is_err());
    let e = parse("# escape=x\nFROM a").unwrap_err();
    assert_eq!(e.to_string(), "Dockerfile parse error line 1: invalid ESCAPE 'x'. Must be ` or \\");
}

#[test]
fn continuations() {
    let file = ok("FROM a\nRUN apt-get update \\\n    # a comment \\\n  && apt-get \\  \t\n install x\nUSER u\n");
    let run = &file.stages[0].instructions[0];
    assert_eq!(run.line, 2);
    assert_eq!(run.text, "RUN apt-get update   && apt-get  install x");
    assert_eq!(run.kind, Kind::Run(shell("apt-get update   && apt-get  install x")));
    assert_eq!(file.stages[0].instructions[1].line, 6);
    assert!(file.warnings.is_empty());
    // Joined with nothing in between, also inside a keyword.
    assert_eq!(one("R\\\nUN echo a\\\nb"), Kind::Run(shell("echo ab")));
}

#[test]
fn a_doubled_escape_does_not_continue() {
    // The Docker docs' Windows example.
    let file = ok("FROM a\nCOPY testfile.txt c:\\\\\nRUN dir c:\\\n");
    let ins = &file.stages[0].instructions;
    assert_eq!(ins.len(), 2);
    assert_eq!(ins[0].kind, Kind::Copy(copy(&["testfile.txt"], "c:\\\\")));
    assert_eq!(ins[1].kind, Kind::Run(shell("dir c:")));
    let file = ok("# escape=`\nFROM a\nRUN a``\nUSER u");
    assert_eq!(file.stages[0].instructions[0].kind, Kind::Run(shell("a``")));
    // A line of only the escape still continues.
    assert_eq!(one("RUN a \\\n\\\n b"), Kind::Run(shell("a  b")));
}

#[test]
fn empty_continuation_lines_warn_once() {
    let file = ok("FROM a\nRUN a \\\n\n  \n b\nRUN c \\\n\n d\n");
    assert_eq!(file.warnings, [EMPTY_CONTINUATION]);
    assert_eq!(file.stages[0].instructions[0].kind, Kind::Run(shell("a  b")));
}

#[test]
fn escape_at_the_end_of_the_file() {
    for text in ["FROM a\nRUN x \\", "FROM a\nRUN x \\\n", "FROM a\nRUN x\n\\\n"] {
        let file = ok(text);
        assert_eq!(file.stages[0].instructions[0].kind, Kind::Run(shell("x")), "{text:?}");
        assert!(file.warnings.is_empty(), "{text:?}");
    }
}

#[test]
fn a_comment_does_not_continue() {
    assert_eq!(one("# note \\\nUSER u"), Kind::User("u".into()));
    // `#` after the start of a line is not a comment.
    assert_eq!(one("RUN echo # no"), Kind::Run(shell("echo # no")));
}

#[test]
fn keywords_ignore_case() {
    assert_eq!(one("  rUn\t echo "), Kind::Run(shell("echo")));
    assert_eq!(ok("from a as B").stages[0].name.as_deref(), Some("b"));
}

#[test]
fn exec_and_shell_forms() {
    assert_eq!(one(r#"RUN ["a", "b c"]"#), Kind::Run(exec(&["a", "b c"])));
    assert_eq!(one(r#"CMD [ "a" ]"#), Kind::Cmd(exec(&["a"])));
    assert_eq!(one(r#"ENTRYPOINT ["a"]"#), Kind::Entrypoint(exec(&["a"])));
    assert_eq!(one("CMD []"), Kind::Cmd(exec(&[])));
    assert_eq!(one("ENTRYPOINT []"), Kind::Entrypoint(exec(&[])));
    for bad in ["['a']", "[ -f x ] && echo", r#"["a",]"#, r#"["a"] && b"#, r#"["c:\x"]"#] {
        assert_eq!(one(&format!("RUN {bad}")), Kind::Run(shell(bad)));
        assert_eq!(one(&format!("CMD {bad}")), Kind::Cmd(shell(bad)));
        assert_eq!(one(&format!("ENTRYPOINT {bad}")), Kind::Entrypoint(shell(bad)));
    }
    assert!(err("CMD [1]").contains("strings only"));
    assert_eq!(err("RUN"), "RUN requires at least one argument");
    assert_eq!(err("RUN []"), "RUN requires at least one argument");
    assert_eq!(err("CMD"), "CMD requires at least one argument");
}

#[test]
fn shell_needs_json() {
    assert_eq!(one(r#"SHELL ["/bin/bash", "-c"]"#), Kind::Shell(strings(&["/bin/bash", "-c"])));
    for bad in ["SHELL /bin/bash -c", "SHELL ['a']"] {
        assert_eq!(err(bad), "SHELL requires the arguments to be in JSON form");
    }
    assert_eq!(err("SHELL []"), "SHELL requires at least one argument");
}

#[test]
fn env_and_label() {
    assert_eq!(one("ENV A b  c=d"), Kind::Env(pairs(&[("A", "b  c=d")])));
    assert_eq!(one("ENV A=1 B= C=x=y"), Kind::Env(pairs(&[("A", "1"), ("B", ""), ("C", "x=y")])));
    assert_eq!(
        one(r#"ENV A="x y" B='$z \' C=p\ q"#),
        Kind::Env(pairs(&[("A", "\"x y\""), ("B", "'$z \\'"), ("C", "p\\ q")]))
    );
    assert_eq!(
        one(r#"LABEL "com.a b"="c d" version=1"#),
        Kind::Label(pairs(&[("\"com.a b\"", "\"c d\""), ("version", "1")]))
    );
    assert_eq!(one("LABEL k v w"), Kind::Label(pairs(&[("k", "v w")])));
    assert_eq!(err("ENV A"), "ENV must have two arguments");
    assert_eq!(err("LABEL A"), "LABEL must have two arguments");
    assert_eq!(err("ENV"), "ENV requires at least one argument");
    assert_eq!(err("ENV A=1 B"), "Syntax error - can't find = in \"B\". Must be of the form: name=value");
    assert_eq!(err("ENV =1"), "ENV names can not be blank");
}

#[test]
fn arg_shapes() {
    let arg =
        |v: &[(&str, Option<&str>)]| Kind::Arg(v.iter().map(|(a, b)| (a.to_string(), b.map(str::to_string))).collect());
    assert_eq!(one("ARG A"), arg(&[("A", None)]));
    assert_eq!(one(r#"ARG A= B="x y" C"#), arg(&[("A", Some("")), ("B", Some("\"x y\"")), ("C", None)]));
    assert_eq!(err("ARG"), "ARG requires at least one argument");
    assert_eq!(err("ARG =x"), "ARG names can not be blank");
}

#[test]
fn single_value_and_list_instructions() {
    assert_eq!(one("WORKDIR /a b"), Kind::Workdir("/a b".into()));
    assert_eq!(one("USER $U:g"), Kind::User("$U:g".into()));
    assert_eq!(one("STOPSIGNAL SIGINT"), Kind::StopSignal("SIGINT".into()));
    assert_eq!(one("MAINTAINER A B <a@b>"), Kind::Maintainer("A B <a@b>".into()));
    assert_eq!(one("EXPOSE 80  443/udp"), Kind::Expose(strings(&["80", "443/udp"])));
    assert_eq!(one(r#"VOLUME ["/a b"]"#), Kind::Volume(strings(&["/a b"])));
    assert_eq!(one("VOLUME /a /b"), Kind::Volume(strings(&["/a", "/b"])));
    assert_eq!(err("WORKDIR"), "WORKDIR requires exactly one argument");
    assert_eq!(err("EXPOSE"), "EXPOSE requires at least one argument");
    assert_eq!(err("VOLUME []"), "VOLUME requires at least one argument");
    assert_eq!(err("USER --x u"), "Unknown flag: x");
    // After `--`, words are no longer flags.
    assert_eq!(one("CMD -- --x"), Kind::Cmd(shell("--x")));
}

#[test]
fn copy_and_add() {
    assert_eq!(one("COPY a b c/"), Kind::Copy(copy(&["a", "b"], "c/")));
    let flags = CopyArgs {
        from: Some("build".into()),
        chown: Some("\"u: g\"".into()),
        chmod: Some("$M".into()),
        link: true,
        ..copy(&["a"], "b")
    };
    assert_eq!(one(r#"COPY --from=build --chown="u: g" --chmod=$M --link a b"#), Kind::Copy(flags.clone()));
    assert_eq!(one(r#"COPY --link=true --chmod=$M --chown="u: g" --from=build ["a", "b"]"#), Kind::Copy(flags));
    // `--from` is dequoted, never expanded.
    let from = |f: &str| CopyArgs { from: Some(f.into()), ..copy(&["a"], "b") };
    assert_eq!(one(r#"COPY --from="build" a b"#), Kind::Copy(from("build")));
    assert_eq!(one(r#"COPY --from='x y' a b"#), Kind::Copy(from("x y")));
    for bad in ["COPY --from=$S a b", "COPY --from=${S:-x} a b", "COPY --from='$S' a b"] {
        assert_eq!(err(bad), FROM_EXPANSION, "{bad}");
    }
    assert_eq!(one(r#"COPY ["a b", "c d"]"#), Kind::Copy(copy(&["a b"], "c d")));
    assert_eq!(one("COPY ['a', 'b']"), Kind::Copy(copy(&["['a',"], "'b']")));
    assert_eq!(
        one("ADD --chown=1 --link=false a b"),
        Kind::Add(CopyArgs { chown: Some("1".into()), ..copy(&["a"], "b") })
    );
}

#[test]
fn copy_and_add_errors() {
    for bad in ["COPY", "COPY a", r#"COPY ["a"]"#, "COPY --from=x a"] {
        assert_eq!(err(bad), "COPY requires at least two arguments");
    }
    assert_eq!(err("ADD a"), "ADD requires at least two arguments");
    assert_eq!(err("COPY --chwn=1 a b"), "Unknown flag: chwn");
    assert_eq!(err("ADD --from=x a b"), "Unknown flag: from");
    assert_eq!(err("COPY --checksum=x a b"), "Unknown flag: checksum");
    assert_eq!(err("COPY --chown a b"), "Missing a value on flag: --chown");
    assert_eq!(err("COPY --chown=1 --chown=2 a b"), "Duplicate flag specified: --chown");
    assert_eq!(err("COPY --link=no a b"), "expecting boolean value for flag link, not: no");
    assert_eq!(err("COPY --parents a b"), "COPY --parents is not supported yet");
    assert_eq!(err("COPY --exclude=x a b"), "COPY --exclude is not supported yet");
    assert_eq!(err("ADD --checksum=x a b"), "ADD --checksum is not supported yet");
    assert_eq!(err("ADD --keep-git-dir a b"), "ADD --keep-git-dir is not supported yet");
}

#[test]
fn run_flags() {
    for flag in ["mount", "network", "security"] {
        assert_eq!(err(&format!("RUN --{flag}=x true")), format!("RUN --{flag} is not supported yet"));
    }
    assert_eq!(err("RUN --nope true"), "Unknown flag: nope");
}

#[test]
fn healthcheck_forms() {
    assert_eq!(one("HEALTHCHECK NONE"), Kind::Healthcheck(None));
    assert_eq!(one("healthcheck none"), Kind::Healthcheck(None));
    let all = concat!(
        "HEALTHCHECK --interval=1s --timeout=\"2s\" --start-period=3s ",
        "--start-interval=4s --retries=5 cmd curl --fail x"
    );
    assert_eq!(
        one(all),
        Kind::Healthcheck(Some(HealthArgs {
            cmd: shell("curl --fail x"),
            interval: Some("1s".into()),
            timeout: Some("2s".into()),
            start_period: Some("3s".into()),
            start_interval: Some("4s".into()),
            retries: Some("5".into()),
        }))
    );
    let Kind::Healthcheck(Some(h)) = one(r#"HEALTHCHECK CMD ["a"]"#) else { panic!() };
    assert_eq!((h.cmd, h.interval), (exec(&["a"]), None));
    assert_eq!(err("HEALTHCHECK NONE x"), "HEALTHCHECK NONE takes no arguments");
    assert_eq!(err("HEALTHCHECK run x"), "Unknown type \"RUN\" in HEALTHCHECK (try CMD)");
    assert_eq!(err("HEALTHCHECK"), "HEALTHCHECK requires at least one argument");
    assert_eq!(err("HEALTHCHECK CMD"), "Missing command after HEALTHCHECK CMD");
    assert_eq!(err("HEALTHCHECK --every=1s CMD x"), "Unknown flag: every");
}

#[test]
fn onbuild_triggers() {
    assert_eq!(one("ONBUILD copy --from=x . /app"), Kind::Onbuild("COPY --from=x . /app".into()));
    assert_eq!(one("onbuild Run echo  a"), Kind::Onbuild("RUN echo  a".into()));
    assert_eq!(err("ONBUILD ONBUILD RUN x"), "Chaining ONBUILD via `ONBUILD ONBUILD` isn't allowed");
    assert_eq!(err("ONBUILD from a"), "FROM isn't allowed as an ONBUILD trigger");
    assert_eq!(err("ONBUILD MAINTAINER a"), "MAINTAINER isn't allowed as an ONBUILD trigger");
    assert_eq!(err("ONBUILD FOO"), "unknown instruction: FOO");
    assert_eq!(err("ONBUILD"), "ONBUILD requires at least one argument");
    assert_eq!(err("ONBUILD RUN <<EOF"), "heredocs are not supported yet");
}

#[test]
fn from_lines() {
    let file = ok("FROM --platform=$BUILDPLATFORM img:${TAG} As Build_1.x-y\nFROM scratch");
    assert_eq!(
        file.stages[0].from.kind,
        Kind::From {
            image: "img:${TAG}".into(),
            name: Some("build_1.x-y".into()),
            platform: Some("$BUILDPLATFORM".into())
        }
    );
    assert_eq!(file.stages[1].name, None);
    assert_eq!(file.stage_index("BUILD_1.X-Y"), Some(0));
    assert_eq!(file.stage_index("other"), None);
    for bad in ["1x", "-a", "a/b", "$a"] {
        let message = parse(&format!("FROM a AS {bad}")).unwrap_err().message;
        assert_eq!(
            message,
            format!("invalid name for build stage: \"{bad}\", name can't start with a number or contain symbols")
        );
    }
    for bad in ["FROM", "FROM a b", "FROM a AS", "FROM a to b", "FROM a AS b c"] {
        assert_eq!(parse(bad).unwrap_err().message, "FROM requires either one or three arguments");
    }
    assert_eq!(parse("FROM --x=1 a").unwrap_err().message, "Unknown flag: x");
}

#[test]
fn stages_and_meta_args() {
    let file = ok("ARG A=1\nARG B\nFROM a\nARG A\nFROM b\nUSER u\n");
    assert_eq!(file.meta_args.len(), 2);
    assert_eq!(file.meta_args[1].line, 2);
    assert_eq!(file.stages.len(), 2);
    assert_eq!(file.stages[0].from.line, 3);
    assert_eq!(file.stages[0].instructions.len(), 1);
    assert_eq!(file.stages[1].instructions.len(), 1);
}

#[test]
fn file_level_errors() {
    for text in ["ENV a=b\nFROM a", "ARG a\nUSER u", "ARG a"] {
        assert_eq!(parse(text).unwrap_err().message, NO_STAGE, "{text:?}");
    }
    for text in ["", "\n\n", "# only\n  # comments\n", "\\\n"] {
        assert_eq!(parse(text).unwrap_err().message, "the Dockerfile cannot be empty", "{text:?}");
    }
    assert_eq!(
        parse("FROM a\n\nfoo bar").unwrap_err().to_string(),
        "Dockerfile parse error line 3: unknown instruction: FOO"
    );
}

#[test]
fn heredocs_are_refused() {
    for bad in
        ["RUN <<EOF", "RUN <<-EOF", "RUN cat <<'EOF' > /x", "RUN python3 3<<EOF", "COPY <<-\"X\" /a", "ADD <<X /a"]
    {
        assert_eq!(err(bad), "heredocs are not supported yet", "{bad}");
    }
    // BuildKit lets blanks follow a bare `<<`.
    for bad in ["RUN a << b", "RUN cat << 'EOF' > /x", "RUN 3<< EOF", "COPY << X /a"] {
        assert_eq!(err(bad), "heredocs are not supported yet", "{bad}");
    }
    for fine in ["echo $((1<<2))", "cat <<< x", "echo \"<<EOF\"", "a <<- b", "a <<", "a << <b"] {
        assert_eq!(one(&format!("RUN {fine}")), Kind::Run(shell(fine)));
    }
    assert_eq!(one(r#"RUN ["<<EOF"]"#), Kind::Run(exec(&["<<EOF"])));
}

#[test]
fn a_stage_name_can_only_be_used_once() {
    let e = parse("FROM a AS build\nFROM b AS Build\n").unwrap_err();
    assert_eq!(e.line, 2);
    assert_eq!(e.message, "duplicate stage name \"build\"");
    assert_eq!(ok("FROM a AS one\nFROM b AS two\nFROM c\nFROM d\n").stages.len(), 4);
}
