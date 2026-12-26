//! `papers registry build`, `papers registry check`, and `papers registry remove`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::card;
use crate::catalogue::{self, Issue};
use crate::check;
use crate::config::{self, Config};
use crate::derivative;
use crate::docling;
use crate::finding::{self, Finding, Format, Severity};
use crate::notes;
use crate::registry::{self, Reference, Text};
use crate::structure;
use crate::worktree;

/// Where registry records come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum From {
    /// The numbered Markdown catalogue (`[papers] catalogue` or `--catalogue`).
    Catalogue,
    /// The one-note-per-paper directory (`[papers] notes` or `--papers`).
    Notes,
}

/// Records parsed from the archive, with the problems met on the way.
pub struct Parsed {
    pub records: Vec<Reference>,
    pub issues: Vec<Issue>,
    /// The source as shown in findings and records.
    pub source: String,
    /// 1-based source line per key, for `registry check` evidence without
    /// storing volatile line numbers in the registry.
    pub lines: BTreeMap<String, usize>,
}

/// The default source: the catalogue when one is configured, else the notes.
pub fn default_from(config: &Config) -> From {
    if config.catalogue.is_some() {
        From::Catalogue
    } else {
        From::Notes
    }
}

pub fn parse_source(config: &Config, from: From) -> Result<Parsed, String> {
    match from {
        From::Catalogue => {
            let path = config.catalogue.as_ref().ok_or(
                "no catalogue configured: set [papers] catalogue in research.toml or pass --catalogue",
            )?;
            let text =
                std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
            let source = config.display(path);
            let parsed = catalogue::parse(&text, &source);
            Ok(Parsed {
                records: parsed.records,
                issues: parsed.issues,
                source,
                lines: parsed.lines,
            })
        }
        From::Notes => {
            let all = notes::load(&config.notes)?
                .ok_or_else(|| format!("{}: no such directory", config.notes.display()))?;
            let mut records = Vec::new();
            let mut issues = Vec::new();
            for note in &all {
                let path = config.display(&note.path);
                let record = note.to_reference(&path, &config.status_depth);
                match &note.meta {
                    Err(e) => issues.push(Issue {
                        rule: "frontmatter-invalid",
                        severity: Severity::Error,
                        key: record.key.clone(),
                        path: path.clone(),
                        line: 1,
                        message: e.clone(),
                    }),
                    Ok(meta) => {
                        if let Err(e) = meta.explicit_depth() {
                            issues.push(Issue {
                                rule: "depth-invalid",
                                severity: Severity::Error,
                                key: record.key.clone(),
                                path: path.clone(),
                                line: 1,
                                message: e,
                            });
                        }
                        if let Some(id) = meta.id.as_deref().filter(|id| *id != record.key) {
                            issues.push(Issue {
                                rule: "key-mismatch",
                                severity: Severity::Error,
                                key: record.key.clone(),
                                path: path.clone(),
                                line: 1,
                                message: format!(
                                    "the file is named {}.md but its id is {id:?}",
                                    record.key
                                ),
                            });
                        }
                    }
                }
                records.push(record);
            }
            registry::sort(&mut records);
            let lines = records.iter().map(|r| (r.key.clone(), 1)).collect();
            Ok(Parsed {
                records,
                issues,
                source: config.display(&config.notes),
                lines,
            })
        }
    }
}

