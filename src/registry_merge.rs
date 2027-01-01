//! Three-way by-key merge for `rf.reference/1` registries (`papers registry merge`).
//!
//! Designed as a Git custom merge driver (`papers registry merge %O %A %B`):
//! reads the ancestor (`base`), current (`ours`), and other (`theirs`) JSONL
//! files, merges entries by `key` (and field-by-field when both branches edited
//! the same key, taking the union of `texts[]` by `path`), sorts by
//! [`registry::key_order`], and overwrites `ours`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::{Map, Value};

use crate::derivative;
use crate::registry::{self, Ids, Reference, Source, Text, Verified};

/// Details of an irreconcilable conflict on one registry key.
#[derive(Debug, Clone, PartialEq)]
pub struct ConflictEntry {
    pub key: String,
    pub fields: Vec<String>,
    pub ours: Option<Reference>,
    pub theirs: Option<Reference>,
}

/// Result of merging one registry key across base, ours, and theirs.
#[derive(Debug, Clone, PartialEq)]
pub enum EntryOutcome {
    /// Entry was deleted cleanly.
    Deleted,
    /// Entry merged cleanly.
    Merged(Box<Reference>),
    /// Entry has irreconcilable conflicts on `fields`.
    Conflict(Box<ConflictEntry>),
}

/// Summary of merging three registry files.
#[derive(Debug, Clone, PartialEq)]
pub struct MergeResult {
    pub outcomes: Vec<EntryOutcome>,
}

impl MergeResult {
    /// True when every key merged without conflict.
    pub fn is_clean(&self) -> bool {
        self.outcomes
            .iter()
            .all(|o| !matches!(o, EntryOutcome::Conflict { .. }))
    }

    /// Conflict descriptions for stderr reporting.
    pub fn conflicts(&self) -> Vec<(&str, &[String])> {
        self.outcomes
            .iter()
            .filter_map(|o| match o {
                EntryOutcome::Conflict(c) => Some((c.key.as_str(), c.fields.as_slice())),
                _ => None,
            })
            .collect()
    }

    /// Renders the merged registry; conflicted keys get standard Git conflict
    /// markers around only those entries, while clean keys render as JSONL.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for item in &self.outcomes {
            match item {
                EntryOutcome::Deleted => {}
                EntryOutcome::Merged(r) => {
                    out +=
                        &serde_json::to_string(r.as_ref()).expect("references serialize to JSON");
                    out.push('\n');
                }
                EntryOutcome::Conflict(c) => {
                    out += "<<<<<<< ours\n";
                    if let Some(o) = &c.ours {
                        out += &serde_json::to_string(o).expect("references serialize to JSON");
                        out.push('\n');
                    }
                    out += "=======\n";
                    if let Some(t) = &c.theirs {
                        out += &serde_json::to_string(t).expect("references serialize to JSON");
                        out.push('\n');
                    }
                    out += ">>>>>>> theirs\n";
                }
            }
        }
        out
    }
}

/// Runs the three-way merge driver on `base`, `ours`, and `theirs`, writing
/// the merged output to `ours`. Returns `Ok(true)` when clean, `Ok(false)` on
/// conflict (after writing conflict markers to `ours`), and `Err` on I/O or
/// parse error (leaving `ours` untouched).
pub fn merge_files(base: &Path, ours: &Path, theirs: &Path) -> Result<bool, String> {
    let read =
        |path: &Path| std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()));
    let base_text = read(base)?;
    let ours_text = read(ours)?;
    let theirs_text = read(theirs)?;

    let base_records = registry::parse(&base_text, &base.display().to_string())?;
    let ours_records = registry::parse(&ours_text, &ours.display().to_string())?;
    let theirs_records = registry::parse(&theirs_text, &theirs.display().to_string())?;

    let result = merge_three_way(
        &base_records,
        &base.display().to_string(),
        &ours_records,
        &ours.display().to_string(),
        &theirs_records,
        &theirs.display().to_string(),
    )?;

    derivative::write(ours, result.render().as_bytes())?;
    for (key, fields) in result.conflicts() {
        eprintln!("papers: merge conflict on key {key}: {}", fields.join(", "));
    }
    Ok(result.is_clean())
}

fn index_by_key<'a>(
    records: &'a [Reference],
    origin: &str,
) -> Result<BTreeMap<&'a str, &'a Reference>, String> {
    let mut map = BTreeMap::new();
    for r in records {
        if map.insert(r.key.as_str(), r).is_some() {
            return Err(format!("{origin}: duplicate key {:?}", r.key));
        }
    }
    Ok(map)
}

