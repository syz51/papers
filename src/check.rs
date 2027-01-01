//! `registry check` rules over parsed records and parse issues.
//!
//! | Rule | Severity | Meaning |
//! | --- | --- | --- |
//! | `duplicate-doi`, `duplicate-arxiv`, `duplicate-url`, `duplicate-title` | warn; info when annotated | keys that share a DOI, an arXiv id (any version), a normalized URL, or a normalized title plus first-author surname |
//! | `duplicate-target-missing` | error | `duplicate_of` names a key the registry lacks |
//! | `duplicate-cycle` | error | following `duplicate_of` from a key comes back to it |
//! | `duplicate-chain` | warn | `duplicate_of` names a key that is itself a duplicate |
//! | `verified-mismatch` | warn | `verify --record` found the entry's metadata differs from its index, or not there |
//! | `malformed-doi` | warn | a `doi` that does not parse, or that ends in a character other than an ASCII letter, an ASCII digit or `)` |
//! | `year-id-mismatch` | warn | the entry's `year` differs widely from the year embedded in its DOI or arXiv id |
//! | `no-identifier` | warn | no DOI, arXiv id, or URL |
//! | `malformed-date` | error (warn for reported dates) | an access, reported, `checked` or `verified.at` date that is not a calendar date |
//! | `invalid-value` | error | `type`, `depth` or `verified.status` outside the `rf.reference/1` vocabulary, or `ids.openalex` that is no work id |
//! | `key-mismatch` | error | the heading number and the `[N]` entry number differ |
//! | `text-sha256-conflict` | error | two or more `texts[]` records share a normalized relative path with distinct non-empty `sha256` hashes |
//! | `worktree-duplicate-doi`, `worktree-duplicate-arxiv` | warn | another git worktree already registered the same DOI or arXiv id under a different key |
//! | `worktree-key-conflict` | warn | another git worktree uses the same key for a different title |
//! | plus the parser's `entry-unnumbered`, `entry-missing`, `duplicate-key`, `duplicate-annotation-conflict`, `ambiguous-id`, `authors-unparsed`, `frontmatter-invalid`, `depth-invalid`, `depth-unparsed`, `depth-missing` |

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::json;

use crate::catalogue::Issue;
use crate::config;
use crate::finding::{Finding, Severity};
use crate::id::ArxivId;
use crate::refs::{Doi, Ref};
use crate::registry::{DEPTHS, Reference, TYPES, VERIFIED_STATUSES, key_order};
use crate::text::{self, normalize_url, title_author_key};
use crate::worktree::OtherRegistry;

/// Turns parse issues into findings located in their files.
pub fn issue_findings(issues: &[Issue]) -> Vec<Finding> {
    issues
        .iter()
        .map(|i| {
            Finding::new(i.rule, i.severity, i.key.clone(), i.message.clone())
                .evidence(&i.path, format!("line {}", i.line))
        })
        .collect()
}

/// An entry's DOI: its `doi` (unless an arXiv DOI), else a doi.org, SSRN, or NBER `url`.
fn entry_doi(r: &Reference) -> Option<String> {
    let from_url = || match Ref::from_note_url(r.ids.url.as_deref()?)? {
        Ref::Doi(doi) => Some(doi),
        Ref::Arxiv(_) => None,
    };
    let doi = r.ids.doi.as_deref().and_then(Doi::parse);
    match doi {
        Some(d) if d.arxiv().is_some() => from_url(),
        Some(d) => Some(d),
        None => from_url(),
    }
    .map(|d| d.to_string())
}

/// An entry's versionless arXiv id: its `arxiv`, else an arXiv DOI, else an arxiv.org `url`.
fn entry_arxiv(r: &Reference) -> Option<String> {
    let id = r.ids.arxiv.as_deref().and_then(|a| ArxivId::parse(a).ok());
    let from_doi = || Doi::parse(r.ids.doi.as_deref()?)?.arxiv();
    let from_url = || match Ref::from_note_url(r.ids.url.as_deref()?)? {
        Ref::Arxiv(id) => Some(id),
        Ref::Doi(_) => None,
    };
    id.or_else(from_doi).or_else(from_url).map(|a| a.id)
}

/// A duplicate rule: its name, what the keys share, and the shared value.
type DuplicateRule = (&'static str, &'static str, fn(&Reference) -> Option<String>);