/// How many records have each field, for the build summary.
pub fn stats(records: &[Reference]) -> Vec<(&'static str, usize)> {
    let count = |f: &dyn Fn(&Reference) -> bool| records.iter().filter(|r| f(r)).count();
    vec![
        ("title", count(&|r| r.title.is_some())),
        ("authors", count(&|r| r.authors.is_some())),
        ("authors_truncated", count(&|r| r.authors_truncated)),
        ("year", count(&|r| r.year.is_some())),
        ("venue", count(&|r| r.venue.is_some())),
        ("type", count(&|r| r.kind.is_some())),
        ("ids.doi", count(&|r| r.ids.doi.is_some())),
        ("ids.arxiv", count(&|r| r.ids.arxiv.is_some())),
        ("version", count(&|r| r.version.is_some())),
        ("ids.url", count(&|r| r.ids.url.is_some())),
        ("ids.openalex", count(&|r| r.ids.openalex.is_some())),
        ("ids.dblp", count(&|r| r.ids.dblp.is_some())),
        ("accessed", count(&|r| r.accessed.is_some())),
        ("depth", count(&|r| r.depth.is_some())),
        ("duplicate_of", count(&|r| r.duplicate_of.is_some())),
        ("texts", count(&|r| !r.texts.is_empty())),
        ("verified", count(&|r| r.verified.is_some())),
    ]
}

fn print_stats(records: &[Reference], issues: &[Issue]) {
    let total = records.len();
    eprintln!("  {:<18} {:>6} {:>6}", "field", "known", "null");
    for (field, n) in stats(records) {
        eprintln!("  {field:<18} {n:>6} {:>6}", total - n);
    }
    let mut by_rule: BTreeMap<&str, usize> = BTreeMap::new();
    for i in issues {
        *by_rule.entry(i.rule).or_default() += 1;
    }
    if !by_rule.is_empty() {
        let list: Vec<String> = by_rule.iter().map(|(r, n)| format!("{r} {n}")).collect();
        let hint = if issues.iter().any(|i| i.severity == Severity::Error) {
            "errors are listed above; run papers registry check for the rest"
        } else {
            "run papers registry check for details"
        };
        eprintln!("  parse issues: {} ({hint})", list.join(", "));
    }
}

/// Parse issues after which an entry's main text (the frontmatter, or the
/// catalogue entry line) could not be read.
const UNREADABLE: &[&str] = &["frontmatter-invalid", "entry-missing"];

/// Fills each metadata field that `r` lacks from `prev`. Values the text still
/// gives, such as a catalogue section's labelled lines, win; `source` stays.
fn fill_from(r: &mut Reference, prev: &Reference) {
    fn fill<T: Clone>(field: &mut Option<T>, prev: &Option<T>) {
        if field.is_none() {
            field.clone_from(prev);
        }
    }
    fill(&mut r.kind, &prev.kind);
    fill(&mut r.title, &prev.title);
    if r.authors.is_none() {
        r.authors.clone_from(&prev.authors);
        r.authors_truncated = prev.authors_truncated;
    }
    if r.author_variants.is_empty() {
        r.author_variants.clone_from(&prev.author_variants);
    }
    fill(&mut r.checked, &prev.checked);
    fill(&mut r.year, &prev.year);
    fill(&mut r.venue, &prev.venue);
    fill(&mut r.ids.doi, &prev.ids.doi);
    if r.ids.arxiv.is_none() {
        r.ids.arxiv.clone_from(&prev.ids.arxiv);
        r.version.clone_from(&prev.version);
    }
    fill(&mut r.ids.url, &prev.ids.url);
    fill(&mut r.accessed, &prev.accessed);
    fill(&mut r.depth, &prev.depth);
    fill(&mut r.duplicate_of, &prev.duplicate_of);
}

/// File-name-safe form of a registry key (matching `papers read --key`).
fn file_name_key(key: &str) -> String {
    let safe: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.starts_with('.') || safe.is_empty() {
        format!("_{safe}")
    } else {
        safe
    }
}

/// Normalizes a relative path string (`./a//b.txt` → `a/b.txt`) for duplicate
/// detection in `texts[]`.
fn norm_rel(path: &str) -> String {
    config::normalize(Path::new(path))
        .to_string_lossy()
        .into_owned()
}