/// Three-way by-key merge of parsed registry record lists.
pub fn merge_three_way(
    base: &[Reference],
    base_origin: &str,
    ours: &[Reference],
    ours_origin: &str,
    theirs: &[Reference],
    theirs_origin: &str,
) -> Result<MergeResult, String> {
    let b_map = index_by_key(base, base_origin)?;
    let o_map = index_by_key(ours, ours_origin)?;
    let t_map = index_by_key(theirs, theirs_origin)?;

    let mut keys: Vec<&str> = b_map
        .keys()
        .chain(o_map.keys())
        .chain(t_map.keys())
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    keys.sort_by(|a, b| registry::key_order(a, b));

    let outcomes = keys
        .into_iter()
        .map(|k| {
            merge_entry(
                b_map.get(k).copied(),
                o_map.get(k).copied(),
                t_map.get(k).copied(),
            )
        })
        .collect();
    Ok(MergeResult { outcomes })
}

fn merge_entry(
    base: Option<&Reference>,
    ours: Option<&Reference>,
    theirs: Option<&Reference>,
) -> EntryOutcome {
    match (base, ours, theirs) {
        (None, None, None) => EntryOutcome::Deleted,
        (None, Some(o), None) => EntryOutcome::Merged(Box::new(o.clone())),
        (None, None, Some(t)) => EntryOutcome::Merged(Box::new(t.clone())),
        (None, Some(o), Some(t)) => {
            if o == t {
                EntryOutcome::Merged(Box::new(o.clone()))
            } else {
                merge_fields(None, o, t)
            }
        }
        (Some(_), None, None) => EntryOutcome::Deleted,
        (Some(b), Some(o), None) => {
            if o == b {
                EntryOutcome::Deleted
            } else {
                EntryOutcome::Conflict(Box::new(ConflictEntry {
                    key: o.key.clone(),
                    fields: vec!["entry (modified vs deleted)".to_owned()],
                    ours: Some(o.clone()),
                    theirs: None,
                }))
            }
        }
        (Some(b), None, Some(t)) => {
            if t == b {
                EntryOutcome::Deleted
            } else {
                EntryOutcome::Conflict(Box::new(ConflictEntry {
                    key: t.key.clone(),
                    fields: vec!["entry (deleted vs modified)".to_owned()],
                    ours: None,
                    theirs: Some(t.clone()),
                }))
            }
        }
        (Some(b), Some(o), Some(t)) => {
            if o == t {
                EntryOutcome::Merged(Box::new(o.clone()))
            } else if o == b {
                EntryOutcome::Merged(Box::new(t.clone()))
            } else if t == b {
                EntryOutcome::Merged(Box::new(o.clone()))
            } else {
                merge_fields(Some(b), o, t)
            }
        }
    }
}

fn merge_opt<T: Clone + PartialEq>(
    b: Option<&Option<T>>,
    o: &Option<T>,
    t: &Option<T>,
) -> Result<Option<T>, ()> {
    if o == t {
        return Ok(o.clone());
    }
    match b {
        Some(b) => {
            if o == b {
                Ok(t.clone())
            } else if t == b {
                Ok(o.clone())
            } else {
                Err(())
            }
        }
        None => match (o, t) {
            (Some(_), None) => Ok(o.clone()),
            (None, Some(_)) => Ok(t.clone()),
            _ => Err(()),
        },
    }
}

fn merge_schema(b: Option<&str>, o: &str, t: &str) -> Result<String, ()> {
    if o == t {
        return Ok(o.to_owned());
    }
    if b == Some(o) {
        return Ok(t.to_owned());
    }
    if b == Some(t) {
        return Ok(o.to_owned());
    }
    let minor = |s: &str| -> Option<u64> {
        let rest = s.strip_prefix("rf.reference/1")?;
        if rest.is_empty() {
            Some(0)
        } else {
            rest.strip_prefix('.')?.parse().ok()
        }
    };
    match (minor(o), minor(t)) {
        (Some(om), Some(tm)) => Ok(if om >= tm { o } else { t }.to_owned()),
        _ => Err(()),
    }
}

