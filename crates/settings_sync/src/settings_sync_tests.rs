use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use cloud_api_client::{
    ClientApiError, SyncedSettings, SyncedSettingsGroupTarget, SyncedSettingsPathProvenance,
};
use feature_flags::FeatureFlagAppExt as _;
use fs::{FakeFs, FileLock, FileLockKind, Fs as _, RemoveOptions};
use futures::FutureExt as _;
use gpui::{AppContext as _, Entity, TestAppContext, UpdateGlobal as _};
use http_client::StatusCode;
use indoc::indoc;
use serde_json::{Value, json};
use settings::SettingsStore;

use crate::classifier::DocumentClassifier;
use crate::document::{
    BUILT_IN_SETTINGS_EXCLUSIONS, DEVICE_BOUND_SETTINGS, DocumentSpec, FirstSyncChoice,
    FirstSyncPreview, Plan, PlanError, PlanInput, SCHEMA_EPOCH_BUMPS, SyncBase, SyncPlan,
    keep_exclusions_through_migration, plan, restored_text, reverted_text,
};
use crate::engine::{
    EraseScope, LOCK_FILE, MAX_PUSH_ATTEMPTS, PendingDecision, RECONCILE_INTERVAL,
    RETRY_INITIAL_DELAY, SYNC_DEBOUNCE, SYNC_LOCK_TIMEOUT, SettingsSyncEngine, StopReason,
    SyncConflict, SyncState, SyncStatus, load_state, lock_as_another_zed,
};
use crate::merge::{
    Conflict, Exclusions, Node, agreed, apply_to_text, changed_by, diff, get_in, merge,
    parse_document, set_in, strip_as_the_cloud_does, target, view,
};
use crate::server::{
    FakeSettingsSyncBackend, FakeSettingsSyncServer, ServerError, SettingsSyncServer as _,
};
use crate::sync_path::SyncPath;

#[test]
fn test_view_holds_only_what_syncs() {
    let spec = test_spec();
    let cases = [
        (
            "empty containers and the device switch are not synced, null is a value",
            json!({
                "theme": null,
                "terminal": {},
                "macos": null,
                "languages": { "Rust": {}, "Ruby": null, "Go": { "tab_size": null } },
                "settings_sync": { "enabled": true, "exclude": null },
                "font_size": 15.0,
            }),
            json!([]),
            json!({ "theme": null, "languages": { "Go": { "tab_size": null } }, "font_size": 15 }),
        ),
        (
            "an exclusion covers its subtree and leaves siblings",
            json!({ "terminal": { "env": { "TOKEN": "secret" }, "font_size": 12.5 }, "theme": "One" }),
            json!(["/theme"]),
            json!({ "terminal": { "font_size": 12.5 }, "settings_sync": { "exclude": ["/theme"] } }),
        ),
        (
            "an object that holds a credential stays on the device, a pattern matches one key",
            json!({ "servers": {
                "a": { "command": "run", "env": { "KEY": "secret" }, "args": [1.0, null] },
                "env": { "command": "env", "args": [1.0, null] },
            } }),
            json!([]),
            json!({ "servers": { "env": { "command": "env", "args": [1, null] } } }),
        ),
        (
            "below a setting that this Zed does not know, a pointer takes what the cloud strips: \
             the key that it names, escaped as in JSON pointers, or a whole list",
            json!({ "unknown": { "list": ["a", "b"], "a/b": { "~c": 1, "d": 2 } } }),
            json!(["/unknown/a~1b/~0c", "/unknown/list/0", "/unknown/a~1b/~0c"]),
            json!({
                "unknown": { "a/b": { "d": 2 } },
                "settings_sync": { "exclude": ["/unknown/a~1b/~0c", "/unknown/list/0"] },
            }),
        ),
        (
            "a whole number is one value however it is spelled, and no number is rounded",
            json!({ "unknown": [15.0, -2.0, -0.0, 1e3, 1e19, 1e20, 9007199254740992.0, 1.5, -1e19] }),
            json!([]),
            json!({ "unknown": [15, -2, 0, 1000, 10000000000000000000u64, 1e20, 9007199254740992u64, 1.5, -1e19] }),
        ),
        (
            "values that the schema does not describe are leaves, and sync as they are",
            json!({ "unknown": { "nested": {}, "option": null, "float": 0.30000000000000004 } }),
            json!([]),
            json!({ "unknown": { "nested": {}, "option": null, "float": 0.30000000000000004 } }),
        ),
    ];
    for (name, mut document, exclude, expected) in cases {
        if exclude != json!([]) {
            document["settings_sync"] = json!({ "exclude": exclude });
        }
        let exclusions = spec.device_exclusions(&spec.exclusions(Some(&exclude)), &document);
        let root = Node::root(&spec.classifier, &exclusions);
        assert_eq!(view(&root, &document), expected, "{name}");
    }
}

#[test]
fn test_numbers_are_read_as_they_were_written() {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    for round in 0..100_000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let float = match round % 3 {
            0 => f64::from_bits(state),
            1 => (state % 1_000_000_007) as f64 / 1e7,
            _ => (state % 1_000_000) as f64 * 10f64.powi((state % 61) as i32 - 30),
        };
        if !float.is_finite() {
            continue;
        }
        let document = json!({ "font_size": float });
        let uploaded = serde_json::to_string(&document).unwrap();
        let in_settings_file = apply_to_text("{}", &json!({}), &document).unwrap();
        assert_eq!(
            (
                serde_json::from_str::<Value>(&uploaded).unwrap(),
                parse_document(&uploaded).unwrap(),
                parse_document(&in_settings_file).unwrap(),
            ),
            (document.clone(), document.clone(), document),
            "{float:e}: without the `float_roundtrip` feature of serde_json and \
             serde_json_lenient, an unchanged number looks edited after a hop"
        );
    }
}

#[test]
fn test_three_way_merge_rules() {
    let spec = test_spec();
    let exclusions = spec.exclusions(None);
    let root = Node::root(&spec.classifier, &exclusions);
    let cases = [
        (
            "each side's own change is kept, an equal change of both is no conflict",
            json!({ "theme": "One", "font_size": 14, "languages": { "Rust": { "tab_size": 4 } } }),
            json!({ "theme": "Two", "font_size": 16, "languages": { "Rust": { "tab_size": 4 } } }),
            json!({ "theme": "One", "font_size": 16, "languages": { "Rust": { "tab_size": 2 } } }),
            json!({ "theme": "Two", "font_size": 16, "languages": { "Rust": { "tab_size": 2 } } }),
            Vec::new(),
        ),
        (
            "a deletion of one side wins over an unchanged value, both deletions agree",
            json!({ "theme": "One", "font_size": 14, "terminal": { "shell": "zsh" } }),
            json!({ "font_size": 14 }),
            json!({ "theme": "One", "terminal": { "shell": "zsh" } }),
            json!({}),
            Vec::new(),
        ),
        (
            "different changes and change against deletion conflict, the remote side wins",
            json!({ "theme": "One", "font_size": 14, "terminal": { "shell": "zsh" } }),
            json!({ "theme": "Two", "terminal": { "shell": "zsh" } }),
            json!({ "theme": "Three", "font_size": 16 }),
            json!({ "theme": "Three", "font_size": 16 }),
            Vec::from([
                ("/theme", Some(json!("Two")), Some(json!("Three"))),
                ("/font_size", None, Some(json!(16))),
            ]),
        ),
        (
            "platform blocks are owned by their authors",
            json!({ "font_size": 14, "macos": { "theme": "One Dark" }, "windows": { "theme": "One Light" } }),
            json!({ "font_size": 16, "macos": { "theme": "One Dark" }, "windows": { "theme": "One Light" } }),
            json!({ "font_size": 14, "macos": { "theme": "One Dark" }, "windows": { "theme": "Solarized" } }),
            json!({ "font_size": 16, "macos": { "theme": "One Dark" }, "windows": { "theme": "Solarized" } }),
            Vec::new(),
        ),
        (
            "a renamed map key is a deletion and an addition, an edit under the old key conflicts",
            json!({ "languages": { "Rust": { "tab_size": 4 } } }),
            json!({ "languages": { "Rust": { "tab_size": 8 } } }),
            json!({ "languages": { "Ruby": { "tab_size": 4 } } }),
            json!({ "languages": { "Ruby": { "tab_size": 4 } } }),
            Vec::from([("/languages/Rust", Some(json!({ "tab_size": 8 })), None)]),
        ),
        (
            "so does an addition under the old key: no rest of the entry stays behind",
            json!({ "languages": { "Rust": { "tab_size": 4 } } }),
            json!({ "languages": { "Rust": { "tab_size": 4, "hard_tabs": true } } }),
            json!({ "languages": { "Ruby": { "tab_size": 4 } } }),
            json!({ "languages": { "Ruby": { "tab_size": 4 } } }),
            Vec::from([(
                "/languages/Rust",
                Some(json!({ "tab_size": 4, "hard_tabs": true })),
                None,
            )]),
        ),
        (
            "an entry that this device removed and another one changed comes back whole",
            json!({ "languages": { "Rust": { "tab_size": 4, "hard_tabs": true } } }),
            json!({}),
            json!({ "languages": { "Rust": { "tab_size": 8, "hard_tabs": true } } }),
            json!({ "languages": { "Rust": { "tab_size": 8, "hard_tabs": true } } }),
            Vec::from([(
                "/languages/Rust",
                None,
                Some(json!({ "tab_size": 8, "hard_tabs": true })),
            )]),
        ),
        (
            "the keys of a block that the schema names are settings of their own",
            json!({ "terminal": { "shell": "zsh" } }),
            json!({ "terminal": { "shell": "zsh", "font_size": 12 } }),
            json!({}),
            json!({ "terminal": { "font_size": 12 } }),
            Vec::new(),
        ),
        (
            "an atomic value merges as a whole",
            json!({ "tools": { "a": { "command": "one", "args": [] } } }),
            json!({ "tools": { "a": { "command": "two", "args": [] } } }),
            json!({ "tools": { "a": { "command": "one", "args": ["-v"] } } }),
            json!({ "tools": { "a": { "command": "one", "args": ["-v"] } } }),
            Vec::from([(
                "/tools/a",
                Some(json!({ "command": "two", "args": [] })),
                Some(json!({ "command": "one", "args": ["-v"] })),
            )]),
        ),
    ];
    for (name, base, local, remote, expected, expected_conflicts) in cases {
        let (merged, conflicts) = merge(&root, Some(&base), &local, Some(&remote));
        let expected_conflicts = expected_conflicts
            .into_iter()
            .map(|(path, local, remote)| conflict(path, local, remote))
            .collect::<Vec<_>>();
        assert_eq!(
            (merged, conflicts),
            (expected, expected_conflicts),
            "{name}"
        );
    }

    let lost_answers = [
        (
            json!({ "languages": { "Rust": { "tab_size": 4 } } }),
            json!({ "languages": { "Rust": { "hard_tabs": true } } }),
            json!({}),
        ),
        (
            json!({ "theme": "One" }),
            json!({ "theme": "Two" }),
            json!({ "theme": "Three" }),
        ),
    ];
    for (base, local, remote) in lost_answers {
        let (uploaded, conflicts) = merge(&root, Some(&base), &local, Some(&remote));
        let base_after_a_lost_answer = agreed(&root, &base, &local, &uploaded);
        assert_eq!(
            (
                conflicts.len(),
                merge(
                    &root,
                    Some(&base_after_a_lost_answer),
                    &local,
                    Some(&uploaded)
                )
            ),
            (1, (uploaded, conflicts)),
            "an upload whose answer was lost ends as it would have, conflict included"
        );
    }

    let local = json!({ "theme": "One", "languages": { "Rust": { "tab_size": 4 } } });
    let remote = json!({ "theme": "Two", "languages": { "Go": { "tab_size": 8 } } });
    assert_eq!(
        merge(&root, None, &local, Some(&remote)),
        (
            json!({ "theme": "Two", "languages": { "Rust": { "tab_size": 4 }, "Go": { "tab_size": 8 } } }),
            Vec::from([conflict("/theme", Some(json!("One")), Some(json!("Two")))]),
        ),
        "without a base, disjoint paths unite and the remote side wins the rest"
    );
}

#[test]
fn test_conflict_names_the_device_that_wrote_or_removed_its_value() {
    let entry = |version, system_id: &str| SyncedSettingsPathProvenance {
        version,
        system_id: system_id.to_string(),
    };
    // The cloud records a removal with the object that lost the value.
    let provenance = BTreeMap::from([
        (String::new(), entry(5, "tablet")),
        (String::from("/tools/a/command"), entry(1, "laptop")),
        (String::from("/tools/a"), entry(3, "desktop")),
        (String::from("/tools/ab"), entry(9, "tablet")),
        (String::from("/tools/b/args"), entry(4, "phone")),
        (String::from("/tools/b"), entry(2, "desktop")),
        (String::from("/theme"), entry(2, "laptop")),
    ]);
    let remote = json!({
        "tools": { "a": { "command": "run" }, "ab": "run", "b": { "args": [] } },
        "theme": "One",
        "vim_mode": true,
    });
    let writers = [
        "/tools/a",
        "/tools/a/command",
        "/tools/b",
        "/theme",
        "/font_size",
        "/tools/a/args",
        "/tools/c/args",
        "/vim_mode",
    ]
    .map(|pointer| changed_by(&provenance, &SyncPath::parse(pointer).unwrap(), &remote));
    assert_eq!(
        writers,
        [
            Some("desktop"),
            Some("laptop"),
            Some("phone"),
            Some("laptop"),
            Some("tablet"),
            Some("desktop"),
            None,
            None,
        ],
        "a value that is gone names the last removal from the nearest object around it that \
         the cloud holds; a value that the cloud holds without a record names nobody"
    );
}

#[test]
fn test_strip_is_the_cloud_strip() {
    let cases = [
        (
            json!({ "theme": "One", "tab_size": 4 }),
            ["/tab_size"].as_slice(),
            json!({ "theme": "One" }),
        ),
        (
            json!({ "terminal": { "env": { "TOKEN": "secret" } }, "theme": "One" }),
            &["/terminal/env"],
            json!({ "terminal": {}, "theme": "One" }),
        ),
        (
            json!({ "a/b": { "~c": 1, "d": 2 } }),
            &["/a~1b/~0c"],
            json!({ "a/b": { "d": 2 } }),
        ),
        (
            json!({ "lsp": { "env": { "KEEP": "1" }, "gopls": { "env": { "A": "2" }, "nested": { "env": { "KEEP": "3" } } } } }),
            &["/lsp/*/env"],
            json!({ "lsp": { "env": { "KEEP": "1" }, "gopls": { "nested": { "env": { "KEEP": "3" } } } } }),
        ),
        (
            json!({ "lsp": { "gopls": { "env": 1, "path": 2 }, "other": { "env": 3 } } }),
            &["/lsp/*/env", "/lsp/gopls/path", "/*/other"],
            json!({ "lsp": { "gopls": {} } }),
        ),
        (
            json!({ "file_types": { "JSON": ["*.json", "*.jsonc"], "Rust": ["*.rs"] } }),
            &["/file_types/JSON/0"],
            json!({ "file_types": { "Rust": ["*.rs"] } }),
        ),
        (
            json!({ "terminal": { "font_size": 12 } }),
            &["/terminal/font_size/unit", "/does_not_exist/child"],
            json!({ "terminal": { "font_size": 12 } }),
        ),
    ];
    for (mut doc, pointers, expected) in cases {
        let pointers = pointers
            .iter()
            .map(|pointer| pointer.to_string())
            .collect::<Vec<_>>();
        strip_as_the_cloud_does(&mut doc, &pointers);
        assert_eq!(doc, expected, "the cases of Cloud's own test, {pointers:?}");
    }
}

#[test]
fn test_exclude_list_merges_as_a_set() {
    let spec = test_spec();
    let exclusions = spec.exclusions(None);
    let root = Node::root(&spec.classifier, &exclusions);
    let list = |entries: Value| json!({ "settings_sync": { "exclude": entries } });
    let cases = [
        (
            "additions of both sides stay",
            Some(list(json!(["/a"]))),
            list(json!(["/local", "/a"])),
            list(json!(["/remote", "/a"])),
            list(json!(["/a", "/local", "/remote"])),
        ),
        (
            "a removal by either side wins",
            Some(list(json!(["/a", "/b", "/c"]))),
            list(json!(["/a", "/c"])),
            list(json!(["/a", "/b"])),
            list(json!(["/a"])),
        ),
        (
            "an emptied list is no list",
            Some(list(json!(["/a", "/b"]))),
            list(json!(["/a"])),
            list(json!(["/b"])),
            json!({}),
        ),
        (
            "an empty list and no list are the same",
            None,
            list(json!([])),
            json!({}),
            json!({}),
        ),
        (
            "without a base the lists unite",
            None,
            list(json!(["/local"])),
            list(json!(["/remote"])),
            list(json!(["/local", "/remote"])),
        ),
    ];
    for (name, base, local, remote, expected) in cases {
        let (local, remote) = (view(&root, &local), view(&root, &remote));
        assert_eq!(
            [
                merge(&root, base.as_ref(), &local, Some(&remote)),
                merge(&root, base.as_ref(), &remote, Some(&local)),
            ],
            [(expected.clone(), Vec::new()), (expected, Vec::new())],
            "{name}: every device arrives at one list"
        );
    }
}

#[test]
fn test_apply_edits_only_what_changed() {
    let spec = test_spec();
    let text = indoc! {r#"
        // My settings
        {
          "theme": "One", // kept by the cloud
          "font_size": 15.0,
          "terminal": {
            // secrets stay here
            "env": { "TOKEN": "secret" },
            "shell": "zsh"
          },
          "languages": {
            "Rust": {
              // the last synced key of this block
              "tab_size": 4
            }
          },
          "servers": {
            "private": { "command": "run", "env": { "KEY": "secret" } },
            "gone": { "command": "run", "env": { "KEY": "secret" } },
            "local": { "env": { "KEY": "secret" } }
          },
          "windows": {
            "font_size": 1e+20
          }
        }
    "#};
    let document = parse_document(text).unwrap();
    let exclusions = spec.device_exclusions(&spec.exclusions(None), &document);
    let root = Node::root(&spec.classifier, &exclusions);
    assert_eq!(
        target(&root, &document, &view(&root, &document)),
        document,
        "a document is the target of its own view"
    );

    let desired = json!({
        "theme": "Two",
        "font_size": 15,
        "terminal": { "shell": "zsh" },
        "servers": { "other": { "command": "new" } },
        "macos": { "font_size": 16 },
        "windows": { "font_size": 2e20, "theme": null },
    });
    let target_document = target(&root, &document, &desired);
    let new_text = apply_to_text(text, &document, &target_document).unwrap();
    let without_trailing_spaces = new_text
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        without_trailing_spaces,
        indoc! {r#"
            // My settings
            {
              "macos": {
                "font_size": 16
              },
              "theme": "Two", // kept by the cloud
              "font_size": 15.0,
              "terminal": {
                // secrets stay here
                "env": { "TOKEN": "secret" },
                "shell": "zsh"
              },
              "languages": {

              },
              "servers": {
                "other": {
                  "command": "new"
                },
                "private": { "command": "run", "env": { "KEY": "secret" } },
                "gone": { "command": "run", "env": { "KEY": "secret" } },
                "local": { "env": { "KEY": "secret" } }
              },
              "windows": {
                "theme": null,
                "font_size": 2e+20
              }
            }"#},
        "a number that is written with `e+` can be edited, and a null value is written; an \
         entry that is removed goes whole, with its comments; objects that hold credentials \
         stay as they are"
    );
    assert_eq!(
        view(&root, &target_document),
        desired,
        "the view of a target is what was asked for"
    );

    let text = r#"{
        "unknown": [1],
        "custom": { "public": 1, "secret": null },
        "listed": { "items": [1] },
        "kept": { "public": 1, "secret": 2 }
    }"#;
    let document = parse_document(text).unwrap();
    let exclusions = spec.exclusions(Some(&json!([
        "/custom/secret",
        "/listed/items/0",
        "/kept/secret"
    ])));
    let root_with_secret = Node::root(&spec.classifier, &exclusions);
    let desired =
        json!({ "unknown": [{ "option": null }, null, 1.5e300], "custom": 2, "listed": 3 });
    let target_document = target(&root_with_secret, &document, &desired);
    let new_text = apply_to_text(text, &document, &target_document).unwrap();
    assert_eq!(
        parse_document(&new_text).unwrap(),
        json!({
            "unknown": [{ "option": null }, null, 1.5e300],
            "custom": { "public": 1, "secret": null },
            "listed": { "items": [1] },
            "kept": { "secret": 2 },
        }),
        "null values inside a list are written; below a setting that this Zed does not know, \
         what an exclusion keeps stays, and so does an object around it that no other value \
         can keep it in"
    );

    let deep = r#"{ "profiles": { "Work": { "settings": { "languages": { "Go": { "tab_size": 4 } } } } } }"#;
    let document = parse_document(deep).unwrap();
    let mut target_document = document.clone();
    target_document["profiles"]["Work"]["settings"]["languages"]["Go"]["tab_size"] = json!(8);
    assert_eq!(
        apply_to_text(deep, &document, &target_document).unwrap(),
        deep.replace('4', "8"),
        "a short key deep in the file is found"
    );

    let empty_text = "";
    let empty = parse_document(empty_text).unwrap();
    let target_document = target(&root, &empty, &json!({ "theme": "Two" }));
    let new_text = apply_to_text(empty_text, &empty, &target_document).unwrap();
    assert_eq!(
        parse_document(&new_text).unwrap(),
        json!({ "theme": "Two" })
    );
}