/// Directories that may hold `<key>.json` / `<key>.docling.json` manifests
/// beside extracted texts: any directory already named by `records`, then
/// `<registry parent>/sources/text`, `<catalogue parent>/sources/text`,
/// `<card_dir parent>/text`, and `<root>/sources/text`.
fn candidate_text_dirs(config: &Config, records: &[Reference]) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    let mut dirs = Vec::new();
    let mut push = |dir: PathBuf| {
        let dir = config::normalize(&dir);
        if seen.insert(dir.clone()) && dir.is_dir() {
            dirs.push(dir);
        }
    };
    let mut from_texts = BTreeSet::new();
    for r in records {
        for t in &r.texts {
            if let Some(parent) = config.root.join(&t.path).parent() {
                from_texts.insert(config::normalize(parent));
            }
        }
    }
    for dir in from_texts {
        push(dir);
    }
    if let Some(parent) = config.registry.parent() {
        push(parent.join("sources/text"));
    }
    if let Some(parent) = config.catalogue.as_deref().and_then(Path::parent) {
        push(parent.join("sources/text"));
    }
    if let Some(parent) = config.card_dir.parent() {
        push(parent.join("text"));
    }
    push(config.root.join("sources/text"));
    dirs
}

/// Recovers missing `texts[]` records from sidecar `<key>.json` and
/// `<key>.docling.json` manifests in the project's text directory so rebuilding
/// after taking the other side of a `references.jsonl` conflict loses no text
/// record. Any text already recorded for an entry at the same path stays as it
/// was.
fn recover_texts_from_manifests(config: &Config, records: &mut [Reference]) {
    let dirs = candidate_text_dirs(config, records);
    if dirs.is_empty() {
        return;
    }
    let mut by_key_name: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_text_stem: BTreeMap<(PathBuf, String), usize> = BTreeMap::new();
    for (idx, r) in records.iter().enumerate() {
        by_key_name.entry(file_name_key(&r.key)).or_insert(idx);
        for t in &r.texts {
            let full = config::normalize(&config.root.join(&t.path));
            if let (Some(parent), Some(name)) =
                (full.parent(), full.file_name().and_then(|n| n.to_str()))
                && let Some(stem) = name.strip_suffix(".txt")
            {
                by_text_stem
                    .entry((parent.to_owned(), stem.to_owned()))
                    .or_insert(idx);
            }
        }
    }
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut manifests: Vec<(String, bool, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.ends_with(structure::SUFFIX) {
                continue;
            }
            if let Some(stem) = name.strip_suffix(docling::MANIFEST_SUFFIX) {
                manifests.push((stem.to_owned(), true, path));
            } else if let Some(stem) = name.strip_suffix(".json") {
                manifests.push((stem.to_owned(), false, path));
            }
        }
        // Sort by stem, plain/layout (`false`) before Docling (`true`), so
        // recovered texts follow the natural plain-then-docling order.
        manifests.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));

        for (stem, _is_docling, manifest_path) in manifests {
            let Some(&idx) = by_key_name
                .get(&stem)
                .or_else(|| by_text_stem.get(&(dir.clone(), stem.clone())))
            else {
                continue;
            };
            let Ok(bytes) = std::fs::read(&manifest_path) else {
                continue;
            };
            let Ok(mut text) = serde_json::from_slice::<Text>(&bytes) else {
                continue;
            };
            if text.path.trim().is_empty() || text.sha256.trim().is_empty() {
                continue;
            }
            // Legacy manifests written from a subdirectory (e.g. `sources/text/49.txt`
            // sitting inside `docs/research/sources/text/49.json`) still point at the
            // sibling text file in `dir`; normalize to project-root relative path.
            if !config.root.join(&text.path).is_file()
                && let Some(fname) = Path::new(&text.path).file_name()
            {
                let sibling = dir.join(fname);
                if sibling.is_file() {
                    text.path = config.display(&sibling);
                }
            }
            let want = norm_rel(&text.path);
            let already = records[idx]
                .texts
                .iter()
                .any(|existing| norm_rel(&existing.path) == want);
            if !already {
                records[idx].texts.push(text);
            }
        }
    }
}

