use super::*;

/// Go's table from `path/filepath/match_test.go` (the Unix rows).
#[test]
fn go_match_table() {
    const YES: Result<bool, BadPattern> = Ok(true);
    const NO: Result<bool, BadPattern> = Ok(false);
    const BAD: Result<bool, BadPattern> = Err(BadPattern);
    let table = [
        ("abc", "abc", YES),
        ("*", "abc", YES),
        ("*c", "abc", YES),
        ("a*", "a", YES),
        ("a*", "abc", YES),
        ("a*", "ab/c", NO),
        ("a*/b", "abc/b", YES),
        ("a*/b", "a/c/b", NO),
        ("a*b*c*d*e*/f", "axbxcxdxe/f", YES),
        ("a*b*c*d*e*/f", "axbxcxdxexxx/f", YES),
        ("a*b*c*d*e*/f", "axbxcxdxe/xxx/f", NO),
        ("a*b*c*d*e*/f", "axbxcxdxexxx/fff", NO),
        ("a*b?c*x", "abxbbxdbxebxczzx", YES),
        ("a*b?c*x", "abxbbxdbxebxczzy", NO),
        ("ab[c]", "abc", YES),
        ("ab[b-d]", "abc", YES),
        ("ab[e-g]", "abc", NO),
        ("ab[^c]", "abc", NO),
        ("ab[^b-d]", "abc", NO),
        ("ab[^e-g]", "abc", YES),
        ("a\\*b", "a*b", YES),
        ("a\\*b", "ab", NO),
        ("a?b", "a☺b", YES),
        ("a[^a]b", "a☺b", YES),
        ("a???b", "a☺b", NO),
        ("a[^a][^a][^a]b", "a☺b", NO),
        ("[a-ζ]*", "α", YES),
        ("*[a-ζ]", "A", NO),
        ("a?b", "a/b", NO),
        ("a*b", "a/b", NO),
        ("[\\]a]", "]", YES),
        ("[\\-]", "-", YES),
        ("[x\\-]", "x", YES),
        ("[x\\-]", "-", YES),
        ("[x\\-]", "z", NO),
        ("[\\-x]", "x", YES),
        ("[\\-x]", "-", YES),
        ("[\\-x]", "a", NO),
        ("[]a]", "]", BAD),
        ("[-]", "-", BAD),
        ("[x-]", "x", BAD),
        ("[x-]", "-", BAD),
        ("[x-]", "z", BAD),
        ("[-x]", "x", BAD),
        ("[-x]", "-", BAD),
        ("[-x]", "a", BAD),
        ("\\", "a", BAD),
        ("[a-b-c]", "a", BAD),
        ("[", "a", BAD),
        ("[^", "a", BAD),
        ("[^bc", "a", BAD),
        ("a[", "a", BAD),
        ("a[", "ab", BAD),
        ("a[", "x", BAD),
        ("a/b[", "x", BAD),
        ("*x", "xxx", YES),
        ("[a-", "a", BAD),
    ];
    for (pattern, name, want) in table {
        assert_eq!(matches(pattern, name), want, "matches({pattern:?}, {name:?})");
    }
}

#[test]
fn wildcards_and_prefixes() {
    assert!(has_wildcard("a/*.c") && has_wildcard("a?") && has_wildcard("[ab]"));
    assert!(!has_wildcard("a/b.c") && !has_wildcard("a\\*b") && !has_wildcard("a]"));
    assert_eq!(literal_prefix("a/b/*.c"), "a/b");
    assert_eq!(literal_prefix("a/b*/c"), "a");
    assert_eq!(literal_prefix("a/b/c"), "a/b");
    assert_eq!(literal_prefix("*.c"), "");
    assert_eq!(literal_prefix("a"), "");
    assert_eq!(literal_prefix("/a*"), "/");
    assert_eq!(literal_prefix("d/a\\*b/c"), "d");
}
