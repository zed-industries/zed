use super::{MatchState, PathPattern};
use proptest::prelude::*;
use proptest::test_runner::{Config, FileFailurePersistence, RngSeed, TestCaseResult, TestRunner};
use std::path::Path;

#[test]
fn negation_subtracts_one_literal_suffix() {
    let config = Config {
        cases: std::env::var("ITERATIONS").map_or(256, |value| value.parse().unwrap()),
        rng_seed: RngSeed::Fixed(std::env::var("SEED").map_or(0, |value| value.parse().unwrap())),
        source_file: Some(file!()),
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..Config::default()
    };
    TestRunner::new(config)
        .run(&("[a-z]{0,8}", "[a-z]{1,8}", "[a-z]{0,8}"), check_negation)
        .unwrap();
}

fn check_negation((prefix, excluded, other): (String, String, String)) -> TestCaseResult {
    let pattern = PathPattern::new(format!("/project/**/{prefix}!({excluded})")).unwrap();
    let broad = PathPattern::new(format!("/project/**/{prefix}*")).unwrap();
    let exception = PathPattern::new(format!("/project/**/{prefix}{excluded}")).unwrap();
    for filename in [
        format!("{prefix}{excluded}"),
        format!("{prefix}{excluded}{excluded}"),
        format!("{prefix}{other}"),
        format!("0{other}"),
    ] {
        if filename.is_empty() {
            continue;
        }
        // An empty prefix could match `0` as well, so give it only one
        // component to match after `/project`.
        let path = if prefix.is_empty() {
            format!("/project/{filename}")
        } else {
            format!("/project/0/{filename}/0")
        };
        let path = Path::new(&path);
        let expected = broad.matches(path) && !exception.matches(path);
        prop_assert_eq!(pattern.matches(path), expected);
        prop_assert_eq!(pattern.state_after(path) == MatchState::Matched, expected);
    }
    for malformed in [
        format!("/project/{prefix}*!({excluded})"),
        format!("/project/{prefix}!({excluded}?)"),
        format!("/project/{prefix}!({excluded})trailing"),
        format!("/project/{prefix}!({excluded}"),
        format!("/project/{prefix}!()"),
    ] {
        prop_assert!(PathPattern::new(&malformed).is_err(), "{malformed}");
    }
    Ok(())
}