fn merge_map(
    b: Option<&Map<String, Value>>,
    o: &Map<String, Value>,
    t: &Map<String, Value>,
    prefix: &str,
    conflicts: &mut Vec<String>,
) -> Map<String, Value> {
    let mut keys = BTreeSet::new();
    if let Some(b) = b {
        keys.extend(b.keys().map(String::as_str));
    }
    keys.extend(o.keys().map(String::as_str));
    keys.extend(t.keys().map(String::as_str));

    let mut out = Map::new();
    for k in keys {
        let bv = b.and_then(|m| m.get(k));
        let ov = o.get(k);
        let tv = t.get(k);
        let merged = match (bv, ov, tv) {
            (_, Some(ov), Some(tv)) if ov == tv => Ok(Some(ov.clone())),
            (Some(bv), Some(ov), Some(tv)) => {
                if ov == bv {
                    Ok(Some(tv.clone()))
                } else if tv == bv {
                    Ok(Some(ov.clone()))
                } else {
                    Err(())
                }
            }
            (None, Some(ov), None) => Ok(Some(ov.clone())),
            (None, None, Some(tv)) => Ok(Some(tv.clone())),
            (None, Some(_), Some(_)) => Err(()),
            (Some(bv), Some(ov), None) => {
                if ov == bv {
                    Ok(None)
                } else {
                    Err(())
                }
            }
            (Some(bv), None, Some(tv)) => {
                if tv == bv {
                    Ok(None)
                } else {
                    Err(())
                }
            }
            (_, None, None) => Ok(None),
        };
        match merged {
            Ok(Some(v)) => {
                out.insert(k.to_owned(), v);
            }
            Ok(None) => {}
            Err(()) => conflicts.push(format!("{prefix}{k}")),
        }
    }
    out
}

fn merge_ids(b: Option<&Ids>, o: &Ids, t: &Ids, conflicts: &mut Vec<String>) -> Ids {
    let mut field =
        |name: &str, bv: Option<&Option<String>>, ov: &Option<String>, tv: &Option<String>| {
            match merge_opt(bv, ov, tv) {
                Ok(v) => v,
                Err(()) => {
                    conflicts.push(name.to_owned());
                    ov.clone()
                }
            }
        };
    let doi = field("ids.doi", b.map(|x| &x.doi), &o.doi, &t.doi);
    let arxiv = field("ids.arxiv", b.map(|x| &x.arxiv), &o.arxiv, &t.arxiv);
    let dblp = field("ids.dblp", b.map(|x| &x.dblp), &o.dblp, &t.dblp);
    let openalex = field(
        "ids.openalex",
        b.map(|x| &x.openalex),
        &o.openalex,
        &t.openalex,
    );
    let url = field("ids.url", b.map(|x| &x.url), &o.url, &t.url);
    let extra = merge_map(b.map(|x| &x.extra), &o.extra, &t.extra, "ids.", conflicts);
    Ids {
        doi,
        arxiv,
        dblp,
        openalex,
        url,
        extra,
    }
}

fn merge_source(
    b: Option<&Option<Source>>,
    o: &Option<Source>,
    t: &Option<Source>,
) -> Result<Option<Source>, ()> {
    if o == t {
        return Ok(o.clone());
    }
    if let Some(b) = b {
        if o == b {
            return Ok(t.clone());
        }
        if t == b {
            return Ok(o.clone());
        }
        // When both branches share the same catalogue path: if either dropped
        // `source.line` (the line-less form), keep `line: None`; if both still
        // carry legacy `source.line` values, combine the two line offsets.
        if let (Some(bs), Some(os), Some(ts)) = (b, o, t)
            && bs.path == os.path
            && bs.path == ts.path
        {
            let line = match (bs.line, os.line, ts.line) {
                (_, None, _) | (_, _, None) => None,
                (Some(bl), Some(ol), Some(tl)) => {
                    let delta_o = ol as isize - bl as isize;
                    let delta_t = tl as isize - bl as isize;
                    Some((bl as isize + delta_o + delta_t).max(1) as usize)
                }
                (None, Some(ol), Some(_)) => Some(ol),
            };
            return Ok(Some(Source {
                path: bs.path.clone(),
                line,
            }));
        }
        return Err(());
    }
    match (o, t) {
        (Some(_), None) => Ok(o.clone()),
        (None, Some(_)) => Ok(t.clone()),
        (Some(os), Some(ts)) if os.path == ts.path => Ok(Some(Source {
            path: os.path.clone(),
            line: os.line.and(ts.line),
        })),
        _ => Err(()),
    }
}

fn merge_retrieved(
    b: Option<&Option<String>>,
    o: &Option<String>,
    t: &Option<String>,
) -> Option<String> {
    if let Ok(v) = merge_opt(b, o, t) {
        return v;
    }
    // Same text content downloaded independently on two branches: keep the
    // earlier RFC 3339 UTC timestamp.
    match (o, t) {
        (Some(ov), Some(tv)) => Some(if ov <= tv { ov } else { tv }.clone()),
        (Some(ov), None) => Some(ov.clone()),
        (None, Some(tv)) => Some(tv.clone()),
        (None, None) => None,
    }
}