/// Merges the parsed records into `previous`. An entry whose main text could
/// not be read keeps the recorded values the text no longer gives; for notes,
/// a recorded depth stays when the note gives none. Missing `texts[]` records
/// are recovered from sidecar manifests in the text directory.
fn merge(
    config: &Config,
    from: From,
    parsed: &Parsed,
    previous: Vec<Reference>,
) -> (Vec<Reference>, Vec<String>) {
    let unreadable: BTreeSet<&str> = parsed
        .issues
        .iter()
        .filter(|i| UNREADABLE.contains(&i.rule))
        .map(|i| i.key.as_str())
        .collect();
    let mut fresh = parsed.records.clone();
    if !unreadable.is_empty() {
        let recorded: BTreeMap<&str, &Reference> =
            previous.iter().map(|p| (p.key.as_str(), p)).collect();
        for r in &mut fresh {
            if unreadable.contains(r.key.as_str())
                && let Some(prev) = recorded.get(r.key.as_str())
            {
                fill_from(r, prev);
            }
        }
    }
    if from == From::Notes {
        registry::keep_recorded_depth(&mut fresh, &previous);
    }
    let (mut merged, vanished) = registry::merge(fresh, previous);
    recover_texts_from_manifests(config, &mut merged);
    (merged, vanished)
}

/// Writes the registry even when parsing finds errors, so one bad entry does
/// not hold back the others; returns false when any error-severity issue was
/// found. An entry whose note has an invalid depth keeps its recorded depth.
pub fn build(config: &Config, from: From, dry_run: bool) -> Result<bool, String> {
    let parsed = parse_source(config, from)?;
    // Printed before the write, so a failed write does not hide them.
    let errors: Vec<&Issue> = parsed
        .issues
        .iter()
        .filter(|i| i.severity == Severity::Error)
        .collect();
    for i in &errors {
        eprintln!(
            "papers: error: {}:{}: {} {}: {}",
            i.path, i.line, i.rule, i.key, i.message
        );
    }
    let merge = |records: &mut Vec<Reference>| {
        let (merged, vanished) = merge(config, from, &parsed, std::mem::take(records));
        *records = merged;
        vanished
    };
    let mut merged = registry::load(&config.registry)?.unwrap_or_default();
    let vanished = if dry_run {
        let vanished = merge(&mut merged);
        registry::sort(&mut merged);
        print!("{}", registry::render(&merged));
        vanished
    } else {
        // Merged into the registry as it is under the lock, so a concurrent
        // verify or read is not overwritten.
        registry::update(&config.registry, |records| {
            let vanished = merge(records);
            merged = records.clone();
            Ok(vanished)
        })?
    };
    for key in &vanished {
        eprintln!(
            "papers: warning: key {key} is in {} but no longer in {}; kept (keys are never deleted; run papers registry remove {key} to remove it)",
            config.display(&config.registry),
            parsed.source
        );
    }
    eprintln!(
        "papers: {} {} entries from {} → {}",
        if dry_run { "parsed" } else { "wrote" },
        merged.len(),
        parsed.source,
        config.display(&config.registry)
    );
    print_stats(&merged, &parsed.issues);
    Ok(errors.is_empty())
}

