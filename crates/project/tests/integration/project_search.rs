use std::sync::Arc;

use crate::init_test;
use fs::FakeFs;
use project::{
    Project,
    project_search::PathInclusionMatcher,
    search::{SearchQuery, SearchScope},
};
use serde_json::json;
use settings::Settings;
use util::{
    path,
    paths::{PathMatcher, PathStyle},
    rel_path::rel_path,
};
use worktree::WorktreeSettings;

#[gpui::test]
async fn test_path_inclusion_matcher(cx: &mut gpui::TestAppContext) {
    init_test(cx);

    let fs = FakeFs::new(cx.background_executor().clone());
    fs.insert_tree(
        path!("/root"),
        json!({
            ".git": {},
            ".gitignore": "src/data/\nsrc/alias/\n",
            "src": {
                "data": {
                    "main.csv": "field_1,field_2,field_3",
                },
                "lib": {
                    "main.txt": "Are you familiar with fields?",
                },
            },
        }),
    )
    .await;

    fs.insert_symlink(path!("/root/src/alias"), "data".into())
        .await;

    let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
    let worktree = project.read_with(cx, |project, cx| {
        project.worktrees(cx).next().expect("root worktree")
    });
    let (settings, snapshot) = worktree.update(cx, |worktree, cx| {
        let settings_location = worktree.settings_location(cx);
        (
            WorktreeSettings::get(Some(settings_location), cx).clone(),
            worktree.snapshot(),
        )
    });
    let directory = snapshot
        .entry_for_path(rel_path("src/data"))
        .expect("ignored directory");
    let symlink = snapshot
        .entry_for_path(rel_path("src/alias"))
        .expect("ignored symlink");

    let matcher = |files_to_include, skip_symlinks| {
        let include_ignored = true;
        let query = SearchQuery::text(
            "field",
            false,
            false,
            include_ignored,
            files_to_include,
            PathMatcher::default(),
            false,
            SearchScope::Project { skip_symlinks },
        )
        .expect("valid query");
        PathInclusionMatcher::new(Arc::new(query))
    };

    let ordinary = matcher(PathMatcher::default(), false);
    assert!(ordinary.should_scan_gitignored_dir(directory, &snapshot, &settings));
    assert!(ordinary.should_scan_gitignored_dir(symlink, &snapshot, &settings));

    let restricted = matcher(PathMatcher::default(), true);
    assert!(restricted.should_scan_gitignored_dir(directory, &snapshot, &settings));
    assert!(!restricted.should_scan_gitignored_dir(symlink, &snapshot, &settings));

    let files_to_include = PathMatcher::new(["src/lib"], PathStyle::Unix).expect("valid glob");
    let filtered = matcher(files_to_include, false);
    assert!(!filtered.should_scan_gitignored_dir(directory, &snapshot, &settings));
}
