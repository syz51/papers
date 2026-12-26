//! `papers registry remove <key>` deletes entries whose key is no longer given
//! by the source (notes or catalogue), preserves every other entry and its
//! texts unchanged, and refuses with exit 1 when the source still gives a key.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn project(name: &str, config: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("papers-remove-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("notes")).unwrap();
    std::fs::write(
        dir.join("research.toml"),
        format!("[papers]\nregistry = \"refs.jsonl\"\n{config}"),
    )
    .unwrap();
    dir
}

fn papers(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_papers"))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run papers")
}

fn write_note(dir: &Path, key: &str, title: &str, url: &str) {
    std::fs::write(
        dir.join(format!("notes/{key}.md")),
        format!("---\nid: {key}\ntitle: {title}\nauthors: [Ann Lee]\nyear: 2025\nurl: {url}\nstatus: read\n---\n"),
    )
    .unwrap();
}

fn entries(dir: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(dir.join("refs.jsonl"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn check_rules(dir: &Path) -> Vec<String> {
    let out = papers(dir, &["registry", "check", "--format", "jsonl"]);
    assert!(
        out.status.success(),
        "registry check stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).unwrap()["rule"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

#[test]
fn removes_deleted_note_entry_keeps_other_entries_and_clears_check() {
    let dir = project("deleted-note", "notes = \"notes\"\n");
    write_note(&dir, "keep", "Kept Paper", "https://example.org/keep");
    write_note(&dir, "gone", "Gone Paper", "https://example.org/gone");

    let build = papers(&dir, &["registry", "build"]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );

    // Attach a text to `keep`, plus record verified, abstract, and an unknown
    // extra field so we verify every piece of tool state on other entries stays
    // completely unchanged.
    std::fs::create_dir_all(dir.join("sources/text")).unwrap();
    std::fs::write(
        dir.join("sources/text/keep.txt"),
        "Full text of kept paper.\n",
    )
    .unwrap();
    let attach = papers(
        &dir,
        &[
            "registry",
            "attach",
            "--key",
            "keep",
            "--text",
            "sources/text/keep.txt",
            "--origin",
            "https://example.org/keep.pdf",
        ],
    );
    assert!(
        attach.status.success(),
        "{}",
        String::from_utf8_lossy(&attach.stderr)
    );

    // Add abstract + extra field directly to `keep` to verify unknown fields survive.
    let mut lines: Vec<String> = Vec::new();
    for mut v in entries(&dir) {
        if v["key"] == "keep" {
            v["abstract"] = serde_json::json!("Kept abstract.");
            v["abstract_source"] = serde_json::json!("openalex:W1");
            v["custom_tool_field"] = serde_json::json!({"flag": true});
        }
        lines.push(v.to_string());
    }
    std::fs::write(dir.join("refs.jsonl"), lines.join("\n") + "\n").unwrap();
    let keep_before = entries(&dir)
        .into_iter()
        .find(|v| v["key"] == "keep")
        .unwrap();

    // Delete `gone.md`: build keeps it and check flags `key-missing-from-source`.
    std::fs::remove_file(dir.join("notes/gone.md")).unwrap();
    assert_eq!(check_rules(&dir), vec!["key-missing-from-source"]);

    // `papers registry remove gone` deletes `gone` and leaves `keep` untouched.
    let rm = papers(&dir, &["registry", "remove", "gone"]);
    let stdout = String::from_utf8_lossy(&rm.stdout);
    let stderr = String::from_utf8_lossy(&rm.stderr);
    assert!(rm.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("removed key gone from refs.jsonl"),
        "{stdout}"
    );

    let after = entries(&dir);
    assert_eq!(after.len(), 1);
    assert_eq!(after[0], keep_before);
    assert!(dir.join("sources/text/keep.txt").is_file());

    // After removal, `registry check` reports no `key-missing-from-source` or `registry-stale`.
    assert!(check_rules(&dir).is_empty(), "{:?}", check_rules(&dir));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn removes_deleted_catalogue_entry_and_leaves_others_unchanged() {
    let dir = project("deleted-catalogue", "catalogue = \"refs.md\"\n");
    std::fs::write(
        dir.join("refs.md"),
        "\
## Reference 1

[1] Ann Lee. **First Paper**. Venue A, 2025. https://example.org/1

Inspection depth: full.

## Reference 2

[2] Bo Chen. **Second Paper**. Venue B, 2025. https://example.org/2

Inspection depth: method.
",
    )
    .unwrap();
    let build = papers(&dir, &["registry", "build"]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );

    std::fs::create_dir_all(dir.join("sources/text")).unwrap();
    std::fs::write(dir.join("sources/text/1.txt"), "Text of ref 1.\n").unwrap();
    let attach = papers(
        &dir,
        &[
            "registry",
            "attach",
            "--key",
            "1",
            "--text",
            "sources/text/1.txt",
        ],
    );
    assert!(
        attach.status.success(),
        "{}",
        String::from_utf8_lossy(&attach.stderr)
    );
    let ref1_before = entries(&dir).into_iter().find(|v| v["key"] == "1").unwrap();

    // Remove Reference 2 from the catalogue.
    std::fs::write(
        dir.join("refs.md"),
        "\
## Reference 1

[1] Ann Lee. **First Paper**. Venue A, 2025. https://example.org/1

Inspection depth: full.
",
    )
    .unwrap();
    assert_eq!(check_rules(&dir), vec!["key-missing-from-source"]);

    let rm = papers(&dir, &["registry", "remove", "2"]);
    assert!(
        rm.status.success(),
        "{}",
        String::from_utf8_lossy(&rm.stderr)
    );
    let after = entries(&dir);
    assert_eq!(after.len(), 1);
    assert_eq!(after[0], ref1_before);
    assert!(check_rules(&dir).is_empty());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn refuses_key_still_present_in_notes_with_exit_1() {
    let dir = project("refuse-note", "notes = \"notes\"\n");
    write_note(&dir, "keep", "Kept Paper", "https://example.org/keep");
    let build = papers(&dir, &["registry", "build"]);
    assert!(build.status.success());
    let before = std::fs::read_to_string(dir.join("refs.jsonl")).unwrap();

    let rm = papers(&dir, &["registry", "remove", "keep"]);
    assert_eq!(rm.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&rm.stderr);
    assert!(
        stderr.contains("refusing to remove key keep") && stderr.contains("notes"),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("refs.jsonl")).unwrap(),
        before
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn refuses_key_still_present_in_catalogue_with_exit_1() {
    let dir = project("refuse-catalogue", "catalogue = \"refs.md\"\n");
    std::fs::write(
        dir.join("refs.md"),
        "## Reference 1\n\n[1] Ann Lee. **First Paper**. Venue A, 2025. https://example.org/1\n\nInspection depth: full.\n",
    )
    .unwrap();
    let build = papers(&dir, &["registry", "build"]);
    assert!(build.status.success());
    let before = std::fs::read_to_string(dir.join("refs.jsonl")).unwrap();

    let rm = papers(&dir, &["registry", "remove", "1"]);
    assert_eq!(rm.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&rm.stderr);
    assert!(
        stderr.contains("refusing to remove key 1") && stderr.contains("refs.md"),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("refs.jsonl")).unwrap(),
        before
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn refuses_note_with_invalid_frontmatter_still_on_disk() {
    let dir = project("refuse-invalid-note", "notes = \"notes\"\n");
    write_note(&dir, "bad", "Good Before", "https://example.org/bad");
    assert!(papers(&dir, &["registry", "build"]).status.success());
    let before = std::fs::read_to_string(dir.join("refs.jsonl")).unwrap();

    std::fs::write(
        dir.join("notes/bad.md"),
        "---\nid: bad\ntitle: [broken\n---\n",
    )
    .unwrap();
    let rm = papers(&dir, &["registry", "remove", "bad"]);
    assert_eq!(rm.status.code(), Some(1));
    assert_eq!(
        std::fs::read_to_string(dir.join("refs.jsonl")).unwrap(),
        before
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn multi_key_refusal_is_atomic_and_dry_run_writes_nothing() {
    let dir = project("atomic-dry-run", "notes = \"notes\"\n");
    write_note(&dir, "keep", "Kept", "https://example.org/keep");
    write_note(&dir, "gone1", "Gone One", "https://example.org/gone1");
    write_note(&dir, "gone2", "Gone Two", "https://example.org/gone2");
    assert!(papers(&dir, &["registry", "build"]).status.success());
    std::fs::remove_file(dir.join("notes/gone1.md")).unwrap();
    std::fs::remove_file(dir.join("notes/gone2.md")).unwrap();
    let before = std::fs::read_to_string(dir.join("refs.jsonl")).unwrap();

    // Mixed vanished + still-present: refuses with exit 1 and removes nothing.
    let mixed = papers(&dir, &["registry", "remove", "gone1", "keep"]);
    assert_eq!(mixed.status.code(), Some(1));
    assert_eq!(
        std::fs::read_to_string(dir.join("refs.jsonl")).unwrap(),
        before
    );

    // Mixed vanished + unknown key: exits 2 and removes nothing.
    let unknown = papers(&dir, &["registry", "remove", "gone1", "no-such-key"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("no entry with key no-such-key"),
        "{}",
        String::from_utf8_lossy(&unknown.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("refs.jsonl")).unwrap(),
        before
    );

    // `--dry-run` reports removals without modifying the registry.
    let dry = papers(&dir, &["registry", "remove", "--dry-run", "gone1", "gone2"]);
    assert!(dry.status.success());
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(
        dry_out.contains("would remove key gone1 from refs.jsonl"),
        "{dry_out}"
    );
    assert!(
        dry_out.contains("would remove key gone2 from refs.jsonl"),
        "{dry_out}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("refs.jsonl")).unwrap(),
        before
    );

    // Removing both vanished keys succeeds and leaves only `keep`.
    let rm = papers(&dir, &["registry", "remove", "gone1", "gone2"]);
    assert!(rm.status.success());
    let keys: Vec<String> = entries(&dir)
        .into_iter()
        .map(|v| v["key"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(keys, vec!["keep"]);
    assert!(check_rules(&dir).is_empty());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn renamed_note_workflow_clears_missing_and_duplicate_warnings() {
    let dir = project("renamed-note", "notes = \"notes\"\n");
    write_note(
        &dir,
        "2009-rempel",
        "Study of Shi Jing",
        "https://example.org/rempel",
    );
    write_note(&dir, "other", "Other Work", "https://example.org/other");
    assert!(papers(&dir, &["registry", "build"]).status.success());

    // Rename the note (like guwen-8), rebuild, remove the old key, then check.
    std::fs::remove_file(dir.join("notes/2009-rempel.md")).unwrap();
    write_note(
        &dir,
        "1999-rempel",
        "Study of Shi Jing",
        "https://example.org/rempel",
    );

    let build = papers(&dir, &["registry", "build"]);
    let build_err = String::from_utf8_lossy(&build.stderr);
    assert!(build.status.success(), "{build_err}");
    assert!(
        build_err.contains("papers registry remove 2009-rempel"),
        "{build_err}"
    );
    let before_rules = check_rules(&dir);
    assert!(
        before_rules.contains(&"key-missing-from-source".to_owned()),
        "{before_rules:?}"
    );

    let rm = papers(&dir, &["registry", "remove", "2009-rempel"]);
    assert!(
        rm.status.success(),
        "{}",
        String::from_utf8_lossy(&rm.stderr)
    );

    let keys: Vec<String> = entries(&dir)
        .into_iter()
        .map(|v| v["key"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(keys, vec!["1999-rempel", "other"]);
    assert!(check_rules(&dir).is_empty(), "{:?}", check_rules(&dir));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn errors_with_exit_2_when_registry_missing() {
    let dir = project("no-registry", "notes = \"notes\"\n");
    let rm = papers(&dir, &["registry", "remove", "gone"]);
    assert_eq!(rm.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&rm.stderr).contains("no registry at refs.jsonl"),
        "{}",
        String::from_utf8_lossy(&rm.stderr)
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