#[test]
fn test_parse_document_refuses_what_an_edit_cannot_respect() {
    let errors = [r#"["theme"]"#, r#"{ "theme": "#].map(|text| parse_document(text).is_err());
    assert_eq!(errors, [true; 2]);
    let twice = r#"{ "theme": "One", "theme": "Two" }"#;
    let document = parse_document(twice).unwrap();
    assert_eq!(
        (
            document.clone(),
            apply_to_text(twice, &document, &json!({ "theme": "Three" }))
                .map_err(|error| error.to_string())
        ),
        (
            json!({ "theme": "Two" }),
            Err(String::from(
                "\"/theme\" does not take the edit: the file holds a key there twice, or a key \
                 such as `#1`"
            ))
        ),
        "a key that is there twice reads as Zed reads it, and an edit of it is refused"
    );
    assert_eq!(
        parse_document("// only a comment\n{ \"theme\": \"One\", /* trailing */ }").unwrap(),
        json!({ "theme": "One" })
    );

    // The editing function takes a key like `#1` for a place in a list.
    let text = r#"{ "languages": { "Rust": { "tab_size": 4 } } }"#;
    let target = json!({ "languages": { "Rust": { "tab_size": 4 }, "#1": { "tab_size": 2 } } });
    let document = parse_document(text).unwrap();
    assert_eq!(
        apply_to_text(text, &document, &target).map_err(|error| error.to_string()),
        Err(String::from(
            "\"/languages\" does not take the edit: the file holds a key there twice, or a key \
             such as `#1`"
        ))
    );
}

#[test]
fn test_first_sync_previews_exactly_what_each_choice_does() {
    let spec = test_spec();
    let local_text = indoc! {r#"
        {
          "theme": "Local",
          "terminal": { "font_size": 14, "env": { "SECRET": "keep-local" } },
          "settings_sync": { "enabled": true, "exclude": ["/font_size"] },
          "font_size": 15
        }
    "#};
    let remote = synced(
        3,
        spec.schema_epoch,
        json!({ "theme": "Cloud", "font_size": 12 }),
    );
    let Plan::Choose(preview) = plan(input(&spec, local_text, None, Some(&remote), None)).unwrap()
    else {
        panic!("differing sides need a choice");
    };
    let changes = |preview: &FirstSyncPreview, choice: FirstSyncChoice| {
        let option = preview
            .options
            .iter()
            .find(|option| option.choice == choice)
            .unwrap();
        let describe = |changes: &[crate::Change]| {
            changes
                .iter()
                .map(|change| (change.path.to_string(), change.after.clone()))
                .collect::<Vec<_>>()
        };
        (
            describe(&option.local_changes),
            describe(&option.cloud_changes),
        )
    };
    let exclude = Some(json!(["/font_size"]));
    assert_eq!(
        [
            changes(&preview, FirstSyncChoice::Merge),
            changes(&preview, FirstSyncChoice::KeepCloud),
            changes(&preview, FirstSyncChoice::KeepLocal),
        ],
        [
            (
                Vec::from([(String::from("/theme"), Some(json!("Cloud")))]),
                Vec::from([
                    (String::from("/font_size"), None),
                    (String::from("/terminal/font_size"), Some(json!(14))),
                    (String::from("/settings_sync/exclude"), exclude.clone()),
                ]),
            ),
            (
                Vec::from([
                    (String::from("/theme"), Some(json!("Cloud"))),
                    (String::from("/terminal/font_size"), None),
                ]),
                Vec::from([
                    (String::from("/font_size"), None),
                    (String::from("/settings_sync/exclude"), exclude.clone()),
                ]),
            ),
            (
                Vec::new(),
                Vec::from([
                    (String::from("/theme"), Some(json!("Local"))),
                    (String::from("/font_size"), None),
                    (String::from("/terminal/font_size"), Some(json!(14))),
                    (String::from("/settings_sync/exclude"), exclude),
                ]),
            ),
        ],
        "every choice lists the removal from the cloud of what this device's exclusions \
         take off it"
    );

    let into_a_server = synced(
        1,
        spec.schema_epoch,
        json!({ "theme": "Cloud", "settings_sync": { "exclude": ["/servers/a/args"] } }),
    );
    assert_eq!(
        plan_error(plan(input(
            &spec,
            r#"{ "settings_sync": { "enabled": true } }"#,
            None,
            Some(&into_a_server),
            None
        ))),
        "the synced settings of this group: settings_sync.exclude holds \"/servers/a/args\", \
         which reaches into \"/servers/a\", a value that Zed syncs whole; name \"/servers/a\" \
         itself; update this Zed, or change that on the device that set it",
        "a pointer of another Zed that reaches into a value that this one syncs whole is \
         refused: the cloud would strip less than this Zed keeps off it"
    );

    let with_server = r#"{
        "theme": "Cloud",
        "servers": { "a": { "command": "run", "env": { "KEY": "secret" } } },
        "settings_sync": { "enabled": true }
    }"#;
    let without_server = synced(
        1,
        spec.schema_epoch,
        json!({ "theme": "Cloud", "font_size": 9 }),
    );
    let Plan::Choose(bound) =
        plan(input(&spec, with_server, None, Some(&without_server), None)).unwrap()
    else {
        panic!("differing sides need a choice");
    };
    assert_eq!(
        changes(&bound, FirstSyncChoice::KeepCloud),
        (
            Vec::from([(String::from("/font_size"), Some(json!(9)))]),
            Vec::new(),
        ),
        "an object that holds a credential is no part of any choice"
    );

    let approved = (preview.clone(), FirstSyncChoice::KeepCloud);
    let kept_cloud = sync_plan(plan(input(
        &spec,
        local_text,
        None,
        Some(&remote),
        Some(&approved),
    )));
    assert_eq!(
        (
            kept_cloud.merged,
            kept_cloud.upload,
            kept_cloud.new_local_text.as_deref()
        ),
        (
            json!({ "theme": "Cloud", "settings_sync": { "exclude": ["/font_size"] } }),
            true,
            Some(indoc! {r#"
                {
                  "theme": "Cloud",
                  "terminal": { "env": { "SECRET": "keep-local" } },
                  "settings_sync": { "enabled": true, "exclude": ["/font_size"] },
                  "font_size": 15
                }
            "#}),
        ),
        "Keep Cloud uploads only what its preview lists, excluded values stay"
    );

    let changed_remote = synced(4, spec.schema_epoch, json!({ "theme": "Newer" }));
    let stale = plan(input(
        &spec,
        local_text,
        None,
        Some(&changed_remote),
        Some(&approved),
    ));
    assert!(
        matches!(stale, Ok(Plan::Choose(fresh)) if fresh != preview),
        "an approval does not carry over to another preview"
    );

    let same = synced(
        1,
        spec.schema_epoch,
        json!({ "theme": "Local", "terminal": { "font_size": 14 }, "settings_sync": { "exclude": ["/font_size"] } }),
    );
    let adopted = sync_plan(plan(input(&spec, local_text, None, Some(&same), None)));
    assert_eq!((adopted.upload, adopted.new_local_text), (false, None));

    let empty_list = r#"{ "theme": "One", "settings_sync": { "enabled": true, "exclude": [] } }"#;
    let cloud = synced(1, spec.schema_epoch, json!({ "theme": "One" }));
    let adopted = sync_plan(plan(input(&spec, empty_list, None, Some(&cloud), None)));
    assert_eq!(
        (adopted.upload, adopted.new_local_text),
        (false, None),
        "an empty exclude list is no difference to ask about"
    );

    let first = sync_plan(plan(input(&spec, local_text, None, None, None)));
    assert_eq!(
        (first.upload, first.merged, first.new_local_text),
        (
            true,
            json!({ "theme": "Local", "terminal": { "font_size": 14 }, "settings_sync": { "exclude": ["/font_size"] } }),
            None
        ),
        "a group without settings takes the local ones"
    );

    let base_of_a_gone_document = SyncBase {
        version: 3,
        schema_epoch: spec.schema_epoch,
        doc: json!({ "theme": "Gone", "tab_size": 2 }),
    };
    let first = sync_plan(plan(input(
        &spec,
        local_text,
        Some(&base_of_a_gone_document),
        None,
        None,
    )));
    assert_eq!(
        (first.upload, first.new_local_text),
        (true, None),
        "a base without the cloud document it was merged with deletes nothing"
    );
}

#[test]
fn test_plan_handles_exclusions_before_anything_else() {
    let spec = test_spec();
    let base = SyncBase {
        version: 1,
        schema_epoch: spec.schema_epoch,
        doc: json!({ "theme": "One", "font_size": 14 }),
    };

    let local_text = r#"{ "theme": "Mine", "font_size": 14 }"#;
    let remote = synced(
        2,
        spec.schema_epoch,
        json!({ "font_size": 14, "settings_sync": { "exclude": ["/theme"] } }),
    );
    let pulled = sync_plan(plan(input(
        &spec,
        local_text,
        Some(&base),
        Some(&remote),
        None,
    )));
    assert_eq!(
        (
            pulled.merged,
            pulled.upload,
            pulled.conflicts,
            parse_document(&pulled.new_local_text.unwrap()).unwrap()
        ),
        (
            json!({ "font_size": 14, "settings_sync": { "exclude": ["/theme"] } }),
            false,
            Vec::new(),
            json!({ "theme": "Mine", "font_size": 14, "settings_sync": { "exclude": ["/theme"] } }),
        ),
        "an exclusion that another device added keeps the local value and its edit at home"
    );

    let local_text = r#"{
        "theme": "One",
        "font_size": 14,
        "macos": { "theme": "Mac" },
        "settings_sync": { "exclude": ["/theme", "/macos/theme"] }
    }"#;
    let with_block = SyncBase {
        version: 1,
        schema_epoch: spec.schema_epoch,
        doc: json!({ "theme": "One", "font_size": 14, "macos": { "theme": "Mac" } }),
    };
    let remote = synced(1, spec.schema_epoch, with_block.doc.clone());
    let pushed = sync_plan(plan(input(
        &spec,
        local_text,
        Some(&with_block),
        Some(&remote),
        None,
    )));
    assert_eq!(
        (pushed.merged, pushed.upload, pushed.new_local_text),
        (
            json!({ "font_size": 14, "settings_sync": { "exclude": ["/macos/theme", "/theme"] } }),
            true,
            None,
        ),
        "a new exclusion takes the value out of the cloud with the same push, and leaves no \
         empty block that the next device would upload again"
    );
    assert_eq!(
        pushed.exclusions,
        [
            "/macos/theme",
            "/settings_sync/enabled",
            "/terminal/env",
            "/theme"
        ],
        "the exclusions go to the cloud, which takes them out of the history too"
    );

    let exclude = json!({ "exclude": ["/custom/secret", "/listed/0"] });
    let local_text = r#"{
        "custom": { "public": "run", "secret": "kept" },
        "listed": [1, 2],
        "settings_sync": { "exclude": ["/custom/secret", "/listed/0"] }
    }"#;
    let base = SyncBase {
        version: 1,
        schema_epoch: spec.schema_epoch,
        doc: json!({ "custom": { "public": "walk" }, "settings_sync": exclude }),
    };
    let other_kinds = [
        json!({ "custom": "whole", "settings_sync": exclude }),
        json!({ "custom": { "public": "walk" }, "listed": { "a": 1 }, "settings_sync": exclude }),
    ]
    .map(|doc| {
        let remote = synced(2, spec.schema_epoch, doc);
        match plan(input(&spec, local_text, Some(&base), Some(&remote), None)) {
            Err(PlanError::Invalid(problem)) => problem,
            _ => String::from("no stop that the settings file can end"),
        }
    });
    assert_eq!(
        other_kinds,
        ["/custom", "/listed/a"].map(|path| format!(
            "this settings file cannot take \"{path}\" of the synced settings: it keeps an \
             excluded setting in a value of another kind there; change that value or its \
             exclusion here, or the value on the device that set it"
        )),
        "below a setting that this Zed does not know, a value of another kind cannot keep \
         what the settings file excludes in it, and is not taken"
    );

    let typos = ["proxy", "/theme/", ""];
    let covers_the_exclude_list = [
        "/*",
        "/settings_sync",
        "/settings_sync/*",
        "/settings_sync/exclude",
        "/settings_sync/exclude/0",
        "/*/*/env",
    ];
    for entry in typos.into_iter().chain(covers_the_exclude_list) {
        let local_text = json!({ "settings_sync": { "exclude": [entry] } }).to_string();
        assert_eq!(
            plan_error(plan(input(&spec, &local_text, None, None, None))),
            not_a_pointer(entry)
        );
    }
    assert_eq!(
        plan_error(plan(input(
            &spec,
            r#"{ "settings_sync": { "exclude": "/theme" } }"#,
            None,
            None,
            None
        ))),
        "settings_sync.exclude must be a list",
        "an exclusion that Zed does not read as one is not ignored"
    );
    let foreign = synced(
        1,
        spec.schema_epoch,
        json!({ "theme": "One", "settings_sync": { "exclude": ["/*"] } }),
    );
    assert_eq!(
        plan_error(plan(input(&spec, "{}", None, Some(&foreign), None))),
        format!(
            "the synced settings of this group: {}{WAYS_OUT}",
            not_a_pointer("/*")
        ),
        "an exclusion from the cloud that this Zed cannot apply stops it before any upload"
    );
    let unloadable_spec = DocumentSpec {
        settings_error: |text| {
            text.contains("unloadable")
                .then(|| String::from("an error"))
        },
        ..test_spec()
    };
    let unloadable = synced(2, spec.schema_epoch, json!({ "theme": "unloadable" }));
    let base = SyncBase {
        version: 1,
        schema_epoch: spec.schema_epoch,
        doc: json!({ "theme": "One" }),
    };
    assert_eq!(
        plan_error(plan(input(
            &unloadable_spec,
            r#"{ "theme": "One" }"#,
            Some(&base),
            Some(&unloadable),
            None
        ))),
        format!(
            "the synced settings of this group hold a value that this Zed reports an \
             error for (an error){WAYS_OUT}"
        ),
        "a value that Zed reports an error for is not written"
    );
    let causes = [
        plan(input(&spec, "{}", None, Some(&foreign), None)),
        plan(input(
            &unloadable_spec,
            r#"{ "theme": "One" }"#,
            Some(&base),
            Some(&unloadable),
            None,
        )),
    ]
    .map(|planned| matches!(planned, Err(PlanError::InvalidCloudCopy(_))));
    assert_eq!(
        causes,
        [true, true],
        "both stops name the group's settings as their cause, not the settings file"
    );
    assert_eq!(
        restored_text(
            &unloadable_spec,
            r#"{ "theme": "One" }"#,
            None,
            None,
            spec.schema_epoch,
            &unloadable.doc
        )
        .map_err(|error| error.to_string()),
        Err(String::from(
            "this revision holds a value that this Zed cannot load (an error)"
        )),
        "nor is it restored from the history"
    );
    let from_the_cloud = json!(covers_the_exclude_list);
    assert_eq!(
        spec.exclusions(Some(&from_the_cloud)).pointers(),
        spec.exclusions(None).pointers(),
        "such entries exclude nothing when another client put them into the list"
    );
}

#[test]
fn test_plan_across_schema_epochs() {
    let spec = DocumentSpec {
        schema_epoch: 2,
        migrate: rename_colour_to_theme,
        ..test_spec()
    };
    let base = SyncBase {
        version: 1,
        schema_epoch: 1,
        doc: json!({ "colour": "One", "font_size": 14 }),
    };
    let remote = synced(2, 1, json!({ "colour": "Three", "font_size": 16 }));
    let local_text = r#"{ "theme": "One", "font_size": 14 }"#;
    let migrated = sync_plan(plan(input(
        &spec,
        local_text,
        Some(&base),
        Some(&remote),
        None,
    )));
    assert_eq!(
        (migrated.merged, migrated.upload, migrated.conflicts),
        (
            json!({ "theme": "Three", "font_size": 16 }),
            true,
            Vec::new()
        ),
        "older documents are migrated before they are merged"
    );
    let same_at_an_older_epoch = synced(2, 1, json!({ "theme": "One", "font_size": 14 }));
    let raised = sync_plan(plan(input(
        &spec,
        local_text,
        Some(&base),
        Some(&same_at_an_older_epoch),
        None,
    )));
    assert_eq!(
        (raised.upload, raised.new_local_text),
        (true, None),
        "an unchanged document of an older epoch is uploaded again: that raises its epoch, and \
         the cloud learns the exclusions of this one"
    );

    let renaming_in_the_text = DocumentSpec {
        schema_epoch: 2,
        migrate: |text| {
            let renamed = text.replace("\"colour\"", "\"theme\"");
            Ok((renamed != text).then_some(renamed))
        },
        ..test_spec()
    };
    let both_names = synced(2, 1, json!({ "colour": "Old", "theme": "New" }));
    let adopted = sync_plan(plan(input(
        &renaming_in_the_text,
        r#"{ "theme": "New" }"#,
        None,
        Some(&both_names),
        None,
    )));
    assert_eq!(
        (adopted.merged, adopted.conflicts),
        (json!({ "theme": "New" }), Vec::new()),
        "a migration that meets the new name next to the old one is read as Zed reads it"
    );
    let same_in_another_order = SyncBase {
        version: 1,
        schema_epoch: 1,
        doc: json!({ "theme": "New", "colour": "Old" }),
    };
    let unchanged = sync_plan(plan(input(
        &renaming_in_the_text,
        r#"{ "theme": "Mine" }"#,
        Some(&same_in_another_order),
        Some(&both_names),
        None,
    )));
    assert_eq!(
        (unchanged.merged, unchanged.conflicts),
        (json!({ "theme": "Mine" }), Vec::new()),
        "which name wins does not depend on the order of a document's keys"
    );

    let observed_base = SyncBase {
        version: 2,
        schema_epoch: 2,
        doc: json!({ "theme": "One", "font_size": 14 }),
    };
    let newer = synced(
        3,
        3,
        json!({ "theme": "Two", "renamed_font_size": 14, "terminal": { "shell": "zsh" } }),
    );
    let observer = sync_plan(plan(input(
        &spec,
        r#"{ "theme": "One", "font_size": 14 }"#,
        Some(&observed_base),
        Some(&newer),
        None,
    )));
    assert_eq!(
        (
            observer.is_observer,
            observer.upload,
            observer.agreed_base,
            observer.conflicts,
            parse_document(&observer.new_local_text.unwrap()).unwrap()
        ),
        (
            true,
            false,
            None,
            Vec::new(),
            json!({ "theme": "Two", "font_size": 14, "terminal": { "shell": "zsh" } }),
        ),
        "below the group's epoch, a device takes the settings that it knows and no removal, \
         and uploads nothing"
    );
    let observed_again = SyncBase {
        version: 3,
        schema_epoch: 2,
        doc: observer.merged,
    };
    let newer_again = synced(4, 3, json!({ "theme": "Three", "renamed_font_size": 14 }));
    let local_after = r#"{ "theme": "Two", "font_size": 14, "terminal": { "shell": "zsh" } }"#;
    let again = sync_plan(plan(input(
        &spec,
        local_after,
        Some(&observed_again),
        Some(&newer_again),
        None,
    )));
    let updated = DocumentSpec {
        schema_epoch: 3,
        ..test_spec()
    };
    let observed_twice = SyncBase {
        version: 4,
        schema_epoch: 2,
        doc: again.merged.clone(),
    };
    let local_after = again.new_local_text.clone().unwrap();
    let after_the_update = sync_plan(plan(input(
        &updated,
        &local_after,
        Some(&observed_twice),
        Some(&newer_again),
        None,
    )));
    assert_eq!(
        (
            again.conflicts,
            parse_document(&local_after).unwrap(),
            after_the_update.upload,
            after_the_update.conflicts,
            parse_document(&after_the_update.new_local_text.unwrap()).unwrap()
        ),
        (
            Vec::new(),
            json!({ "theme": "Three", "font_size": 14, "terminal": { "shell": "zsh" } }),
            false,
            Vec::new(),
            json!({ "theme": "Three", "renamed_font_size": 14, "terminal": {} }),
        ),
        "what an observer took is no edit of its own: a later change of it is no conflict, and \
         a removal by the newer devices holds once this device is updated"
    );
    assert_eq!(
        plan_error(plan(input(&spec, local_text, None, Some(&newer), None))),
        PlanError::UpdateRequired.to_string(),
        "a device that never synced with the group cannot start below its epoch"
    );
    assert_eq!(
        plan_error(plan(input(
            &spec,
            r#"{ "colour": "One" }"#,
            None,
            None,
            None
        ))),
        PlanError::MigrationRequired.to_string()
    );
}

#[test]
fn test_reverted_and_restored_text() {
    let spec = test_spec();
    let text = indoc! {r#"
        {
          "theme": "Cloud",
          "terminal": { "env": { "TOKEN": "secret" }, "shell": "zsh" },
          "settings_sync": { "enabled": true, "exclude": ["/font_size"] },
          "font_size": 15
        }
    "#};
    let theme_conflict = conflict("/theme", Some(json!("Mine")), Some(json!("Cloud")));
    assert_eq!(
        reverted_text(&spec, text, &theme_conflict)
            .unwrap()
            .as_deref(),
        Some(text.replace("Cloud", "Mine").as_str())
    );
    let shell_conflict = conflict("/terminal/shell", None, Some(json!("zsh")));
    assert_eq!(
        reverted_text(&spec, text, &shell_conflict)
            .unwrap()
            .as_deref(),
        Some(text.replace(r#", "shell": "zsh""#, "").as_str())
    );
    let outdated = conflict("/theme", Some(json!("Mine")), Some(json!("Older")));
    assert_eq!(reverted_text(&spec, text, &outdated).unwrap(), None);

    let revision = json!({ "theme": "Old", "macos": { "theme": "Old" }, "font_size": 9, "settings_sync": { "exclude": ["/theme_fallback"] } });
    assert_eq!(
        parse_document(
            &restored_text(&spec, text, None, None, spec.schema_epoch, &revision).unwrap()
        )
        .unwrap(),
        json!({
            "theme": "Old",
            "terminal": { "env": { "TOKEN": "secret" } },
            "settings_sync": { "enabled": true, "exclude": ["/font_size", "/theme_fallback"] },
            "font_size": 15,
            "macos": { "theme": "Old" },
        }),
        "a restore keeps excluded values and every exclusion"
    );
    let local = r#"{ "theme": "Mine", "vim_mode": true, "settings_sync": { "enabled": true } }"#;
    let base = SyncBase {
        version: 2,
        schema_epoch: spec.schema_epoch,
        doc: json!({ "theme": "Mine", "vim_mode": true }),
    };
    let head = synced(
        3,
        spec.schema_epoch,
        json!({ "theme": "Mine", "settings_sync": { "exclude": ["/vim_mode"] } }),
    );
    assert_eq!(
        parse_document(
            &restored_text(
                &spec,
                local,
                Some(&base),
                Some(&head),
                spec.schema_epoch,
                &json!({ "theme": "Old" })
            )
            .unwrap()
        )
        .unwrap(),
        json!({
            "theme": "Old",
            "vim_mode": true,
            "settings_sync": { "enabled": true, "exclude": ["/vim_mode"] },
        }),
        "what the group excludes by now stays as the settings file has it"
    );
    assert_eq!(
        restored_text(&spec, text, None, None, spec.schema_epoch + 1, &revision)
            .map_err(|error| error.to_string()),
        Err(PlanError::UpdateRequired.to_string())
    );
    let foreign_list = json!({ "theme": "Old", "settings_sync": { "exclude": ["newer:syntax"] } });
    assert_eq!(
        restored_text(&spec, text, None, None, spec.schema_epoch, &foreign_list)
            .map_err(|error| error.to_string()),
        Err(format!("this revision: {}", not_a_pointer("newer:syntax"))),
        "a restore writes nothing that would stop the next sync"
    );
    let refused_by_this_zed = synced(
        3,
        spec.schema_epoch,
        json!({ "theme": "Mine", "settings_sync": { "exclude": ["/servers/a/args"] } }),
    );
    assert_eq!(
        restored_text(
            &spec,
            text,
            None,
            Some(&refused_by_this_zed),
            spec.schema_epoch,
            &revision
        )
        .map_err(|error| error.to_string()),
        Err(String::from(
            "the synced settings of this group: settings_sync.exclude holds \"/servers/a/args\", \
             which reaches into \"/servers/a\", a value that Zed syncs whole; name \
             \"/servers/a\" itself; update this Zed, or change that on the device that set it"
        )),
        "a restore keeps off what the group excludes, so it stops where a sync stops"
    );
}

#[test]
fn test_object_that_holds_a_credential_stays_on_the_device() {
    let spec = test_spec();
    let named_and_bound = r#"{
        "servers": { "a": { "command": "mine", "env": { "KEY": "secret" } } },
        "settings_sync": { "enabled": true, "exclude": ["/servers/a"] }
    }"#;
    let before_the_pointer = synced(
        1,
        spec.schema_epoch,
        json!({ "servers": { "a": { "command": "run" } } }),
    );
    let base_before_the_pointer = SyncBase {
        version: 1,
        schema_epoch: spec.schema_epoch,
        doc: before_the_pointer.doc.clone(),
    };
    assert_eq!(
        sync_plan(plan(input(
            &spec,
            named_and_bound,
            Some(&base_before_the_pointer),
            Some(&before_the_pointer),
            None,
        )))
        .uploaded,
        json!({ "settings_sync": { "exclude": ["/servers/a"] } }),
        "an object that the group's list names and this device binds leaves no empty block \
         that the next device would upload again"
    );

    let local_text = r#"{
        "servers": {
            "a": { "command": "mine", "env": { "KEY": "secret" } },
            "b": { "command": "shared" }
        },
        "settings_sync": { "enabled": true }
    }"#;
    let base = SyncBase {
        version: 1,
        schema_epoch: spec.schema_epoch,
        doc: json!({ "servers": { "a": { "command": "run" }, "b": { "command": "shared" } } }),
    };
    let elsewhere = json!({ "command": "elsewhere" });
    let changed = synced(
        2,
        spec.schema_epoch,
        json!({ "servers": { "a": elsewhere, "b": { "command": "shared" } } }),
    );
    let removed = synced(
        2,
        spec.schema_epoch,
        json!({ "servers": { "b": { "command": "shared" } } }),
    );
    let plans = [&changed, &removed].map(|remote| {
        let planned = sync_plan(plan(input(
            &spec,
            local_text,
            Some(&base),
            Some(remote),
            None,
        )));
        (
            planned.new_local_text,
            planned.conflicts,
            planned.upload,
            planned.uploaded == remote.doc,
            planned.merged == remote.doc,
            planned.agreed_base.as_ref() == Some(&remote.doc),
        )
    });
    let kept = (None, Vec::new(), false, true, true, true);
    assert_eq!(
        plans,
        [kept.clone(), kept],
        "another device's command never meets this device's credentials, and no device loses \
         its copy of the object, which is the base of the next merge"
    );

    let deleted =
        r#"{ "servers": { "b": { "command": "shared" } }, "settings_sync": { "enabled": true } }"#;
    let synced_base = SyncBase {
        version: 2,
        schema_epoch: spec.schema_epoch,
        doc: changed.doc.clone(),
    };
    let after_the_deletion = sync_plan(plan(input(
        &spec,
        deleted,
        Some(&synced_base),
        Some(&changed),
        None,
    )));
    assert_eq!(
        (
            after_the_deletion.upload,
            after_the_deletion.new_local_text,
            after_the_deletion.uploaded
        ),
        (
            true,
            None,
            json!({ "servers": { "b": { "command": "shared" } } })
        ),
        "a deleted object that held credentials is a removal, not a gap that the group fills"
    );

    let newer = synced(
        3,
        spec.schema_epoch + 1,
        json!({ "servers": { "a": { "command": "newer" }, "b": { "command": "shared" } } }),
    );
    let observer = sync_plan(plan(input(
        &spec,
        local_text,
        Some(&synced_base),
        Some(&newer),
        None,
    )));
    assert_eq!(
        (observer.is_observer, observer.merged),
        (true, changed.doc),
        "an observer keeps the group's copy that it had in its base"
    );

    let first = sync_plan(plan(input(&spec, local_text, None, None, None)));
    assert_eq!(
        (first.upload, first.uploaded),
        (true, json!({ "servers": { "b": { "command": "shared" } } })),
        "the object never leaves the device"
    );

    let user_settings = DocumentSpec::user_settings();
    let headers_on_macos = r#"{
        "language_models": { "openai": { "api_url": "https://mine.example" } },
        "macos": { "language_models": { "openai": { "custom_headers": { "A": "secret" } } } },
        "settings_sync": { "enabled": true }
    }"#;
    let base = SyncBase {
        version: 1,
        schema_epoch: user_settings.schema_epoch,
        doc: json!({ "language_models": { "openai": { "api_url": "https://mine.example" } } }),
    };
    let other_url = synced(
        2,
        user_settings.schema_epoch,
        json!({ "language_models": { "openai": { "api_url": "https://other.example" } } }),
    );
    let planned = sync_plan(plan(input(
        user_settings,
        headers_on_macos,
        Some(&base),
        Some(&other_url),
        None,
    )));
    assert_eq!(
        (planned.new_local_text, planned.uploaded == other_url.doc),
        (None, true),
        "Zed merges the platform block into the root: the object at the root stays on the \
         device too"
    );
}

#[test]
fn test_exclusions_follow_values_through_a_migration() {
    let original = indoc! {r#"
        {
          // kept at home
          "settings_sync": { "exclude": ["/assistant/enabled"] },
          "assistant": { "enabled": false }
        }
    "#};
    let migrated = migrator::migrate_settings(original).unwrap().unwrap();
    let extended = keep_exclusions_through_migration(original, migrated.clone()).unwrap();
    assert_eq!(
        extended,
        indoc! {r#"
            {
              // kept at home
              "settings_sync": { "exclude": [
                  "/assistant/enabled",
                  "/agent/enabled"
                ] },
              "agent": { "enabled": false }
            }
        "#}
    );

    let not_a_list = original.replace(r#"["/assistant/enabled"]"#, r#""/assistant/enabled""#);
    let migrated_not_a_list = migrator::migrate_settings(&not_a_list).unwrap().unwrap();
    assert_eq!(
        keep_exclusions_through_migration(&not_a_list, migrated_not_a_list)
            .map_err(|error| error.to_string()),
        Err(String::from(
            "settings sync: the exclusions cannot follow the migration: settings_sync.exclude \
             must be a list"
        )),
        "an exclude list that sync cannot read stops the migration too, and says why"
    );
    let escaped_key = migrated.replacen("settings_sync", r"settings\u005fsync", 1);
    assert!(
        keep_exclusions_through_migration(original, escaped_key).is_err(),
        "when the exclusions cannot follow, the migration must not be written"
    );

    let unrelated = original.replace("/assistant/enabled", "/theme");
    let migrated = migrator::migrate_settings(&unrelated).unwrap().unwrap();
    assert_eq!(
        keep_exclusions_through_migration(&unrelated, migrated.clone()).unwrap(),
        migrated
    );
}

#[test]
fn test_built_in_exclusions_change_only_with_the_schema_epoch() {
    let pointers = BUILT_IN_SETTINGS_EXCLUSIONS
        .iter()
        .map(|pattern| SyncPath::from_segments(pattern.iter().copied()).to_string())
        .collect::<Vec<_>>();
    let bound = DEVICE_BOUND_SETTINGS.iter().map(|(pattern, settings)| {
        let pointer = SyncPath::from_segments(pattern.iter().copied());
        format!(" | {pointer}: {}", settings.join(" "))
    });
    assert_eq!(
        (
            SCHEMA_EPOCH_BUMPS,
            pointers.join(" ") + &bound.collect::<String>()
        ),
        (
            0,
            String::from(
                "/settings_sync/enabled /proxy /edit_predictions/copilot/proxy \
                 /edit_predictions/copilot/proxy_no_verify /server_url /credentials_url \
                 /ssh_connections /wsl_connections /dev_container_connections \
                 /audio/experimental.input_audio_device /audio/experimental.output_audio_device \
                 /terminal/env /agent/sandbox_permissions /agent/tool_permissions \
                 /session/trust_all_worktrees | /lsp/*/binary: env | /dap/*: env | \
                 /context_servers/*: env headers oauth settings | \
                 /agent_servers/*: env default_mode default_config_options | \
                 /language_models/*: api_key custom_headers | \
                 /language_models/openai_compatible/*: custom_headers | \
                 /language_models/anthropic_compatible/*: custom_headers"
            )
        ),
        "a Zed with other built-in exclusions must not share a schema epoch with this one: \
         raise SCHEMA_EPOCH_BUMPS together with the list"
    );
    let spec = DocumentSpec::user_settings();
    assert_eq!(
        (
            spec.exclusions(None).pointers().len(),
            spec.schema_epoch >= 39
        ),
        (pointers.len() * 9, true),
        "the list applies at the root and in 3 platform, 4 release channel and all profile \
         blocks, and the schema epoch never goes down: raise SCHEMA_EPOCH_BUMPS when one of \
         these blocks is added or a migration is removed"
    );
    let fixed = spec
        .exclusions(None)
        .pointers()
        .into_iter()
        .chain(spec.scopes.iter().flat_map(|scope| {
            DEVICE_BOUND_SETTINGS.iter().map(move |(pattern, _)| {
                let object = pattern
                    .iter()
                    .map(|key| if *key == "*" { "x" } else { key });
                SyncPath::from_segments(scope.iter().copied().chain(object)).to_string()
            })
        }))
        .collect::<Vec<_>>();
    let text = json!({ "settings_sync": { "enabled": true, "exclude": fixed } }).to_string();
    assert_eq!(
        plan(input(spec, &text, None, None, None))
            .err()
            .map(|error| error.to_string()),
        None,
        "no built-in exclusion and no object bound to the device reaches into a value that Zed \
         reads whole, in any scope: such a value would sync whole"
    );
}

#[test]
fn test_cloud_errors_map_to_what_the_engine_does_next() {
    let error = |status: u16, body: &str| {
        let error = ClientApiError::ServerError {
            status: StatusCode::from_u16(status).unwrap(),
            body: body.to_string(),
            host: String::from("cloud"),
        };
        match ServerError::from(error) {
            ServerError::Conflict => "merge again",
            ServerError::GroupChanged => "read the group again",
            ServerError::Busy => "try again",
            ServerError::TooLarge => "stop: too large",
            ServerError::Unavailable => "feature off",
            ServerError::Rejected(_) => "stop: rejected",
            ServerError::Other(_) => "retry later",
        }
    };
    let coded = |code: &str| json!({ "code": code, "message": "" }).to_string();
    assert_eq!(
        [
            error(409, &coded("settings_sync_conflict")),
            error(409, &coded("settings_sync_busy")),
            error(409, &coded("settings_sync_group_changed")),
            error(413, &coded("settings_sync_document_too_large")),
            error(413, "Request body too large"),
            error(404, "Not Found"),
            error(404, &coded("settings_sync_revision_not_found")),
            error(422, &coded("settings_sync_too_many_hosts")),
            error(400, &coded("settings_sync_invalid_request")),
            error(429, &coded("settings_sync_rate_limited")),
            error(500, "Internal Server Error"),
            error(401, "Unauthorized"),
        ],
        [
            "merge again",
            "try again",
            "read the group again",
            "stop: too large",
            "stop: too large",
            "feature off",
            "stop: rejected",
            "stop: rejected",
            "stop: rejected",
            "retry later",
            "retry later",
            "retry later",
        ]
    );
}

#[test]
fn test_user_settings_schema_keys_and_excludes_as_intended() {
    let spec = DocumentSpec::user_settings();
    let exclusions = spec.exclusions(None);
    let root = Node::root(&spec.classifier, &exclusions);
    let settings = json!({
        "buffer_font_size": 15,
        "macos": { "buffer_font_size": 16, "proxy": "http://mac" },
        "languages": { "Rust": { "tab_size": 4 } },
        "buffer_font_features": { "calt": false },
        "profiles": { "Presenting": { "settings": { "buffer_font_size": 22, "terminal": { "env": { "A": "b" } } } } },
        "proxy": "http://user:password@host",
        "ssh_connections": [{ "host": "example.com" }],
        "terminal": { "env": { "TOKEN": "secret" }, "font_size": 12 },
        "lsp": { "gopls": { "binary": { "path": "gopls", "env": { "GOFLAGS": "-mod=mod" } } } },
        "context_servers": { "private": { "command": "server", "args": ["--fast"], "env": { "KEY": "secret" } } },
        "language_models": {
            "openai": { "api_url": "https://example.com", "available_models": [{ "name": "model" }], "custom_headers": { "X": "secret" } },
            "openai_compatible": { "Custom": { "api_url": "https://example.com", "custom_headers": { "X": "secret" } } },
            "lmstudio": { "api_key": "secret" },
        },
        "settings_sync": { "enabled": true },
    });
    let mut with_agent_server = settings.clone();
    with_agent_server["agent_servers"] = json!({
        "gone": { "type": "custom", "command": "agent", "env": { "KEY": "secret" } },
    });
    let device_root_of = |document: &Value| spec.device_exclusions(&exclusions, document);
    let with_agent_server_exclusions = device_root_of(&with_agent_server);
    assert_eq!(
        target(
            &Node::root(&spec.classifier, &with_agent_server_exclusions),
            &with_agent_server,
            &json!({})
        ),
        json!({
            "macos": { "proxy": "http://mac" },
            "languages": {},
            "buffer_font_features": {},
            "profiles": { "Presenting": { "settings": { "terminal": { "env": { "A": "b" } } } } },
            "proxy": "http://user:password@host",
            "ssh_connections": [{ "host": "example.com" }],
            "terminal": { "env": { "TOKEN": "secret" } },
            "lsp": { "gopls": { "binary": { "path": "gopls", "env": { "GOFLAGS": "-mod=mod" } } } },
            "context_servers": { "private": { "command": "server", "args": ["--fast"], "env": { "KEY": "secret" } } },
            "language_models": {
                "openai": { "api_url": "https://example.com", "available_models": [{ "name": "model" }], "custom_headers": { "X": "secret" } },
                "openai_compatible": { "Custom": { "api_url": "https://example.com", "custom_headers": { "X": "secret" } } },
                "lmstudio": { "api_key": "secret" },
            },
            "settings_sync": { "enabled": true },
            "agent_servers": { "gone": { "type": "custom", "command": "agent", "env": { "KEY": "secret" } } },
        }),
        "when every synced setting is removed, the excluded ones stay, and so does every object \
         that holds credentials"
    );
    let misplaced = [
        r#"{ "terminal": [] }"#,
        r#"{ "agent_servers": { "x": [] } }"#,
        r#"{ "languages": { "Rust": "tabs" } }"#,
    ]
    .map(|text| {
        let text = text.replacen('{', r#"{ "settings_sync": { "enabled": true }, "#, 1);
        matches!(
            plan(input(spec, &text, None, None, None)),
            Err(PlanError::Unreadable(_))
        )
    });
    assert_eq!(
        misplaced, [true; 3],
        "a value in the wrong place is a settings error, and is not synced"
    );

    let refusals = [
        "/terminal/env",
        "/languages/*/formatter",
        "/lsp/gopls/settings",
        "/file_types/*",
        "/buffer_font_size/x",
        "/agent_servers/*/args",
        "/new_setting/x",
        "/*/env",
    ]
    .map(|pointer| {
        let text = json!({ "settings_sync": { "enabled": true, "exclude": [pointer] } });
        plan(input(spec, &text.to_string(), None, None, None))
            .err()
            .map(|error| error.to_string())
    });
    assert_eq!(
        refusals,
        [
            None,
            None,
            None,
            None,
            Some(String::from(
                "settings_sync.exclude holds \"/buffer_font_size/x\", which reaches into \
                 \"/buffer_font_size\", a value that Zed syncs whole; name \"/buffer_font_size\" \
                 itself"
            )),
            Some(String::from(
                "settings_sync.exclude holds \"/agent_servers/*/args\", which reaches into \
                 \"/agent_servers/*\", a value that Zed syncs whole; name \"/agent_servers/*\" \
                 itself"
            )),
            None,
            Some(String::from(
                "settings_sync.exclude holds \"/*/env\", whose `*` stands for any setting; a \
                 `*` can stand only for the entries of a map, such as languages or profiles"
            )),
        ],
        "a pointer reaches only into groups of settings and maps, and into settings that a newer \
         Zed may know, as the cloud strips it"
    );

    let settings_exclusions = device_root_of(&settings);
    let synced = view(
        &Node::root(&spec.classifier, &settings_exclusions),
        &settings,
    );
    assert_eq!(
        synced,
        json!({
            "buffer_font_size": 15,
            "macos": { "buffer_font_size": 16 },
            "languages": { "Rust": { "tab_size": 4 } },
            "buffer_font_features": { "calt": false },
            "profiles": { "Presenting": { "settings": { "buffer_font_size": 22 } } },
            "terminal": { "font_size": 12 },
        })
    );
    let without_credentials = json!({
        "context_servers": { "public": { "command": "server", "args": ["--fast"] } },
        "language_models": { "openai": { "api_url": "https://example.com" } },
    });
    assert_eq!(
        view(
            &Node::root(&spec.classifier, &device_root_of(&without_credentials)),
            &without_credentials
        ),
        without_credentials,
        "the same objects sync while they hold no credentials"
    );
    let paths = diff(&root, &json!({}), &synced)
        .into_iter()
        .map(|change| change.path.to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        [
            "/buffer_font_size",
            "/macos/buffer_font_size",
            "/languages/Rust/tab_size",
            "/buffer_font_features/calt",
            "/profiles/Presenting/settings/buffer_font_size",
            "/terminal/font_size",
        ]
    );

    let base = json!({ "profiles": { "Presenting": { "settings": { "buffer_font_size": 22 } } } });
    let edited_profile = json!({ "settings": { "buffer_font_size": 22, "tab_size": 2 } });
    let local = json!({ "profiles": { "Presenting": edited_profile } });
    let remote = json!({ "profiles": { "Demo": { "settings": { "buffer_font_size": 22 } } } });
    assert_eq!(
        merge(&root, Some(&base), &local, Some(&remote)),
        (
            remote.clone(),
            Vec::from([conflict("/profiles/Presenting", Some(edited_profile), None)])
        ),
        "the RFC's renamed map key: a concurrent edit under the old key is a conflict"
    );

    let mut schema_paths = Vec::new();
    collect_schema_paths(
        spec.classifier.root_schema(),
        spec.classifier.root_schema(),
        Vec::new(),
        &mut schema_paths,
    );
    let bound_settings = DEVICE_BOUND_SETTINGS
        .iter()
        .flat_map(|(pattern, settings)| {
            settings
                .iter()
                .map(|setting| pattern.iter().chain([setting]).copied().collect::<Vec<_>>())
        });
    let unknown_to_the_schema = BUILT_IN_SETTINGS_EXCLUSIONS
        .iter()
        .map(|pattern| pattern.to_vec())
        .chain(bound_settings)
        .filter(|pattern| {
            !schema_paths.iter().any(|path| {
                path.len() == pattern.len()
                    && path
                        .iter()
                        .zip(pattern.iter())
                        .all(|(key, segment)| *segment == "*" || key == segment)
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        unknown_to_the_schema,
        Vec::<Vec<&str>>::new(),
        "a built-in exclusion names no setting: when a setting is renamed or moved, its \
         exclusion moves with it"
    );
    let widened = BUILT_IN_SETTINGS_EXCLUSIONS
        .iter()
        .filter(|pattern| {
            let (setting, scope) = pattern.split_last().unwrap();
            let in_scope = |leaf: Value| {
                scope
                    .iter()
                    .rev()
                    .fold(leaf, |inner, key| json!({ key.replace('*', "any"): inner }))
            };
            let probe = in_scope(json!({ *setting: "x", "sibling": 1 }));
            view(&root, &probe) != in_scope(json!({ "sibling": 1 }))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        widened,
        Vec::<&&[&str]>::new(),
        "a built-in exclusion takes only its own setting, never the value around it"
    );
    let secret_paths = schema_paths
        .iter()
        .filter(|path| {
            path.last()
                .is_some_and(|key| SECRET_KEYS.contains(&key.as_str()))
        })
        .collect::<Vec<_>>();
    let uncovered = secret_paths
        .iter()
        .filter(|path| {
            let mut probe = json!("secret");
            for key in path.iter().rev() {
                probe = json!({ key.as_str(): probe });
            }
            view(
                &Node::root(&spec.classifier, &device_root_of(&probe)),
                &probe,
            ) != json!({})
        })
        .collect::<Vec<_>>();
    assert_eq!(
        (secret_paths.len() > 10, uncovered),
        (true, Vec::<&&Vec<String>>::new()),
        "every header, key and environment setting of the schema is a built-in exclusion"
    );
}

#[test]
fn test_devices_converge_and_keep_every_edit() {
    let spec = test_spec();
    let keys = [
        "theme",
        "font_size",
        "terminal/shell",
        "terminal/font_size",
        "languages/Rust/tab_size",
        "languages/Go/tab_size",
        "servers/a",
        "servers/a/env",
        "macos/theme",
    ];
    for seed in 0..300_u64 {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut cloud = None::<SyncedSettings>;
        let mut devices = (0..3)
            .map(|index| SimulatedDevice {
                text: format!(r#"{{ "terminal": {{ "env": {{ "DEVICE": "{index}" }} }} }}"#),
                base: None,
            })
            .collect::<Vec<_>>();
        let mut edits = BTreeMap::<&str, (BTreeSet<usize>, Option<Value>)>::new();

        for step in 0..40 {
            let device_index = random.below(devices.len());
            if random.below(8) == 0 {
                devices[device_index].edit_exclude_list(&mut random);
            } else if random.below(3) == 0 {
                let key = keys[random.below(keys.len())];
                let value = (random.below(4) > 0).then(|| match key {
                    "servers/a" => json!({ "command": format!("{seed}-{step}") }),
                    "servers/a/env" => json!({ "KEY": format!("{seed}-{step}") }),
                    _ => json!(format!("{seed}-{step}")),
                });
                devices[device_index].edit(key, value.clone());
                let (key, value) = match key.strip_suffix("/env") {
                    Some(object) => {
                        let document = parse_document(&devices[device_index].text).unwrap();
                        let mut synced_part = get_in(&document, &["servers", "a"]).cloned();
                        if let Some(Value::Object(object)) = &mut synced_part {
                            object.remove("env");
                        }
                        (object, synced_part.filter(|object| object != &json!({})))
                    }
                    None => (key, value),
                };
                let edit = edits.entry(key).or_default();
                edit.0.insert(device_index);
                edit.1 = value;
            } else {
                let loses_race = random.below(4) == 0;
                devices[device_index].sync(&spec, &mut cloud, loses_race);
            }
        }
        for _ in 0..3 {
            for device in &mut devices {
                device.sync(&spec, &mut cloud, false);
            }
        }

        let cloud = cloud.unwrap();
        assert_eq!(
            get_in(&cloud.doc, &["servers", "a", "env"]),
            None,
            "seed {seed}: a credential reached the cloud"
        );
        let holds_credentials = |device: &SimulatedDevice| {
            let document = parse_document(&device.text).unwrap();
            get_in(&document, &["servers", "a", "env"]).is_some_and(|env| !env.is_null())
        };
        for device in &devices {
            let document = parse_document(&device.text).unwrap();
            let exclusions = spec.device_exclusions(&spec.exclusions(None), &document);
            let root = Node::root(&spec.classifier, &exclusions);
            assert_eq!(
                view(&root, &document),
                view(&root, &cloud.doc),
                "seed {seed}: devices diverged"
            );
        }
        for (key, (editors, last_value)) in edits {
            let is_bound_on_its_editor = key.starts_with("servers/a")
                && editors
                    .iter()
                    .any(|editor| holds_credentials(&devices[*editor]));
            if editors.len() == 1 && !is_bound_on_its_editor {
                let path = key.split('/').collect::<Vec<_>>();
                assert_eq!(
                    get_in(&cloud.doc, &path),
                    last_value.as_ref(),
                    "seed {seed}: the only editor of {key} lost its edit"
                );
            }
        }
        for (index, device) in devices.iter().enumerate() {
            let document = parse_document(&device.text).unwrap();
            assert_eq!(
                document["terminal"]["env"],
                json!({ "DEVICE": index.to_string() }),
                "seed {seed}: an excluded value changed"
            );
            let idle = device.plan(&spec, Some(&cloud));
            assert_eq!(
                (idle.upload, idle.new_local_text, idle.conflicts),
                (false, None, Vec::new()),
                "seed {seed}: an idle sync changed something"
            );
        }
    }
}

#[gpui::test]
async fn test_two_devices_enable_merge_and_converge(
    cx_a: &mut TestAppContext,
    cx_b: &mut TestAppContext,
) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let laptop_settings = r#"{
  // laptop
  "theme": "One",
  "tab_size": 2,
  "proxy": "http://laptop",
  "settings_sync": { "enabled": true }
}"#;
    let laptop = TestDevice::new(&backend, "laptop", laptop_settings, cx_a).await;
    laptop.settle(cx_a);
    assert_eq!(laptop.decision(cx_a), Some(FIRST_CONSENT));
    assert_eq!(
        backend.fetch_count(),
        0,
        "nothing is asked of the cloud before the consent"
    );

    laptop.accept_consent(cx_a).await;
    assert_eq!(laptop.decision(cx_a), Some(PendingDecision::JoinGroup));
    laptop.join(SyncedSettingsGroupTarget::New, cx_a).await;
    assert_eq!(laptop.status(cx_a), SyncStatus::Synced);
    let group_id = backend.hosts()[0].group_id.clone();
    assert_eq!(
        backend
            .document(&group_id)
            .map(|document| (document.version, document.doc)),
        Some((1, json!({ "theme": "One", "tab_size": 2 })))
    );

    let desktop_settings = r#"{
  "theme": "Two",
  "vim_mode": true,
  "proxy": "http://desktop",
  "settings_sync": { "enabled": true }
}"#;
    let desktop = TestDevice::new(&backend, "desktop", desktop_settings, cx_b).await;
    desktop.accept_consent(cx_b).await;
    assert_eq!(desktop.decision(cx_b), Some(PendingDecision::JoinGroup));
    let hosts = desktop
        .engine
        .update(cx_b, |engine, cx| engine.list_hosts(cx))
        .await
        .unwrap();
    assert_eq!(
        hosts
            .iter()
            .map(|host| host.label.as_str())
            .collect::<Vec<_>>(),
        ["laptop"]
    );
    desktop
        .join(
            SyncedSettingsGroupTarget::Existing {
                group_id: group_id.clone(),
            },
            cx_b,
        )
        .await;
    let Some(PendingDecision::FirstSync(preview)) = desktop.decision(cx_b) else {
        panic!("differing settings are combined only after a choice");
    };
    assert_eq!(
        desktop.settings().await,
        parse_document(desktop_settings).unwrap()
    );
    assert_eq!(
        backend.pushes().len(),
        1,
        "nothing is uploaded before the choice"
    );

    desktop.engine.update(cx_b, |engine, cx| {
        engine.choose_first_sync(preview, crate::FirstSyncChoice::Merge, cx)
    });
    desktop.settle(cx_b);
    assert_eq!(
        (
            desktop.settings().await,
            backend.document(&group_id).map(|document| document.doc)
        ),
        (
            json!({
                "theme": "One",
                "vim_mode": true,
                "proxy": "http://desktop",
                "settings_sync": { "enabled": true },
                "tab_size": 2,
            }),
            Some(json!({ "theme": "One", "tab_size": 2, "vim_mode": true })),
        )
    );
    let conflicts = desktop
        .engine
        .read_with(cx_b, |engine, _| engine.conflicts().to_vec());
    assert_eq!(
        conflicts,
        [SyncConflict {
            conflict: conflict("/theme", Some(json!("Two")), Some(json!("One"))),
            changed_by: Some(String::from("laptop")),
            version: 2,
        }]
    );

    let fetches = backend.fetch_count();
    laptop.remote_changed("another group", 9, cx_a);
    laptop.remote_changed(&group_id, 1, cx_a);
    laptop.settle(cx_a);
    assert_eq!(
        backend.fetch_count(),
        fetches,
        "other groups and known versions are ignored"
    );
    laptop.remote_changed(&group_id, 2, cx_a);
    laptop.settle(cx_a);
    assert_eq!(
        laptop.settings_text().await,
        r#"{
  // laptop
  "vim_mode": true,
  "theme": "One",
  "tab_size": 2,
  "proxy": "http://laptop",
  "settings_sync": { "enabled": true }
}"#
    );
    assert_eq!(
        backend.fetch_count(),
        fetches + 1,
        "the engine's own write of the settings file starts no further cycle"
    );

    desktop
        .engine
        .update(cx_b, |engine, cx| {
            engine.revert_conflict(conflicts[0].clone(), cx)
        })
        .await
        .unwrap();
    desktop.settle(cx_b);
    laptop.remote_changed(&group_id, 3, cx_a);
    laptop.settle(cx_a);
    assert_eq!(
        (
            laptop.settings().await["theme"].clone(),
            backend
                .document(&group_id)
                .map(|document| document.doc["theme"].clone()),
            desktop
                .engine
                .read_with(cx_b, |engine, _| engine.conflicts().len()),
        ),
        (json!("Two"), Some(json!("Two")), 0),
        "a reverted conflict is a local edit and syncs like one"
    );
}

#[gpui::test]
async fn test_racing_writes_are_merged_and_contention_stops(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One", "tab_size": 2 }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();

    backend.before_next_push({
        let group_id = group_id.clone();
        move |backend| {
            backend.write(
                &group_id,
                "other",
                json!({ "theme": "One", "tab_size": 2, "vim_mode": true }),
            );
        }
    });
    device.write_settings(
        r#"{ "theme": "Mine", "tab_size": 2, "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    assert_eq!(
        (
            backend
                .document(&group_id)
                .map(|document| (document.version, document.doc)),
            device.settings().await,
            device.status(cx),
        ),
        (
            Some((
                3,
                json!({ "theme": "Mine", "tab_size": 2, "vim_mode": true })
            )),
            json!({ "vim_mode": true, "theme": "Mine", "tab_size": 2, "settings_sync": { "enabled": true } }),
            SyncStatus::Synced,
        ),
        "the loser of a race merges with the winner's document and writes again"
    );

    fn keep_racing(backend: &FakeSettingsSyncBackend, group_id: String, rounds: u32) {
        if rounds == 0 {
            return;
        }
        backend.before_next_push(move |backend| {
            let mut document = backend.document(&group_id).unwrap();
            document.doc["tab_size"] = json!(document.version);
            backend.write(&group_id, "other", document.doc);
            keep_racing(backend, group_id, rounds - 1);
        });
    }
    keep_racing(&backend, group_id.clone(), MAX_PUSH_ATTEMPTS);
    device.write_settings(
        r#"{ "vim_mode": true, "theme": "Again", "tab_size": 2, "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            device.settings().await["tab_size"].clone()
        ),
        (SyncStatus::Stopped(StopReason::Contended), json!(2)),
        "a device that keeps losing the race stops and changes nothing"
    );

    device.engine.update(cx, |engine, _| engine.refresh());
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            backend
                .document(&group_id)
                .map(|document| document.doc["theme"].clone())
        ),
        (SyncStatus::Synced, Some(json!("Again")))
    );
}

#[gpui::test]
async fn test_settings_file_edit_during_a_cycle_is_not_overwritten(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    backend.write(
        &group_id,
        "other",
        json!({ "theme": "One", "vim_mode": true }),
    );

    backend.before_next_push({
        let fs = device.fs.clone();
        move |_| {
            let edited = r#"{ "theme": "One", "tab_size": 2, "preferred_line_length": 100, "settings_sync": { "enabled": true } }"#;
            fs.insert_file(paths::settings_file(), edited.as_bytes().to_vec())
                .now_or_never()
                .unwrap();
        }
    });
    device.write_settings(
        r#"{ "theme": "One", "tab_size": 2, "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    assert_eq!(
        (
            device.settings().await,
            backend.document(&group_id).map(|document| document.doc)
        ),
        (
            json!({
                "vim_mode": true,
                "theme": "One",
                "tab_size": 2,
                "preferred_line_length": 100,
                "settings_sync": { "enabled": true },
            }),
            Some(
                json!({ "theme": "One", "vim_mode": true, "tab_size": 2, "preferred_line_length": 100 })
            ),
        )
    );
    assert_eq!(
        device.backups().await,
        Vec::from([String::from(
            r#"{ "theme": "One", "tab_size": 2, "preferred_line_length": 100, "settings_sync": { "enabled": true } }"#
        )]),
        "what sync replaces is kept, and the write that was refused left no backup"
    );

    let pushes = backend.pushes().len();
    backend.after_next_fetch({
        let fs = device.fs.clone();
        move || {
            fs.insert_file(paths::settings_file(), b"{ \"theme\": \"Mine\" }".to_vec())
                .now_or_never()
                .unwrap();
        }
    });
    device.write_settings(
        r#"{ "theme": "Mine", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    assert_eq!(
        (device.status(cx), backend.pushes().len()),
        (SyncStatus::Off, pushes),
        "nothing is uploaded once the switch is off, also when a cycle is under way"
    );
}

#[gpui::test]
async fn test_lost_cloud_copy_or_group_asks_before_uploading_again(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let other = FakeSettingsSyncServer::new(backend.clone(), "other");
    let other_identity = crate::server::SettingsSyncServer::identity(other.as_ref()).unwrap();
    let group_id = backend.hosts()[0].group_id.clone();
    let join = |group: SyncedSettingsGroupTarget| {
        crate::server::SettingsSyncServer::join_group(
            other.as_ref(),
            &other_identity,
            other.group_id(),
            String::from("other"),
            group,
        )
    };
    join(SyncedSettingsGroupTarget::Existing {
        group_id: group_id.clone(),
    })
    .await
    .unwrap();

    crate::server::SettingsSyncServer::erase(other.as_ref(), &other_identity, Some(&group_id))
        .await
        .unwrap();
    let group_id = backend.hosts()[0].group_id.clone();
    backend.write(&group_id, "other", json!({ "theme": "Uploaded again" }));
    device.engine.update(cx, |engine, _| engine.refresh());
    device.settle(cx);
    assert_eq!(
        (
            device.decision(cx),
            device.settings().await["theme"].clone(),
            backend.pushes().len()
        ),
        (Some(CONSENT_AFTER_REMOVAL), json!("One"), 1),
        "after an erasure nothing is merged or uploaded without a new consent"
    );
    assert_eq!(
        device
            .engine
            .read_with(cx, |engine, _| engine.last_sync().cloned()),
        None,
        "and the device is not in sync with a group anymore"
    );
    device.accept_consent(cx).await;
    let Some(PendingDecision::FirstSync(preview)) = device.decision(cx) else {
        panic!("what another device uploaded since is compared like a first sync");
    };
    device.engine.update(cx, |engine, cx| {
        engine.choose_first_sync(preview, FirstSyncChoice::KeepLocal, cx)
    });
    device.settle(cx);
    assert_eq!(device.status(cx), SyncStatus::Synced);

    let other_group = join(SyncedSettingsGroupTarget::New).await.unwrap().group_id;
    backend.write(&other_group, "other", json!({ "theme": "Other" }));
    device
        .join(
            SyncedSettingsGroupTarget::Existing {
                group_id: other_group.clone(),
            },
            cx,
        )
        .await;
    assert!(
        matches!(device.decision(cx), Some(PendingDecision::FirstSync(_))),
        "a move of a synced device combines the settings like a first sync"
    );
    assert_eq!(
        (
            device.settings().await["theme"].clone(),
            backend.document(&group_id)
        ),
        (json!("One"), None),
        "the group that lost its last device is gone"
    );

    crate::server::SettingsSyncServer::erase(other.as_ref(), &other_identity, Some(&other_group))
        .await
        .unwrap();
    device.engine.update(cx, |engine, _| engine.refresh());
    device.settle(cx);
    assert_eq!(
        (device.decision(cx), backend.pushes().len()),
        (Some(CONSENT_AFTER_REMOVAL), 2),
        "a device that waits for its first sync does not fill an erased group either"
    );
    device.accept_consent(cx).await;

    crate::server::SettingsSyncServer::remove_host(other.as_ref(), &other_identity, "device")
        .await
        .unwrap();
    device.engine.update(cx, |engine, _| engine.refresh());
    device.settle(cx);
    assert_eq!(device.decision(cx), Some(CONSENT_AFTER_REMOVAL));
}

#[gpui::test]
async fn test_settings_file_that_takes_the_place_of_a_deleted_one_asks_again(
    cx: &mut TestAppContext,
) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One", "tab_size": 2 }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    let pushes = backend.pushes().len();

    device
        .fs
        .remove_file(paths::settings_file(), RemoveOptions::default())
        .await
        .unwrap();
    cx.run_until_parked();
    device.write_settings(r#"{ "settings_sync": { "enabled": true } }"#, cx);
    device.settle(cx);
    assert_eq!(
        (
            device.decision(cx),
            backend.pushes().len(),
            backend.document(&group_id).map(|document| document.doc)
        ),
        (
            Some(FIRST_CONSENT),
            pushes,
            Some(json!({ "theme": "One", "tab_size": 2 }))
        ),
        "a file that replaced a deleted one before a cycle saw the deletion is no edit"
    );

    let second = TestDevice::synced(&backend, r#"{ "theme": "Two" }"#, cx).await;
    let text = second.settings_text().await;
    second
        .fs
        .remove_file(paths::settings_file(), RemoveOptions::default())
        .await
        .unwrap();
    cx.run_until_parked();
    second.write_settings(&text, cx);
    second.settle(cx);
    assert_eq!(
        second.decision(cx),
        Some(FIRST_CONSENT),
        "the same text written back is a file that took the place of a deleted one too"
    );
}

#[gpui::test]
async fn test_what_the_cloud_strips_is_nothing_to_sync_again(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(
        &backend,
        r#"{ "theme": "One", "listed": [1, 2], "servers": { "a": { "command": "run", "args": [1] } } }"#,
        cx,
    )
    .await;
    let group_id = backend.hosts()[0].group_id.clone();
    let excluded = r#"{
        "theme": "One",
        "listed": [1, 2],
        "servers": { "a": { "command": "run", "args": [1] } },
        "settings_sync": { "enabled": true, "exclude": ["/listed/0", "/servers/*/args"] }
    }"#;
    device.write_settings(excluded, cx);
    device.settle(cx);
    let pushes = backend.pushes().len();
    device.engine.update(cx, |engine, _| engine.refresh());
    device.settle(cx);
    assert_eq!(
        (
            backend.pushes().len(),
            device.settings_text().await,
            backend.document(&group_id).map(|document| document.doc)
        ),
        (
            pushes,
            excluded.to_string(),
            Some(json!({
                "theme": "One",
                "servers": { "a": { "command": "run" } },
                "settings_sync": { "exclude": ["/listed/0", "/servers/*/args"] },
            }))
        ),
        "below settings that this Zed does not know, a pointer keeps on the device what the \
         cloud strips, and that strip is no change that comes back"
    );
}

#[gpui::test]
async fn test_move_around_an_erasure_asks_before_uploading(cx: &mut TestAppContext) {
    for is_chosen_after_the_erasure in [false, true] {
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
        let group_id = backend.hosts()[0].group_id.clone();
        let other = FakeSettingsSyncServer::new(backend.clone(), "other");
        let other_identity = crate::server::SettingsSyncServer::identity(other.as_ref()).unwrap();
        crate::server::SettingsSyncServer::join_group(
            other.as_ref(),
            &other_identity,
            None,
            String::from("other"),
            SyncedSettingsGroupTarget::Existing {
                group_id: group_id.clone(),
            },
        )
        .await
        .unwrap();
        crate::server::SettingsSyncServer::erase(other.as_ref(), &other_identity, Some(&group_id))
            .await
            .unwrap();
        let pushes = backend.pushes().len();
        let from_group_id = if is_chosen_after_the_erasure {
            backend
                .hosts()
                .into_iter()
                .find(|host| host.system_id != "other")
                .map(|host| host.group_id)
        } else {
            Some(group_id)
        };

        let moved = device.engine.update(cx, |engine, cx| {
            engine.join_group(
                from_group_id,
                SyncedSettingsGroupTarget::New,
                String::from("device"),
                cx,
            )
        });
        device.settle(cx);
        let expected_move = if is_chosen_after_the_erasure {
            Ok(())
        } else {
            Err(ServerError::GroupChanged.to_string())
        };
        assert_eq!(
            (
                moved.await.map_err(|error| error.to_string()),
                device.decision(cx),
                backend.pushes().len()
            ),
            (expected_move, Some(CONSENT_AFTER_REMOVAL), pushes),
            "a move that was chosen in the erased group is refused, one chosen in the group \
             that replaced it is made; neither uploads without a new consent \
             (chosen after the erasure: {is_chosen_after_the_erasure})"
        );
    }

    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    backend.lose_next_push_answer();
    device.write_settings(
        r#"{ "theme": "Two", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    let group_id = backend.hosts()[0].group_id.clone();
    let other = FakeSettingsSyncServer::new(backend.clone(), "other");
    let other_identity = crate::server::SettingsSyncServer::identity(other.as_ref()).unwrap();
    crate::server::SettingsSyncServer::join_group(
        other.as_ref(),
        &other_identity,
        None,
        String::from("other"),
        SyncedSettingsGroupTarget::Existing {
            group_id: group_id.clone(),
        },
    )
    .await
    .unwrap();
    crate::server::SettingsSyncServer::erase(other.as_ref(), &other_identity, Some(&group_id))
        .await
        .unwrap();
    let new_group_id = backend.hosts()[0].group_id.clone();
    backend.write(&new_group_id, "other", json!({ "theme": "Three" }));
    let restored = device
        .engine
        .update(cx, |engine, cx| {
            engine.restore_revision(new_group_id.clone(), 1, cx)
        })
        .await
        .map_err(|error| error.to_string());
    assert_eq!(
        (restored, device.settings().await["theme"].clone()),
        (Ok(()), json!("Three")),
        "a restore in the group that replaced the erased one does not compare with the base of \
         the erased group"
    );
}

#[gpui::test]
async fn test_group_erased_under_a_first_sync_question_is_not_filled_again(
    cx: &mut TestAppContext,
) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    let other = FakeSettingsSyncServer::new(backend.clone(), "other");
    let other_identity = crate::server::SettingsSyncServer::identity(other.as_ref()).unwrap();
    crate::server::SettingsSyncServer::join_group(
        other.as_ref(),
        &other_identity,
        None,
        String::from("other"),
        SyncedSettingsGroupTarget::Existing {
            group_id: group_id.clone(),
        },
    )
    .await
    .unwrap();

    device.write_settings(r#"{ "theme": "Two" }"#, cx);
    device.settle(cx);
    device.write_settings(
        r#"{ "theme": "Two", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    device.accept_consent(cx).await;
    assert!(
        matches!(device.decision(cx), Some(PendingDecision::FirstSync(_))),
        "the device is in its group still, and asks how to combine the settings"
    );

    crate::server::SettingsSyncServer::erase(other.as_ref(), &other_identity, Some(&group_id))
        .await
        .unwrap();
    device.engine.update(cx, |engine, _| engine.refresh());
    device.settle(cx);
    assert_eq!(
        (device.decision(cx), backend.pushes().len()),
        (Some(CONSENT_AFTER_REMOVAL), 1),
        "the empty group that replaced the erased one takes no upload without a new consent"
    );
}

#[gpui::test]
async fn test_cloud_copy_that_this_zed_does_not_take_stops_sync(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    let text = device.settings_text().await;
    let pushes = backend.pushes().len();

    backend.write(&group_id, "other", json!({ "theme": "Two", "terminal": 5 }));
    device.engine.update(cx, |engine, _| engine.refresh());
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            device.settings_text().await,
            backend.pushes().len()
        ),
        (
            SyncStatus::Stopped(StopReason::CloudCopy(
                format!(
                    "the synced settings of this group hold a value that this Zed reports an \
                     error for (invalid type: integer `5`, expected a map){WAYS_OUT}"
                )
                .into()
            )),
            text,
            pushes
        ),
        "the settings file is neither written nor uploaded, and the stop does not name it \
         as the place to fix"
    );

    device
        .engine
        .update(cx, |engine, cx| {
            engine.restore_revision(group_id.clone(), 1, cx)
        })
        .await
        .unwrap();
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            backend.document(&group_id).map(|document| document.doc)
        ),
        (SyncStatus::Synced, Some(json!({ "theme": "One" }))),
        "a restore on a stopped device gives the group that version, without the value that \
         stopped it"
    );
}

#[gpui::test]
async fn test_consent_is_for_the_group_that_the_device_is_in(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    let other = FakeSettingsSyncServer::new(backend.clone(), "other");
    let other_identity = crate::server::SettingsSyncServer::identity(other.as_ref()).unwrap();
    crate::server::SettingsSyncServer::join_group(
        other.as_ref(),
        &other_identity,
        None,
        String::from("other"),
        SyncedSettingsGroupTarget::Existing {
            group_id: group_id.clone(),
        },
    )
    .await
    .unwrap();
    let pushes = backend.pushes().len();

    let switched_on = r#"{ "theme": "One", "settings_sync": { "enabled": true } }"#;
    device.write_settings(r#"{ "theme": "One" }"#, cx);
    device.settle(cx);
    device.write_settings(switched_on, cx);
    device.settle(cx);
    assert_eq!(device.decision(cx), Some(FIRST_CONSENT));

    // Another Zed is in a cycle on this settings file: the consent is not recorded, and is
    // asked for again.
    let lock = device.lock_as_another_zed().await;
    let accepted = device
        .engine
        .update(cx, |engine, cx| engine.accept_consent(cx));
    cx.executor().advance_clock(SYNC_LOCK_TIMEOUT);
    cx.run_until_parked();
    assert_eq!(
        (
            accepted.await.map_err(|error| error.to_string()),
            load_state(device.fs.as_ref(), &device.state_dir)
                .await
                .unwrap()
                .consented,
        ),
        (
            Err(String::from("another Zed is syncing this settings file")),
            false
        )
    );
    drop(lock);
    cx.executor()
        .advance_clock(SYNC_LOCK_TIMEOUT + RETRY_INITIAL_DELAY);
    device.settle(cx);
    assert_eq!(device.decision(cx), Some(FIRST_CONSENT));

    // The consent is given, and no sync reads the group before it is erased: the cycle
    // after the consent finds a settings file that it cannot read.
    device
        .fs
        .insert_file(paths::settings_file(), b"{".to_vec())
        .await;
    device.accept_consent(cx).await;
    crate::server::SettingsSyncServer::erase(other.as_ref(), &other_identity, Some(&group_id))
        .await
        .unwrap();
    device.write_settings(switched_on, cx);
    device.settle(cx);
    assert_eq!(
        (device.decision(cx), backend.pushes().len()),
        (Some(CONSENT_AFTER_REMOVAL), pushes),
        "the empty group that replaced the erased one takes no upload without a new consent"
    );

    let asked = TestDevice::new(&backend, "asked", switched_on, cx).await;
    backend.fail_next_requests(["the cloud is down"]);
    let accepted = asked
        .engine
        .update(cx, |engine, cx| engine.accept_consent(cx))
        .await;
    asked.settle(cx);
    assert_eq!(
        (
            accepted.map_err(|error| error.to_string()),
            load_state(asked.fs.as_ref(), &asked.state_dir)
                .await
                .unwrap()
                .consented,
            asked.decision(cx),
        ),
        (
            Err(String::from("the cloud is down")),
            false,
            Some(FIRST_CONSENT)
        ),
        "a consent whose group cannot be read is not recorded, and is asked again"
    );

    let never_asked = TestDevice::new(&backend, "another", r#"{ "theme": "One" }"#, cx).await;
    let accepted = never_asked
        .engine
        .update(cx, |engine, cx| engine.accept_consent(cx))
        .await;
    assert_eq!(
        (
            accepted.map_err(|error| error.to_string()),
            load_state(never_asked.fs.as_ref(), &never_asked.state_dir)
                .await
                .unwrap()
        ),
        (
            Err(String::from("settings sync does not wait for a consent")),
            SyncState::default()
        ),
        "a consent that nobody was asked for is not recorded"
    );
}

#[gpui::test]
async fn test_cycle_holds_the_lock_of_its_settings_file_until_it_ends(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let lock_file = device.state_dir.join(LOCK_FILE);

    let upload = backend.hold_next_push();
    device.write_settings(
        r#"{ "theme": "Two", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    let is_locked_during_the_upload = device
        .fs
        .try_lock_file(&lock_file, FileLockKind::Exclusive)
        .await
        .unwrap()
        .is_none();
    drop(upload);
    device.settle(cx);
    let is_free_after_the_cycle = device
        .fs
        .try_lock_file(&lock_file, FileLockKind::Exclusive)
        .await
        .unwrap()
        .is_some();
    assert_eq!(
        (
            is_locked_during_the_upload,
            is_free_after_the_cycle,
            device.status(cx)
        ),
        (true, true, SyncStatus::Synced),
        "one cycle at a time on a settings file: what another Zed on the file reads and \
         writes for its sync waits for the end of this cycle"
    );
}

#[gpui::test]
async fn test_upload_is_not_sent_once_another_account_signed_in(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let pushes = backend.pushes().len();

    backend.after_next_fetch({
        let server = device.server.clone();
        move || server.sign_in_as_account(2)
    });
    device.write_settings(
        r#"{ "theme": "Two", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    assert_eq!(
        backend.pushes().len(),
        pushes,
        "what was merged for one account is not uploaded after another one signed in"
    );
}

#[gpui::test]
async fn test_what_stops_sync_and_what_it_retries(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    let enabled =
        |settings: &str| format!(r#"{{ {settings}, "settings_sync": {{ "enabled": true }} }}"#);
    let pushes = backend.pushes().len();
    let state = load_state(device.fs.as_ref(), &device.state_dir)
        .await
        .unwrap();

    let invalid_texts = [
        r#"{ "theme": "Two", "settings_sync": { "enabled": true, "exclude": "/theme" } }"#
            .to_string(),
        r#"{ "theme": "Two", "settings_sync": { "enabled": true }"#.to_string(),
        enabled(r#""theme": "Two", "auto_install_extensions": { "html": "yes" }"#),
        enabled(r#""theme": "Two", "assistant": { "enabled": true }"#),
    ];
    let expected = [
        |status: SyncStatus| matches!(status, SyncStatus::Stopped(StopReason::InvalidSettings(_))),
        |status: SyncStatus| {
            matches!(
                status,
                SyncStatus::Stopped(StopReason::UnreadableSettings(_))
            )
        },
        |status: SyncStatus| {
            matches!(
                status,
                SyncStatus::Stopped(StopReason::UnreadableSettings(_))
            )
        },
        |status: SyncStatus| status == SyncStatus::Stopped(StopReason::MigrationRequired),
    ];
    for (text, is_expected) in invalid_texts.iter().zip(expected) {
        device.write_settings(text, cx);
        device.settle(cx);
        assert_eq!(
            (
                is_expected(device.status(cx)),
                backend.pushes().len(),
                device.settings_text().await,
                load_state(device.fs.as_ref(), &device.state_dir)
                    .await
                    .unwrap()
            ),
            (true, pushes, text.clone(), state.clone()),
            "a settings file that cannot be synced is not uploaded, not touched, and stays in sync"
        );
    }

    backend.fail_next_requests(["the cloud is down"]);
    device.write_settings(&enabled(r#""theme": "Two""#), cx);
    device.settle(cx);
    assert_eq!(
        (device.status(cx), backend.pushes().len()),
        (SyncStatus::Failed("the cloud is down".into()), pushes)
    );
    cx.executor().advance_clock(RETRY_INITIAL_DELAY);
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            backend.document(&group_id).map(|document| document.doc)
        ),
        (SyncStatus::Synced, Some(json!({ "theme": "Two" })))
    );

    backend.write(&group_id, "other", json!({ "theme": "Newer" }));
    backend.set_schema_epoch(&group_id, DocumentSpec::user_settings().schema_epoch + 1);
    let pushes = backend.pushes().len();
    device.remote_changed(&group_id, 3, cx);
    device.settle(cx);
    device.write_settings(&enabled(r#""theme": "Newer", "vim_mode": true"#), cx);
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            device.settings().await["theme"].clone(),
            backend.pushes().len()
        ),
        (SyncStatus::Observing, json!("Newer"), pushes),
        "the settings of a newer Zed are taken, and nothing is uploaded"
    );
    assert_eq!(
        load_state(device.fs.as_ref(), &device.state_dir)
            .await
            .unwrap()
            .base
            .map(|base| base.doc),
        Some(json!({ "theme": "Newer" })),
        "the base knows what was taken, and not what was edited here meanwhile"
    );
    backend.set_schema_epoch(&group_id, DocumentSpec::user_settings().schema_epoch);
    cx.executor().advance_clock(RECONCILE_INTERVAL);
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            backend.document(&group_id).map(|document| document.doc)
        ),
        (
            SyncStatus::Synced,
            Some(json!({ "theme": "Newer", "vim_mode": true }))
        ),
        "what was edited meanwhile is uploaded by the first sync at the group's epoch"
    );

    let state = load_state(device.fs.as_ref(), &device.state_dir)
        .await
        .unwrap();
    let newer_zed_was_here = SyncState {
        schema_epoch: state.schema_epoch + 1,
        ..state.clone()
    };
    device.store_state(&newer_zed_was_here);
    let pushes = backend.pushes().len();
    device.write_settings(&enabled(r#""theme": "Migrated""#), cx);
    device.settle(cx);
    assert_eq!(
        (device.status(cx), backend.pushes().len()),
        (SyncStatus::Stopped(StopReason::UpdateRequired), pushes),
        "what a newer Zed did to the shared settings file is not uploaded as an edit"
    );
    device.store_state(&state);
    device.write_settings(&enabled(r#""theme": "Newer""#), cx);
    device.settle(cx);
    assert_eq!(device.status(cx), SyncStatus::Synced);

    let pushes = backend.pushes().len();
    let state = load_state(device.fs.as_ref(), &device.state_dir)
        .await
        .unwrap();
    let mut ahead = state.clone();
    if let Some(base) = &mut ahead.base {
        base.version += 1;
    }
    device.store_state(&ahead);
    device.write_settings(&enabled(r#""theme": "Local""#), cx);
    device.settle(cx);
    let restored = device
        .engine
        .update(cx, |engine, cx| {
            engine.restore_revision(group_id.clone(), 1, cx)
        })
        .await
        .map_err(|error| error.to_string());
    assert_eq!(
        (
            device.status(cx),
            restored,
            device.settings().await["theme"].clone(),
            backend.pushes().len()
        ),
        (
            SyncStatus::Failed(
                "the cloud answered with an older version of the synced settings".into()
            ),
            Err(String::from(
                "the cloud answered with an older version of the synced settings"
            )),
            json!("Local"),
            pushes
        ),
        "an answer that is older than what this device merged before is not merged or restored"
    );
    device.store_state(&state);

    let too_large = enabled(&format!(r#""theme": "{}""#, "x".repeat(1 << 20)));
    device.write_settings(&too_large, cx);
    device.settle(cx);
    assert_eq!(
        (device.status(cx), backend.pushes().len()),
        (SyncStatus::Stopped(StopReason::TooLarge), pushes)
    );
    device.write_settings(&enabled(r#""theme": "Local""#), cx);
    device.settle(cx);
    assert_eq!(device.status(cx), SyncStatus::Synced);

    backend.set_unavailable(true);
    device.engine.update(cx, |engine, _| engine.refresh());
    device.settle(cx);
    assert_eq!(device.status(cx), SyncStatus::Unavailable);
    backend.set_unavailable(false);

    device.server.sign_out();
    device.engine.update(cx, |engine, _| engine.refresh());
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            device
                .engine
                .read_with(cx, |engine, _| engine.last_sync().cloned())
        ),
        (SyncStatus::SignedOut, None),
        "a device that does not sync is not in sync with a version"
    );

    device.write_settings(r#"{ "theme": "Off" }"#, cx);
    device.settle(cx);
    assert_eq!(device.status(cx), SyncStatus::Off);
}

#[gpui::test]
async fn test_turning_sync_on_again_asks_and_compares_like_a_first_sync(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One", "tab_size": 2 }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    let schema_epoch = DocumentSpec::user_settings().schema_epoch;
    let no_sync = SyncState {
        account_id: Some(1),
        schema_epoch,
        ..SyncState::default()
    };

    device.write_settings(r#"{ "theme": "One", "tab_size": 2 }"#, cx);
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            load_state(device.fs.as_ref(), &device.state_dir)
                .await
                .unwrap()
        ),
        (SyncStatus::Off, no_sync.clone())
    );
    backend.write(
        &group_id,
        "other",
        json!({ "theme": "Remote", "tab_size": 2 }),
    );

    device.write_settings(
        r#"{ "theme": "One", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    assert_eq!(device.decision(cx), Some(FIRST_CONSENT));
    device.accept_consent(cx).await;
    let Some(PendingDecision::FirstSync(preview)) = device.decision(cx) else {
        panic!("what changed while sync was off is not taken for an edit");
    };
    assert_eq!(backend.pushes().len(), 1);

    device.engine.update(cx, |engine, cx| {
        engine.choose_first_sync(preview, FirstSyncChoice::KeepCloud, cx)
    });
    device.settle(cx);
    assert_eq!(
        (device.status(cx), device.settings().await),
        (
            SyncStatus::Synced,
            json!({ "theme": "Remote", "settings_sync": { "enabled": true }, "tab_size": 2 }),
        )
    );

    device
        .fs
        .remove_file(paths::settings_file(), fs::RemoveOptions::default())
        .await
        .unwrap();
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            backend.pushes().len(),
            load_state(device.fs.as_ref(), &device.state_dir)
                .await
                .unwrap()
        ),
        (SyncStatus::Off, 1, no_sync),
        "a deleted settings file ends the sync of this device, which the settings store does \
         not hear of"
    );

    device.write_settings(r#"{ "settings_sync": { "enabled": true } }"#, cx);
    device.settle(cx);
    assert_eq!(
        (
            device.decision(cx),
            backend.pushes().len(),
            backend.document(&group_id).map(|document| document.doc)
        ),
        (
            Some(FIRST_CONSENT),
            1,
            Some(json!({ "theme": "Remote", "tab_size": 2 }))
        ),
        "a file that takes its place asks again, and is no edit that removes every setting"
    );

    device
        .fs
        .insert_file(paths::settings_file(), Vec::new())
        .await;
    device.settle(cx);
    assert_eq!(
        (device.status(cx), backend.pushes().len()),
        (SyncStatus::Off, 1),
        "neither is an emptied one, which the settings store has not read yet"
    );
}

#[gpui::test]
async fn test_without_the_feature_flag_only_the_switch_is_read(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let synced = load_state(device.fs.as_ref(), &device.state_dir)
        .await
        .unwrap();
    let fetch_count = backend.fetch_count();

    device.write_settings(
        r#"{
            "theme": "Two",
            "feature_flags": { "settings-sync": "off" },
            "settings_sync": { "enabled": true }
        }"#,
        cx,
    );
    device.settle(cx);
    let status_with_the_switch_on = device.status(cx);
    device.write_settings(
        r#"{
            "theme": "Two",
            "theme": "Two",
            "feature_flags": { "settings-sync": "off" },
            "settings_sync": { "enabled": true }
        }"#,
        cx,
    );
    device.settle(cx);
    assert_eq!(
        (
            [status_with_the_switch_on, device.status(cx)],
            backend.fetch_count(),
            load_state(device.fs.as_ref(), &device.state_dir)
                .await
                .unwrap(),
        ),
        (
            [SyncStatus::Unavailable, SyncStatus::Unavailable],
            fetch_count,
            synced
        ),
        "nothing is requested, no mistake is reported, and the device stays ready to sync"
    );

    backend.set_unavailable(true);
    device
        .engine
        .update(cx, |engine, cx| {
            engine.erase_cloud_data(EraseScope::Account, cx)
        })
        .await
        .unwrap();
    backend.set_unavailable(false);
    device.settle(cx);
    assert_eq!(
        (
            backend.hosts(),
            device.settings().await["settings_sync"]["enabled"].clone()
        ),
        (Vec::new(), json!(false)),
        "the status that it shows offers the erasure, which the cloud carries out without the \
         feature"
    );

    device.write_settings(
        r#"{ "theme": "Two", "feature_flags": { "settings-sync": "off" } }"#,
        cx,
    );
    device.settle(cx);
    device.write_settings(
        r#"{ "theme": "Two", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    assert_eq!(
        (device.decision(cx), backend.fetch_count()),
        (Some(FIRST_CONSENT), fetch_count),
        "the switch that went off ended the sync of this device"
    );
}

#[gpui::test]
async fn test_settings_that_zed_rejects_are_not_synced(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    backend.write(&group_id, "other", json!({ "theme": "Theirs" }));

    let pushes = backend.pushes().len();
    let rejected =
        r#"{ "theme": "Mine", "vim_mode": "yes", "settings_sync": { "enabled": true } }"#;
    device.write_settings(rejected, cx);
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            device.settings_text().await,
            backend.pushes().len()
        ),
        (
            SyncStatus::Stopped(StopReason::UnreadableSettings(
                "invalid type: string \"yes\", expected a boolean".into()
            )),
            rejected.to_string(),
            pushes
        ),
        "a value that Zed reports an error for never reaches the other devices"
    );
}

#[gpui::test]
async fn test_restore_a_revision_and_erase_the_cloud_copy(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(
        &backend,
        r#"{ "theme": "One", "proxy": "http://mine" }"#,
        cx,
    )
    .await;
    let group_id = backend.hosts()[0].group_id.clone();
    let edited =
        r#"{ "theme": "Two", "proxy": "http://mine", "settings_sync": { "enabled": true } }"#;
    device.write_settings(edited, cx);
    device.settle(cx);
    assert_eq!(
        load_state(device.fs.as_ref(), &device.state_dir)
            .await
            .unwrap()
            .attempt,
        None,
        "a cycle that ended leaves no upload to look for"
    );

    let history = device
        .engine
        .update(cx, |engine, cx| engine.list_history(cx))
        .await
        .unwrap();
    assert_eq!(
        (
            history.group_id.as_ref(),
            history
                .revisions
                .iter()
                .map(|revision| revision.version)
                .collect::<Vec<_>>()
        ),
        (Some(&group_id), Vec::from([2, 1]))
    );
    device
        .engine
        .update(cx, |engine, cx| {
            engine.restore_revision(group_id.clone(), 1, cx)
        })
        .await
        .unwrap();
    device.settle(cx);
    assert_eq!(
        (
            device.settings().await,
            backend
                .document(&group_id)
                .map(|document| (document.version, document.doc)),
            device.backups().await,
        ),
        (
            json!({ "theme": "One", "proxy": "http://mine", "settings_sync": { "enabled": true } }),
            Some((3, json!({ "theme": "One" }))),
            Vec::from([edited.to_string()]),
        )
    );

    backend.write(&group_id, "other", json!({ "theme": "Four" }));
    let state = load_state(device.fs.as_ref(), &device.state_dir)
        .await
        .unwrap();
    let newest_backup = device.state_dir.join("backups").join("settings.0.json");
    device
        .fs
        .remove_file(&newest_backup, RemoveOptions::default())
        .await
        .unwrap();
    device.fs.create_dir(&newest_backup).await.unwrap();
    let restored = device
        .engine
        .update(cx, |engine, cx| {
            engine.restore_revision(group_id.clone(), 1, cx)
        })
        .await
        .map_err(|error| error.to_string());
    assert_eq!(
        (
            restored,
            load_state(device.fs.as_ref(), &device.state_dir)
                .await
                .unwrap()
        ),
        (
            Err(String::from(
                "keeping the settings file that a write would replace"
            )),
            state
        ),
        "a restore that did not write the settings file keeps the base"
    );
    device
        .fs
        .remove_dir(&newest_backup, RemoveOptions::default())
        .await
        .unwrap();
    device.settle(cx);
    backend.write(&group_id, "other", json!({ "theme": "Five" }));
    device
        .engine
        .update(cx, |engine, cx| {
            engine.restore_revision(group_id.clone(), 1, cx)
        })
        .await
        .unwrap();
    device.settle(cx);
    assert_eq!(
        (
            device.settings().await["theme"].clone(),
            backend
                .document(&group_id)
                .map(|document| (document.version, document.doc)),
        ),
        (json!("One"), Some((6, json!({ "theme": "One" })))),
        "a restore also replaces a newer version that this device has not synced yet"
    );

    let restored_from_another_group = device
        .engine
        .update(cx, |engine, cx| {
            engine.restore_revision(String::from("left-meanwhile"), 2, cx)
        })
        .await;
    let another_group = backend.write_as_new_host("other", json!({ "theme": "Other" }));
    let erased_another_group = device
        .engine
        .update(cx, |engine, cx| {
            engine.erase_cloud_data(EraseScope::Group(another_group), cx)
        })
        .await;
    assert_eq!(
        (
            restored_from_another_group.map_err(|error| error.to_string()),
            erased_another_group.map_err(|error| error.to_string()),
            backend.document(&group_id).map(|document| document.version),
            device.settings().await,
        ),
        (
            Err(String::from(
                "this device moved to another sync group, open the history again"
            )),
            Err(String::from(
                "this device is not in that sync group anymore"
            )),
            Some(6),
            json!({ "theme": "One", "proxy": "http://mine", "settings_sync": { "enabled": true } }),
        ),
        "only the group that the list or the question named is restored from or erased"
    );
    device
        .engine
        .update(cx, |engine, cx| {
            engine.erase_cloud_data(EraseScope::Group(group_id.clone()), cx)
        })
        .await
        .unwrap();
    device.settle(cx);
    assert_eq!(
        (
            backend.document(&group_id),
            device.settings().await["settings_sync"]["enabled"].clone(),
            device.status(cx),
            load_state(device.fs.as_ref(), &device.state_dir)
                .await
                .unwrap(),
        ),
        (
            None,
            json!(false),
            SyncStatus::Off,
            SyncState {
                account_id: Some(1),
                schema_epoch: DocumentSpec::user_settings().schema_epoch,
                ..SyncState::default()
            }
        )
    );

    backend.write(
        &backend.hosts()[0].group_id,
        "other",
        json!({ "theme": "Three" }),
    );
    let group_id = backend.hosts()[0].group_id.clone();
    device
        .engine
        .update(cx, |engine, cx| {
            engine.restore_revision(group_id.clone(), 1, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        device.settings().await["theme"],
        json!("Three"),
        "the history can be restored from while sync is off"
    );

    let backups = device.backups().await;
    device
        .fs
        .remove_file(paths::settings_file(), RemoveOptions::default())
        .await
        .unwrap();
    device
        .engine
        .update(cx, |engine, cx| engine.restore_revision(group_id, 1, cx))
        .await
        .unwrap();
    assert_eq!(
        (
            device.settings().await["theme"].clone(),
            device.backups().await
        ),
        (json!("Three"), backups),
        "also into a settings file that does not exist, of which there is nothing to keep"
    );
}

#[gpui::test]
async fn test_own_upload_is_not_a_conflict_when_its_cycle_did_not_finish(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    let enabled =
        |settings: &str| format!(r#"{{ {settings}, "settings_sync": {{ "enabled": true }} }}"#);
    let synced_theme = |cx: &mut TestAppContext| {
        let conflicts = device
            .engine
            .read_with(cx, |engine, _| engine.conflicts().len());
        let cloud_theme = backend
            .document(&group_id)
            .map(|document| document.doc["theme"].clone());
        (cloud_theme, conflicts)
    };

    backend.lose_next_push_answer();
    device.write_settings(&enabled(r#""theme": "Two""#), cx);
    device.settle(cx);
    assert_eq!(
        (device.status(cx), synced_theme(cx)),
        (
            SyncStatus::Failed("the connection was lost".into()),
            (Some(json!("Two")), 0)
        )
    );
    device.write_settings(&enabled(r#""theme": "Three""#), cx);
    cx.executor().advance_clock(RETRY_INITIAL_DELAY);
    device.settle(cx);
    assert_eq!(
        (device.settings().await["theme"].clone(), synced_theme(cx)),
        (json!("Three"), (Some(json!("Three")), 0)),
        "the newer value wins over the value that this device uploaded without an answer"
    );

    // Another device adds a setting, and this device's settings are saved again, with the
    // edit taken back, while its cycle uploads the edit and before it writes the addition.
    backend.write(
        &group_id,
        "other",
        json!({ "theme": "Three", "vim_mode": true }),
    );
    backend.before_next_push({
        let (fs, taken_back) = (device.fs.clone(), enabled(r#""theme": "Three""#));
        move |_| {
            fs.insert_file(paths::settings_file(), taken_back.into_bytes())
                .now_or_never()
                .unwrap();
        }
    });
    device.write_settings(&enabled(r#""theme": "Four""#), cx);
    device.settle(cx);
    assert_eq!(
        (device.settings().await, synced_theme(cx)),
        (
            json!({ "vim_mode": true, "theme": "Three", "settings_sync": { "enabled": true } }),
            (Some(json!("Three")), 0)
        ),
        "the edit that was taken back during the cycle stays taken back"
    );

    // The other device excludes a setting; this device excludes another one in the same
    // cycle whose answer is lost.
    let excluding = |list: Value| json!({ "theme": "Three", "vim_mode": true, "settings_sync": { "exclude": list } });
    backend.write(&group_id, "other", excluding(json!(["/ui_font_size"])));
    backend.lose_next_push_answer();
    device.write_settings(
        r#"{ "vim_mode": true, "theme": "Three", "settings_sync": { "enabled": true, "exclude": ["/tab_size"] } }"#,
        cx,
    );
    device.settle(cx);
    cx.executor().advance_clock(RETRY_INITIAL_DELAY);
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            backend.document(&group_id).map(|document| document.doc)
        ),
        (
            SyncStatus::Synced,
            Some(excluding(json!(["/tab_size", "/ui_font_size"])))
        ),
        "the other device's exclusion survives the upload that this device did not see end"
    );

    // This device deletes a setting, and the deletion is taken back while the cycle uploads
    // it. A deletion leaves no provenance in the cloud.
    let with_vim_mode = device.settings_text().await;
    let mut doc = excluding(json!(["/tab_size", "/ui_font_size"]));
    doc["font_size"] = json!(12);
    backend.write(&group_id, "other", doc);
    backend.before_next_push({
        let (fs, taken_back) = (device.fs.clone(), with_vim_mode.clone());
        move |_| {
            fs.insert_file(paths::settings_file(), taken_back.into_bytes())
                .now_or_never()
                .unwrap();
        }
    });
    device.write_settings(&with_vim_mode.replace(r#""vim_mode": true, "#, ""), cx);
    device.settle(cx);
    let cloud = backend.document(&group_id).map(|document| document.doc);
    assert_eq!(
        (
            device.settings().await["vim_mode"].clone(),
            cloud.map(|cloud| (cloud["vim_mode"].clone(), cloud["font_size"].clone())),
        ),
        (json!(true), Some((json!(true), json!(12)))),
        "the deletion that was taken back during the cycle stays taken back"
    );

    // Another Zed that syncs under this system id, as a second settings file of this machine
    // does, writes the version that this device's upload would have made.
    let mut theirs = backend.document(&group_id).unwrap().doc;
    theirs["preferred_line_length"] = json!(90);
    backend.before_next_push({
        let group_id = group_id.clone();
        move |backend| {
            backend.write(&group_id, "device", theirs);
        }
    });
    let edited = device
        .settings_text()
        .await
        .replace(r#""theme": "Three""#, r#""theme": "Five""#);
    device.write_settings(&edited, cx);
    device.settle(cx);
    let cloud = backend.document(&group_id).map(|document| document.doc);
    assert_eq!(
        (
            device.settings().await["theme"].clone(),
            cloud.map(|cloud| (
                cloud["theme"].clone(),
                cloud["preferred_line_length"].clone()
            )),
            synced_theme(cx).1,
        ),
        (json!("Five"), Some((json!("Five"), json!(90))), 0),
        "a version that another Zed wrote is not taken for the upload of this one"
    );

    // The answer is lost, another device writes on top of the upload, and this device
    // edits the uploaded setting again before it syncs.
    backend.lose_next_push_answer();
    let edited = device
        .settings_text()
        .await
        .replace(r#""theme": "Five""#, r#""theme": "Six""#);
    device.write_settings(&edited, cx);
    device.settle(cx);
    let mut theirs = backend.document(&group_id).unwrap().doc;
    theirs["preferred_line_length"] = json!(95);
    backend.write(&group_id, "other", theirs);
    device.write_settings(
        &edited.replace(r#""theme": "Six""#, r#""theme": "Seven""#),
        cx,
    );
    cx.executor().advance_clock(RETRY_INITIAL_DELAY);
    device.settle(cx);
    let cloud = backend.document(&group_id).map(|document| document.doc);
    assert_eq!(
        (
            device.settings().await["theme"].clone(),
            cloud.map(|cloud| (
                cloud["theme"].clone(),
                cloud["preferred_line_length"].clone()
            )),
            synced_theme(cx).1,
        ),
        (json!("Seven"), Some((json!("Seven"), json!(95))), 0),
        "the upload is found in the history when it is no longer the newest version"
    );
}

#[gpui::test]
async fn test_first_sync_choice_that_is_taken_back_is_not_carried_out(cx: &mut TestAppContext) {
    for choice in [FirstSyncChoice::KeepLocal, FirstSyncChoice::KeepCloud] {
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        let group_id = backend.write_as_new_host("other", json!({ "theme": "Cloud" }));
        let settings = r#"{ "theme": "Local", "settings_sync": { "enabled": true } }"#;
        let device = TestDevice::new(&backend, "device", settings, cx).await;
        device.accept_consent(cx).await;
        device
            .join(
                SyncedSettingsGroupTarget::Existing {
                    group_id: group_id.clone(),
                },
                cx,
            )
            .await;
        let Some(PendingDecision::FirstSync(preview)) = device.decision(cx) else {
            panic!("differing settings are combined only after a choice");
        };

        let fetches = backend.fetch_count();
        device.engine.update(cx, |engine, cx| {
            engine.choose_first_sync(preview.clone(), choice, cx)
        });
        // The cycle of the choice has its answer from the cloud, and has done nothing yet.
        while backend.fetch_count() == fetches {
            assert!(cx.executor().tick(), "the cycle asks the cloud");
        }
        device.engine.update(cx, |engine, cx| {
            engine.select_first_sync_choice(FirstSyncChoice::Merge, cx)
        });
        device.settle(cx);
        assert_eq!(
            (
                backend.pushes().len(),
                device.settings_text().await.as_str(),
                device.decision(cx)
            ),
            (
                0,
                settings,
                Some(PendingDecision::FirstSync(preview.clone()))
            ),
            "{choice:?} is neither uploaded nor written"
        );

        // A choice that is given while a cycle runs is for the next one.
        let fetches = backend.fetch_count();
        device.engine.update(cx, |engine, _| engine.refresh());
        while backend.fetch_count() == fetches {
            assert!(cx.executor().tick(), "the cycle asks the cloud");
        }
        device.engine.update(cx, |engine, cx| {
            engine.choose_first_sync(preview, choice, cx)
        });
        device.settle(cx);
        let cloud_theme = backend
            .document(&group_id)
            .map(|document| document.doc["theme"].clone());
        let kept_theme = match choice {
            FirstSyncChoice::KeepLocal => json!("Local"),
            _ => json!("Cloud"),
        };
        assert_eq!(
            (
                device.status(cx),
                device.settings().await["theme"].clone(),
                cloud_theme
            ),
            (SyncStatus::Synced, kept_theme.clone(), Some(kept_theme)),
            "{choice:?} is carried out"
        );
    }
}

#[gpui::test]
async fn test_first_sync_is_carried_out_as_selected(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let group_id = backend.write_as_new_host("other", json!({ "theme": "Cloud" }));
    let settings =
        r#"{ "theme": "Local", "vim_mode": true, "settings_sync": { "enabled": true } }"#;
    let device = TestDevice::new(&backend, "device", settings, cx).await;
    device.accept_consent(cx).await;
    device
        .join(
            SyncedSettingsGroupTarget::Existing {
                group_id: group_id.clone(),
            },
            cx,
        )
        .await;
    let select = |choice, cx: &mut TestAppContext| {
        device
            .engine
            .update(cx, |engine, cx| engine.select_first_sync_choice(choice, cx))
    };
    let apply = |cx: &mut TestAppContext| {
        let Some(PendingDecision::FirstSync(preview)) = device.decision(cx) else {
            panic!("differing settings are combined only after a choice");
        };
        device.engine.update(cx, |engine, cx| {
            let choice = engine.first_sync_choice();
            engine.choose_first_sync(preview, choice, cx)
        });
    };
    let selected = |cx: &mut TestAppContext| {
        device
            .engine
            .read_with(cx, |engine, _| engine.first_sync_choice())
    };
    let cloud_theme = || {
        backend
            .document(&group_id)
            .map(|document| document.doc["theme"].clone())
    };
    let is_approved = |cx: &mut TestAppContext| {
        device
            .engine
            .read_with(cx, |engine, _| engine.is_decision_answered())
    };

    let Some(PendingDecision::FirstSync(preview)) = device.decision(cx) else {
        panic!("differing settings are combined only after a choice");
    };
    backend.fail_next_requests(["the cloud is down"]);
    device.engine.update(cx, |engine, cx| {
        engine.choose_first_sync(preview, FirstSyncChoice::KeepLocal, cx)
    });
    device.settle(cx);
    let version = backend.write(&group_id, "other", json!({ "theme": "Cloud 2" }));
    device.remote_changed(&group_id, version, cx);
    device.settle(cx);
    assert_eq!(
        (selected(cx), cloud_theme(), is_approved(cx)),
        (FirstSyncChoice::KeepLocal, Some(json!("Cloud 2")), false),
        "what is selected is what was last carried out, and it stays when the other side \
         changes, without being carried out on what was not shown, now or later"
    );

    backend.fail_next_requests(["the cloud is down"]);
    apply(cx);
    device.settle(cx);
    select(FirstSyncChoice::KeepCloud, cx);
    let after_the_selection = (is_approved(cx), device.status(cx));
    cx.executor().advance_clock(RECONCILE_INTERVAL);
    device.settle(cx);
    assert_eq!(
        (cloud_theme(), after_the_selection, selected(cx)),
        (
            Some(json!("Cloud 2")),
            (false, SyncStatus::Failed("the cloud is down".into())),
            FirstSyncChoice::KeepCloud
        ),
        "what was tried without success is not tried again after another choice is selected, \
         and the failure of the last sync stays what it is"
    );

    backend.set_unavailable(true);
    apply(cx);
    device.settle(cx);
    backend.set_unavailable(false);
    cx.executor().advance_clock(RECONCILE_INTERVAL);
    device.settle(cx);
    assert_eq!(
        (
            device.settings().await["theme"].clone(),
            matches!(device.decision(cx), Some(PendingDecision::FirstSync(_))),
            selected(cx)
        ),
        (json!("Local"), true, FirstSyncChoice::Merge),
        "a choice is not carried out after its question went away: it is asked again"
    );

    select(FirstSyncChoice::KeepCloud, cx);
    apply(cx);
    device.write_settings(
        &settings.replace(
            r#""vim_mode": true, "#,
            r#""vim_mode": true, "vim_mode": true, "#,
        ),
        cx,
    );
    device.settle(cx);
    let is_paused = matches!(device.status(cx), SyncStatus::Stopped(_));
    device.write_settings(settings, cx);
    cx.executor().advance_clock(RECONCILE_INTERVAL);
    device.settle(cx);
    assert_eq!(
        (
            is_paused,
            device.settings().await["theme"].clone(),
            matches!(device.decision(cx), Some(PendingDecision::FirstSync(_))),
            selected(cx)
        ),
        (true, json!("Local"), true, FirstSyncChoice::Merge),
        "the same after a sync that ended paused"
    );

    select(FirstSyncChoice::KeepCloud, cx);
    backend.fail_next_requests(["the cloud is down"]);
    apply(cx);
    device.settle(cx);
    select(FirstSyncChoice::KeepCloud, cx);
    cx.executor().advance_clock(RETRY_INITIAL_DELAY);
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            device.settings().await["theme"].clone(),
            cloud_theme()
        ),
        (SyncStatus::Synced, json!("Cloud 2"), Some(json!("Cloud 2"))),
        "selecting what is selected keeps the retry"
    );

    device.write_settings(r#"{ "theme": "Local again" }"#, cx);
    device.settle(cx);
    device.write_settings(
        r#"{ "theme": "Local again", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    device.accept_consent(cx).await;
    assert_eq!(
        (
            matches!(device.decision(cx), Some(PendingDecision::FirstSync(_))),
            selected(cx)
        ),
        (true, FirstSyncChoice::Merge),
        "a selection ends with its question"
    );

    select(FirstSyncChoice::KeepLocal, cx);
    let other_group = backend.write_as_new_host("elsewhere", json!({ "theme": "Elsewhere" }));
    device
        .join(
            SyncedSettingsGroupTarget::Existing {
                group_id: other_group.clone(),
            },
            cx,
        )
        .await;
    let asked_group = match device.decision(cx) {
        Some(PendingDecision::FirstSync(preview)) => Some(preview.group_id.clone()),
        _ => None,
    };
    assert_eq!(
        (asked_group, selected(cx)),
        (Some(other_group), FirstSyncChoice::Merge),
        "and is not for the question of another group"
    );
}

#[gpui::test]
async fn test_accepted_consent_is_not_asked_again_by_a_cycle_that_began_before(
    cx: &mut TestAppContext,
) {
    for ticks_before_the_answer in 0..40 {
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        let settings = r#"{ "theme": "One", "settings_sync": { "enabled": true } }"#;
        let device = TestDevice::new(&backend, "device", settings, cx).await;
        device.engine.update(cx, |engine, _| engine.refresh());
        for _ in 0..ticks_before_the_answer {
            cx.executor().tick();
        }

        let accepted = device
            .engine
            .update(cx, |engine, cx| engine.accept_consent(cx));
        let mut is_asked_again = false;
        while cx.executor().tick() {
            is_asked_again |= device.decision(cx) == Some(FIRST_CONSENT);
        }
        accepted.await.unwrap();
        device.settle(cx);
        assert_eq!(
            (is_asked_again, device.decision(cx)),
            (false, Some(PendingDecision::JoinGroup)),
            "{ticks_before_the_answer} steps into the cycle"
        );
    }
}

#[gpui::test]
async fn test_consent_is_not_kept_when_the_switch_went_off_meanwhile(cx: &mut TestAppContext) {
    for ticks_before_the_answer in 0..40 {
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        let settings = r#"{ "theme": "One", "settings_sync": { "enabled": true } }"#;
        let device = TestDevice::new(&backend, "device", settings, cx).await;
        assert_eq!(device.decision(cx), Some(FIRST_CONSENT));

        // The file changes, and the cycle that reads it runs while the answer is given.
        let switched_off = r#"{ "theme": "One", "settings_sync": { "enabled": false } }"#;
        device
            .fs
            .insert_file(paths::settings_file(), switched_off.as_bytes().to_vec())
            .await;
        device.engine.update(cx, |engine, _| engine.refresh());
        for _ in 0..ticks_before_the_answer {
            cx.executor().tick();
        }
        let accepted = device
            .engine
            .update(cx, |engine, cx| engine.accept_consent(cx));
        device.settle(cx);
        drop(accepted);
        assert_eq!(
            (
                load_state(device.fs.as_ref(), &device.state_dir)
                    .await
                    .unwrap()
                    .consented,
                device.status(cx)
            ),
            (false, SyncStatus::Off),
            "{ticks_before_the_answer} steps into the cycle"
        );
    }
}

#[gpui::test]
async fn test_text_that_a_skipped_cycle_read_first_is_still_synced(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();

    // The message about this device's own upload arrives, and the file is saved again
    // before the settings store has heard of the save.
    let edited = r#"{ "theme": "Two", "settings_sync": { "enabled": true } }"#;
    device
        .fs
        .insert_file(paths::settings_file(), edited.as_bytes().to_vec())
        .now_or_never()
        .unwrap();
    device.remote_changed(&group_id, 1, cx);
    device.settle(cx);
    device.load_settings_into_store(edited, cx);
    device.settle(cx);
    assert_eq!(
        backend.document(&group_id).map(|document| document.doc),
        Some(json!({ "theme": "Two" }))
    );
}

#[gpui::test]
async fn test_settings_file_with_a_mistake_is_reported_while_its_switch_is_on(
    cx: &mut TestAppContext,
) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let mistake = r#"{ "settings_sync": { "enabled": true, "exclude": ["proxy"] } }"#;
    let device = TestDevice::new(&backend, "device", mistake, cx).await;
    let problem = "settings_sync.exclude holds \"proxy\", which is not a JSON pointer such as \
                   \"/proxy\", or covers the exclude list itself";
    assert_eq!(
        (
            device.status(cx),
            device.decision(cx),
            backend.fetch_count()
        ),
        (
            SyncStatus::Stopped(StopReason::InvalidSettings(problem.into())),
            None,
            0
        ),
        "a device that has not synced yet says what keeps it from starting"
    );

    device.write_settings(&mistake.replace("true", "false"), cx);
    device.settle(cx);
    assert_eq!(
        device.status(cx),
        SyncStatus::Off,
        "with the switch off the mistake is not sync's business"
    );

    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    device.write_settings(
        r#"{ "settings_sync": { "enabled": true, "exclude": ["/the\u0000me"] } }"#,
        cx,
    );
    device.settle(cx);
    assert_eq!(
        device.status(cx),
        SyncStatus::Stopped(StopReason::InvalidSettings(
            "The list of excluded settings must hold JSON pointers without NUL characters.".into()
        )),
        "what the cloud refuses to store came from the settings file, which ends the stop"
    );
}

#[gpui::test]
async fn test_sync_state_of_another_account_is_not_used(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let state = load_state(device.fs.as_ref(), &device.state_dir)
        .await
        .unwrap();
    device.store_state(&SyncState {
        account_id: Some(2),
        ..state
    });
    let requests = (backend.fetch_count(), backend.pushes().len());

    device.write_settings(
        r#"{ "theme": "Two", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    assert_eq!(
        (
            device.decision(cx),
            (backend.fetch_count(), backend.pushes().len())
        ),
        (Some(FIRST_CONSENT), requests),
        "the account that is signed in now has not agreed to anything"
    );
    device.accept_consent(cx).await;
    assert!(
        matches!(device.decision(cx), Some(PendingDecision::FirstSync(_))),
        "the other account's base says nothing about this account's settings"
    );
}

#[gpui::test]
async fn test_question_and_answer_belong_to_one_account(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::new(
        &backend,
        "device",
        r#"{ "theme": "One", "settings_sync": { "enabled": true } }"#,
        cx,
    )
    .await;
    assert_eq!(device.decision(cx), Some(FIRST_CONSENT));
    let state_of_the_second_account = SyncState {
        account_id: Some(2),
        consented: true,
        schema_epoch: DocumentSpec::user_settings().schema_epoch,
        ..SyncState::default()
    };
    device.fs.create_dir(&device.state_dir).await.unwrap();
    device.store_state(&state_of_the_second_account);

    let is_cycle_running = Arc::new(AtomicBool::new(false));
    backend.after_next_fetch({
        let is_cycle_running = is_cycle_running.clone();
        move || is_cycle_running.store(true, Ordering::SeqCst)
    });
    device.server.sign_in_as_account(2);
    let asked_before_the_next_cycle = device.decision(cx);
    device.engine.update(cx, |engine, _| engine.refresh());
    while !is_cycle_running.load(Ordering::SeqCst) && cx.executor().tick() {}
    let asked_during_the_next_cycle = device.decision(cx);
    device.settle(cx);
    assert_eq!(
        (
            is_cycle_running.load(Ordering::SeqCst),
            [asked_before_the_next_cycle, asked_during_the_next_cycle],
        ),
        (true, [None, None]),
        "what one account is asked is not shown to the next"
    );

    // The answer of the first account waits for the cycle loop, and the second account
    // signs in before its turn.
    device.server.sign_in_as_account(1);
    device.engine.update(cx, |engine, _| engine.refresh());
    device.settle(cx);
    assert_eq!(device.decision(cx), Some(FIRST_CONSENT));
    let accepted = device
        .engine
        .update(cx, |engine, cx| engine.accept_consent(cx));
    device.server.sign_in_as_account(2);
    let accepted = accepted.await.map_err(|error| error.to_string());
    device.settle(cx);
    assert_eq!(
        (
            accepted,
            load_state(device.fs.as_ref(), &device.state_dir)
                .await
                .unwrap(),
        ),
        (
            Err(String::from("the account changed meanwhile")),
            state_of_the_second_account,
        ),
        "the consent of one account is not recorded as that of the next"
    );
}

#[gpui::test]
async fn test_first_sync_asks_again_when_its_upload_did_not_finish(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let group_id = backend.write_as_new_host("other", json!({ "theme": "Cloud" }));
    let settings =
        r#"{ "theme": "Local", "vim_mode": true, "settings_sync": { "enabled": true } }"#;
    let device = TestDevice::new(&backend, "device", settings, cx).await;
    device.accept_consent(cx).await;
    device
        .join(SyncedSettingsGroupTarget::Existing { group_id }, cx)
        .await;
    let Some(PendingDecision::FirstSync(preview)) = device.decision(cx) else {
        panic!("differing settings are combined only after a choice");
    };

    backend.lose_next_push_answer();
    device.engine.update(cx, |engine, cx| {
        engine.choose_first_sync(preview, FirstSyncChoice::Merge, cx)
    });
    device.settle(cx);
    cx.executor().advance_clock(RETRY_INITIAL_DELAY);
    device.settle(cx);
    assert_eq!(
        (
            matches!(device.decision(cx), Some(PendingDecision::FirstSync(_))),
            device.settings_text().await.as_str()
        ),
        (true, settings),
        "without a base nothing is combined before the user has seen what changes"
    );
}

#[gpui::test]
async fn test_newer_zed_marks_the_settings_file_also_when_it_does_not_sync(
    cx: &mut TestAppContext,
) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let state = load_state(device.fs.as_ref(), &device.state_dir)
        .await
        .unwrap();
    device.store_state(&SyncState {
        schema_epoch: state.schema_epoch - 1,
        ..state.clone()
    });

    let signed_out = FakeSettingsSyncServer::new(backend.clone(), "device");
    signed_out.sign_out();
    // While another Zed is in a cycle, the record waits for it.
    let lock = device.lock_as_another_zed().await;
    let newer_zed = cx.update(|cx| {
        cx.new(|cx| {
            SettingsSyncEngine::new(signed_out, device.fs.clone(), device.state_dir.clone(), cx)
        })
    });
    cx.run_until_parked();
    let status_at_once = newer_zed.read_with(cx, |engine, _| engine.status().clone());
    cx.executor().advance_clock(SYNC_LOCK_TIMEOUT);
    cx.run_until_parked();
    assert_eq!(
        (
            [
                status_at_once,
                newer_zed.read_with(cx, |engine, _| engine.status().clone())
            ],
            load_state(device.fs.as_ref(), &device.state_dir)
                .await
                .unwrap()
                .schema_epoch,
        ),
        (
            [SyncStatus::SignedOut, SyncStatus::SignedOut],
            state.schema_epoch - 1
        ),
        "a Zed that does not sync shows that at once, and no failure while another one syncs"
    );
    drop(lock);
    cx.run_until_parked();
    assert_eq!(
        load_state(device.fs.as_ref(), &device.state_dir)
            .await
            .unwrap(),
        state,
        "an older Zed that shares the file finds the newer schema epoch and stops"
    );

    let never_synced = TestDevice::new(&backend, "another", r#"{ "theme": "One" }"#, cx).await;
    assert_eq!(
        never_synced
            .fs
            .is_file(&never_synced.state_dir.join("state.json"))
            .await,
        false,
        "a settings file that never synced gets no sync state"
    );
}

#[gpui::test]
async fn test_two_engines_share_one_settings_file(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let stable = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let preview = cx.update(|cx| {
        cx.new(|cx| {
            SettingsSyncEngine::new(
                stable.server.clone(),
                stable.fs.clone(),
                stable.state_dir.clone(),
                cx,
            )
        })
    });
    stable.settle(cx);
    let group_id = backend.hosts()[0].group_id.clone();

    stable.write_settings(
        r#"{ "theme": "Two", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    stable.settle(cx);
    backend.write(
        &group_id,
        "other",
        json!({ "theme": "Two", "vim_mode": true }),
    );
    for engine in [&stable.engine, &preview] {
        engine.update(cx, |engine, _| {
            engine.handle_remote_changed(&group_id, "settings", 3)
        });
    }
    stable.settle(cx);
    assert_eq!(
        (
            backend
                .document(&group_id)
                .map(|document| (document.version, document.doc)),
            stable.settings().await,
            stable.status(cx),
            preview.read_with(cx, |engine, _| engine.status().clone()),
            load_state(stable.fs.as_ref(), &stable.state_dir)
                .await
                .unwrap()
                .base
                .map(|base| base.version),
        ),
        (
            Some((3, json!({ "theme": "Two", "vim_mode": true }))),
            json!({ "vim_mode": true, "theme": "Two", "settings_sync": { "enabled": true } }),
            SyncStatus::Synced,
            SyncStatus::Synced,
            Some(3),
        ),
        "two release channels on one settings file write each change once"
    );
    assert_eq!(
        stable.backups().await,
        Vec::from([String::from(
            r#"{ "theme": "Two", "settings_sync": { "enabled": true } }"#
        )]),
        "and keep one backup of what the one write replaced"
    );
}

#[gpui::test]
async fn test_sync_state_is_written_only_when_it_changes(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    // A number that reads back as it was written only with serde_json's `float_roundtrip`.
    let device = TestDevice::synced(&backend, r#"{ "a_number": 7.0189991333099e-10 }"#, cx).await;
    let state_file = device.state_dir.join("state.json");
    let written = device
        .fs
        .metadata(&state_file)
        .await
        .unwrap()
        .unwrap()
        .mtime;
    let fetch_count = backend.fetch_count();

    device.engine.update(cx, |engine, _| engine.refresh());
    device.settle(cx);
    assert_eq!(
        (
            backend.fetch_count(),
            device
                .fs
                .metadata(&state_file)
                .await
                .unwrap()
                .unwrap()
                .mtime
        ),
        (fetch_count + 1, written)
    );

    // An upload of that number whose answer is lost is still recognized.
    let group_id = backend.hosts()[0].group_id.clone();
    let edit = |theme: &str| {
        format!(
            r#"{{ "a_number": 7.0189991333099e-10, "theme": "{theme}", "settings_sync": {{ "enabled": true }} }}"#
        )
    };
    backend.lose_next_push_answer();
    device.write_settings(&edit("One"), cx);
    device.settle(cx);
    device.write_settings(&edit("Two"), cx);
    cx.executor().advance_clock(RETRY_INITIAL_DELAY);
    device.settle(cx);
    assert_eq!(
        (
            backend
                .document(&group_id)
                .map(|document| document.doc["theme"].clone()),
            device
                .engine
                .read_with(cx, |engine, _| engine.conflicts().len())
        ),
        (Some(json!("Two")), 0)
    );
}

#[gpui::test(iterations = 30)]
async fn test_backups_hold_what_the_last_writes_replaced(
    cx: &mut TestAppContext,
    other_zed_cx: &mut TestAppContext,
) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    let backups_dir = device.state_dir.join("backups");
    device.fs.create_dir(&backups_dir).await.unwrap();
    device
        .fs
        .insert_file(backups_dir.join("my own copy.json"), b"mine".to_vec())
        .await;
    // Another Zed on the same settings file and sync state, as Preview is next to Stable.
    other_zed_cx.update(|cx| {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        cx.update_flags(true, Vec::from([String::from("settings-sync")]));
    });
    let other_zed = other_zed_cx.update(|cx| {
        cx.new(|cx| {
            SettingsSyncEngine::new(
                device.server.clone(),
                device.fs.clone(),
                device.state_dir.clone(),
                cx,
            )
        })
    });

    // A Zed that ended between its copy and its write left the copy.
    device
        .fs
        .insert_file(
            backups_dir.join("settings.0.json"),
            device.settings_text().await.into_bytes(),
        )
        .await;

    let mut replaced = Vec::new();
    for tab_size in 1..=4 {
        let text = device.settings_text().await;
        other_zed_cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(&text, cx).result().ok();
            })
        });
        device.settle(cx);
        replaced.push(text);
        let version = backend.write(
            &group_id,
            "other",
            json!({ "theme": "One", "tab_size": tab_size }),
        );
        device.remote_changed(&group_id, version, cx);
        other_zed.update(other_zed_cx, |engine, _| {
            engine.handle_remote_changed(&group_id, "settings", version)
        });
        device.settle(cx);
        let mut newest_first = replaced.clone();
        newest_first.reverse();
        newest_first.truncate(3);
        assert_eq!(
            device.backups().await,
            newest_first,
            "one backup for each of the {tab_size} writes, the newest three stay"
        );
    }
    replaced.reverse();
    replaced.truncate(3);
    assert_eq!(
        device
            .fs
            .load(&backups_dir.join("my own copy.json"))
            .await
            .ok(),
        Some(String::from("mine")),
        "no other file is touched"
    );

    // A Zed that ended after it moved the older backups, before it wrote the newest.
    let newest_backup = backups_dir.join("settings.0.json");
    device
        .fs
        .remove_file(&newest_backup, RemoveOptions::default())
        .await
        .unwrap();
    replaced[0] = device.settings_text().await;
    let version = backend.write(&group_id, "other", json!({ "theme": "Two" }));
    device.remote_changed(&group_id, version, cx);
    device.settle(cx);
    assert_eq!(
        device.backups().await,
        replaced,
        "no backup goes while a slot is free"
    );

    device
        .fs
        .remove_file(&newest_backup, RemoveOptions::default())
        .await
        .unwrap();
    device.fs.create_dir(&newest_backup).await.unwrap();
    let text = device.settings_text().await;
    let version = backend.write(&group_id, "other", json!({ "theme": "Three" }));
    device.remote_changed(&group_id, version, cx);
    device.settle(cx);
    assert_eq!(
        (
            device.settings_text().await,
            matches!(device.status(cx), SyncStatus::Failed(_))
        ),
        (text, true),
        "a write does not happen without a backup of what it replaces"
    );
}

#[gpui::test]
async fn test_cycle_waits_for_another_zed_only_so_long(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    // Another Zed that hangs in the middle of its cycle.
    let lock = device.lock_as_another_zed().await;

    let fetches = backend.fetch_count();
    let version = backend.write(&group_id, "other", json!({ "theme": "Two" }));
    device.remote_changed(&group_id, version, cx);
    cx.executor().advance_clock(SYNC_DEBOUNCE);
    cx.run_until_parked();
    cx.executor().advance_clock(SYNC_LOCK_TIMEOUT);
    cx.run_until_parked();
    assert_eq!(
        (
            device.status(cx),
            device.settings().await["theme"].clone(),
            backend.fetch_count() - fetches
        ),
        (
            SyncStatus::Failed("another Zed is syncing this settings file".into()),
            json!("One"),
            0
        ),
        "the cycle asks the cloud for nothing while another one runs; it fails, and is tried \
         again as any failed one"
    );

    drop(lock);
    cx.executor().advance_clock(RETRY_INITIAL_DELAY);
    device.settle(cx);
    assert_eq!(
        (device.status(cx), device.settings().await["theme"].clone()),
        (SyncStatus::Synced, json!("Two"))
    );
}

#[gpui::test]
async fn test_cycle_that_waited_for_another_zed_reads_what_that_zed_wrote(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    let pushes = backend.pushes().len();

    // Another device changes the theme. Another Zed on this settings file is first to sync
    // that: this one has read the file, and waits.
    let lock = device.lock_as_another_zed().await;
    let version = backend.write(&group_id, "other", json!({ "theme": "Two" }));
    device.remote_changed(&group_id, version, cx);
    cx.executor().advance_clock(SYNC_DEBOUNCE);
    cx.run_until_parked();
    let mut state = load_state(device.fs.as_ref(), &device.state_dir)
        .await
        .unwrap();
    state.base = Some(SyncBase {
        version,
        schema_epoch: state.schema_epoch,
        doc: backend.document(&group_id).unwrap().doc,
    });
    device.store_state(&state);
    device.write_settings(
        r#"{ "theme": "Two", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    // The other device takes its change back before this Zed has its turn.
    backend.write(&group_id, "other", json!({ "theme": "One" }));
    drop(lock);
    device.settle(cx);
    assert_eq!(
        (
            device.settings().await["theme"].clone(),
            backend
                .document(&group_id)
                .map(|document| document.doc["theme"].clone()),
            backend.pushes().len() - pushes,
            device.status(cx),
        ),
        (json!("One"), Some(json!("One")), 0, SyncStatus::Synced),
        "the text that the cycle read before it waited is not what it syncs: with it, the \
         value that the other Zed wrote would count as an edit and go back to the cloud"
    );
}

#[gpui::test]
async fn test_actions_wait_for_another_zed_before_their_first_step(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    // Another device's theme wins over the one of this device: a conflict to take back.
    backend.write(&group_id, "other", json!({ "theme": "Two" }));
    device.write_settings(
        r#"{ "theme": "Three", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    let conflict = device
        .engine
        .read_with(cx, |engine, _| engine.conflicts()[0].clone());

    let lock = device.lock_as_another_zed().await;
    let moved = device.engine.update(cx, |engine, cx| {
        engine.join_group(
            Some(group_id.clone()),
            SyncedSettingsGroupTarget::New,
            String::from("device"),
            cx,
        )
    });
    let restored = device.engine.update(cx, |engine, cx| {
        engine.restore_revision(group_id.clone(), 1, cx)
    });
    let reverted = device
        .engine
        .update(cx, |engine, cx| engine.revert_conflict(conflict, cx));
    for _ in 0..3 {
        cx.executor().advance_clock(SYNC_LOCK_TIMEOUT);
        cx.run_until_parked();
    }
    let refused = String::from("another Zed is syncing this settings file");
    assert_eq!(
        (
            [moved.await, restored.await, reverted.await]
                .map(|result| result.map_err(|error| error.to_string())),
            backend.hosts()[0].group_id.clone(),
            device.settings().await["theme"].clone(),
        ),
        (
            [(); 3].map(|()| Err(refused.clone())),
            group_id.clone(),
            json!("Two")
        ),
        "an action that cannot be recorded here changes nothing, in the cloud or in the file"
    );

    // The cycle that follows the actions gives up as well. Then another account signs in
    // while an action waits.
    cx.executor().advance_clock(SYNC_LOCK_TIMEOUT);
    cx.run_until_parked();
    let restored = device
        .engine
        .update(cx, |engine, cx| engine.restore_revision(group_id, 1, cx));
    cx.run_until_parked();
    device.server.sign_in_as_account(2);
    drop(lock);
    assert_eq!(
        (
            restored.await.map_err(|error| error.to_string()),
            device.settings().await["theme"].clone(),
        ),
        (
            Err(String::from("the account changed meanwhile")),
            json!("Two")
        ),
        "what one account asked for is not done once another is signed in"
    );
}

#[gpui::test]
async fn test_last_sync_is_of_the_group_that_the_device_is_in(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let first_group_id = backend.hosts()[0].group_id.clone();

    // The first upload into the next group is under way.
    let upload = backend.hold_next_push();
    device.join(SyncedSettingsGroupTarget::New, cx).await;
    let last_synced_group = |cx: &mut TestAppContext| {
        device.engine.read_with(cx, |engine, _| {
            engine
                .last_sync()
                .map(|last_sync| last_sync.group_id.clone())
        })
    };
    let during_the_first_upload = last_synced_group(cx);
    drop(upload);
    device.settle(cx);
    let second_group_id = backend.hosts()[0].group_id.clone();
    assert_eq!(
        (
            [during_the_first_upload, last_synced_group(cx)],
            first_group_id != second_group_id
        ),
        ([None, Some(second_group_id)], true),
        "a device that moved has not synced with its new group yet"
    );
}

#[gpui::test]
async fn test_zed_that_does_not_sync_takes_no_lock(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::new(&backend, "device", r#"{ "theme": "One" }"#, cx).await;
    let has_written = device.fs.is_dir(&device.state_dir).await;
    device.server.sign_in_as_account(2);
    let status_for_another_account = device.status(cx);
    device.server.sign_in_as_account(1);

    let _lock = device.lock_as_another_zed().await;
    device.engine.update(cx, |engine, _| engine.refresh());
    cx.run_until_parked();
    cx.executor().advance_clock(SYNC_LOCK_TIMEOUT);
    cx.run_until_parked();
    let status_with_the_switch_off = device.status(cx);
    device.server.sign_out();
    device.write_settings(
        r#"{ "theme": "One", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    cx.executor().advance_clock(SYNC_DEBOUNCE);
    cx.run_until_parked();
    cx.executor().advance_clock(SYNC_LOCK_TIMEOUT);
    cx.run_until_parked();
    assert_eq!(
        (
            has_written,
            [
                status_for_another_account,
                status_with_the_switch_off,
                device.status(cx)
            ]
        ),
        (
            false,
            [SyncStatus::Off, SyncStatus::Off, SyncStatus::SignedOut]
        ),
        "a Zed with nothing to sync writes nothing, and does not wait for the Zeds that sync; \
         off is what the file says, whoever is signed in"
    );
}

#[gpui::test]
async fn test_busy_answers_do_not_pause_sync(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    let fetches = backend.fetch_count();

    // Two pushes find another change of the account under way, the third loses a race.
    backend.answer_next_pushes_as_busy(2);
    backend.before_next_push({
        let group_id = group_id.clone();
        move |backend| {
            backend.write(&group_id, "other", json!({ "theme": "One", "tab_size": 2 }));
        }
    });
    device.write_settings(
        r#"{ "theme": "Two", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    assert_eq!(
        (device.status(cx), backend.fetch_count() - fetches),
        (
            SyncStatus::Failed("another change of your synced settings was under way".into()),
            3
        ),
        "a busy answer is tried again within the cycle, and is not a lost race: three lost \
         races pause sync, this does not"
    );

    cx.executor().advance_clock(RETRY_INITIAL_DELAY);
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            backend.document(&group_id).map(|document| document.doc),
        ),
        (
            SyncStatus::Synced,
            Some(json!({ "theme": "Two", "tab_size": 2 }))
        )
    );
}

#[gpui::test]
async fn test_conflicts_and_last_sync_belong_to_one_account(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    backend.write(&group_id, "other", json!({ "theme": "Two" }));
    device.write_settings(
        r#"{ "theme": "Three", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    let found = |cx: &mut TestAppContext| {
        device.engine.read_with(cx, |engine, _| {
            (
                engine.status().clone(),
                engine.conflicts().len(),
                engine.last_sync().is_some(),
            )
        })
    };
    let found_for_the_first_account = found(cx);
    let conflict = device
        .engine
        .read_with(cx, |engine, _| engine.conflicts()[0].clone());
    backend.set_unavailable(true);
    device.engine.update(cx, |engine, _| engine.refresh());
    device.settle(cx);
    let found_while_unavailable = found(cx);
    backend.set_unavailable(false);
    // A device that the cloud did not serve reacts to the message of any group.
    device.remote_changed("the group of other devices", 1, cx);
    device.settle(cx);
    assert_eq!(
        [
            found_for_the_first_account,
            found_while_unavailable,
            found(cx)
        ],
        [
            (SyncStatus::Synced, 1, true),
            (SyncStatus::Unavailable, 1, false),
            (SyncStatus::Synced, 1, true)
        ],
        "sync did not end: the conflict stays listed while the cloud does not serve the account"
    );

    device.server.sign_in_as_account(2);
    let found_before_the_next_cycle = found(cx);
    let reverted = device
        .engine
        .update(cx, |engine, cx| engine.revert_conflict(conflict, cx));
    // The first cycle of the next account waits for another Zed, and fails. What starts it
    // is the sign-in, which the client's status tells the engine.
    let lock = device.lock_as_another_zed().await;
    device.engine.update(cx, |engine, _| engine.refresh());
    cx.executor().advance_clock(SYNC_DEBOUNCE);
    cx.run_until_parked();
    let found_while_the_next_cycle_waits = found(cx);
    cx.executor().advance_clock(SYNC_LOCK_TIMEOUT);
    cx.run_until_parked();
    let waited = SyncStatus::Failed("another Zed is syncing this settings file".into());
    assert_eq!(
        (
            [
                found_before_the_next_cycle,
                found_while_the_next_cycle_waits,
                found(cx)
            ],
            reverted.await.map_err(|error| error.to_string()),
            device.settings().await["theme"].clone(),
        ),
        (
            [
                (SyncStatus::Syncing, 0, false),
                (SyncStatus::Syncing, 0, false),
                (waited, 0, false)
            ],
            Err(String::from("this conflict is not listed anymore")),
            json!("Two"),
        ),
        "what was found for one account is not shown to the next, and cannot be acted on, \
         before or after the first cycle of that account"
    );
    drop(lock);
}

#[gpui::test]
async fn test_sign_in_reaches_the_engine_once_the_account_is_known(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        cx.update_flags(true, Vec::from([String::from("settings-sync")]));
        // With a release channel, the client would keep the credentials of this test in a file.
        assert_eq!(release_channel::ReleaseChannel::try_global(cx), None);
    });
    let fs = FakeFs::new(cx.background_executor.clone());
    let settings = r#"{ "settings_sync": { "enabled": true } }"#;
    fs.insert_tree(paths::config_dir(), json!({ "settings.json": settings }))
        .await;
    let client = cx.update(|cx| {
        let clock = Arc::new(clock::FakeSystemClock::new());
        let http_client = http_client::FakeHttpClient::with_404_response();
        let client = client::Client::new(clock, http_client, cx);
        let system_id = Some(String::from("device"));
        client
            .telemetry()
            .start(system_id, None, String::from("session"), cx);
        crate::init(&client, fs.clone(), cx);
        client
    });
    let engine = cx.update(|cx| crate::engine(cx)).unwrap();
    let seen_by_the_engine = |cx: &mut TestAppContext| {
        engine.read_with(cx, |engine, _| {
            (engine.account_id(), engine.status().clone())
        })
    };

    // As with a browser, the client is "authenticating" for a while, without an account.
    client.override_authenticate(|cx| {
        let executor = cx.background_executor().clone();
        cx.background_spawn(async move {
            executor.timer(std::time::Duration::from_secs(2)).await;
            Ok(client::Credentials {
                user_id: 1,
                access_token: String::from("token"),
            })
        })
    });
    let signed_in = cx.update(|cx| {
        let client = client.clone();
        cx.spawn(async move |cx| client.sign_in(false, cx).await)
    });
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    let while_authenticating = seen_by_the_engine(cx);
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(2));
    cx.run_until_parked();
    signed_in.await.unwrap();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(
        (while_authenticating, seen_by_the_engine(cx)),
        (
            (None, SyncStatus::SignedOut),
            (Some(1), SyncStatus::WaitingForDecision)
        ),
        "the engine is told when the sign-in has an account, not only when it begins"
    );
}

#[gpui::test]
async fn test_end_of_sync_drops_what_was_found_and_waits_for_no_other_zed(cx: &mut TestAppContext) {
    for (is_another_zed_in_a_cycle, is_turned_off_by_the_engine) in
        [(false, false), (true, false), (false, true)]
    {
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
        let group_id = backend.hosts()[0].group_id.clone();
        backend.write(&group_id, "other", json!({ "theme": "Two" }));
        device.write_settings(
            r#"{ "theme": "Three", "settings_sync": { "enabled": true } }"#,
            cx,
        );
        device.settle(cx);
        let found = |cx: &mut TestAppContext| {
            device.engine.read_with(cx, |engine, _| {
                (
                    engine.status().clone(),
                    engine.conflicts().len(),
                    engine.last_sync().is_some(),
                )
            })
        };
        let found_while_synced = found(cx);
        let conflict = device
            .engine
            .read_with(cx, |engine, _| engine.conflicts()[0].clone());

        let lock = match is_another_zed_in_a_cycle {
            true => Some(device.lock_as_another_zed().await),
            false => None,
        };
        // The engine's own switch shows the end before any cycle; an edit of the file is
        // seen by the cycle that it starts.
        let found_at_once = if is_turned_off_by_the_engine {
            let turned_off = device
                .engine
                .update(cx, |engine, cx| engine.set_enabled(false, cx));
            let found_at_once = found(cx);
            turned_off.await.unwrap();
            found_at_once
        } else {
            device.write_settings(r#"{ "theme": "Two" }"#, cx);
            cx.executor().advance_clock(SYNC_DEBOUNCE);
            cx.run_until_parked();
            found(cx)
        };
        cx.executor().advance_clock(SYNC_LOCK_TIMEOUT);
        cx.run_until_parked();
        let has_ended = async || {
            !load_state(device.fs.as_ref(), &device.state_dir)
                .await
                .unwrap()
                .consented
        };
        let ended_meanwhile = has_ended().await;
        drop(lock);
        cx.run_until_parked();
        let reverted = device
            .engine
            .update(cx, |engine, cx| engine.revert_conflict(conflict, cx));
        assert_eq!(
            (
                [found_while_synced, found_at_once, found(cx)],
                [ended_meanwhile, has_ended().await],
                reverted.await.map_err(|error| error.to_string()),
            ),
            (
                [
                    (SyncStatus::Synced, 1, true),
                    (SyncStatus::Off, 0, false),
                    (SyncStatus::Off, 0, false)
                ],
                [!is_another_zed_in_a_cycle, true],
                Err(String::from("this conflict is not listed anymore")),
            ),
            "off shows at once, without a failure and with nothing of the sync that ended; \
             the sync state ends when no other Zed is in a cycle (one was: \
             {is_another_zed_in_a_cycle}; turned off by the engine: \
             {is_turned_off_by_the_engine}); a conflict of that sync cannot be acted on"
        );
    }
}

#[gpui::test]
async fn test_lost_upload_is_found_in_the_record_of_its_host(cx: &mut TestAppContext) {
    let enabled =
        |settings: &str| format!(r#"{{ {settings}, "settings_sync": {{ "enabled": true }} }}"#);
    // The cloud keeps 20 versions, and the record of the host's last upload beyond them.
    for newer_versions in [19, 20] {
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
        let group_id = backend.hosts()[0].group_id.clone();
        backend.lose_next_push_answer();
        device.write_settings(&enabled(r#""theme": "Two""#), cx);
        device.settle(cx);
        for tab_size in 1..=newer_versions {
            backend.write(
                &group_id,
                "other",
                json!({ "theme": "Two", "tab_size": tab_size }),
            );
        }
        device.write_settings(&enabled(r#""theme": "Three""#), cx);
        cx.executor().advance_clock(RETRY_INITIAL_DELAY);
        device.settle(cx);
        assert_eq!(
            (
                device.settings().await["theme"].clone(),
                backend
                    .document(&group_id)
                    .map(|document| document.doc["theme"].clone()),
                device
                    .engine
                    .read_with(cx, |engine, _| engine.conflicts().len())
            ),
            (json!("Three"), Some(json!("Three")), 0),
            "{newer_versions} newer versions: the edit after the lost upload syncs"
        );
    }

    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    backend.lose_next_push_answer();
    device.write_settings(&enabled(r#""theme": "Two""#), cx);
    device.settle(cx);
    backend.write(
        &group_id,
        "other",
        json!({ "theme": "Two", "settings_sync": { "exclude": ["/theme/x"] } }),
    );
    cx.executor().advance_clock(RETRY_INITIAL_DELAY);
    device.settle(cx);
    let state = load_state(device.fs.as_ref(), &device.state_dir)
        .await
        .unwrap();
    assert_eq!(
        (
            matches!(device.status(cx), SyncStatus::Stopped(_)),
            state.base.map(|base| base.version),
            state.attempt
        ),
        (true, Some(2), None),
        "a lost upload that a cycle found in the cloud stays found when that cycle stops"
    );

    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One", "vim_mode": true }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    let excluded = |vim_mode: bool| {
        json!({
            "theme": "One",
            "vim_mode": vim_mode,
            "settings_sync": { "enabled": true, "exclude": ["/vim_mode"] },
        })
        .to_string()
    };
    device.write_settings(&excluded(true), cx);
    device.settle(cx);
    backend.lose_next_push_answer();
    device.write_settings(&enabled(r#""theme": "One", "vim_mode": true"#), cx);
    device.settle(cx);
    for tab_size in 1..=20 {
        backend.write(
            &group_id,
            "other",
            json!({ "theme": "One", "vim_mode": true, "tab_size": tab_size }),
        );
    }
    let pushes = backend.pushes().len();
    device.write_settings(&excluded(false), cx);
    cx.executor().advance_clock(RETRY_INITIAL_DELAY);
    device.settle(cx);
    assert_eq!(
        (
            backend
                .document(&group_id)
                .map(|document| document.doc["vim_mode"].clone()),
            backend.pushes()[pushes..]
                .iter()
                .any(|push| push.doc.get("vim_mode") == Some(&json!(false))),
            device.settings().await,
            device
                .engine
                .read_with(cx, |engine, _| engine.conflicts().len()),
        ),
        (
            Some(json!(null)),
            false,
            json!({
                "theme": "One",
                "vim_mode": false,
                "tab_size": 20,
                "settings_sync": { "enabled": true, "exclude": ["/vim_mode"] },
            }),
            0
        ),
        "an exclusion that the lost upload removed and that comes back stays, and the cloud \
         strips what it covers"
    );

    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One", "vim_mode": false }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    device.write_settings(&excluded(true), cx);
    device.settle(cx);
    backend.lose_next_push_answer();
    device.write_settings(&enabled(r#""theme": "One", "vim_mode": true"#), cx);
    device.settle(cx);
    backend.write(
        &group_id,
        "other",
        json!({ "theme": "One", "settings_sync": { "exclude": ["/vim_mode"] } }),
    );
    device
        .engine
        .update(cx, |engine, cx| {
            engine.restore_revision(group_id.clone(), 1, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        device.settings().await["vim_mode"],
        json!(true),
        "a restore before the next sync keeps what the group excludes since the lost upload"
    );

    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One", "tab_size": 2 }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    backend.write(&group_id, "other", json!({ "theme": "Two", "tab_size": 2 }));
    backend.lose_next_push_answer();
    device.write_settings(&enabled(r#""theme": "One", "tab_size": 4"#), cx);
    device.settle(cx);
    device
        .engine
        .update(cx, |engine, cx| {
            engine.restore_revision(group_id.clone(), 1, cx)
        })
        .await
        .unwrap();
    device.settle(cx);
    assert_eq!(
        backend.document(&group_id).map(|document| document.doc),
        Some(json!({ "theme": "One", "tab_size": 2 })),
        "a restore after a lost answer also replaces what that upload merged from other devices"
    );

    // The device is moved to another group between the fetch and the push of the cycle after
    // its lost upload.
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    let other_group = backend.write_as_new_host("elsewhere", json!({ "theme": "Elsewhere" }));
    backend.lose_next_push_answer();
    device.write_settings(&enabled(r#""theme": "Two""#), cx);
    device.settle(cx);
    backend.write(&group_id, "other", json!({ "theme": "Two", "tab_size": 1 }));
    let edited = enabled(r#""theme": "Three""#);
    device.write_settings(&edited, cx);
    let pushes = backend.pushes().len();
    backend.after_next_fetch({
        let (server, group_id) = (device.server.clone(), other_group);
        move || {
            let identity = server.identity().unwrap();
            server
                .join_group(
                    &identity,
                    server.group_id(),
                    String::from("device"),
                    SyncedSettingsGroupTarget::Existing { group_id },
                )
                .now_or_never()
                .unwrap()
                .unwrap();
        }
    });
    cx.executor().advance_clock(RETRY_INITIAL_DELAY);
    device.settle(cx);
    assert_eq!(
        (
            device.settings_text().await,
            backend.pushes().len() - pushes,
            device.decision(cx)
        ),
        (edited, 0, Some(CONSENT_AFTER_REMOVAL)),
        "nothing is uploaded into the other group without a new consent"
    );
}

const WAYS_OUT: &str = "; update this Zed, or change that on the device that set it";

const FIRST_CONSENT: PendingDecision = PendingDecision::Consent {
    cloud_copy_removed: false,
};
const CONSENT_AFTER_REMOVAL: PendingDecision = PendingDecision::Consent {
    cloud_copy_removed: true,
};

struct TestDevice {
    fs: Arc<FakeFs>,
    server: Arc<FakeSettingsSyncServer>,
    engine: Entity<SettingsSyncEngine>,
    state_dir: PathBuf,
}

impl TestDevice {
    async fn new(
        backend: &Arc<FakeSettingsSyncBackend>,
        system_id: &str,
        settings_text: &str,
        cx: &mut TestAppContext,
    ) -> Self {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            cx.update_flags(true, Vec::from([String::from("settings-sync")]));
        });
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            paths::config_dir(),
            json!({ "settings.json": settings_text }),
        )
        .await;
        let server = FakeSettingsSyncServer::new(backend.clone(), system_id);
        let state_dir = PathBuf::from("/settings_sync_state");
        let engine =
            cx.update(|cx| crate::init_test(server.clone(), fs.clone(), state_dir.clone(), cx));
        let device = Self {
            fs,
            server,
            engine,
            state_dir,
        };
        device.load_settings_into_store(settings_text, cx);
        device.settle(cx);
        device
    }

    /// A device named "device" that is alone in a new group and holds `settings` plus the switch.
    async fn synced(
        backend: &Arc<FakeSettingsSyncBackend>,
        settings: &str,
        cx: &mut TestAppContext,
    ) -> Self {
        let mut document = parse_document(settings).unwrap();
        document["settings_sync"] = json!({ "enabled": true });
        let text = serde_json::to_string(&document).unwrap();
        let device = Self::new(backend, "device", &text, cx).await;
        device.accept_consent(cx).await;
        device.join(SyncedSettingsGroupTarget::New, cx).await;
        assert_eq!(device.status(cx), SyncStatus::Synced);
        device
    }

    fn settle(&self, cx: &mut TestAppContext) {
        for _ in 0..2 * MAX_PUSH_ATTEMPTS {
            cx.executor().advance_clock(SYNC_DEBOUNCE);
            cx.run_until_parked();
        }
    }

    async fn accept_consent(&self, cx: &mut TestAppContext) {
        self.engine
            .update(cx, |engine, cx| engine.accept_consent(cx))
            .await
            .unwrap();
        self.settle(cx);
    }

    async fn join(&self, group: SyncedSettingsGroupTarget, cx: &mut TestAppContext) {
        let label = self
            .engine
            .read_with(cx, |engine, _| engine.system_id())
            .unwrap();
        let from_group_id = self.server.group_id();
        self.engine
            .update(cx, |engine, cx| {
                engine.join_group(from_group_id, group, label, cx)
            })
            .await
            .unwrap();
        self.settle(cx);
    }

    fn remote_changed(&self, group_id: &str, version: u64, cx: &mut TestAppContext) {
        self.engine.update(cx, |engine, _| {
            engine.handle_remote_changed(group_id, "settings", version)
        });
    }

    /// What the watcher of the settings file does after a save.
    fn write_settings(&self, text: &str, cx: &mut TestAppContext) {
        self.fs
            .insert_file(paths::settings_file(), text.as_bytes().to_vec())
            .now_or_never()
            .unwrap();
        self.load_settings_into_store(text, cx);
    }

    fn load_settings_into_store(&self, text: &str, cx: &mut TestAppContext) {
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(text, cx).result().ok();
            })
        });
    }

    async fn settings_text(&self) -> String {
        self.fs.load(paths::settings_file()).await.unwrap()
    }

    /// The texts of the backups, newest first.
    async fn backups(&self) -> Vec<String> {
        let mut texts = Vec::new();
        for slot in 0..4 {
            let backup = self.state_dir.join(format!("backups/settings.{slot}.json"));
            texts.extend(self.fs.load(&backup).await.ok());
        }
        texts
    }

    async fn settings(&self) -> Value {
        parse_document(&self.settings_text().await).unwrap()
    }

    /// The lock of a Zed that is in the middle of a cycle on the same settings file.
    async fn lock_as_another_zed(&self) -> FileLock {
        lock_as_another_zed(self.fs.as_ref(), &self.state_dir)
            .await
            .unwrap()
    }

    fn store_state(&self, state: &SyncState) {
        self.fs
            .insert_file(
                self.state_dir.join("state.json"),
                serde_json::to_vec(state).unwrap(),
            )
            .now_or_never()
            .unwrap();
    }

    fn status(&self, cx: &mut TestAppContext) -> SyncStatus {
        self.engine
            .read_with(cx, |engine, _| engine.status().clone())
    }

    fn decision(&self, cx: &mut TestAppContext) -> Option<PendingDecision> {
        self.engine
            .read_with(cx, |engine, _| engine.pending_decision().cloned())
    }
}

struct SimulatedDevice {
    text: String,
    base: Option<SyncBase>,
}

impl SimulatedDevice {
    fn edit(&mut self, key: &str, value: Option<Value>) {
        let document = parse_document(&self.text).unwrap();
        let mut edited = document.clone();
        set_in(&mut edited, &key.split('/').collect::<Vec<_>>(), value);
        self.text = apply_to_text(&self.text, &document, &edited).unwrap();
    }

    /// Adds or removes one entry, at a place of the list that differs between devices.
    fn edit_exclude_list(&mut self, random: &mut Random) {
        let document = parse_document(&self.text).unwrap();
        let mut entries = get_in(&document, &["settings_sync", "exclude"])
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let entry = json!(format!("/unused_{}", random.below(4)));
        match entries.iter().position(|other| *other == entry) {
            Some(position) => {
                entries.remove(position);
            }
            None => entries.insert(random.below(entries.len() + 1), entry),
        }
        self.edit("settings_sync/exclude", Some(Value::Array(entries)));
    }

    fn plan(&self, spec: &DocumentSpec, cloud: Option<&SyncedSettings>) -> SyncPlan {
        let preview = match plan(input(spec, &self.text, self.base.as_ref(), cloud, None)).unwrap()
        {
            Plan::Sync(plan) => return plan,
            Plan::Choose(preview) => preview,
        };
        let approved = (preview, FirstSyncChoice::Merge);
        sync_plan(plan(input(
            spec,
            &self.text,
            self.base.as_ref(),
            cloud,
            Some(&approved),
        )))
    }

    /// One cycle of the engine. A device that loses the race for the write changes nothing.
    fn sync(&mut self, spec: &DocumentSpec, cloud: &mut Option<SyncedSettings>, loses_race: bool) {
        let fetched = cloud.clone();
        let planned = self.plan(spec, fetched.as_ref());
        if planned.upload && loses_race {
            return;
        }
        let version = match (&fetched, planned.upload) {
            (fetched, true) => {
                let version = fetched.as_ref().map_or(0, |fetched| fetched.version) + 1;
                *cloud = Some(synced(version, spec.schema_epoch, planned.uploaded.clone()));
                version
            }
            (Some(fetched), false) => fetched.version,
            (None, false) => unreachable!("a group without settings takes the local ones"),
        };
        if let Some(new_text) = planned.new_local_text {
            self.text = new_text;
        }
        self.base = Some(SyncBase {
            version,
            schema_epoch: spec.schema_epoch,
            doc: planned.merged,
        });
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % bound as u64) as usize
    }
}

fn test_spec() -> DocumentSpec {
    let block = json!({ "properties": { "theme": {}, "font_size": {} } });
    DocumentSpec {
        schema_epoch: 1,
        classifier: DocumentClassifier::new(json!({
            "properties": {
                "theme": { "type": "string" },
                "font_size": { "type": "number" },
                "terminal": { "properties": {
                    "font_size": {},
                    "shell": {},
                    "env": { "additionalProperties": { "type": "string" } },
                } },
                "languages": { "additionalProperties": {
                    "properties": { "tab_size": {}, "hard_tabs": {} },
                } },
                "servers": { "additionalProperties": {
                    "required": ["command"],
                    "properties": { "command": {}, "args": {}, "env": {} },
                } },
                "tools": { "additionalProperties": {
                    "required": ["command"],
                    "properties": { "command": {}, "args": {} },
                } },
                "settings_sync": { "properties": { "enabled": {}, "exclude": {} } },
                "macos": block,
                "windows": block,
            }
        })),
        built_in_exclusions: Exclusions::from_patterns([
            Vec::from(["settings_sync", "enabled"]),
            Vec::from(["terminal", "env"]),
        ]),
        scopes: Vec::from([Vec::new(), Vec::from(["macos"]), Vec::from(["windows"])]),
        device_bound: &[(&["servers", "*"], &["env"])],
        migrate: |_| Ok(None),
        settings_error: |_| None,
    }
}

fn rename_colour_to_theme(text: &str) -> Result<Option<String>> {
    let mut document = parse_document(text)?;
    let Some(colour) = document
        .as_object_mut()
        .and_then(|object| object.remove("colour"))
    else {
        return Ok(None);
    };
    document["theme"] = colour;
    Ok(Some(serde_json::to_string(&document)?))
}

fn input<'a>(
    spec: &'a DocumentSpec,
    local_text: &'a str,
    base: Option<&'a SyncBase>,
    remote: Option<&'a SyncedSettings>,
    approved: Option<&'a (Arc<FirstSyncPreview>, FirstSyncChoice)>,
) -> PlanInput<'a> {
    PlanInput {
        spec,
        group_id: "group",
        local_text,
        base,
        remote,
        approved,
    }
}

fn plan_error(planned: Result<Plan, PlanError>) -> String {
    match planned {
        Ok(_) => panic!("expected a refusal"),
        Err(error) => error.to_string(),
    }
}

fn not_a_pointer(entry: &str) -> String {
    format!(
        "settings_sync.exclude holds {}, which is not a JSON pointer such as \"/proxy\", \
         or covers the exclude list itself",
        json!(entry)
    )
}

fn sync_plan(planned: Result<Plan, PlanError>) -> SyncPlan {
    match planned {
        Ok(Plan::Sync(plan)) => plan,
        Ok(Plan::Choose(_)) => panic!("expected a sync, got a choice"),
        Err(error) => panic!("expected a sync, got {error}"),
    }
}

fn synced(version: u64, schema_epoch: u64, doc: Value) -> SyncedSettings {
    SyncedSettings {
        version,
        schema_epoch,
        doc,
        provenance: BTreeMap::new(),
    }
}

fn conflict(pointer: &str, local: Option<Value>, remote: Option<Value>) -> Conflict {
    Conflict {
        path: SyncPath::parse(pointer).unwrap(),
        local,
        remote,
    }
}

const SECRET_KEYS: [&str; 4] = ["env", "custom_headers", "api_key", "headers"];

/// The paths of the settings that the schema names, with `*` for a key that the user
/// chooses, down to the settings that hold secrets.
fn collect_schema_paths(
    root: &Value,
    schema: &Value,
    path: Vec<String>,
    found: &mut Vec<Vec<String>>,
) {
    if path.len() > 6 {
        return;
    }
    let mut schema = schema;
    while let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let Some(definition) = root.pointer(reference.trim_start_matches('#')) else {
            return;
        };
        schema = definition;
    }
    for keyword in ["anyOf", "oneOf", "allOf"] {
        for branch in schema
            .get(keyword)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            collect_schema_paths(root, branch, path.clone(), found);
        }
    }
    let properties = schema.get("properties").and_then(Value::as_object);
    for (key, child) in properties.into_iter().flatten() {
        let child_path = path
            .iter()
            .cloned()
            .chain([key.clone()])
            .collect::<Vec<_>>();
        found.push(child_path.clone());
        if !SECRET_KEYS.contains(&key.as_str()) {
            collect_schema_paths(root, child, child_path, found);
        }
    }
    if let Some(additional) = schema
        .get("additionalProperties")
        .filter(|value| value.is_object())
    {
        let child_path = path
            .iter()
            .cloned()
            .chain([String::from("*")])
            .collect::<Vec<_>>();
        found.push(child_path.clone());
        collect_schema_paths(root, additional, child_path, found);
    }
}
