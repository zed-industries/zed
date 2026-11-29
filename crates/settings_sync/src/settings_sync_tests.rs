use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use cloud_api_client::{ClientApiError, SyncedSettings, SyncedSettingsGroupTarget};
use feature_flags::FeatureFlagAppExt as _;
use fs::{FakeFs, FileLockKind, Fs as _, RemoveOptions};
use futures::FutureExt as _;
use gpui::{AppContext as _, Entity, TestAppContext, UpdateGlobal as _};
use http_client::StatusCode;
use indoc::indoc;
use serde_json::{Value, json};
use settings::SettingsStore;

use crate::classifier::DocumentClassifier;
use crate::document::{
    BUILT_IN_SETTINGS_EXCLUSIONS, DocumentSpec, FirstSyncChoice, FirstSyncPreview, Plan, PlanError,
    PlanInput, SCHEMA_EPOCH_BUMPS, SyncBase, SyncPlan, keep_exclusions_through_migration, plan,
    restored_text, reverted_text,
};
use crate::engine::{
    BACKUPS_LOCK_TIMEOUT, EraseScope, MAX_PUSH_ATTEMPTS, PendingDecision, RECONCILE_INTERVAL,
    RETRY_INITIAL_DELAY, SYNC_DEBOUNCE, SettingsSyncEngine, StopReason, SyncConflict, SyncState,
    SyncStatus, load_state,
};
use crate::merge::{
    Conflict, Exclusions, Node, apply_to_text, canonical, diff, get_in, merge, parse_document,
    set_in, target, view,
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
            "null members, empty containers and the device switch are not synced",
            json!({
                "theme": null,
                "terminal": {},
                "languages": { "Rust": { "tab_size": null } },
                "settings_sync": { "enabled": true },
                "font_size": 15.0,
            }),
            json!([]),
            json!({ "font_size": 15 }),
        ),
        (
            "an exclusion covers its subtree and leaves siblings",
            json!({ "terminal": { "env": { "TOKEN": "secret" }, "font_size": 12.5 }, "theme": "One" }),
            json!(["/theme"]),
            json!({ "terminal": { "font_size": 12.5 }, "settings_sync": { "exclude": ["/theme"] } }),
        ),
        (
            "an exclusion splits an atomic value, a wildcard matches one key",
            json!({ "servers": {
                "a": { "command": "run", "env": { "KEY": "secret" }, "args": [1.0, null] },
                "env": { "command": "env" },
            } }),
            json!([]),
            json!({ "servers": { "a": { "command": "run", "args": [1, null] }, "env": { "command": "env" } } }),
        ),
        (
            "a pointer into a list keeps the whole list, one into a scalar keeps nothing",
            json!({ "unknown": { "list": ["a", "b"], "scalar": 1, "a/b": { "~c": 1, "d": 2 } } }),
            json!([
                "/unknown/list/0",
                "/unknown/scalar/unit",
                "/unknown/a~1b/~0c",
                "/unknown/list/0"
            ]),
            json!({
                "unknown": { "scalar": 1, "a/b": { "d": 2 } },
                "settings_sync": { "exclude": ["/unknown/a~1b/~0c", "/unknown/list/0", "/unknown/scalar/unit"] },
            }),
        ),
        (
            "values that the schema does not describe are leaves, null members inside go",
            json!({ "unknown": { "nested": {}, "gone": null, "float": 0.30000000000000004 } }),
            json!([]),
            json!({ "unknown": { "nested": {}, "float": 0.3 } }),
        ),
    ];
    for (name, mut document, exclude, expected) in cases {
        if exclude != json!([]) {
            document["settings_sync"] = json!({ "exclude": exclude });
        }
        let exclusions = spec.exclusions(Some(&exclude));
        let root = Node::root(&spec.classifier, &exclusions);
        assert_eq!(view(&root, &document), expected, "{name}");
    }
}