/// Runs the record rules, using `lines` (key → 1-based line in the source
/// file) when an entry's `source` omits `line`.
pub fn check_with_lines(records: &[Reference], lines: &BTreeMap<String, usize>) -> Vec<Finding> {
    let mut out = Vec::new();
    let keys: BTreeSet<&str> = records.iter().map(|r| r.key.as_str()).collect();
    let rules: [DuplicateRule; 4] = [
        ("duplicate-doi", "DOI", entry_doi),
        ("duplicate-arxiv", "arXiv id", entry_arxiv),
        ("duplicate-url", "URL", |r| {
            // URLs that name an arXiv paper or a DOI are covered by those rules.
            let url = r.ids.url.as_deref()?;
            Ref::from_note_url(url)
                .is_none()
                .then(|| normalize_url(url))?
        }),
        ("duplicate-title", "title and first author", |r| {
            title_author_key(
                r.title.as_deref()?,
                r.authors
                    .as_ref()
                    .and_then(|a| a.first())
                    .map(String::as_str),
            )
        }),
    ];
    for (rule, what, value) in rules {
        let mut groups: BTreeMap<String, Vec<&Reference>> = BTreeMap::new();
        for r in records {
            if let Some(v) = value(r) {
                groups.entry(v).or_default().push(r);
            }
        }
        let mut found: Vec<Finding> = groups
            .into_iter()
            .filter(|(_, g)| g.len() > 1)
            .map(|(v, g)| duplicate_finding(rule, what, &v, &g, lines))
            .collect();
        found.sort_by(|a, b| key_order(&a.subject, &b.subject));
        out.extend(found);
    }
    out.extend(duplicate_chains(records, lines));
    for r in records {
        if let Some(target) = &r.duplicate_of
            && !keys.contains(target.as_str())
        {
            out.push(with_source(
                Finding::new(
                    "duplicate-target-missing",
                    Severity::Error,
                    r.key.clone(),
                    format!("duplicate_of names key {target}, which the registry does not have"),
                ),
                r,
                lines,
            ));
        }
        if r.ids.doi.is_none() && r.ids.arxiv.is_none() && r.ids.url.is_none() {
            out.push(with_source(
                Finding::new(
                    "no-identifier",
                    Severity::Warn,
                    r.key.clone(),
                    "the entry has no DOI, arXiv id, or URL".to_owned(),
                ),
                r,
                lines,
            ));
        }
        if let Some(id) = &r.ids.openalex
            && crate::openalex::parse_id(id).is_none()
        {
            out.push(with_source(
                Finding::new(
                    "invalid-value",
                    Severity::Error,
                    r.key.clone(),
                    format!("ids.openalex {id:?} is not an OpenAlex work id such as W2345273518"),
                ),
                r,
                lines,
            ));
        }
        for (field, value, allowed) in [
            ("type", &r.kind, &TYPES[..]),
            ("depth", &r.depth, &DEPTHS[..]),
        ] {
            if let Some(v) = value
                && !allowed.contains(&v.as_str())
            {
                out.push(with_source(
                    Finding::new(
                        "invalid-value",
                        Severity::Error,
                        r.key.clone(),
                        format!("{field} {v:?} is not one of {}", allowed.join(", ")),
                    ),
                    r,
                    lines,
                ));
            }
        }
        if let Some(v) = &r.verified {
            let mut found = Vec::new();
            if !VERIFIED_STATUSES.contains(&v.status.as_str()) {
                found.push(Finding::new(
                    "invalid-value",
                    Severity::Error,
                    r.key.clone(),
                    format!(
                        "verified.status {:?} is not one of {}",
                        v.status,
                        VERIFIED_STATUSES.join(", ")
                    ),
                ));
            } else if !matches!(v.status.as_str(), "match" | "manual") {
                found.push(Finding::new(
                    "verified-mismatch",
                    Severity::Warn,
                    r.key.clone(),
                    format!(
                        "papers verify recorded {} against {} on {}; check the entry, then run papers verify --keys {} --record",
                        v.status, v.against, v.at, r.key
                    ),
                ));
            }
            if !valid_iso_date(&v.at) {
                found.push(Finding::new(
                    "malformed-date",
                    Severity::Error,
                    r.key.clone(),
                    format!("verified.at {:?} is not a YYYY-MM-DD calendar date", v.at),
                ));
            }
            out.extend(found.into_iter().map(|f| with_source(f, r, lines)));
        }
        if let Some(doi) = &r.ids.doi
            && (Doi::parse(doi).is_none()
                || !doi.ends_with(|c: char| c.is_ascii_alphanumeric() || c == ')'))
        {
            out.push(with_source(
                Finding::new(
                    "malformed-doi",
                    Severity::Warn,
                    r.key.clone(),
                    format!("doi {doi:?} is not a DOI, or ends in a stray character"),
                ),
                r,
                lines,
            ));
        }
        if let Some(date) = &r.checked
            && !valid_iso_date(date)
        {
            out.push(with_source(
                Finding::new(
                    "malformed-date",
                    Severity::Error,
                    r.key.clone(),
                    format!("checked {date:?} is not a YYYY-MM-DD calendar date"),
                ),
                r,
                lines,
            ));
        }
        if let Some(date) = &r.accessed
            && !valid_iso_date(date)
        {
            out.push(with_source(
                Finding::new(
                    "malformed-date",
                    Severity::Error,
                    r.key.clone(),
                    format!("accessed {date:?} is not a YYYY-MM-DD calendar date"),
                ),
                r,
                lines,
            ));
        }
        if let Some(f) = year_id_mismatch(r) {
            out.push(with_source(f, r, lines));
        }
    }
    out.extend(text_sha256_conflicts(records, lines));
    out
}

/// Normalizes a relative text path (`./a//b.txt` → `a/b.txt`) for grouping.
fn norm_text_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    config::normalize(Path::new(trimmed))
        .to_string_lossy()
        .into_owned()
}

/// Reports an order-independent error finding whenever two or more `texts[]`
/// records (across entries or within a single entry) share a normalized
/// relative path with distinct non-empty `sha256` values (compared ASCII
/// case-insensitively).
fn text_sha256_conflicts(records: &[Reference], lines: &BTreeMap<String, usize>) -> Vec<Finding> {
    #[derive(Default)]
    struct Group<'a> {
        hashes: BTreeSet<String>,
        members: Vec<&'a Reference>,
    }

    let mut by_path: BTreeMap<String, Group<'_>> = BTreeMap::new();
    for r in records {
        let mut seen_paths = BTreeSet::new();
        for t in &r.texts {
            let sha = t.sha256.trim();
            if sha.is_empty() {
                continue;
            }
            let norm = norm_text_path(&t.path);
            if norm.is_empty() {
                continue;
            }
            let group = by_path.entry(norm.clone()).or_default();
            group.hashes.insert(sha.to_ascii_lowercase());
            if seen_paths.insert(norm) {
                group.members.push(r);
            }
        }
    }

    let mut out = Vec::new();
    for (path, mut group) in by_path {
        if group.hashes.len() < 2 {
            continue;
        }
        group.members.sort_by(|a, b| {
            key_order(&a.key, &b.key)
                .then_with(|| {
                    a.source
                        .as_ref()
                        .map(|s| s.path.as_str())
                        .cmp(&b.source.as_ref().map(|s| s.path.as_str()))
                })
                .then_with(|| source_line(a, lines).cmp(&source_line(b, lines)))
        });
        let mut keys: Vec<&str> = group.members.iter().map(|r| r.key.as_str()).collect();
        keys.dedup();
        let hashes: Vec<&str> = group.hashes.iter().map(String::as_str).collect();
        let message = if keys.len() == 1 {
            format!(
                "key {} records conflicting sha256 values for {path}: {}",
                keys[0],
                hashes.join(", ")
            )
        } else {
            format!(
                "keys {} record conflicting sha256 values for {path}: {}",
                keys.join(", "),
                hashes.join(", ")
            )
        };
        let mut f = Finding::new(
            "text-sha256-conflict",
            Severity::Error,
            path.clone(),
            message,
        )
        .data(json!({
            "path": path,
            "keys": keys,
            "hashes": hashes,
        }));
        for r in &group.members {
            if let Some(s) = &r.source {
                let loc = match source_line(r, lines) {
                    Some(line) => format!("line {line} (key {})", r.key),
                    None => format!("key {}", r.key),
                };
                f = f.evidence(&s.path, loc);
            }
        }
        out.push(f);
    }
    out
}