fn merge_text_pair(
    b: Option<&Text>,
    o: &Text,
    t: &Text,
    conflicts: &mut Vec<String>,
) -> Option<Text> {
    if o == t {
        return Some(o.clone());
    }
    if let Some(b) = b {
        if o == b {
            return Some(t.clone());
        }
        if t == b {
            return Some(o.clone());
        }
        // Both sides changed this text entry; only merge field-by-field when
        // both refer to the exact same file hash.
        if o.sha256 != b.sha256 || t.sha256 != b.sha256 {
            conflicts.push(format!("texts[{}]", o.path));
            return None;
        }
    } else if o.sha256 != t.sha256 {
        conflicts.push(format!("texts[{}]", o.path));
        return None;
    }

    let before = conflicts.len();
    let origin = match merge_opt(b.map(|x| &x.origin), &o.origin, &t.origin) {
        Ok(v) => v,
        Err(()) => {
            conflicts.push(format!("texts[{}].origin", o.path));
            o.origin.clone()
        }
    };
    let retrieved = merge_retrieved(b.map(|x| &x.retrieved), &o.retrieved, &t.retrieved);
    let prefix = format!("texts[{}].", o.path);
    let extra = merge_map(b.map(|x| &x.extra), &o.extra, &t.extra, &prefix, conflicts);
    if conflicts.len() > before {
        return None;
    }
    Some(Text {
        path: o.path.clone(),
        sha256: o.sha256.clone(),
        origin,
        retrieved,
        extra,
    })
}

fn index_texts<'a>(texts: &'a [Text]) -> Result<BTreeMap<&'a str, &'a Text>, String> {
    let mut map: BTreeMap<&'a str, &'a Text> = BTreeMap::new();
    for text in texts {
        if let Some(prev) = map.insert(text.path.as_str(), text)
            && prev != text
        {
            return Err(text.path.clone());
        }
    }
    Ok(map)
}

fn merge_texts(
    b: Option<&[Text]>,
    o: &[Text],
    t: &[Text],
    conflicts: &mut Vec<String>,
) -> Vec<Text> {
    let b_map = match b.map(index_texts) {
        Some(Ok(m)) => m,
        Some(Err(p)) => {
            conflicts.push(format!("texts[{p}]"));
            return o.to_vec();
        }
        None => BTreeMap::new(),
    };
    let o_map = match index_texts(o) {
        Ok(m) => m,
        Err(p) => {
            conflicts.push(format!("texts[{p}]"));
            return o.to_vec();
        }
    };
    let t_map = match index_texts(t) {
        Ok(m) => m,
        Err(p) => {
            conflicts.push(format!("texts[{p}]"));
            return o.to_vec();
        }
    };

    // Preserve ours' order, then append paths added by theirs.
    let mut ordered_paths: Vec<&str> = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for text in o.iter().chain(t.iter()) {
        if seen.insert(text.path.as_str()) {
            ordered_paths.push(text.path.as_str());
        }
    }

    let mut out = Vec::new();
    for path in ordered_paths {
        match (
            b_map.get(path).copied(),
            o_map.get(path).copied(),
            t_map.get(path).copied(),
        ) {
            (None, Some(oi), None) => out.push(oi.clone()),
            (None, None, Some(ti)) => out.push(ti.clone()),
            (None, Some(oi), Some(ti)) => {
                if let Some(merged) = merge_text_pair(None, oi, ti, conflicts) {
                    out.push(merged);
                }
            }
            (Some(bi), Some(oi), None) => {
                if oi != bi {
                    conflicts.push(format!("texts[{path}]"));
                }
            }
            (Some(bi), None, Some(ti)) => {
                if ti != bi {
                    conflicts.push(format!("texts[{path}]"));
                }
            }
            (Some(bi), Some(oi), Some(ti)) => {
                if let Some(merged) = merge_text_pair(Some(bi), oi, ti, conflicts) {
                    out.push(merged);
                }
            }
            (_, None, None) => {}
        }
    }
    out
}

fn merge_string_set(b: Option<&[String]>, o: &[String], t: &[String]) -> Vec<String> {
    let b_set: BTreeSet<&str> = b.into_iter().flatten().map(String::as_str).collect();
    let o_set: BTreeSet<&str> = o.iter().map(String::as_str).collect();
    let t_set: BTreeSet<&str> = t.iter().map(String::as_str).collect();

    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for item in o {
        let s = item.as_str();
        // Drop items that were in base and removed by theirs.
        if b_set.contains(s) && !t_set.contains(s) {
            continue;
        }
        if seen.insert(s) {
            out.push(item.clone());
        }
    }
    for item in t {
        let s = item.as_str();
        // Skip items that were in base and removed by ours.
        if b_set.contains(s) && !o_set.contains(s) {
            continue;
        }
        if seen.insert(s) {
            out.push(item.clone());
        }
    }
    out
}