#[test]
fn test_canonical_numbers_survive_json_round_trips() {
    let spec = test_spec();
    let exclusions = Exclusions::default();
    let root = Node::root(&spec.classifier, &exclusions);
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    for round in 0..200_000 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let float = match round % 3 {
            0 => f64::from_bits(state),
            1 => (state % 1_000_000_007) as f64 / 1e7,
            _ => {
                ((state >> 11) as f64 / (1u64 << 53) as f64) * 10f64.powi((state % 60) as i32 - 30)
            }
        };
        if !float.is_finite() {
            continue;
        }
        let uploaded = view(&root, &json!({ "font_size": float }));
        let text = serde_json::to_string(&uploaded).unwrap();
        let read_by_serde_json = serde_json::from_str::<Value>(&text).unwrap();
        let read_as_settings = parse_document(&text).unwrap();
        assert_eq!(
            (
                canonical(&read_by_serde_json),
                view(&root, &read_by_serde_json),
                view(&root, &read_as_settings)
            ),
            (uploaded.clone(), uploaded.clone(), uploaded),
            "{float:e}"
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
            Vec::from([("/languages/Rust/tab_size", Some(json!(8)), None)]),
        ),
        (
            "an atomic value merges as a whole, unless an exclusion splits it",
            json!({ "tools": { "a": { "command": "one", "args": [] } }, "servers": { "a": { "command": "one", "args": [] } } }),
            json!({ "tools": { "a": { "command": "two", "args": [] } }, "servers": { "a": { "command": "two", "args": [] } } }),
            json!({ "tools": { "a": { "command": "one", "args": ["-v"] } }, "servers": { "a": { "command": "one", "args": ["-v"] } } }),
            json!({ "tools": { "a": { "command": "one", "args": ["-v"] } }, "servers": { "a": { "command": "two", "args": ["-v"] } } }),
            Vec::from([(
                "/tools/a",
                Some(json!({ "command": "two", "args": [] })),
                Some(json!({ "command": "one", "args": ["-v"] })),
            )]),
        ),
        (
            "a scalar in place of a container is one value",
            json!({ "terminal": { "shell": "zsh" } }),
            json!({ "terminal": { "shell": "zsh", "font_size": 12 } }),
            json!({ "terminal": "broken" }),
            json!({ "terminal": "broken" }),
            Vec::from([(
                "/terminal",
                Some(json!({ "shell": "zsh", "font_size": 12 })),
                Some(json!("broken")),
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
            "private": { "command": "run", "env": { "KEY": "secret" } }
          },
          "unused": null
        }
    "#};
    let document = parse_document(text).unwrap();
    let exclusions = spec.exclusions(None);
    let root = Node::root(&spec.classifier, &exclusions);
    assert_eq!(
        target(&root, &document, &view(&root, &document)),
        document,
        "a document is the target of its own view"
    );

    let desired = json!({
        "theme": "Two",
        "font_size": 15,
        "terminal": "broken",
        "servers": { "private": { "command": "walk" }, "other": { "command": "new" } },
        "macos": { "font_size": 16 },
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
                "Rust": {
                  // the last synced key of this block

                }
              },
              "servers": {
                "other": {
                  "command": "new"
                },
                "private": { "command": "walk", "env": { "KEY": "secret" } }
              },
              "unused": null
            }"#}
    );
    assert_eq!(
        view(&root, &target_document),
        json!({
            "theme": "Two",
            "font_size": 15,
            "terminal": { "shell": "zsh" },
            "servers": { "private": { "command": "walk" }, "other": { "command": "new" } },
            "macos": { "font_size": 16 },
        }),
        "a value that is no object does not replace one that holds excluded settings"
    );

    let text = r#"{ "unknown": { "kept": null, "value": 1 } }"#;
    let document = parse_document(text).unwrap();
    let target_document = target(&root, &document, &json!({ "unknown": { "value": 2 } }));
    assert_eq!(
        apply_to_text(text, &document, &target_document).unwrap(),
        r#"{ "unknown": { "kept": null, "value": 2 } }"#,
        "a null member, which sync does not see, stays where it is"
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
    let errors = [
        r#"{ "theme": "One", "theme": "Two" }"#,
        r#"{ "terminal": { "shell": "zsh", "shell": "fish" } }"#,
        r#"["theme"]"#,
        r#"{ "theme": "#,
    ]
    .map(|text| parse_document(text).is_err());
    assert_eq!(errors, [true; 4]);
    assert_eq!(
        parse_document("// only a comment\n{ \"theme\": \"One\", /* trailing */ }").unwrap(),
        json!({ "theme": "One" })
    );

    // The editing function takes a key like `#1` for a place in a list, and leaves
    // `"macos": null` behind when it also removes a number written with `e+`.
    let edits = [
        (
            r#"{ "languages": { "Rust": { "tab_size": 4 } } }"#,
            json!({ "languages": { "Rust": { "tab_size": 4 }, "#1": { "tab_size": 2 } } }),
        ),
        (r#"{"font_size":1e+29,"macos":7}"#, json!({})),
    ]
    .map(|(text, target)| {
        let document = parse_document(text).unwrap();
        apply_to_text(text, &document, &target).map_err(|error| error.to_string())
    });
    let refused = || {
        Err(String::from(
            "the edited settings do not hold the expected values",
        ))
    };
    assert_eq!(edits, [refused(), refused()]);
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
        json!({ "theme": "Cloud", "terminal": null }),
    );
    let Plan::Choose(preview) = plan(input(&spec, local_text, None, Some(&remote), None)).unwrap()
    else {
        panic!("differing sides need a choice");
    };
    let changes = |choice: FirstSyncChoice| {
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
            changes(FirstSyncChoice::Merge),
            changes(FirstSyncChoice::KeepCloud),
            changes(FirstSyncChoice::KeepLocal),
        ],
        [
            (
                Vec::from([(String::from("/theme"), Some(json!("Cloud")))]),
                Vec::from([
                    (String::from("/terminal/font_size"), Some(json!(14))),
                    (String::from("/settings_sync/exclude"), exclude.clone()),
                ]),
            ),
            (
                Vec::from([
                    (String::from("/theme"), Some(json!("Cloud"))),
                    (String::from("/terminal/font_size"), None),
                ]),
                Vec::from([(String::from("/settings_sync/exclude"), exclude.clone())]),
            ),
            (
                Vec::new(),
                Vec::from([
                    (String::from("/theme"), Some(json!("Local"))),
                    (String::from("/terminal/font_size"), Some(json!(14))),
                    (String::from("/settings_sync/exclude"), exclude),
                ]),
            ),
        ]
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

    let local_text =
        r#"{ "theme": "One", "font_size": 14, "settings_sync": { "exclude": ["/theme"] } }"#;
    let remote = synced(1, spec.schema_epoch, base.doc.clone());
    let pushed = sync_plan(plan(input(
        &spec,
        local_text,
        Some(&base),
        Some(&remote),
        None,
    )));
    assert_eq!(
        (pushed.merged, pushed.upload, pushed.new_local_text),
        (
            json!({ "font_size": 14, "settings_sync": { "exclude": ["/theme"] } }),
            true,
            None,
        ),
        "a new exclusion takes the value out of the cloud with the same push"
    );
    assert_eq!(
        pushed
            .exclusions
            .iter()
            .filter(
                |pointer| ["/theme", "/terminal/env", "/servers/*/env"].contains(&pointer.as_str())
            )
            .count(),
        3
    );

    let local_text = r#"{ "terminal": { "shell": "zsh", "env": { "TOKEN": "secret" } } }"#;
    let base = SyncBase {
        version: 1,
        schema_epoch: spec.schema_epoch,
        doc: json!({ "terminal": { "shell": "bash" } }),
    };
    let remote = synced(2, spec.schema_epoch, json!({ "terminal": "broken" }));
    let kept = sync_plan(plan(input(
        &spec,
        local_text,
        Some(&base),
        Some(&remote),
        None,
    )));
    assert_eq!(
        (
            kept.merged,
            kept.upload,
            kept.new_local_text,
            kept.conflicts
        ),
        (
            json!({ "terminal": { "shell": "zsh" } }),
            true,
            None,
            Vec::new()
        ),
        "a value without room for this device's excluded settings is replaced in the cloud"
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
    let foreign = synced(
        1,
        spec.schema_epoch,
        json!({ "theme": "One", "settings_sync": { "exclude": ["/*"] } }),
    );
    assert_eq!(
        plan_error(plan(input(&spec, "{}", None, Some(&foreign), None))),
        format!("the synced settings of this group: {}", not_a_pointer("/*")),
        "an exclusion from the cloud that this Zed cannot apply stops it before any upload"
    );
    let unloadable_spec = DocumentSpec {
        is_loadable: |text| !text.contains("unloadable"),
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
        "the synced settings hold a value that this Zed cannot load, \
         correct that value or update this Zed",
        "a value that would make Zed drop the whole settings file is not written"
    );
    assert_eq!(
        restored_text(
            &unloadable_spec,
            r#"{ "theme": "One" }"#,
            spec.schema_epoch,
            &unloadable.doc
        )
        .map_err(|error| error.to_string()),
        Err(String::from(
            "the synced settings hold a value that this Zed cannot load, \
             correct that value or update this Zed"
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

    let newer = synced(3, 3, json!({ "theme": "One" }));
    assert_eq!(
        plan_error(plan(input(
            &spec,
            local_text,
            Some(&base),
            Some(&newer),
            None
        ))),
        PlanError::UpdateRequired.to_string()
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
        parse_document(&restored_text(&spec, text, spec.schema_epoch, &revision).unwrap()).unwrap(),
        json!({
            "theme": "Old",
            "terminal": { "env": { "TOKEN": "secret" } },
            "settings_sync": { "enabled": true, "exclude": ["/font_size", "/theme_fallback"] },
            "font_size": 15,
            "macos": { "theme": "Old" },
        }),
        "a restore keeps excluded values and every exclusion"
    );
    assert_eq!(
        restored_text(&spec, text, spec.schema_epoch + 1, &revision)
            .map_err(|error| error.to_string()),
        Err(PlanError::UpdateRequired.to_string())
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
    let extended = keep_exclusions_through_migration(original, migrated).unwrap();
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
    assert_eq!(
        (SCHEMA_EPOCH_BUMPS, pointers.join(" ")),
        (
            0,
            String::from(
                "/settings_sync/enabled /proxy /edit_predictions/copilot/proxy \
                 /edit_predictions/copilot/proxy_no_verify /server_url /credentials_url \
                 /ssh_connections /wsl_connections /dev_container_connections \
                 /audio/experimental.input_audio_device /audio/experimental.output_audio_device \
                 /terminal/env /lsp/*/binary/env /dap/*/env /context_servers/*/env \
                 /context_servers/*/command/env /context_servers/*/headers \
                 /context_servers/*/oauth /context_servers/*/settings /agent_servers/*/env \
                 /agent/sandbox_permissions /agent/tool_permissions \
                 /language_models/*/api_key /language_models/*/custom_headers \
                 /language_models/openai_compatible/*/custom_headers \
                 /language_models/anthropic_compatible/*/custom_headers"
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
            "merge again",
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
    let synced = view(&root, &settings);
    assert_eq!(
        synced,
        json!({
            "buffer_font_size": 15,
            "macos": { "buffer_font_size": 16 },
            "languages": { "Rust": { "tab_size": 4 } },
            "buffer_font_features": { "calt": false },
            "profiles": { "Presenting": { "settings": { "buffer_font_size": 22 } } },
            "terminal": { "font_size": 12 },
            "lsp": { "gopls": { "binary": { "path": "gopls" } } },
            "context_servers": { "private": { "command": "server", "args": ["--fast"] } },
            "language_models": {
                "openai": { "api_url": "https://example.com", "available_models": [{ "name": "model" }] },
                "openai_compatible": { "Custom": { "api_url": "https://example.com" } },
            },
        })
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
            "/lsp/gopls/binary/path",
            "/context_servers/private/command",
            "/context_servers/private/args",
            "/language_models/openai/api_url",
            "/language_models/openai/available_models",
            "/language_models/openai_compatible/Custom/api_url",
        ]
    );

    let mut secret_paths = Vec::new();
    collect_secret_paths(
        spec.classifier.root_schema(),
        spec.classifier.root_schema(),
        Vec::new(),
        &mut secret_paths,
    );
    let uncovered = secret_paths
        .iter()
        .filter(|path| {
            let mut probe = json!("secret");
            for key in path.iter().rev() {
                probe = json!({ key.as_str(): probe });
            }
            view(&root, &probe) != json!({})
        })
        .collect::<Vec<_>>();
    assert_eq!(
        (secret_paths.len() > 10, uncovered),
        (true, Vec::<&Vec<String>>::new()),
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
                    _ => json!(format!("{seed}-{step}")),
                });
                devices[device_index].edit(key, value.clone());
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

        let exclusions = spec.exclusions(None);
        let root = Node::root(&spec.classifier, &exclusions);
        let cloud = cloud.unwrap();
        let views = devices
            .iter()
            .map(|device| view(&root, &parse_document(&device.text).unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(
            views,
            vec![cloud.doc.clone(); 3],
            "seed {seed}: devices diverged"
        );
        for (key, (editors, last_value)) in edits {
            if editors.len() == 1 {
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
    device
        .engine
        .update(cx, |engine, cx| engine.handle_remote_invalidated(cx));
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
    assert!(
        matches!(device.decision(cx), Some(PendingDecision::FirstSync(_))),
        "what another device uploaded since is compared like a first sync"
    );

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
        "a move to another group combines the settings like a first sync"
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
    device
        .engine
        .update(cx, |engine, cx| engine.handle_remote_invalidated(cx));
    device.settle(cx);
    assert_eq!(
        (device.decision(cx), backend.pushes().len()),
        (Some(CONSENT_AFTER_REMOVAL), 1),
        "a device that waits for its first sync does not fill an erased group either"
    );
    device.accept_consent(cx).await;

    crate::server::SettingsSyncServer::remove_host(other.as_ref(), &other_identity, "device")
        .await
        .unwrap();
    device
        .engine
        .update(cx, |engine, cx| engine.handle_remote_invalidated(cx));
    device.settle(cx);
    assert_eq!(device.decision(cx), Some(CONSENT_AFTER_REMOVAL));
}

#[gpui::test]
async fn test_what_stops_sync_and_what_it_retries(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    let enabled =
        |settings: &str| format!(r#"{{ {settings}, "settings_sync": {{ "enabled": true }} }}"#);
    let pushes = backend.pushes().len();
    let state = load_state(device.fs.as_ref(), &device.state_dir).await;

    let invalid_texts = [
        r#"{ "theme": "Two", "theme": "Three", "settings_sync": { "enabled": true } }"#.to_string(),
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
                load_state(device.fs.as_ref(), &device.state_dir).await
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
    device.remote_changed(&group_id, 3, cx);
    device.settle(cx);
    assert_eq!(
        (device.status(cx), device.settings().await["theme"].clone()),
        (
            SyncStatus::Stopped(StopReason::UpdateRequired),
            json!("Two")
        ),
        "settings of a newer Zed are not applied"
    );
    backend.set_schema_epoch(&group_id, DocumentSpec::user_settings().schema_epoch);
    cx.executor().advance_clock(RECONCILE_INTERVAL);
    device.settle(cx);
    assert_eq!(
        (device.status(cx), device.settings().await["theme"].clone()),
        (SyncStatus::Synced, json!("Newer")),
        "a missed change is picked up by the periodic sync"
    );

    let state = load_state(device.fs.as_ref(), &device.state_dir).await;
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
    let state = load_state(device.fs.as_ref(), &device.state_dir).await;
    let mut ahead = state.clone();
    if let Some(base) = &mut ahead.base {
        base.version += 1;
    }
    device.store_state(&ahead);
    device.write_settings(&enabled(r#""theme": "Local""#), cx);
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            device.settings().await["theme"].clone(),
            backend.pushes().len()
        ),
        (
            SyncStatus::Failed(
                "the cloud answered with an older version of the synced settings".into()
            ),
            json!("Local"),
            pushes
        ),
        "an answer that is older than what this device merged before is not merged"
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
    assert_eq!(device.status(cx), SyncStatus::SignedOut);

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
            load_state(device.fs.as_ref(), &device.state_dir).await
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
    device.engine.update(cx, |engine, _| engine.refresh());
    device.settle(cx);
    assert_eq!(
        (
            device.status(cx),
            backend.pushes().len(),
            load_state(device.fs.as_ref(), &device.state_dir).await
        ),
        (SyncStatus::Off, 1, no_sync),
        "a deleted settings file is not an edit that removes every setting"
    );

    device
        .fs
        .insert_file(paths::settings_file(), Vec::new())
        .await;
    device.engine.update(cx, |engine, _| engine.refresh());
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
    let synced = load_state(device.fs.as_ref(), &device.state_dir).await;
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
            device.status(cx),
            backend.fetch_count(),
            load_state(device.fs.as_ref(), &device.state_dir).await,
        ),
        (SyncStatus::Off, fetch_count, synced),
        "nothing is requested or reported, and the device stays ready to sync"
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
async fn test_settings_that_zed_rejects_do_not_fail_the_sync(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    backend.write(&group_id, "other", json!({ "theme": "Theirs" }));

    device.write_settings(
        r#"{ "theme": "Mine", "vim_mode": "yes", "settings_sync": { "enabled": true } }"#,
        cx,
    );
    device.settle(cx);
    let conflicts = device
        .engine
        .read_with(cx, |engine, _| engine.conflicts().to_vec());
    assert_eq!(
        (device.status(cx), device.settings().await, conflicts),
        (
            SyncStatus::Synced,
            json!({ "theme": "Theirs", "vim_mode": "yes", "settings_sync": { "enabled": true } }),
            Vec::from([SyncConflict {
                conflict: conflict("/theme", Some(json!("Mine")), Some(json!("Theirs"))),
                changed_by: None,
            }]),
        ),
        "the write happened, although Zed reports an error for the value it cannot read"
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

    device
        .engine
        .update(cx, |engine, cx| {
            engine.erase_cloud_data(EraseScope::Group, cx)
        })
        .await
        .unwrap();
    device.settle(cx);
    assert_eq!(
        (
            backend.document(&group_id),
            device.settings().await["settings_sync"]["enabled"].clone(),
            device.status(cx),
            load_state(device.fs.as_ref(), &device.state_dir).await,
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
            .read_with(cx, |engine, _| engine.is_first_sync_approved())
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
}

#[gpui::test]
async fn test_sync_state_of_another_account_is_not_used(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let state = load_state(device.fs.as_ref(), &device.state_dir).await;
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
    let state = load_state(device.fs.as_ref(), &device.state_dir).await;
    device.store_state(&SyncState {
        schema_epoch: state.schema_epoch - 1,
        ..state.clone()
    });

    let signed_out = FakeSettingsSyncServer::new(backend.clone(), "device");
    signed_out.sign_out();
    let _newer_zed = cx.update(|cx| {
        cx.new(|cx| {
            SettingsSyncEngine::new(signed_out, device.fs.clone(), device.state_dir.clone(), cx)
        })
    });
    cx.run_until_parked();
    assert_eq!(
        load_state(device.fs.as_ref(), &device.state_dir).await,
        state,
        "an older Zed that shares the file finds the newer schema epoch and stops"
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
    // A number that JSON does not read back as it wrote it.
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
        cx.set_staff(true);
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
async fn test_number_that_changes_on_its_way_through_the_cloud_does_not_stop_sync(
    cx: &mut TestAppContext,
) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    // The three reads of a document between two devices give this number another 15th digit.
    let device = TestDevice::synced(&backend, r#"{ "a_number": 9.8098e-19 }"#, cx).await;
    let pushes = backend.pushes().len();
    for _ in 0..3 {
        cx.executor().advance_clock(RECONCILE_INTERVAL);
        device.settle(cx);
    }
    assert_eq!(
        (
            device.status(cx),
            backend.pushes().len() - pushes,
            device.backups().await.len()
        ),
        (SyncStatus::Synced, 0, 1),
        "the device takes the number as the cloud holds it, once, and uploads nothing for it"
    );
}

#[gpui::test]
async fn test_settings_write_waits_for_another_zed_only_so_long(cx: &mut TestAppContext) {
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    let backups_dir = device.state_dir.join("backups");
    device.fs.create_dir(&backups_dir).await.unwrap();
    // Another Zed that hangs in the middle of its write.
    let lock = device
        .fs
        .lock_file(&backups_dir.join("lock"), FileLockKind::Exclusive)
        .await
        .unwrap();

    let version = backend.write(&group_id, "other", json!({ "theme": "Two" }));
    device.remote_changed(&group_id, version, cx);
    cx.executor().advance_clock(SYNC_DEBOUNCE);
    cx.run_until_parked();
    let fetches = backend.fetch_count();
    cx.executor().advance_clock(BACKUPS_LOCK_TIMEOUT);
    cx.run_until_parked();
    assert_eq!(
        (
            device.status(cx),
            device.settings().await["theme"].clone(),
            backend.fetch_count() - fetches
        ),
        (
            SyncStatus::Failed(
                "writing synced settings: another Zed is writing the settings file".into()
            ),
            json!("One"),
            0
        ),
        "the cycle fails, and is tried again as any failed one, instead of starting over"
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
async fn test_lost_upload_is_looked_up_in_the_history_of_its_group(cx: &mut TestAppContext) {
    let enabled =
        |settings: &str| format!(r#"{{ {settings}, "settings_sync": {{ "enabled": true }} }}"#);
    // The cloud keeps 20 versions: after 19 newer ones the upload is still among them.
    for (newer_versions, theme_that_wins, conflicts) in [(19, "Three", 0), (20, "Two", 1)] {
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
            (
                json!(theme_that_wins),
                Some(json!(theme_that_wins)),
                conflicts
            ),
            "{newer_versions} newer versions"
        );
    }

    // The device is moved to another group, which has a version of that number too,
    // between the two requests of the cycle that looks its upload up.
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let device = TestDevice::synced(&backend, r#"{ "theme": "One" }"#, cx).await;
    let group_id = backend.hosts()[0].group_id.clone();
    let other_group = backend.write_as_new_host("elsewhere", json!({ "theme": "Elsewhere" }));
    backend.write(&other_group, "elsewhere", json!({ "theme": "Elsewhere 2" }));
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
        "a version of another group is not taken for the upload"
    );
}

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
            cx.set_staff(true);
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
        self.engine
            .update(cx, |engine, cx| engine.join_group(group, label, cx))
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
                *cloud = Some(synced(version, spec.schema_epoch, planned.merged.clone()));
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
                "languages": { "additionalProperties": { "properties": { "tab_size": {} } } },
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
            Vec::from(["servers", "*", "env"]),
        ]),
        migrate: |_| Ok(None),
        is_loadable: |_| true,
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

fn collect_secret_paths(
    root: &Value,
    schema: &Value,
    path: Vec<String>,
    found: &mut Vec<Vec<String>>,
) {
    const SECRET_KEYS: [&str; 4] = ["env", "custom_headers", "api_key", "headers"];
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
            collect_secret_paths(root, branch, path.clone(), found);
        }
    }
    let properties = schema.get("properties").and_then(Value::as_object);
    for (key, child) in properties.into_iter().flatten() {
        let child_path = path
            .iter()
            .cloned()
            .chain([key.clone()])
            .collect::<Vec<_>>();
        if SECRET_KEYS.contains(&key.as_str()) {
            found.push(child_path);
        } else {
            collect_secret_paths(root, child, child_path, found);
        }
    }
    if let Some(additional) = schema
        .get("additionalProperties")
        .filter(|value| value.is_object())
    {
        let child_path = path.iter().cloned().chain([String::from("any")]).collect();
        collect_secret_paths(root, additional, child_path, found);
    }
}

include!("/private/tmp/claude-501/-Users-someonetoignore-work-zed-zed--delta-worktrees-3jw3p49yh6am-zed/b02a74e4-1ce1-43a1-ba5b-547db3ba8af5/scratchpad/review-r10-core/review_tests_1.rs");
