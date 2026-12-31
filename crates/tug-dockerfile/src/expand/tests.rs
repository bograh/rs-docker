use super::*;

fn env(name: &str) -> Option<String> {
    let value = match name {
        "A" => "a",
        "B" => "b",
        "A_1" => "a1",
        "E" => "",
        "S" => " x  y ",
        "Q" => "'$A' \"q\"",
        _ => return None,
    };
    Some(value.into())
}

fn w(raw: &str) -> String {
    word(raw, '\\', &env).unwrap_or_else(|e| panic!("{raw:?}: {e}"))
}

fn ws(raw: &str) -> Vec<String> {
    words(raw, '\\', &env).unwrap_or_else(|e| panic!("{raw:?}: {e}"))
}

fn err(raw: &str) -> String {
    word(raw, '\\', &env).expect_err(raw)
}

#[test]
fn variables() {
    for (raw, out) in [
        ("$A", "a"),
        ("${A}", "a"),
        ("x$A-y${B}z", "xa-ybz"),
        ("$A_1", "a1"),
        ("$Ab", ""),
        ("${A}b", "ab"),
        ("$UNSET.", "."),
        ("$A$B", "ab"),
        // A value is not expanded or dequoted again.
        ("$Q", "'$A' \"q\""),
    ] {
        assert_eq!(w(raw), out, "{raw:?}");
    }
}

#[test]
fn literal_dollars() {
    for raw in ["$", "a$", "$.", "$ A", "a$/b", "$%", "$:"] {
        assert_eq!(w(raw), raw);
    }
}

/// Positional and special parameters are names that are never set (BuildKit's `processName`).
#[test]
fn special_parameters() {
    for (raw, out) in [
        ("$1", ""),
        ("$10x", "x"),
        ("costs $5", "costs "),
        ("a$$b", "ab"),
        ("$-x", "x"),
        ("$@$*$#$?$!$0.", "."),
        ("$1A", "A"),
        ("${1}", ""),
        ("${10}x", "x"),
        ("${1:-d}", "d"),
        ("${@-d}", "d"),
        ("${1:+x}", ""),
        ("\"$1\"", ""),
    ] {
        assert_eq!(w(raw), out, "{raw:?}");
    }
}

#[test]
fn modifiers() {
    for (raw, out) in [
        ("${A:-d}", "a"),
        ("${E:-d}", "d"),
        ("${U:-d}", "d"),
        ("${A-d}", "a"),
        ("${E-d}", ""),
        ("${U-d}", "d"),
        ("${A:+x}", "x"),
        ("${E:+x}", ""),
        ("${U:+x}", ""),
        ("${A+x}", "x"),
        ("${E+x}", "x"),
        ("${U+x}", ""),
        ("${U:-}", ""),
        ("${U:-${B}}", "b"),
        ("${U:-${V:-deep}}-", "deep-"),
        ("${A:+<${B}>}", "<b>"),
        ("${U:-$B c}", "b c"),
        ("${U:-'}$A'}", "}$A"),
        ("${U:-\"}$A\"}", "}a"),
        ("${U:-\\}}", "}"),
        ("${U:-a:-b}", "a:-b"),
    ] {
        assert_eq!(w(raw), out, "{raw:?}");
    }
}

#[test]
fn errors() {
    for raw in ["${", "${A", "${A:", "${A:-", "${A:-x", "${A:-${B}", "${A:-'x}", "${A:-\"x}"] {
        assert_eq!(err(raw), "syntax error: missing '}'", "{raw:?}");
    }
    for raw in ["${}", "${:-x}", "${{A}}", "${.}"] {
        assert_eq!(err(raw), "syntax error: bad substitution", "{raw:?}");
    }
    for (raw, modifier) in [("${A:?x}", "?"), ("${A?x}", "?"), ("${A#x}", "#"), ("${A%x}", "%"), ("${A/a/b}", "/")] {
        assert_eq!(err(raw), format!("unsupported modifier ({modifier}) in substitution"), "{raw:?}");
    }
    assert_eq!(err("'a"), "unexpected end of statement while looking for matching single-quote");
    assert_eq!(err("\"a"), "unexpected end of statement while looking for matching double-quote");
    assert_eq!(err("\"a\\\""), "unexpected end of statement while looking for matching double-quote");
    assert!(words("\"a", '\\', &env).is_err());
    let deep = "${U:-".repeat(100_000);
    assert_eq!(err(&deep), "substitution is nested too deeply");
}

#[test]
fn quotes_and_escapes() {
    for (raw, out) in [
        ("'$A ${B} \\x'", "$A ${B} \\x"),
        ("\"$A  ${B}\"", "a  b"),
        ("a'b'\"c\"d", "abcd"),
        ("\"'$A'\"", "'a'"),
        ("'\"'", "\""),
        ("\\$A", "$A"),
        ("\\${A}", "${A}"),
        ("\"\\$A\"", "$A"),
        ("\"\\\"\\\\\"", "\"\\"),
        ("\"a\\nb\"", "a\\nb"),
        ("a\\nb", "anb"),
        ("\\'$A\\'", "'a'"),
        ("a\\", "a"),
        ("\\\\$A", "\\a"),
        ("  $A  ", "  a  "),
        // Flag values come from the parser raw.
        ("\"builder\"", "builder"),
        ("'1000:1000'", "1000:1000"),
    ] {
        assert_eq!(w(raw), out, "{raw:?}");
    }
}

#[test]
fn backtick_escape() {
    let w = |raw| word(raw, '`', &env).unwrap();
    assert_eq!(w("`$A"), "$A");
    assert_eq!(w("\"`$A `\" ``\""), "$A \" `");
    assert_eq!(w("c:\\$A"), "c:\\a");
}

#[test]
fn splitting() {
    assert_eq!(ws(" 80  443\t$A "), ["80", "443", "a"]);
    assert_eq!(ws("p$S-q"), ["p", "x", "y", "-q"]);
    assert_eq!(ws("\"$S\" 'a b' c\\ d"), [" x  y ", "a b", "c d"]);
    assert_eq!(ws("${U:-a b}"), ["a", "b"]);
    assert_eq!(ws("\"${U:-a b}\""), ["a b"]);
    // Empty words are dropped, quoted or not.
    assert_eq!(ws("\"\" '' $E $U ${U}"), Vec::<String>::new());
    assert_eq!(ws("a \"\" b"), ["a", "b"]);
    assert_eq!(ws("\"$E\"x"), ["x"]);
    assert_eq!(ws("x$E"), ["x"]);
    assert!(ws("").is_empty());
}