#[derive(Clone, Copy)]
enum VerifiedOrigin {
    None,
    Ours,
    Theirs,
    Both,
}

fn merge_verified(
    b: Option<&Option<Verified>>,
    o: &Option<Verified>,
    t: &Option<Verified>,
) -> Result<(Option<Verified>, VerifiedOrigin), ()> {
    if o == t {
        return Ok((o.clone(), VerifiedOrigin::Both));
    }
    if let Some(b) = b {
        if o == b {
            return Ok((t.clone(), VerifiedOrigin::Theirs));
        }
        if t == b {
            return Ok((o.clone(), VerifiedOrigin::Ours));
        }
    } else {
        match (o, t) {
            (Some(_), None) => return Ok((o.clone(), VerifiedOrigin::Ours)),
            (None, Some(_)) => return Ok((t.clone(), VerifiedOrigin::Theirs)),
            _ => {}
        }
    }
    // Both branches ran verify independently with the same verdict and source:
    // keep the more recent verification date.
    if let (Some(ov), Some(tv)) = (o, t)
        && ov.status == tv.status
        && ov.against == tv.against
    {
        return if ov.at >= tv.at {
            Ok((Some(ov.clone()), VerifiedOrigin::Ours))
        } else {
            Ok((Some(tv.clone()), VerifiedOrigin::Theirs))
        };
    }
    Err(())
}

fn merge_opt_field<T: Clone + PartialEq>(
    name: &str,
    b: Option<&Option<T>>,
    o: &Option<T>,
    t: &Option<T>,
    conflicts: &mut Vec<String>,
) -> Option<T> {
    match merge_opt(b, o, t) {
        Ok(v) => v,
        Err(()) => {
            conflicts.push(name.to_owned());
            o.clone()
        }
    }
}

