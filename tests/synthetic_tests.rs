use coderabbit_steward::coverage::FileCoverageState;
use coderabbit_steward::synthetic::{
    GitTreePatchEntry, area_for_path, build_base_tree_entries, build_base_tree_patch_entries,
    select_proactive_batch,
};
use jiff::Timestamp;
use std::collections::HashMap;

#[test]
fn selects_highest_priority_area_and_builds_delta_base_tree() {
    let now: Timestamp = "2026-11-25T00:00:00Z".parse().unwrap();
    let files = vec![
        FileCoverageState {
            path: "README.md".into(),
            reviewed_blob: Some("blob_readme".into()),
            current_blob: None,
            reviewed_commit: Some("c1".into()),
            by: Some("pr".into()),
            unreviewed_lines: 0,
            unreviewed_since: None,
            excluded: false,
        },
        FileCoverageState {
            path: "src/auth.rs".into(),
            reviewed_blob: Some("blob_auth_old".into()),
            current_blob: None,
            reviewed_commit: Some("c1".into()),
            by: Some("pr".into()),
            unreviewed_lines: 80,
            unreviewed_since: Some("2026-11-20T00:00:00Z".into()),
            excluded: false,
        },
        FileCoverageState {
            path: "src/new_mod.rs".into(),
            reviewed_blob: None,
            current_blob: None,
            reviewed_commit: None,
            by: None,
            unreviewed_lines: 120,
            unreviewed_since: Some("2026-11-21T00:00:00Z".into()),
            excluded: false,
        },
        FileCoverageState {
            path: "docs/guide.md".into(),
            reviewed_blob: None,
            current_blob: None,
            reviewed_commit: None,
            by: None,
            unreviewed_lines: 15,
            unreviewed_since: Some("2026-11-24T00:00:00Z".into()),
            excluded: false,
        },
    ];

    assert_eq!(area_for_path("src/auth.rs"), "src");
    assert_eq!(area_for_path("README.md"), "root");

    let batch = select_proactive_batch(&files, now, 50, 2000).expect("batch should be selected");
    assert_eq!(batch.area, "src");
    assert_eq!(batch.files.len(), 2);

    let head_entries = vec![
        ("README.md".into(), "100644".into(), "blob".into(), "blob_readme".into()),
        ("src/auth.rs".into(), "100644".into(), "blob".into(), "blob_auth_new".into()),
        ("src/new_mod.rs".into(), "100644".into(), "blob".into(), "blob_new_mod".into()),
        ("docs/guide.md".into(), "100644".into(), "blob".into(), "blob_guide".into()),
        ("vendor/sub".into(), "160000".into(), "commit".into(), "sub_commit_sha".into()),
    ];

    let base_tree = build_base_tree_entries(&head_entries, &batch.files, &HashMap::new());
    // Unchanged files and submodules stay at head entry for full context
    assert!(base_tree.iter().any(|e| e.path == "README.md" && e.sha == "blob_readme"));
    assert!(base_tree.iter().any(|e| e.path == "docs/guide.md" && e.sha == "blob_guide"));
    assert!(base_tree.iter().any(|e| e.path == "vendor/sub" && e.entry_type == "commit" && e.sha == "sub_commit_sha"));
    // Previously reviewed batch file reverts to reviewed_blob (diff = only unreviewed delta)
    assert!(base_tree.iter().any(|e| e.path == "src/auth.rs" && e.sha == "blob_auth_old"));
    // Never-reviewed batch file is omitted from base tree (diff = whole file)
    assert!(!base_tree.iter().any(|e| e.path == "src/new_mod.rs"));
}

#[test]
fn base_tree_and_patch_preserve_reviewed_modes_for_exec_and_symlinks() {
    let batch = vec![
        FileCoverageState {
            path: "bin/run.sh".into(),
            reviewed_blob: Some("blob_run".into()),
            current_blob: Some("blob_run".into()),
            reviewed_commit: Some("c_prev".into()),
            by: Some("pr".into()),
            unreviewed_lines: 1,
            unreviewed_since: None,
            excluded: false,
        },
        FileCoverageState {
            path: "config/link".into(),
            reviewed_blob: Some("blob_link".into()),
            current_blob: Some("blob_link".into()),
            reviewed_commit: Some("c_prev".into()),
            by: Some("pr".into()),
            unreviewed_lines: 1,
            unreviewed_since: None,
            excluded: false,
        },
        FileCoverageState {
            path: "src/fresh.rs".into(),
            reviewed_blob: None,
            current_blob: Some("blob_fresh".into()),
            reviewed_commit: None,
            by: None,
            unreviewed_lines: 20,
            unreviewed_since: None,
            excluded: false,
        },
        FileCoverageState {
            path: "src/unchanged.rs".into(),
            reviewed_blob: Some("blob_same".into()),
            current_blob: Some("blob_same".into()),
            reviewed_commit: Some("c_prev".into()),
            by: Some("pr".into()),
            unreviewed_lines: 1,
            unreviewed_since: None,
            excluded: false,
        },
    ];

    let head_entries = vec![
        ("bin/run.sh".into(), "100755".into(), "blob".into(), "blob_run".into()),
        ("config/link".into(), "120000".into(), "blob".into(), "blob_link".into()),
        ("src/fresh.rs".into(), "100644".into(), "blob".into(), "blob_fresh".into()),
        ("src/unchanged.rs".into(), "100644".into(), "blob".into(), "blob_same".into()),
    ];
    let reviewed_modes = HashMap::from([
        ("bin/run.sh".to_string(), "100644".to_string()),
        ("config/link".to_string(), "100644".to_string()),
        ("src/unchanged.rs".to_string(), "100644".to_string()),
    ]);

    let full_tree = build_base_tree_entries(&head_entries, &batch, &reviewed_modes);
    assert!(full_tree.iter().any(|e| e.path == "bin/run.sh" && e.mode == "100644" && e.sha == "blob_run"));
    assert!(full_tree.iter().any(|e| e.path == "config/link" && e.mode == "100644" && e.sha == "blob_link"));
    assert!(!full_tree.iter().any(|e| e.path == "src/fresh.rs"));

    let head_blobs: HashMap<String, (String, String)> = head_entries
        .iter()
        .map(|(p, m, _, s)| (p.clone(), (m.clone(), s.clone())))
        .collect();
    let patch = build_base_tree_patch_entries(&head_blobs, &batch, &reviewed_modes);
    assert_eq!(
        patch,
        vec![
            GitTreePatchEntry {
                path: "bin/run.sh".into(),
                mode: "100644".into(),
                entry_type: "blob".into(),
                sha: Some("blob_run".into()),
            },
            GitTreePatchEntry {
                path: "config/link".into(),
                mode: "100644".into(),
                entry_type: "blob".into(),
                sha: Some("blob_link".into()),
            },
            GitTreePatchEntry {
                path: "src/fresh.rs".into(),
                mode: "100644".into(),
                entry_type: "blob".into(),
                sha: None,
            },
        ]
    );
    // Never-reviewed entry serializes `sha` as explicit `null` for GitHub `base_tree` deletion.
    let serialized = serde_json::to_value(&patch[2]).unwrap();
    assert!(serialized.get("sha").is_some_and(|v| v.is_null()));
}
