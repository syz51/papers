//! `papers registry build` writes the registry despite parse errors, prints
//! each error, and exits 1 only when an error-severity issue exists.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn project(name: &str, config: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("papers-build-{name}-{}", std::process::id()));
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

/// Each registry entry's key and title, in registry order.
fn titles(dir: &Path) -> Vec<(String, Option<String>)> {
    std::fs::read_to_string(dir.join("refs.jsonl"))
        .unwrap()
        .lines()
        .map(|line| {
            let entry: serde_json::Value = serde_json::from_str(line).unwrap();
            (
                entry["key"].as_str().unwrap().to_owned(),
                entry["title"].as_str().map(str::to_owned),
            )
        })
        .collect()
}

#[test]
fn an_error_issue_is_printed_and_exits_1_but_the_registry_is_written() {
    let dir = project("error", "notes = \"notes\"\n");
    std::fs::write(
        dir.join("notes/a.md"),
        "---\nid: a\ntitle: Good\nurl: https://example.org/a\n---\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("notes/b.md"),
        "---\nid: c\ntitle: Misnamed\nurl: https://example.org/b\n---\n",
    )
    .unwrap();

    let dry = papers(&dir, &["registry", "build", "--dry-run"]);
    assert_eq!(dry.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&dry.stderr);
    assert!(
        stderr.contains(
            "papers: error: notes/b.md:1: key-mismatch b: the file is named b.md but its id is \"c\""
        ),
        "{stderr}"
    );
    assert!(!dir.join("refs.jsonl").exists());

    let build = papers(&dir, &["registry", "build"]);
    assert_eq!(build.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&build.stderr),
        stderr.replace("papers: parsed ", "papers: wrote ")
    );
    assert_eq!(
        titles(&dir),
        [
            ("a".to_owned(), Some("Good".to_owned())),
            ("b".to_owned(), Some("Misnamed".to_owned())),
        ]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn warnings_alone_exit_0() {
    let dir = project("warn", "catalogue = \"refs.md\"\n");
    std::fs::write(
        dir.join("refs.md"),
        "## Reference 1\n\nAnn Lee. **A title**. https://example.org/a\n",
    )
    .unwrap();
    let build = papers(&dir, &["registry", "build"]);
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert!(build.status.success(), "{stderr}");
    assert!(stderr.contains("entry-unnumbered 1"), "{stderr}");
    assert!(!stderr.contains("papers: error"), "{stderr}");
    assert_eq!(titles(&dir), [("1".to_owned(), Some("A title".to_owned()))]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The registry line for `key`.
fn entry(dir: &Path, key: &str) -> String {
    std::fs::read_to_string(dir.join("refs.jsonl"))
        .unwrap()
        .lines()
        .find(|line| line.contains(&format!("\"key\":\"{key}\"")))
        .unwrap()
        .to_owned()
}

#[test]
fn a_note_with_invalid_frontmatter_keeps_its_previous_entry() {
    let dir = project("frontmatter", "notes = \"notes\"\n");
    let note = |key: &str, title: &str| {
        std::fs::write(
            dir.join(format!("notes/{key}.md")),
            format!(
                "---\nid: {key}\ntitle: {title}\nauthors: [Ann Lee]\nyear: 2026\n\
                 url: https://example.org/{key}\nstatus: read\n---\n"
            ),
        )
        .unwrap()
    };
    note("a", "First");
    note("b", "Second");
    let first = papers(&dir, &["registry", "build"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let before = entry(&dir, "a");
    std::fs::write(
        dir.join("notes/a.md"),
        "---\nid: a\ntitle: [unclosed\n---\n",
    )
    .unwrap();
    note("b", "Second, revised");

    let build = papers(&dir, &["registry", "build"]);
    assert_eq!(build.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert!(
        stderr.contains("papers: error: notes/a.md:1: frontmatter-invalid a: "),
        "{stderr}"
    );
    assert_eq!(entry(&dir, "a"), before);
    assert_eq!(
        titles(&dir),
        [
            ("a".to_owned(), Some("First".to_owned())),
            ("b".to_owned(), Some("Second, revised".to_owned())),
        ]
    );

    // check agrees: the kept entry is not reported as stale.
    let check = papers(&dir, &["registry", "check", "--format", "jsonl"]);
    let rules: Vec<String> = String::from_utf8_lossy(&check.stdout)
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["rule"].to_string())
        .collect();
    assert_eq!(rules, ["\"frontmatter-invalid\""]);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_catalogue_section_without_an_entry_line_keeps_its_previous_entry() {
    let dir = project("entry-missing", "catalogue = \"refs.md\"\n");
    let second = "## Reference 2\n\n[2] Bo Chen. **Second**. https://example.org/b\n";
    std::fs::write(
        dir.join("refs.md"),
        format!("## Reference 1\n\n[1] Ann Lee. **First**. https://example.org/a\n\n{second}"),
    )
    .unwrap();
    let first = papers(&dir, &["registry", "build"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let before = entry(&dir, "1");
    std::fs::write(dir.join("refs.md"), format!("## Reference 1\n\n{second}")).unwrap();

    let build = papers(&dir, &["registry", "build"]);
    assert_eq!(build.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert!(
        stderr.contains("papers: error: refs.md:1: entry-missing 1: Reference 1 has no entry line"),
        "{stderr}"
    );
    // The metadata and source path stay (no volatile source.line).
    let after: serde_json::Value = serde_json::from_str(&entry(&dir, "1")).unwrap();
    let before: serde_json::Value = serde_json::from_str(&before).unwrap();
    assert_eq!(after["source"], serde_json::json!({"path": "refs.md"}));
    assert_eq!(after, before);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_section_without_an_entry_line_still_updates_its_labelled_values() {
    let dir = project("labels", "catalogue = \"refs.md\"\n");
    std::fs::write(
        dir.join("refs.md"),
        "## Reference 1\n\n[1] Ann Lee. **First**. https://example.org/a\n\n\
         Authors in source metadata: Ann Lee.\n",
    )
    .unwrap();
    let first = papers(&dir, &["registry", "build"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    std::fs::write(
        dir.join("refs.md"),
        "# Catalogue\n\nIntro.\n\n## Reference 1\n\n\
         Authors in source metadata: Ann Lee; Bo Chen.\n",
    )
    .unwrap();

    let build = papers(&dir, &["registry", "build"]);
    assert_eq!(build.status.code(), Some(1));
    let entry: serde_json::Value = serde_json::from_str(&entry(&dir, "1")).unwrap();
    assert_eq!(entry["title"], "First");
    assert_eq!(entry["ids"]["url"], "https://example.org/a");
    assert_eq!(entry["authors"], serde_json::json!(["Ann Lee", "Bo Chen"]));
    assert_eq!(entry["source"], serde_json::json!({"path": "refs.md"}));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn adding_a_paragraph_to_one_catalogue_entry_leaves_other_registry_lines_unchanged() {
    let dir = project("no-line-churn", "catalogue = \"refs.md\"\n");
    let before_md = "\
## Reference 1

[1] Ann Lee. **First Paper**. Venue A, 2025. https://example.org/1

Inspection depth: abstract.

## Reference 2

[2] Bo Chen. **Second Paper**. Venue B, 2025. https://example.org/2

Inspection depth: method.

## Reference 3

[3] Cy Okafor. **Third Paper**. Venue C, 2025. https://example.org/3

Inspection depth: full.
";
    std::fs::write(dir.join("refs.md"), before_md).unwrap();
    let first = papers(&dir, &["registry", "build"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let before_lines: Vec<String> = std::fs::read_to_string(dir.join("refs.jsonl"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(before_lines.len(), 3);
    for line in &before_lines {
        assert!(!line.contains("\"line\""), "no line field stored: {line}");
    }

    // Add a multi-line paragraph to entry 1 and update its depth; entries 2
    // and 3 shift down in refs.md but must not change in refs.jsonl.
    let after_md = before_md.replace(
        "Inspection depth: abstract.",
        "Added a long note paragraph on entry 1.\n\
         Second line of the note.\n\
         Third line of the note.\n\n\
         Inspection depth: method.",
    );
    std::fs::write(dir.join("refs.md"), after_md).unwrap();
    let second = papers(&dir, &["registry", "build"]);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let after_lines: Vec<String> = std::fs::read_to_string(dir.join("refs.jsonl"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(after_lines.len(), 3);
    assert_ne!(after_lines[0], before_lines[0], "entry 1 updated");
    assert_eq!(after_lines[1], before_lines[1], "entry 2 unchanged");
    assert_eq!(after_lines[2], before_lines[2], "entry 3 unchanged");

    // Adding a prose-only paragraph to entry 1 changes zero lines in refs.jsonl.
    let after_prose_md = std::fs::read_to_string(dir.join("refs.md"))
        .unwrap()
        .replace(
            "Inspection depth: method.\n\n## Reference 2",
            "Inspection depth: method.\n\nAnother prose paragraph.\n\n## Reference 2",
        );
    std::fs::write(dir.join("refs.md"), after_prose_md).unwrap();
    let third = papers(&dir, &["registry", "build"]);
    assert!(
        third.status.success(),
        "{}",
        String::from_utf8_lossy(&third.stderr)
    );
    let after_prose_lines: Vec<String> = std::fs::read_to_string(dir.join("refs.jsonl"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(after_prose_lines, after_lines);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn rebuild_recovers_missing_texts_from_sidecar_manifests_without_clobbering_existing() {
    let dir = project("manifest-recovery", "catalogue = \"docs/refs.md\"\n");
    std::fs::write(
        dir.join("research.toml"),
        "[papers]\ncatalogue = \"docs/refs.md\"\nregistry = \"docs/refs.jsonl\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("docs/sources/text")).unwrap();
    std::fs::write(
        dir.join("docs/refs.md"),
        "\
## Reference 1

[1] Ann Lee. **First Paper**. Venue A, 2025. https://example.org/1

Inspection depth: full.

## Reference 2

[2] Bo Chen. **Second Paper**. Venue B, 2025. https://example.org/2

Inspection depth: full.
",
    )
    .unwrap();
    let plain_manifest = serde_json::json!({
        "path": "docs/sources/text/1.txt",
        "sha256": "aaaa",
        "origin": "https://example.org/1.pdf",
        "retrieved": "2026-11-12T04:00:00Z",
        "extraction": "plain",
        "pdf_sha256": "pppp"
    });
    let docling_manifest = serde_json::json!({
        "path": "docs/sources/text/1.docling.md",
        "sha256": "bbbb",
        "origin": "https://example.org/1.pdf",
        "retrieved": "2026-11-12T04:05:00Z",
        "extraction": "docling",
        "extractor": "docling 2.150.0",
        "pdf_sha256": "pppp"
    });
    let manifest_2 = serde_json::json!({
        "path": "docs/sources/text/2.txt",
        "sha256": "cccc",
        "origin": "https://example.org/2.pdf",
        "retrieved": "2026-11-12T05:00:00Z",
        "extraction": "plain"
    });
    std::fs::write(
        dir.join("docs/sources/text/1.json"),
        format!("{plain_manifest}\n"),
    )
    .unwrap();
    std::fs::write(
        dir.join("docs/sources/text/1.docling.json"),
        format!("{docling_manifest}\n"),
    )
    .unwrap();
    std::fs::write(
        dir.join("docs/sources/text/2.json"),
        format!("{manifest_2}\n"),
    )
    .unwrap();
    // A structure sidecar must not be read as a text manifest.
    std::fs::write(
        dir.join("docs/sources/text/1.txt.structure.json"),
        r#"{"schema":"rf.paper-structure/1","text":{"path":"docs/sources/text/1.txt","sha256":"aaaa"}}"#,
    )
    .unwrap();

    // Build with no prior registry (all texts[] absent): all manifests recover.
    let first = papers(&dir, &["registry", "build"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let read_entry = |key: &str| -> serde_json::Value {
        let text = std::fs::read_to_string(dir.join("docs/refs.jsonl")).unwrap();
        text.lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .find(|v| v["key"] == key)
            .unwrap()
    };
    assert_eq!(
        read_entry("1")["texts"],
        serde_json::json!([plain_manifest, docling_manifest])
    );
    assert_eq!(read_entry("2")["texts"], serde_json::json!([manifest_2]));

    // Delete texts[] from entry 1 (simulating taking the other side of a
    // conflict) and customize entry 2's existing retrieved timestamp.
    let existing_text_2 = serde_json::json!({
        "path": "docs/sources/text/2.txt",
        "sha256": "cccc",
        "origin": "https://example.org/2.pdf",
        "retrieved": "2026-11-12T04:59:00Z",
        "extraction": "plain"
    });
    let mut lines: Vec<String> = Vec::new();
    for l in std::fs::read_to_string(dir.join("docs/refs.jsonl"))
        .unwrap()
        .lines()
    {
        let mut v: serde_json::Value = serde_json::from_str(l).unwrap();
        if v["key"] == "1" {
            v["texts"] = serde_json::json!([]);
        } else if v["key"] == "2" {
            v["texts"] = serde_json::json!([existing_text_2]);
        }
        lines.push(v.to_string());
    }
    std::fs::write(dir.join("docs/refs.jsonl"), lines.join("\n") + "\n").unwrap();

    let second = papers(&dir, &["registry", "build"]);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    // Entry 1's texts came back from manifests; entry 2 kept its existing record untouched.
    assert_eq!(
        read_entry("1")["texts"],
        serde_json::json!([plain_manifest, docling_manifest])
    );
    assert_eq!(
        read_entry("2")["texts"],
        serde_json::json!([existing_text_2])
    );

    // registry check agrees the rebuilt registry is up to date.
    let check = papers(&dir, &["registry", "check", "--format", "jsonl"]);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert!(
        String::from_utf8_lossy(&check.stdout).trim().is_empty(),
        "{}",
        String::from_utf8_lossy(&check.stdout)
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn build_keeps_vanished_keys_and_names_registry_remove() {
    let dir = project("vanished-hint", "notes = \"notes\"\n");
    std::fs::write(
        dir.join("notes/keep.md"),
        "---\nid: keep\ntitle: Kept Paper\nurl: https://example.org/keep\n---\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("notes/gone.md"),
        "---\nid: gone\ntitle: Gone Paper\nurl: https://example.org/gone\n---\n",
    )
    .unwrap();
    let first = papers(&dir, &["registry", "build"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    // Delete gone.md and rebuild: build must still keep `gone` and tell the user
    // about `papers registry remove`.
    std::fs::remove_file(dir.join("notes/gone.md")).unwrap();
    let second = papers(&dir, &["registry", "build"]);
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(second.status.success(), "{stderr}");
    assert!(
        stderr.contains("papers: warning: key gone is in refs.jsonl but no longer in notes")
            && stderr.contains("keys are never deleted")
            && stderr.contains("papers registry remove gone"),
        "{stderr}"
    );
    assert_eq!(
        titles(&dir),
        [
            ("gone".to_owned(), Some("Gone Paper".to_owned())),
            ("keep".to_owned(), Some("Kept Paper".to_owned())),
        ]
    );

    // `registry check` reports `key-missing-from-source` and also names `papers registry remove`.
    let check = papers(&dir, &["registry", "check", "--format", "jsonl"]);
    assert!(check.status.success());
    let findings: Vec<serde_json::Value> = String::from_utf8_lossy(&check.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let missing = findings
        .iter()
        .find(|f| f["rule"] == "key-missing-from-source")
        .expect("expected key-missing-from-source finding");
    assert_eq!(missing["subject"], "gone");
    assert!(
        missing["message"]
            .as_str()
            .unwrap()
            .contains("papers registry remove gone"),
        "{missing}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn catalogue_build_preserves_asterisks_inside_inline_latex_math() {
    let dir = project("latex-math", "catalogue = \"refs.md\"\n");
    std::fs::write(
        dir.join("refs.md"),
        "\
## Reference 1

[1] Ann Lee. **An empirical edge law $t^* \\approx 4\\pi\\lambda^2$ in graphs**. *Journal of $C^*$-Algebras*, 2025. https://example.org/1

Inspection depth: abstract.

## Reference 2

[2] Bo Chen. *An empirical edge law $t^* \\approx 4\\pi\\lambda^2$ with `code`*. Venue, 2025. https://example.org/2

Inspection depth: abstract.

## Reference 3

[3] Cy Okafor. **The biconjugate $f^{**}$ and *emphasis***. Venue, 2025. https://example.org/3

Inspection depth: abstract.
",
    )
    .unwrap();

    let build = papers(&dir, &["registry", "build"]);
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert!(build.status.success(), "{stderr}");
    assert_eq!(
        titles(&dir),
        [
            (
                "1".to_owned(),
                Some(r"An empirical edge law $t^* \approx 4\pi\lambda^2$ in graphs".to_owned()),
            ),
            (
                "2".to_owned(),
                Some(r"An empirical edge law $t^* \approx 4\pi\lambda^2$ with code".to_owned()),
            ),
            (
                "3".to_owned(),
                Some("The biconjugate $f^{**}$ and emphasis".to_owned()),
            ),
        ]
    );
    let r1: serde_json::Value = serde_json::from_str(&entry(&dir, "1")).unwrap();
    assert_eq!(r1["venue"], "Journal of $C^*$-Algebras, 2025");

    let check = papers(&dir, &["registry", "check", "--format", "jsonl"]);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert!(
        String::from_utf8_lossy(&check.stdout).trim().is_empty(),
        "{}",
        String::from_utf8_lossy(&check.stdout)
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn catalogue_build_skips_page_ranges_and_check_flags_year_id_mismatch() {
    let dir = project("page-range-year", "catalogue = \"refs.md\"\n");
    std::fs::write(
        dir.join("refs.md"),
        "\
## Reference 807

[807] Stephen A. Hillegeist; James P. Kavourakis; Matthew Pinnuck. **The association between quarter length, forecast errors, and firms' voluntary disclosures**. *Accounting & Finance 63(2), 1885-1918 (2022)*. DOI [10.1111/acfi.12933](https://doi.org/10.1111/acfi.12933). Accessed 12 November 2026.

Inspection depth: abstract.

## Reference 852

[852] Mansi Uniyal; Mukul Singh; Ryan Nadel. **Agentic Context Strategies for Multi-Format Document Understanding**. Proceedings of ACL (Volume 6: Industry Track), pp. 1956–1966, 2026. DOI 10.18653/v1/2026.acl-industry.133. [Original](https://aclanthology.org/2026.acl-industry.133.pdf). Accessed 18 November 2026.

Inspection depth: method.
",
    )
    .unwrap();

    let build = papers(&dir, &["registry", "build"]);
    let stderr = String::from_utf8_lossy(&build.stderr);
    assert!(build.status.success(), "{stderr}");
    let r807: serde_json::Value = serde_json::from_str(&entry(&dir, "807")).unwrap();
    let r852: serde_json::Value = serde_json::from_str(&entry(&dir, "852")).unwrap();
    assert_eq!(r807["year"], 2022);
    assert_eq!(r852["year"], 2026);

    let check = papers(&dir, &["registry", "check", "--format", "jsonl"]);
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
    assert!(
        String::from_utf8_lossy(&check.stdout).trim().is_empty(),
        "{}",
        String::from_utf8_lossy(&check.stdout)
    );

    // An entry whose parsed year still differs widely from its DOI or arXiv id
    // (for example, a manual typo in the source) triggers `year-id-mismatch`.
    std::fs::write(
        dir.join("refs.md"),
        "\
## Reference 852

[852] Mansi Uniyal; Mukul Singh; Ryan Nadel. **Agentic Context Strategies for Multi-Format Document Understanding**. Proceedings of ACL, 1956. DOI 10.18653/v1/2026.acl-industry.133. [Original](https://aclanthology.org/2026.acl-industry.133.pdf). Accessed 18 November 2026.

Inspection depth: method.
",
    )
    .unwrap();
    let check_mismatch = papers(&dir, &["registry", "check", "--format", "jsonl"]);
    assert!(check_mismatch.status.success());
    let findings: Vec<serde_json::Value> = String::from_utf8_lossy(&check_mismatch.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        findings
            .iter()
            .any(|f| f["rule"] == "year-id-mismatch" && f["subject"] == "852"),
        "{findings:#?}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn registry_check_flags_conflicting_text_sha256_order_independently() {
    let dir = project("text-sha256-conflict", "catalogue = \"refs.md\"\n");
    std::fs::write(
        dir.join("refs.md"),
        "\
## Reference 1

[1] Ann Lee. **First Paper**. Venue A, 2025. https://example.org/1

Inspection depth: abstract.

## Reference 2

[2] Bo Chen. **Second Paper**. Venue B, 2025. https://example.org/2

Inspection depth: abstract.
",
    )
    .unwrap();
    let build = papers(&dir, &["registry", "build"]);
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let raw = std::fs::read_to_string(dir.join("refs.jsonl")).unwrap();
    let mut records: Vec<serde_json::Value> = raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(records.len(), 2);

    let write_records = |recs: &[serde_json::Value]| {
        let content: String = recs
            .iter()
            .map(|r| format!("{}\n", serde_json::to_string(r).unwrap()))
            .collect();
        std::fs::write(dir.join("refs.jsonl"), content).unwrap();
    };

    // 1. Conflicting hashes on equivalent normalized paths produce one error finding.
    records[0]["texts"] = serde_json::json!([
        {"path": "./a//b.txt", "sha256": "BBBB", "origin": null}
    ]);
    records[1]["texts"] = serde_json::json!([
        {"path": "a/b.txt", "sha256": "aaaa", "origin": null}
    ]);
    write_records(&records);

    let check_ab = papers(&dir, &["registry", "check", "--format", "jsonl"]);
    assert_eq!(
        check_ab.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&check_ab.stderr)
    );
    let mut findings_ab: Vec<serde_json::Value> = String::from_utf8_lossy(&check_ab.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(findings_ab.len(), 1, "{findings_ab:#?}");
    assert_eq!(findings_ab[0]["rule"], "text-sha256-conflict");
    assert_eq!(findings_ab[0]["severity"], "error");
    assert_eq!(findings_ab[0]["subject"], "a/b.txt");
    assert_eq!(
        findings_ab[0]["data"],
        serde_json::json!({
            "path": "a/b.txt",
            "keys": ["1", "2"],
            "hashes": ["aaaa", "bbbb"],
        })
    );
    assert_eq!(findings_ab[0]["evidence"].as_array().unwrap().len(), 2);

    // 2. Reversing entry order (in a registry-only check) yields the exact same finding.
    let dir_rev = project("text-sha256-conflict-rev", "");
    std::fs::remove_dir_all(dir_rev.join("notes")).unwrap();
    let rev_content = format!(
        "{}\n{}\n",
        serde_json::to_string(&records[1]).unwrap(),
        serde_json::to_string(&records[0]).unwrap(),
    );
    std::fs::write(dir_rev.join("refs.jsonl"), rev_content).unwrap();
    let check_rev = papers(&dir_rev, &["registry", "check", "--format", "jsonl"]);
    assert_eq!(check_rev.status.code(), Some(1));
    let mut findings_rev: Vec<serde_json::Value> = String::from_utf8_lossy(&check_rev.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(findings_rev.len(), 1, "{findings_rev:#?}");
    let dir_fwd = project("text-sha256-conflict-fwd", "");
    std::fs::remove_dir_all(dir_fwd.join("notes")).unwrap();
    let fwd_content = format!(
        "{}\n{}\n",
        serde_json::to_string(&records[0]).unwrap(),
        serde_json::to_string(&records[1]).unwrap(),
    );
    std::fs::write(dir_fwd.join("refs.jsonl"), fwd_content).unwrap();
    let check_fwd = papers(&dir_fwd, &["registry", "check", "--format", "jsonl"]);
    assert_eq!(check_fwd.status.code(), Some(1));
    let mut findings_fwd: Vec<serde_json::Value> = String::from_utf8_lossy(&check_fwd.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(findings_fwd.len(), 1, "{findings_fwd:#?}");
    findings_ab[0].as_object_mut().unwrap().remove("at");
    findings_rev[0].as_object_mut().unwrap().remove("at");
    findings_fwd[0].as_object_mut().unwrap().remove("at");
    assert_eq!(findings_fwd[0], findings_rev[0]);

    // 3. Case-insensitive equal hex hashes and identical shared hashes produce no finding.
    records[0]["texts"] = serde_json::json!([
        {"path": "./a//b.txt", "sha256": "DEADBEEF", "origin": null},
        {"path": "shared.txt", "sha256": "0123abcd", "origin": null}
    ]);
    records[1]["texts"] = serde_json::json!([
        {"path": "a/b.txt", "sha256": "deadbeef", "origin": null},
        {"path": "shared.txt", "sha256": "0123abcd", "origin": null}
    ]);
    write_records(&records);

    let check_ok = papers(&dir, &["registry", "check", "--format", "jsonl"]);
    assert!(
        check_ok.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&check_ok.stdout),
        String::from_utf8_lossy(&check_ok.stderr)
    );
    assert!(
        String::from_utf8_lossy(&check_ok.stdout).trim().is_empty(),
        "{}",
        String::from_utf8_lossy(&check_ok.stdout)
    );

    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::remove_dir_all(&dir_rev).unwrap();
    std::fs::remove_dir_all(&dir_fwd).unwrap();
}