/// Year encoded in a canonical versionless arXiv id (`YYMM.NNNN(N)` or
/// `archive/YYMMNNN`).
fn arxiv_year(id: &str) -> Option<i64> {
    if let Some((yymm, _)) = id.split_once('.') {
        let yy: i64 = yymm.get(..2)?.parse().ok()?;
        Some(2000 + yy)
    } else if let Some((_, num)) = id.split_once('/') {
        let yy: i64 = num.get(..2)?.parse().ok()?;
        Some(if yy >= 91 { 1900 + yy } else { 2000 + yy })
    } else {
        None
    }
}

/// True when `bytes` is a 9-byte ISSN (`NNNN-NNNC`) with a valid Mod-11 check digit.
fn is_issn(bytes: &[u8]) -> bool {
    if bytes.len() != 9 || bytes[4] != b'-' {
        return false;
    }
    let mut sum: u32 = 0;
    for (idx, weight) in [0, 1, 2, 3, 5, 6, 7].into_iter().zip((2..=8).rev()) {
        if !bytes[idx].is_ascii_digit() {
            return false;
        }
        sum += weight * u32::from(bytes[idx] - b'0');
    }
    let check = match bytes[8] {
        b'0'..=b'9' => u32::from(bytes[8] - b'0'),
        b'x' | b'X' => 10,
        _ => return false,
    };
    (sum + check).is_multiple_of(11)
}

/// End index of an ISBN-13 (`978-…` or `979-…`, 5 hyphen-separated digit groups)
/// starting at `bytes[pos]`, if present.
fn isbn13_end(bytes: &[u8], pos: usize) -> Option<usize> {
    if pos > 0 && bytes[pos - 1].is_ascii_alphanumeric() {
        return None;
    }
    let rest = bytes.get(pos..)?;
    if !(rest.starts_with(b"978-") || rest.starts_with(b"979-")) {
        return None;
    }
    let mut cur = pos + 3;
    let mut total_digits = 3usize;
    for _ in 0..4 {
        if bytes.get(cur) != Some(&b'-') {
            return None;
        }
        cur += 1;
        let start = cur;
        while cur < bytes.len() && bytes[cur].is_ascii_digit() {
            cur += 1;
        }
        if cur == start {
            return None;
        }
        total_digits += cur - start;
    }
    (total_digits == 13).then_some(cur)
}