fn merge_fields(b: Option<&Reference>, o: &Reference, t: &Reference) -> EntryOutcome {
    let mut conflicts = Vec::new();

    let schema = match merge_schema(b.map(|x| x.schema.as_str()), &o.schema, &t.schema) {
        Ok(v) => v,
        Err(()) => {
            conflicts.push("schema".to_owned());
            o.schema.clone()
        }
    };
    let kind = merge_opt_field("type", b.map(|x| &x.kind), &o.kind, &t.kind, &mut conflicts);
    let title = merge_opt_field(
        "title",
        b.map(|x| &x.title),
        &o.title,
        &t.title,
        &mut conflicts,
    );
    let authors = merge_opt_field(
        "authors",
        b.map(|x| &x.authors),
        &o.authors,
        &t.authors,
        &mut conflicts,
    );
    let year = merge_opt_field("year", b.map(|x| &x.year), &o.year, &t.year, &mut conflicts);
    let venue = merge_opt_field(
        "venue",
        b.map(|x| &x.venue),
        &o.venue,
        &t.venue,
        &mut conflicts,
    );
    let ids = merge_ids(b.map(|x| &x.ids), &o.ids, &t.ids, &mut conflicts);
    let version = merge_opt_field(
        "version",
        b.map(|x| &x.version),
        &o.version,
        &t.version,
        &mut conflicts,
    );
    let accessed = merge_opt_field(
        "accessed",
        b.map(|x| &x.accessed),
        &o.accessed,
        &t.accessed,
        &mut conflicts,
    );
    let depth = merge_opt_field(
        "depth",
        b.map(|x| &x.depth),
        &o.depth,
        &t.depth,
        &mut conflicts,
    );
    let texts = merge_texts(
        b.map(|x| x.texts.as_slice()),
        &o.texts,
        &t.texts,
        &mut conflicts,
    );
    let duplicate_of = merge_opt_field(
        "duplicate_of",
        b.map(|x| &x.duplicate_of),
        &o.duplicate_of,
        &t.duplicate_of,
        &mut conflicts,
    );
    let source = match merge_source(b.map(|x| &x.source), &o.source, &t.source) {
        Ok(v) => v,
        Err(()) => {
            conflicts.push("source".to_owned());
            o.source.clone()
        }
    };
    let (verified, verified_origin) =
        match merge_verified(b.map(|x| &x.verified), &o.verified, &t.verified) {
            Ok(v) => v,
            Err(()) => {
                conflicts.push("verified".to_owned());
                (o.verified.clone(), VerifiedOrigin::None)
            }
        };
    let authors_truncated = if o.authors_truncated == t.authors_truncated {
        o.authors_truncated
    } else if let Some(b) = b {
        if o.authors_truncated == b.authors_truncated {
            t.authors_truncated
        } else if t.authors_truncated == b.authors_truncated {
            o.authors_truncated
        } else {
            conflicts.push("authors_truncated".to_owned());
            o.authors_truncated
        }
    } else if o.authors.is_some() && t.authors.is_none() {
        o.authors_truncated
    } else if t.authors.is_some() && o.authors.is_none() {
        t.authors_truncated
    } else {
        conflicts.push("authors_truncated".to_owned());
        o.authors_truncated
    };
    let author_variants = merge_string_set(
        b.map(|x| x.author_variants.as_slice()),
        &o.author_variants,
        &t.author_variants,
    );
    let checked = merge_opt_field(
        "checked",
        b.map(|x| &x.checked),
        &o.checked,
        &t.checked,
        &mut conflicts,
    );
    let extra = merge_map(b.map(|x| &x.extra), &o.extra, &t.extra, "", &mut conflicts);

    if !conflicts.is_empty() {
        return EntryOutcome::Conflict(Box::new(ConflictEntry {
            key: o.key.clone(),
            fields: conflicts,
            ours: Some(o.clone()),
            theirs: Some(t.clone()),
        }));
    }

    let mut merged = Reference {
        schema,
        key: o.key.clone(),
        kind,
        title,
        authors,
        year,
        venue,
        ids,
        version,
        accessed,
        depth,
        texts,
        duplicate_of,
        source,
        verified,
        authors_truncated,
        author_variants,
        checked,
        extra,
    };

    // Invalidate `verified` when the merged bibliographic metadata differs from
    // the side that produced the verification record (matching `registry::merge`).
    if merged.verified.is_some() {
        let valid_for =
            |side: &Reference| merged.same_metadata(side) && !side.hand_check_changed(&merged);
        let keep = match verified_origin {
            VerifiedOrigin::None => false,
            VerifiedOrigin::Ours => valid_for(o),
            VerifiedOrigin::Theirs => valid_for(t),
            VerifiedOrigin::Both => valid_for(o) || valid_for(t),
        };
        if !keep {
            merged.verified = None;
        }
    }

    EntryOutcome::Merged(Box::new(merged))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(key: &str, title: &str) -> Reference {
        let mut r = Reference::new(key.to_owned());
        r.kind = Some("paper".to_owned());
        r.title = Some(title.to_owned());
        r.authors = Some(vec!["Ann Lee".to_owned()]);
        r.year = Some(2026);
        r
    }

    fn text(path: &str, sha256: &str) -> Text {
        Text {
            path: path.to_owned(),
            sha256: sha256.to_owned(),
            origin: Some(format!("https://example.org/{path}")),
            retrieved: None,
            extra: Map::new(),
        }
    }

    #[test]
    fn merges_disjoint_additions_in_key_order_with_texts() {
        let base = vec![sample("1", "Base")];
        let mut ours = base.clone();
        let mut e10 = sample("10", "Ten");
        e10.texts.push(text("sources/text/10.txt", "aa"));
        ours.push(e10);

        let mut theirs = base.clone();
        let mut e2 = sample("2", "Two");
        e2.texts.push(text("sources/text/2.txt", "bb"));
        theirs.push(e2);

        let res = merge_three_way(&base, "base", &ours, "ours", &theirs, "theirs").unwrap();
        assert!(res.is_clean());
        let records = registry::parse(&res.render(), "merged").unwrap();
        let keys: Vec<&str> = records.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(keys, ["1", "2", "10"]);
        assert_eq!(records[1].texts[0].path, "sources/text/2.txt");
        assert_eq!(records[2].texts[0].path, "sources/text/10.txt");
    }

    #[test]
    fn merges_same_key_with_texts_union_and_other_field_change() {
        let mut b = sample("k1", "Original Title");
        b.texts.push(text("sources/text/k1-a.txt", "11"));

        let mut o = b.clone();
        o.title = Some("Updated Title".to_owned());
        o.depth = Some("full".to_owned());
        o.texts.push(text("sources/text/k1-b.txt", "22"));

        let mut t = b.clone();
        t.venue = Some("NeurIPS".to_owned());
        t.texts.push(text("sources/text/k1-c.txt", "33"));
        t.set_abstract("An abstract.".to_owned(), "openalex:W1".to_owned());

        let res = merge_three_way(&[b], "base", &[o], "ours", &[t], "theirs").unwrap();
        assert!(res.is_clean());
        let records = registry::parse(&res.render(), "merged").unwrap();
        assert_eq!(records.len(), 1);
        let r = &records[0];
        assert_eq!(r.title.as_deref(), Some("Updated Title"));
        assert_eq!(r.depth.as_deref(), Some("full"));
        assert_eq!(r.venue.as_deref(), Some("NeurIPS"));
        assert_eq!(r.abstract_text(), Some("An abstract."));
        let paths: Vec<&str> = r.texts.iter().map(|x| x.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "sources/text/k1-a.txt",
                "sources/text/k1-b.txt",
                "sources/text/k1-c.txt"
            ]
        );
    }

    #[test]
    fn combines_catalogue_source_line_offsets() {
        let mut b = sample("50", "Paper");
        b.source = Some(Source {
            path: "docs/references.md".to_owned(),
            line: Some(100),
        });
        let mut o = b.clone();
        o.source.as_mut().unwrap().line = Some(105); // +5 lines above
        let mut t = b.clone();
        t.source.as_mut().unwrap().line = Some(103); // +3 lines above
        t.texts.push(text("sources/text/50.txt", "ff"));

        let res = merge_three_way(&[b], "base", &[o], "ours", &[t], "theirs").unwrap();
        assert!(res.is_clean());
        let records = registry::parse(&res.render(), "merged").unwrap();
        assert_eq!(records[0].source.as_ref().unwrap().line, Some(108));
        assert_eq!(records[0].texts.len(), 1);
    }

    #[test]
    fn merges_lineless_sources_and_drops_legacy_line() {
        let mut b = sample("50", "Paper");
        b.source = Some(Source {
            path: "docs/references.md".to_owned(),
            line: Some(100),
        });
        let mut o = b.clone();
        o.source.as_mut().unwrap().line = None;
        let mut t = b.clone();
        t.source.as_mut().unwrap().line = Some(105);
        t.texts.push(text("sources/text/50.txt", "ff"));

        let res = merge_three_way(&[b], "base", &[o], "ours", &[t], "theirs").unwrap();
        assert!(res.is_clean());
        let rendered = res.render();
        assert!(!rendered.contains("\"line\""), "{rendered}");
        let records = registry::parse(&rendered, "merged").unwrap();
        assert_eq!(records[0].source.as_ref().unwrap().line, None);
        assert_eq!(records[0].texts.len(), 1);
    }

    #[test]
    fn invalidates_verified_when_other_branch_changes_metadata() {
        let b = sample("1", "Old Title");
        let mut o = b.clone();
        o.title = Some("New Title".to_owned());
        let mut t = b.clone();
        t.verified = Some(Verified {
            at: "2026-11-20".to_owned(),
            against: "arxiv".to_owned(),
            status: "match".to_owned(),
        });

        let res = merge_three_way(&[b], "base", &[o], "ours", &[t], "theirs").unwrap();
        assert!(res.is_clean());
        let records = registry::parse(&res.render(), "merged").unwrap();
        assert_eq!(records[0].title.as_deref(), Some("New Title"));
        assert_eq!(records[0].verified, None);
    }

    #[test]
    fn merges_same_text_path_metadata_when_sha256_matches() {
        let mut b = sample("1", "Paper");
        b.texts.push(text("sources/text/1.txt", "deadbeef"));

        let mut o = b.clone();
        o.texts[0].set_pdf_sha256("pdfhash".to_owned());
        o.texts[0].retrieved = Some("2026-11-20T10:00:00Z".to_owned());

        let mut t = b.clone();
        t.texts[0].set_extraction(registry::Extraction::Layout);
        t.texts[0].retrieved = Some("2026-11-20T09:00:00Z".to_owned());

        let res = merge_three_way(&[b], "base", &[o], "ours", &[t], "theirs").unwrap();
        assert!(res.is_clean());
        let records = registry::parse(&res.render(), "merged").unwrap();
        let txt = &records[0].texts[0];
        assert_eq!(txt.pdf_sha256(), Some("pdfhash"));
        assert_eq!(txt.extraction(), Ok(Some(registry::Extraction::Layout)));
        assert_eq!(txt.retrieved.as_deref(), Some("2026-11-20T09:00:00Z"));
    }

    #[test]
    fn marks_only_conflicted_key_when_same_scalar_differs() {
        let b1 = sample("1", "One");
        let b2 = sample("2", "Two");

        let mut o1 = b1.clone();
        o1.title = Some("One (ours)".to_owned());
        let mut o2 = b2.clone();
        o2.texts.push(text("sources/text/2-a.txt", "11"));

        let mut t1 = b1.clone();
        t1.title = Some("One (theirs)".to_owned());
        let mut t2 = b2.clone();
        t2.texts.push(text("sources/text/2-b.txt", "22"));

        let res =
            merge_three_way(&[b1, b2], "base", &[o1, o2], "ours", &[t1, t2], "theirs").unwrap();
        assert!(!res.is_clean());
        assert_eq!(res.conflicts(), vec![("1", &["title".to_owned()][..])]);
        let rendered = res.render();
        assert!(rendered.contains("<<<<<<< ours\n"), "{rendered}");
        assert!(rendered.contains("One (ours)"), "{rendered}");
        assert!(rendered.contains("One (theirs)"), "{rendered}");
        assert!(rendered.contains(">>>>>>> theirs\n"), "{rendered}");
        // Key 2 merged cleanly outside conflict markers.
        let last = rendered.lines().last().unwrap();
        let r2: Reference = serde_json::from_str(last).unwrap();
        assert_eq!(r2.key, "2");
        assert_eq!(r2.texts.len(), 2);
    }

    #[test]
    fn handles_add_add_of_empty_base_and_duplicate_key_error() {
        let o = vec![sample("a", "A")];
        let t = vec![sample("b", "B")];
        let res = merge_three_way(&[], "base", &o, "ours", &t, "theirs").unwrap();
        assert!(res.is_clean());
        let records = registry::parse(&res.render(), "merged").unwrap();
        assert_eq!(records.len(), 2);

        let dup = vec![sample("a", "A1"), sample("a", "A2")];
        let err = merge_three_way(&[], "base", &dup, "ours.jsonl", &[], "theirs").unwrap_err();
        assert!(err.contains("duplicate key \"a\""), "{err}");
    }

    fn tmp_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.ends_with(".tmp").then_some(name)
            })
            .collect()
    }

    #[test]
    fn merge_files_overwrites_ours_atomically_without_temp_leftovers() {
        let dir = std::env::temp_dir().join(format!(
            "papers-registry-merge-atomic-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let base_path = dir.join("base.jsonl");
        let ours_path = dir.join("ours.jsonl");
        let theirs_path = dir.join("theirs.jsonl");

        let base = vec![sample("1", "Base")];
        let mut ours = base.clone();
        ours.push(sample("10", "Ten"));
        let mut theirs = base.clone();
        theirs.push(sample("2", "Two"));

        let original_ours = registry::render(&ours);
        std::fs::write(&base_path, registry::render(&base)).unwrap();
        std::fs::write(&ours_path, &original_ours).unwrap();
        std::fs::write(&theirs_path, registry::render(&theirs)).unwrap();

        // Keep an open handle to the original `ours` inode before merging.
        // An atomic rename replaces the directory entry without truncating
        // the original inode in place.
        #[cfg(unix)]
        let mut original_handle = std::fs::File::open(&ours_path).unwrap();

        let clean = merge_files(&base_path, &ours_path, &theirs_path).unwrap();
        assert!(clean);

        let merged_text = std::fs::read_to_string(&ours_path).unwrap();
        let merged = registry::parse(&merged_text, "ours").unwrap();
        let keys: Vec<&str> = merged.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(keys, ["1", "2", "10"]);
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));

        #[cfg(unix)]
        {
            use std::io::Read;

            let mut from_old_inode = String::new();
            original_handle.read_to_string(&mut from_old_inode).unwrap();
            assert_eq!(
                from_old_inode, original_ours,
                "original inode must stay intact across atomic rename"
            );
        }

        // Conflict path also writes cleanly with zero temp leftovers.
        let mut ours_conflict = vec![sample("1", "Ours Title")];
        ours_conflict[0].year = Some(2026);
        let theirs_conflict = vec![sample("1", "Theirs Title")];
        std::fs::write(&ours_path, registry::render(&ours_conflict)).unwrap();
        std::fs::write(&theirs_path, registry::render(&theirs_conflict)).unwrap();
        let clean = merge_files(&base_path, &ours_path, &theirs_path).unwrap();
        assert!(!clean);
        let conflicted = std::fs::read_to_string(&ours_path).unwrap();
        assert!(conflicted.contains("<<<<<<< ours\n"), "{conflicted}");
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));

        // When staging fails (read-only directory), `ours` stays intact with no temp leftovers.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let ro_dir = dir.join("readonly");
            std::fs::create_dir_all(&ro_dir).unwrap();
            let ro_ours = ro_dir.join("ours.jsonl");
            std::fs::write(&ro_ours, &original_ours).unwrap();
            std::fs::write(&theirs_path, registry::render(&theirs)).unwrap();

            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let ro_enforced = std::fs::write(ro_dir.join(".probe"), b"").is_err();
            let outcome = if ro_enforced {
                Some(merge_files(&base_path, &ro_ours, &theirs_path))
            } else {
                let _ = std::fs::remove_file(ro_dir.join(".probe"));
                None
            };
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            if let Some(res) = outcome {
                let err = res.unwrap_err();
                assert!(!err.is_empty());
                assert_eq!(std::fs::read_to_string(&ro_ours).unwrap(), original_ours);
                assert!(tmp_files(&ro_dir).is_empty(), "{:?}", tmp_files(&ro_dir));
            }
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
