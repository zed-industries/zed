use super::*;
use sandbox_linux::PathPattern;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

#[test]
fn absolute_paths_without_dot_components() {
    for invalid in ["", "relative", "./foo", "/./a", "/a/.", "/a/../b", "/a/.."] {
        assert!(PathPattern::new(invalid).is_err(), "accepted {invalid:?}");
    }
}

#[test]
fn recursive_star_must_be_a_component() {
    for invalid in ["/a**", "/**a", "/a**b/c", "/***/file"] {
        assert!(PathPattern::new(invalid).is_err(), "accepted {invalid}");
    }
}

#[test]
fn exclusion_requires_literal_prefix_and_suffix_and_ends_a_component() {
    for invalid in ["/a!(b)c", "/*!(b)", "/a?!(b)", "/a!(b*)", "/a!(?)"] {
        assert!(PathPattern::new(invalid).is_err(), "accepted {invalid}");
    }
}

#[test]
fn literal_matches_itself_and_descendants_case_sensitively() {
    let project = PathPattern::new("/project").unwrap();
    assert!(project.matches(Path::new("/project")));
    assert!(project.matches(Path::new("/project/src/main.rs")));
    assert!(!project.matches(Path::new("/project-old")));
    assert!(!project.matches(Path::new("/Project")));
}

#[test]
fn star_matches_zero_or_more_bytes_but_not_slashes() {
    let child = PathPattern::new("/foo/*").unwrap();
    assert!(!child.matches(Path::new("/foo")));
    assert!(child.matches(Path::new("/foo/child")));
    assert!(child.matches(Path::new("/foo/child/grandchild")));
    let pattern = PathPattern::new("/foo/a*z").unwrap();
    assert!(pattern.matches(Path::new("/foo/az")));
    assert!(pattern.matches(Path::new("/foo/aéz")));
    assert!(!pattern.matches(Path::new("/foo/a/z")));
}

#[test]
fn question_mark_matches_one_non_slash_byte() {
    let pattern = PathPattern::new("/foo/?.txt").unwrap();
    assert!(pattern.matches(Path::new("/foo/a.txt")));
    assert!(pattern.matches(Path::new(std::ffi::OsStr::from_bytes(b"/foo/\xff.txt"))));
    for path in ["/foo/.txt", "/foo/ab.txt", "/foo/é.txt"] {
        assert!(!pattern.matches(Path::new(path)), "{path}");
    }
    assert!(
        !PathPattern::new("/foo/a?b")
            .unwrap()
            .matches(Path::new("/foo/a/b"))
    );
}

#[test]
fn recursive_star_spans_zero_or_more_components() {
    let pattern = PathPattern::new("/foo/**/bar").unwrap();
    for path in ["/foo/bar", "/foo/a/bar", "/foo/a/b/bar", "/foo/a/bar/b"] {
        assert!(pattern.matches(Path::new(path)), "{path}");
    }
    assert!(!pattern.matches(Path::new("/foo/a/b/barn")));
}

#[test]
fn excluded_name_falls_through_to_an_earlier_rule() {
    in_sandbox(|| {
        let mut ctx = SandboxTestContext::baseline();
        let dir = ctx.dir_in_home();
        ctx.set_rules([fs(&dir).write(Allow).read(Allow)]);
        for name in [".env", ".env.example", ".env.example.old", ".env.dev"] {
            write(dir.join(name), name).unwrap();
        }
        ctx.add_rule(fs(dir.join(".env.!(example)")).read(Deny));
        assert_eq!(read(dir.join(".env.example")).unwrap(), b".env.example");
        assert_eq!(read(dir.join(".env")).unwrap(), b".env");
        assert_denied(read(dir.join(".env.example.old")));
        assert_denied(read(dir.join(".env.dev")));
    });
}