/// Plausible 4-digit years (1900–2099) embedded in a DOI suffix, ignoring
/// ISBN-13 prefixes, valid-checksum ISSNs, letter-attached ids (such as
/// `w1956`), and bare trailing record numbers (such as `zenodo.1956`).
fn doi_years(doi: &str) -> Vec<i64> {
    let Some((_, suffix)) = doi.split_once('/') else {
        return Vec::new();
    };
    let bytes = suffix.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = isbn13_end(bytes, i) {
            i = end;
            continue;
        }
        if (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && i + 9 <= bytes.len()
            && is_issn(&bytes[i..i + 9])
            && (i + 9 == bytes.len() || !bytes[i + 9].is_ascii_alphanumeric())
        {
            i += 9;
            continue;
        }
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
            let right_ok = i < bytes.len()
                && !bytes[i].is_ascii_alphanumeric()
                && (bytes[i] == b')' || bytes[i + 1..].iter().any(u8::is_ascii_alphanumeric));
            if i - start == 4 && left_ok && right_ok {
                let y: i64 = suffix[start..i].parse().unwrap_or_default();
                if (1900..=2099).contains(&y) && !out.contains(&y) {
                    out.push(y);
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Warns when `r.year` differs widely from the year embedded in the entry's
/// DOI (`|year - doi_year| > 10`) or arXiv id (`year < arxiv_year - 10` or
/// `year > arxiv_year + 15`, allowing multi-year preprint revisions and
/// journal publication after an initial arXiv posting).
fn year_id_mismatch(r: &Reference) -> Option<Finding> {
    const DOI_MAX_GAP: i64 = 10;
    const ARXIV_MAX_BEFORE: i64 = 10;
    const ARXIV_MAX_AFTER: i64 = 15;

    let year = r.year?;
    if let Some(doi) = entry_doi(r) {
        let years = doi_years(&doi);
        if !years.is_empty() {
            if years.iter().all(|&dy| (year - dy).abs() > DOI_MAX_GAP) {
                let id_year = *years
                    .iter()
                    .min_by_key(|&&dy| (year - dy).abs())
                    .expect("non-empty");
                return Some(
                    Finding::new(
                        "year-id-mismatch",
                        Severity::Warn,
                        r.key.clone(),
                        format!("year {year} differs widely from DOI {doi} (year {id_year})"),
                    )
                    .data(json!({
                        "year": year,
                        "id_year": id_year,
                        "id": doi,
                        "source": "doi",
                    })),
                );
            }
            // The DOI embeds a year consistent with `r.year`; do not flag an
            // older arXiv preprint id on the same record.
            return None;
        }
    }
    if let Some(arxiv) = entry_arxiv(r)
        && let Some(id_year) = arxiv_year(&arxiv)
        && (year < id_year - ARXIV_MAX_BEFORE || year > id_year + ARXIV_MAX_AFTER)
    {
        return Some(
            Finding::new(
                "year-id-mismatch",
                Severity::Warn,
                r.key.clone(),
                format!("year {year} differs widely from arXiv id {arxiv} (year {id_year})"),
            )
            .data(json!({
                "year": year,
                "id_year": id_year,
                "id": arxiv,
                "source": "arxiv",
            })),
        );
    }
    None
}

/// `duplicate_of` links followed from each key: a cycle once per cycle, at
/// its least key, and a chain at each key whose target is itself a
/// duplicate, naming the key the chain ends at. Missing targets are left to
/// `duplicate-target-missing`.
fn duplicate_chains(records: &[Reference], lines: &BTreeMap<String, usize>) -> Vec<Finding> {
    let by_key: BTreeMap<&str, &Reference> = records.iter().map(|r| (r.key.as_str(), r)).collect();
    let next = |k: &str| by_key.get(k).and_then(|r| r.duplicate_of.as_deref());
    let mut out = Vec::new();
    let mut cycles: BTreeSet<Vec<&str>> = BTreeSet::new();
    let mut members: Vec<&Reference> = records.iter().collect();
    members.sort_by(|a, b| key_order(&a.key, &b.key));
    for r in members {
        let Some(target) = r.duplicate_of.as_deref() else {
            continue;
        };
        // The path from `r` until it ends, leaves the registry, or repeats.
        let mut path = vec![r.key.as_str()];
        let mut at = target;
        let repeat = loop {
            if let Some(i) = path.iter().position(|k| *k == at) {
                break Some(i);
            }
            if !by_key.contains_key(at) {
                break None;
            }
            path.push(at);
            match next(at) {
                Some(n) => at = n,
                None => break None,
            }
        };
        match repeat {
            Some(i) => {
                let mut cycle = path[i..].to_vec();
                let least = (0..cycle.len())
                    .min_by(|a, b| key_order(cycle[*a], cycle[*b]))
                    .unwrap_or(0);
                cycle.rotate_left(least);
                if i == 0 && cycles.insert(cycle.clone()) {
                    let mut shown = cycle.clone();
                    shown.push(cycle[0]);
                    out.push(with_source(
                        Finding::new(
                            "duplicate-cycle",
                            Severity::Error,
                            cycle[0].to_owned(),
                            format!(
                                "duplicate_of links form a cycle: {}; one key must be the survivor, with no duplicate_of",
                                shown.join(" → ")
                            ),
                        )
                        .data(json!({ "keys": cycle })),
                        by_key[cycle[0]],
                        lines,
                    ));
                }
            }
            // Only a chain that ends at a surviving entry: the end is named.
            None if path.len() > 2 && by_key.contains_key(at) => out.push(with_source(
                Finding::new(
                    "duplicate-chain",
                    Severity::Warn,
                    r.key.clone(),
                    format!(
                        "duplicate_of names {target}, which is itself a duplicate: {}; point it at {at}",
                        path.join(" → ")
                    ),
                ),
                r,
                lines,
            )),
            None => {}
        }
    }
    out
}

fn valid_iso_date(s: &str) -> bool {
    s.len() == 10 && s.parse::<jiff::civil::Date>().is_ok()
}

fn source_line(r: &Reference, lines: &BTreeMap<String, usize>) -> Option<usize> {
    r.source
        .as_ref()
        .and_then(|s| s.line)
        .or_else(|| lines.get(&r.key).copied())
}

fn with_source(f: Finding, r: &Reference, lines: &BTreeMap<String, usize>) -> Finding {
    match &r.source {
        Some(s) => match source_line(r, lines) {
            Some(line) => f.evidence(&s.path, format!("line {line}")),
            None => f.evidence(&s.path, format!("key {}", r.key)),
        },
        None => f,
    }
}

/// One finding per group of keys sharing a value. A group whose members all
/// point (via `duplicate_of`) at one surviving member is already annotated: info.
fn duplicate_finding(
    rule: &'static str,
    what: &str,
    value: &str,
    group: &[&Reference],
    lines: &BTreeMap<String, usize>,
) -> Finding {
    let mut members: Vec<&Reference> = group.to_vec();
    members.sort_by(|a, b| key_order(&a.key, &b.key));
    let keys: Vec<&str> = members.iter().map(|r| r.key.as_str()).collect();
    let survivors: Vec<&&Reference> = members
        .iter()
        .filter(|r| r.duplicate_of.is_none())
        .collect();
    let annotated = survivors.len() == 1
        && members
            .iter()
            .filter(|r| r.duplicate_of.is_some())
            .all(|r| r.duplicate_of.as_deref() == Some(survivors[0].key.as_str()));
    let (severity, message) = if annotated {
        (
            Severity::Info,
            format!(
                "keys {} share {what} {value}; annotated as duplicates of {}",
                keys.join(", "),
                survivors[0].key
            ),
        )
    } else {
        (
            Severity::Warn,
            format!("keys {} share {what} {value}", keys.join(", ")),
        )
    };
    let mut f = Finding::new(rule, severity, keys[0].to_owned(), message).data(json!({
        "keys": keys,
        "value": value,
        "annotated": annotated,
    }));
    for r in &members {
        if let Some(s) = &r.source {
            let loc = match source_line(r, lines) {
                Some(line) => format!("line {line} (key {})", r.key),
                None => format!("key {}", r.key),
            };
            f = f.evidence(&s.path, loc);
        }
    }
    f
}

/// Checks `records` against registries from other git worktrees, reporting:
/// - `worktree-duplicate-doi`: a DOI already registered under another key in another worktree;
/// - `worktree-duplicate-arxiv`: an arXiv id already registered under another key in another worktree;
/// - `worktree-key-conflict`: a key that another worktree uses for a different normalized title.
pub fn check_other_worktrees(
    records: &[Reference],
    lines: &BTreeMap<String, usize>,
    others: &[OtherRegistry],
) -> Vec<Finding> {
    if others.is_empty() || records.is_empty() {
        return Vec::new();
    }
    let mut local_doi_keys: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    let mut local_arxiv_keys: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    for r in records {
        if let Some(doi) = entry_doi(r) {
            local_doi_keys.entry(doi).or_default().insert(&r.key);
        }
        if let Some(arxiv) = entry_arxiv(r) {
            local_arxiv_keys.entry(arxiv).or_default().insert(&r.key);
        }
    }

    let mut out = Vec::new();
    for other in others {
        let other_path = other.path.display().to_string();
        let other_by_key: BTreeMap<&str, &Reference> =
            other.records.iter().map(|o| (o.key.as_str(), o)).collect();
        let mut other_by_doi: BTreeMap<String, Vec<&Reference>> = BTreeMap::new();
        let mut other_by_arxiv: BTreeMap<String, Vec<&Reference>> = BTreeMap::new();
        for o in &other.records {
            if let Some(doi) = entry_doi(o) {
                other_by_doi.entry(doi).or_default().push(o);
            }
            if let Some(arxiv) = entry_arxiv(o) {
                other_by_arxiv.entry(arxiv).or_default().push(o);
            }
        }

        for r in records {
            // 1. Key used for a different title in the other worktree.
            if let Some(o) = other_by_key.get(r.key.as_str())
                && let (Some(lt), Some(ot)) = (r.title.as_deref(), o.title.as_deref())
            {
                let lk = text::key(lt);
                let ok = text::key(ot);
                if !lk.is_empty() && !ok.is_empty() && lk != ok {
                    let f = Finding::new(
                        "worktree-key-conflict",
                        Severity::Warn,
                        r.key.clone(),
                        format!(
                            "key {} has title {lt:?} here, but worktree {} uses it for {ot:?}",
                            r.key, other.branch
                        ),
                    )
                    .data(json!({
                        "key": r.key,
                        "branch": other.branch,
                        "title": lt,
                        "other_title": ot,
                    }))
                    .evidence(
                        &other_path,
                        format!("worktree {} (key {})", other.branch, o.key),
                    );
                    out.push(with_source(f, r, lines));
                }
            }

            // 2. DOI registered under a different key in the other worktree.
            if let Some(doi) = entry_doi(r)
                && let Some(matches) = other_by_doi.get(&doi)
            {
                for o in matches {
                    if o.key == r.key
                        || r.duplicate_of.as_deref() == Some(o.key.as_str())
                        || o.duplicate_of.as_deref() == Some(r.key.as_str())
                        || local_doi_keys
                            .get(&doi)
                            .is_some_and(|ks| ks.contains(o.key.as_str()))
                    {
                        continue;
                    }
                    let f = Finding::new(
                        "worktree-duplicate-doi",
                        Severity::Warn,
                        r.key.clone(),
                        format!(
                            "DOI {doi} is also registered as key {} in worktree {}",
                            o.key, other.branch
                        ),
                    )
                    .data(json!({
                        "key": r.key,
                        "other_key": o.key,
                        "branch": other.branch,
                        "value": doi,
                    }))
                    .evidence(
                        &other_path,
                        format!("worktree {} (key {})", other.branch, o.key),
                    );
                    out.push(with_source(f, r, lines));
                }
            }

            // 3. arXiv id registered under a different key in the other worktree.
            if let Some(arxiv) = entry_arxiv(r)
                && let Some(matches) = other_by_arxiv.get(&arxiv)
            {
                for o in matches {
                    if o.key == r.key
                        || r.duplicate_of.as_deref() == Some(o.key.as_str())
                        || o.duplicate_of.as_deref() == Some(r.key.as_str())
                        || local_arxiv_keys
                            .get(&arxiv)
                            .is_some_and(|ks| ks.contains(o.key.as_str()))
                    {
                        continue;
                    }
                    let f = Finding::new(
                        "worktree-duplicate-arxiv",
                        Severity::Warn,
                        r.key.clone(),
                        format!(
                            "arXiv id {arxiv} is also registered as key {} in worktree {}",
                            o.key, other.branch
                        ),
                    )
                    .data(json!({
                        "key": r.key,
                        "other_key": o.key,
                        "branch": other.branch,
                        "value": arxiv,
                    }))
                    .evidence(
                        &other_path,
                        format!("worktree {} (key {})", other.branch, o.key),
                    );
                    out.push(with_source(f, r, lines));
                }
            }
        }
    }

    out.sort_by(|a, b| {
        key_order(&a.subject, &b.subject)
            .then_with(|| a.rule.cmp(b.rule))
            .then_with(|| a.message.cmp(&b.message))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Source;

    fn check(records: &[Reference]) -> Vec<Finding> {
        check_with_lines(records, &BTreeMap::new())
    }

    fn rec(key: &str) -> Reference {
        let mut r = Reference::new(key.to_owned());
        r.source = Some(Source {
            path: "refs.md".into(),
            line: Some(key.parse().unwrap_or(1) * 10),
        });
        r
    }

    fn rules(findings: &[Finding]) -> Vec<(&str, Severity, &str)> {
        findings
            .iter()
            .map(|f| (f.rule, f.severity, f.subject.as_str()))
            .collect()
    }

    #[test]
    fn ids_in_urls_and_arxiv_dois_are_compared() {
        let mut x = rec("1");
        x.ids.arxiv = Some("2601.00002".into());
        let mut y = rec("2");
        y.ids.url = Some("https://arxiv.org/abs/2601.00002v2".into());
        let mut z = rec("3");
        z.ids.doi = Some("10.48550/arXiv.2601.00002".into());
        let mut p = rec("4");
        p.ids.doi = Some("10.5555/w9".into());
        let mut q = rec("5");
        q.ids.url = Some("https://doi.org/10.5555/W9".into());
        let found = check(&[x, y, z, p, q]);
        let subjects = |rule: &str| -> Vec<&str> {
            found
                .iter()
                .filter(|f| f.rule == rule)
                .map(|f| f.subject.as_str())
                .collect()
        };
        assert_eq!(subjects("duplicate-arxiv").len(), 1, "{found:?}");
        assert!(
            found
                .iter()
                .any(|f| f.rule == "duplicate-arxiv" && f.message.contains("1, 2, 3")),
            "{found:?}"
        );
        assert_eq!(subjects("duplicate-doi"), ["4"], "{found:?}");
        assert!(subjects("duplicate-url").is_empty(), "{found:?}");
    }

    #[test]
    fn flags_shared_identifiers() {
        let mut a = rec("1");
        a.ids.doi = Some("10.1234/ABC".into());
        a.ids.url = Some("https://www.example.org/paper/".into());
        let mut b = rec("2");
        b.ids.doi = Some("10.1234/abc".into());
        b.ids.url = Some("http://example.org/paper#top".into());
        let mut c = rec("3");
        c.ids.arxiv = Some("2601.00001".into());
        c.version = Some("v1".into());
        c.title = Some("Widgets, Revisited".into());
        c.authors = Some(vec!["Ann Lee".into()]);
        let mut d = rec("4");
        d.ids.arxiv = Some("2601.00001".into());
        d.version = Some("v3".into());
        d.title = Some("widgets revisited".into());
        d.authors = Some(vec!["A. Lee".into()]);
        let mut e = rec("5");
        e.ids.url = Some("https://arxiv.org/abs/2601.00001".into());
        let f = rec("6");
        let found = check(&[a, b, c, d, e, f]);
        let got = rules(&found);
        assert!(
            got.contains(&("duplicate-doi", Severity::Warn, "1")),
            "{got:?}"
        );
        assert!(
            got.contains(&("duplicate-url", Severity::Warn, "1")),
            "{got:?}"
        );
        assert!(
            got.contains(&("duplicate-arxiv", Severity::Warn, "3")),
            "{got:?}"
        );
        assert!(
            got.contains(&("duplicate-title", Severity::Warn, "3")),
            "{got:?}"
        );
        assert!(
            got.contains(&("no-identifier", Severity::Warn, "6")),
            "{got:?}"
        );
        // arXiv landing pages are left to the arXiv rule.
        assert_eq!(got.iter().filter(|g| g.0 == "duplicate-url").count(), 1);
        let doi = found.iter().find(|f| f.rule == "duplicate-doi").unwrap();
        assert_eq!(doi.data.as_ref().unwrap()["keys"], json!(["1", "2"]));
        assert_eq!(doi.evidence.len(), 2);
    }

    #[test]
    fn annotated_duplicates_are_info() {
        let mut a = rec("177");
        a.ids.arxiv = Some("2601.00001".into());
        let mut b = rec("679");
        b.ids.arxiv = Some("2601.00001".into());
        b.duplicate_of = Some("177".into());
        let mut c = rec("700");
        c.duplicate_of = Some("999".into());
        c.ids.url = Some("https://example.org/x".into());
        c.accessed = Some("2026-02-30".into());
        c.depth = Some("skimmed".into());
        let got = check(&[a, b, c]);
        let got = rules(&got);
        assert!(
            got.contains(&("duplicate-arxiv", Severity::Info, "177")),
            "{got:?}"
        );
        assert!(got.contains(&("duplicate-target-missing", Severity::Error, "700")));
        assert!(got.contains(&("malformed-date", Severity::Error, "700")));
        assert!(got.contains(&("invalid-value", Severity::Error, "700")));
    }

    #[test]
    fn stray_doi_ends_are_reported() {
        let mut a = rec("1");
        a.ids.doi = Some("10.18653/v1/2026.acl-long.923`".into());
        let mut b = rec("2");
        b.ids.doi = Some("not a doi".into());
        let mut c = rec("3");
        c.ids.doi = Some("10.5555/0304-405x(90)90011-x".into());
        let mut d = rec("4");
        d.ids.doi = Some("10.1002/(sici)1097-0258(1996)".into());
        let got = check(&[a, b, c, d]);
        let got: Vec<_> = rules(&got)
            .into_iter()
            .filter(|g| g.0 == "malformed-doi")
            .collect();
        assert_eq!(
            got,
            [
                ("malformed-doi", Severity::Warn, "1"),
                ("malformed-doi", Severity::Warn, "2")
            ]
        );
    }

    #[test]
    fn duplicate_cycles_and_chains_are_reported() {
        let link = |key: &str, to: Option<&str>| {
            let mut r = rec(key);
            r.ids.url = Some(format!("https://example.org/{key}"));
            r.duplicate_of = to.map(str::to_owned);
            r
        };
        let records = [
            link("1", Some("2")),
            link("2", Some("3")),
            link("3", Some("1")),
            link("4", Some("1")),
            link("5", Some("5")),
            link("6", None),
            link("7", Some("8")),
            link("8", Some("6")),
            link("9", Some("6")),
        ];
        let found = check(&records);
        let got = rules(&found);
        let cycles: Vec<_> = got.iter().filter(|g| g.0 == "duplicate-cycle").collect();
        assert_eq!(
            cycles,
            [
                &("duplicate-cycle", Severity::Error, "1"),
                &("duplicate-cycle", Severity::Error, "5")
            ],
            "each cycle once, at its least key; 4 leads into one"
        );
        let cycle = found.iter().find(|f| f.rule == "duplicate-cycle").unwrap();
        assert!(cycle.message.contains("1 → 2 → 3 → 1"), "{}", cycle.message);
        let chains: Vec<_> = found
            .iter()
            .filter(|f| f.rule == "duplicate-chain")
            .collect();
        assert_eq!(chains.len(), 1, "{got:?}");
        assert_eq!(chains[0].subject, "7");
        assert!(
            chains[0].message.contains("7 → 8 → 6; point it at 6"),
            "{}",
            chains[0].message
        );
    }

    #[test]
    fn recorded_verification_is_checked() {
        let verified = |key: &str, at: &str, status: &str| {
            let mut r = rec(key);
            r.ids.url = Some(format!("https://example.org/{key}"));
            r.verified = Some(crate::registry::Verified {
                at: at.into(),
                against: "crossref".into(),
                status: status.into(),
            });
            r
        };
        let records = [
            verified("1", "2026-11-12", "match"),
            verified("2", "2026-11-12", "mismatch"),
            verified("3", "2026-11-12", "not-found"),
            verified("4", "2026-11-12", "checked"),
            verified("5", "12 November", "match"),
            verified("6", "12 November", "checked"),
            verified("7", "2026-11-12", "manual"),
        ];
        let mut hand = verified("8", "2026-11-12", "manual");
        hand.checked = Some("todo".into());
        let mut records = records.to_vec();
        records.push(hand);
        let found = check(&records);
        let got = rules(&found);
        assert_eq!(
            got,
            [
                ("verified-mismatch", Severity::Warn, "2"),
                ("verified-mismatch", Severity::Warn, "3"),
                ("invalid-value", Severity::Error, "4"),
                ("malformed-date", Severity::Error, "5"),
                ("invalid-value", Severity::Error, "6"),
                ("malformed-date", Severity::Error, "6"),
                ("malformed-date", Severity::Error, "8"),
            ]
        );
    }

    #[test]
    fn an_openalex_id_that_is_no_work_id_is_reported() {
        let with = |key: &str, id: &str| {
            let mut r = rec(key);
            r.ids.url = Some(format!("https://example.org/{key}"));
            r.ids.openalex = Some(id.into());
            r
        };
        let records = [
            with("1", "W2345273518"),
            with("2", "https://openalex.org/W2345273518"),
            with("3", "2345273518"),
        ];
        let got: Vec<(&str, &str)> = check(&records)
            .iter()
            .map(|f| (f.rule, f.message.as_str()))
            .filter(|(rule, _)| *rule == "invalid-value")
            .map(|(rule, m)| {
                (
                    rule,
                    if m.contains("ids.openalex") {
                        "openalex"
                    } else {
                        "other"
                    },
                )
            })
            .collect();
        assert_eq!(got, [("invalid-value", "openalex")]);
    }

    #[test]
    fn lineless_source_uses_line_map_or_key_in_evidence() {
        let mut r = Reference::new("42".into());
        r.source = Some(Source {
            path: "refs.md".into(),
            line: None,
        });
        let without_lines = check_with_lines(std::slice::from_ref(&r), &BTreeMap::new());
        assert_eq!(without_lines[0].evidence[0].locator, "key 42");
        let lines = BTreeMap::from([("42".to_owned(), 117)]);
        let with_lines = check_with_lines(&[r], &lines);
        assert_eq!(with_lines[0].evidence[0].locator, "line 117");
    }

    #[test]
    fn check_other_worktrees_flags_conflicts_and_ignores_shared_entries() {
        let mut shared_local = rec("1");
        shared_local.title = Some("Shared: A Study".into());
        shared_local.ids.doi = Some("10.1234/shared.1".into());

        // Punctuation-only title difference on same key is not a conflict.
        let mut shared_other = rec("1");
        shared_other.title = Some("shared — a study".into());
        shared_other.ids.doi = Some("10.1234/shared.1".into());

        // Same key, different title -> worktree-key-conflict.
        let mut clash_local = rec("11");
        clash_local.title = Some("HoH: Hierarchical History".into());
        clash_local.ids.arxiv = Some("2503.04800".into());

        let mut clash_other = rec("11");
        clash_other.title = Some("FRESCO: Fast Retrieval".into());
        clash_other.ids.arxiv = Some("2604.14227".into());

        // Duplicate arXiv id under a different key -> worktree-duplicate-arxiv.
        let mut dup_arxiv_local = rec("12");
        dup_arxiv_local.title = Some("FRESCO: Fast Retrieval".into());
        dup_arxiv_local.ids.url = Some("https://arxiv.org/abs/2604.14227v2".into());

        // Duplicate DOI under a different key -> worktree-duplicate-doi.
        let mut dup_doi_other = rec("13");
        dup_doi_other.title = Some("Alpha Study".into());
        dup_doi_other.ids.doi = Some("10.5555/alpha.1".into());

        let mut dup_doi_local = rec("14");
        dup_doi_local.title = Some("Alpha Study".into());
        dup_doi_local.ids.url = Some("https://doi.org/10.5555/ALPHA.1".into());

        // Annotated duplicate pointing to other key is skipped.
        let mut annotated_local = rec("15");
        annotated_local.ids.doi = Some("10.5555/alpha.1".into());
        annotated_local.duplicate_of = Some("13".into());

        let others = [OtherRegistry {
            branch: "task/peer".into(),
            path: std::path::PathBuf::from("/wt/docs/references.jsonl"),
            records: vec![shared_other, clash_other, dup_doi_other],
        }];
        let found = check_other_worktrees(
            &[
                shared_local,
                clash_local,
                dup_arxiv_local,
                dup_doi_local,
                annotated_local,
            ],
            &BTreeMap::new(),
            &others,
        );
        let got = rules(&found);
        assert_eq!(
            got,
            [
                ("worktree-key-conflict", Severity::Warn, "11"),
                ("worktree-duplicate-arxiv", Severity::Warn, "12"),
                ("worktree-duplicate-doi", Severity::Warn, "14"),
            ],
            "{found:#?}"
        );
        for f in &found {
            assert_eq!(f.data.as_ref().unwrap()["branch"], "task/peer");
        }
    }

    #[test]
    fn flags_year_differing_widely_from_doi_or_arxiv_id() {
        let mut bad_doi = rec("1");
        bad_doi.year = Some(1956);
        bad_doi.ids.doi = Some("10.18653/v1/2026.acl-industry.133".into());

        let mut bad_arxiv = rec("2");
        bad_arxiv.year = Some(1956);
        bad_arxiv.ids.arxiv = Some("2601.00001".into());

        let mut ok_doi = rec("3");
        ok_doi.year = Some(2026);
        ok_doi.ids.doi = Some("10.18653/v1/2026.acl-industry.134".into());

        // Preprint revised/published 11 years later on arXiv is normal.
        let mut revised_arxiv = rec("4");
        revised_arxiv.year = Some(2018);
        revised_arxiv.ids.arxiv = Some("0706.2552".into());

        // Wiley ISSN (1911-3846) inside DOI is ignored; year 2011 matches 2012.
        let mut issn_doi = rec("5");
        issn_doi.year = Some(2012);
        issn_doi.ids.doi = Some("10.1111/j.1911-3846.2011.01130.x".into());

        // Springer ISBN-13 and bare trailing numeric record ids are ignored.
        let mut isbn_doi = rec("6");
        isbn_doi.year = Some(2025);
        isbn_doi.ids.doi = Some("10.1007/978-0-1234-1956-1_2".into());

        let mut zenodo_doi = rec("7");
        zenodo_doi.year = Some(2025);
        zenodo_doi.ids.doi = Some("10.5281/zenodo.1956".into());

        // Old-style arXiv id (hep-th/9901001 -> 1999) with bad year 1956.
        let mut old_arxiv = rec("8");
        old_arxiv.year = Some(1956);
        old_arxiv.ids.arxiv = Some("hep-th/9901001".into());

        let found = check(&[
            bad_doi,
            bad_arxiv,
            ok_doi,
            revised_arxiv,
            issn_doi,
            isbn_doi,
            zenodo_doi,
            old_arxiv,
        ]);
        let got: Vec<_> = rules(&found)
            .into_iter()
            .filter(|g| g.0 == "year-id-mismatch")
            .collect();
        assert_eq!(
            got,
            [
                ("year-id-mismatch", Severity::Warn, "1"),
                ("year-id-mismatch", Severity::Warn, "2"),
                ("year-id-mismatch", Severity::Warn, "8"),
            ],
            "{found:#?}"
        );
    }

    fn text(path: &str, sha256: &str) -> crate::registry::Text {
        crate::registry::Text {
            path: path.into(),
            sha256: sha256.into(),
            origin: None,
            retrieved: None,
            extra: serde_json::Map::new(),
        }
    }

    #[test]
    fn text_sha256_conflict_is_order_independent_and_normalizes_paths() {
        let mut a = rec("2");
        a.ids.url = Some("https://example.org/2".into());
        a.texts.push(text("./a//b.txt", "BBBB"));
        let mut b = rec("10");
        b.ids.url = Some("https://example.org/10".into());
        b.texts.push(text("a/sub/../b.txt", "aaaa"));
        let mut c = rec("1");
        c.ids.url = Some("https://example.org/1".into());
        c.texts.push(text("a/b.txt", "bbbb"));

        let fwd: Vec<Finding> = check(&[a.clone(), b.clone(), c.clone()])
            .into_iter()
            .filter(|f| f.rule == "text-sha256-conflict")
            .collect();
        let rev: Vec<Finding> = check(&[b, c, a])
            .into_iter()
            .filter(|f| f.rule == "text-sha256-conflict")
            .collect();

        assert_eq!(fwd.len(), 1, "{fwd:#?}");
        assert_eq!(rev.len(), 1, "{rev:#?}");
        let f_fwd = &fwd[0];
        let f_rev = &rev[0];
        assert_eq!(f_fwd.severity, Severity::Error);
        assert_eq!(f_fwd.subject, "a/b.txt");
        assert_eq!(f_fwd.message, f_rev.message);
        assert_eq!(f_fwd.evidence, f_rev.evidence);
        assert_eq!(f_fwd.data, f_rev.data);
        assert_eq!(
            f_fwd.data,
            Some(json!({
                "path": "a/b.txt",
                "keys": ["1", "2", "10"],
                "hashes": ["aaaa", "bbbb"],
            }))
        );
        assert_eq!(f_fwd.evidence.len(), 3);
        assert_eq!(f_fwd.evidence[0].locator, "line 10 (key 1)");
        assert_eq!(f_fwd.evidence[1].locator, "line 20 (key 2)");
        assert_eq!(f_fwd.evidence[2].locator, "line 100 (key 10)");
    }

    #[test]
    fn text_sha256_conflict_ignores_matching_case_insensitive_and_empty_hashes() {
        let mut a = rec("1");
        a.ids.url = Some("https://example.org/1".into());
        a.texts.push(text("sources/text/shared.txt", "AABBCC"));
        a.texts.push(text("sources/text/same.txt", "deadbeef"));
        let mut b = rec("2");
        b.ids.url = Some("https://example.org/2".into());
        b.texts.push(text("./sources/text//shared.txt", "aabbcc"));
        b.texts.push(text("sources/text/same.txt", "deadbeef"));
        let mut c = rec("3");
        c.ids.url = Some("https://example.org/3".into());
        c.texts.push(text("sources/text/shared.txt", ""));
        c.texts.push(text("sources/text/same.txt", "   "));

        let conflicts: Vec<Finding> = check(&[a, b, c])
            .into_iter()
            .filter(|f| f.rule == "text-sha256-conflict")
            .collect();
        assert!(conflicts.is_empty(), "{conflicts:#?}");
    }

    #[test]
    fn text_sha256_conflict_detects_within_single_record() {
        let mut a = rec("7");
        a.ids.url = Some("https://example.org/7".into());
        a.texts.push(text("sources/text/7.txt", "1111"));
        a.texts.push(text("./sources/text//7.txt", "2222"));

        let conflicts: Vec<Finding> = check(&[a])
            .into_iter()
            .filter(|f| f.rule == "text-sha256-conflict")
            .collect();
        assert_eq!(conflicts.len(), 1, "{conflicts:#?}");
        let f = &conflicts[0];
        assert_eq!(f.severity, Severity::Error);
        assert_eq!(f.subject, "sources/text/7.txt");
        assert_eq!(
            f.data,
            Some(json!({
                "path": "sources/text/7.txt",
                "keys": ["7"],
                "hashes": ["1111", "2222"],
            }))
        );
        assert_eq!(f.evidence.len(), 1);
        assert_eq!(f.evidence[0].locator, "line 70 (key 7)");
    }
}