pub fn check(config: &Config, from: Option<From>, format: Format) -> Result<bool, String> {
    let existing = registry::load(&config.registry)?;
    let registry_name = config.display(&config.registry);
    let from = match from {
        Some(f) => Some(f),
        None if config.catalogue.is_some() => Some(From::Catalogue),
        None if config.notes.is_dir() => Some(From::Notes),
        None => None,
    };
    let mut findings: Vec<Finding> = Vec::new();
    let (records, lines) = match from {
        Some(from) => {
            let parsed = parse_source(config, from)?;
            findings.extend(check::issue_findings(&parsed.issues));
            let (merged, vanished) =
                merge(config, from, &parsed, existing.clone().unwrap_or_default());
            for key in vanished {
                findings.push(Finding::new(
                    "key-missing-from-source",
                    Severity::Warn,
                    key.clone(),
                    format!(
                        "key {key} is in {registry_name} but not in {}; run papers registry remove {key} to remove it",
                        parsed.source
                    ),
                ));
            }
            if let Some(existing) = &existing
                && registry::render(existing) != registry::render(&merged)
            {
                findings.push(Finding::new(
                    "registry-stale",
                    Severity::Warn,
                    registry_name.clone(),
                    format!("{registry_name} differs from {}; run papers registry build", parsed.source),
                ));
            }
            (merged, parsed.lines)
        }
        None => (
            existing.ok_or_else(|| {
                format!(
                    "nothing to check: no catalogue configured, no notes directory {}, and no registry {registry_name}",
                    config.display(&config.notes)
                )
            })?,
            BTreeMap::new(),
        ),
    };
    findings.extend(check::check_with_lines(&records, &lines));
    let other_wt = worktree::other_registries(config)?;
    for notice in &other_wt.notices {
        eprintln!("papers: note: {notice}");
    }
    findings.extend(check::check_other_worktrees(
        &records,
        &lines,
        &other_wt.registries,
    ));
    findings.extend(derivative::check(config, &records, |r| {
        let path = card::path(config, &r.key);
        // A card made from the Docling text is made again from it.
        let docling = derivative::recorded_input(&path)
            .is_some_and(|(text, _)| text.ends_with(docling::TEXT_SUFFIX));
        let fix = format!(
            "run papers card --key {} --force{}",
            r.key,
            if docling { " --docling" } else { "" }
        );
        vec![(path, fix)]
    }));
    let ok = finding::emit(&findings, format);
    eprintln!(
        "papers: checked {} entries: {} findings{}",
        records.len(),
        findings.len(),
        if findings.is_empty() {
            String::new()
        } else {
            format!(" ({})", finding::summary(&findings))
        }
    );
    Ok(ok)
}

/// Deletes entries from the registry whose keys are no longer present in the
/// source (notes or catalogue). Refuses with exit 1 (`Ok(false)`) and leaves
/// the registry untouched if any requested key is still given by the source.
pub fn remove(config: &Config, from: From, keys: &[String], dry_run: bool) -> Result<bool, String> {
    let registry_name = config.display(&config.registry);
    if !config.registry.is_file() {
        return Err(format!("no registry at {registry_name}"));
    }
    let parsed = parse_source(config, from)?;
    let source_keys: BTreeSet<&str> = parsed.records.iter().map(|r| r.key.as_str()).collect();
    let mut seen = BTreeSet::new();
    let unique_keys: Vec<&str> = keys
        .iter()
        .map(String::as_str)
        .filter(|k| seen.insert(*k))
        .collect();
    let still_present: Vec<&str> = unique_keys
        .iter()
        .copied()
        .filter(|k| source_keys.contains(*k))
        .collect();
    if !still_present.is_empty() {
        for key in still_present {
            eprintln!(
                "papers: refusing to remove key {key}: still in {} (delete it from the source first)",
                parsed.source
            );
        }
        return Ok(false);
    }
    if dry_run {
        let records = registry::load(&config.registry)?
            .ok_or_else(|| format!("no registry at {registry_name}"))?;
        for &key in &unique_keys {
            if !records.iter().any(|r| r.key == key) {
                return Err(format!("{registry_name}: no entry with key {key}"));
            }
        }
        for key in &unique_keys {
            println!("would remove key {key} from {registry_name}");
        }
        return Ok(true);
    }
    let remove_set: BTreeSet<&str> = unique_keys.iter().copied().collect();
    registry::update(&config.registry, |records| {
        for &key in &unique_keys {
            if !records.iter().any(|r| r.key == key) {
                return Err(format!("{registry_name}: no entry with key {key}"));
            }
        }
        records.retain(|r| !remove_set.contains(r.key.as_str()));
        Ok(())
    })?;
    for key in &unique_keys {
        println!("removed key {key} from {registry_name}");
    }
    Ok(true)
}
