//! Lookup of works already in the archive (registry entries and paper notes)
//! by DOI, arXiv id (any version), OpenAlex id, normalized URL, or normalized
//! title.

use std::collections::{BTreeMap, BTreeSet};

use crate::arxiv;
use crate::atom::Paper;
use crate::config::Config;
use crate::id::ArxivId;
use crate::notes;
use crate::refs::{Doi, Ref};
use crate::registry::{self, Reference, key_order};
use crate::text;
use crate::worktree;

/// One archive entry that matched a lookup.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Hit {
    pub key: String,
    /// `registry`, the note's path, or `worktree:<branch>` for another
    /// worktree's registry.
    pub origin: String,
    /// The identifier that matched: `doi`, `arxiv`, `openalex`, `url`, `title`,
    /// or `arxiv->doi` / `arxiv->title` when an arXiv id was resolved through
    /// arXiv metadata.
    pub by: &'static str,
    /// Present when the hit came from another git worktree's registry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// The origin of a registry entry's hits.
const REGISTRY: &str = "registry";

#[derive(Default)]
pub struct Index {
    map: BTreeMap<String, Vec<(String, String, Option<String>)>>,
    /// Whether any source (registry, notes, or another worktree's registry) existed.
    pub loaded: bool,
    /// The local registry's entries, by key.
    registry: BTreeMap<String, Reference>,
}

/// The identifiers a lookup can use.
#[derive(Debug, Default)]
pub struct Query {
    pub doi: Option<String>,
    pub arxiv: Option<String>,
    pub openalex: Option<String>,
    pub url: Option<String>,
    pub title: Option<String>,
}

fn doi_key(doi: &str) -> Option<String> {
    Doi::parse(doi).map(|d| Ref::from_doi(d).key())
}

fn arxiv_key(id: &str) -> Option<String> {
    ArxivId::parse(id).ok().map(|a| format!("arxiv:{}", a.id))
}

fn openalex_key(id: &str) -> Option<String> {
    let id = crate::openalex::short_id(id.trim());
    (!id.is_empty()).then(|| format!("openalex:{}", id.to_ascii_uppercase()))
}

fn url_key(url: &str) -> Option<String> {
    text::normalize_url(url).map(|u| format!("url:{u}"))
}

fn title_key(title: &str) -> Option<String> {
    let k = text::key(title);
    (!k.is_empty()).then(|| format!("title:{k}"))
}

impl Index {
    /// Indexes the registry and the notes directory, whichever exist.
    pub fn load(config: &Config) -> Result<Index, String> {
        let mut index = Index::default();
        if let Some(records) = registry::load(&config.registry)? {
            index.loaded = true;
            for r in records {
                index.add_registered(r);
            }
        }
        if let Some(all) = notes::load(&config.notes)? {
            index.loaded = true;
            for note in &all {
                if let Err(e) = &note.meta {
                    eprintln!("papers: skipping {}: {e}", note.path.display());
                    continue;
                }
                let path = config.display(&note.path);
                index.add(&note.to_reference(&path, &config.status_depth), &path);
            }
        }
        Ok(index)
    }

    /// Indexes the local registry, notes directory, and every other git
    /// worktree's registry, returning any skip notices for worktrees whose
    /// registry was missing or unreadable.
    pub fn load_with_worktrees(config: &Config) -> Result<(Index, Vec<String>), String> {
        let mut index = Index::load(config)?;
        let other = worktree::other_registries(config)?;
        for wt in &other.registries {
            index.add_worktree_registry(&wt.branch, &wt.records);
        }
        Ok((index, other.notices))
    }

    /// Indexes another git worktree's registry under origin `worktree:<branch>`.
    pub fn add_worktree_registry(&mut self, branch: &str, records: &[Reference]) {
        self.loaded = true;
        let origin = format!("worktree:{branch}");
        for r in records {
            self.add_with_branch(r, &origin, Some(branch));
        }
    }

    /// An index of registry entries only.
    pub fn of_registry(records: Vec<Reference>) -> Index {
        let mut index = Index {
            loaded: true,
            ..Index::default()
        };
        for r in records {
            index.add_registered(r);
        }
        index
    }

    /// The first note (not the registry or another worktree) filed under an
    /// index key such as `arxiv:<id>` or `doi:<doi>`, by its path.
    pub fn note(&self, key: &str) -> Option<&str> {
        self.map
            .get(key)?
            .iter()
            .find(|(_, origin, branch)| branch.is_none() && origin != REGISTRY)
            .map(|(_, origin, _)| origin.as_str())
    }

    /// Indexes a registry entry and keeps it for [`Index::registered`].
    pub fn add_registered(&mut self, r: Reference) {
        self.add(&r, REGISTRY);
        self.registry.insert(r.key.clone(), r);
    }

    /// The registry entries that match, in key order. Notes are not entries.
    pub fn registered(&self, q: &Query) -> Vec<&Reference> {
        self.lookup(q)
            .iter()
            .filter(|h| h.branch.is_none() && h.origin == REGISTRY)
            .filter_map(|h| self.registry.get(&h.key))
            .collect()
    }

    pub fn add(&mut self, r: &Reference, origin: &str) {
        self.add_with_branch(r, origin, None);
    }

    fn add_with_branch(&mut self, r: &Reference, origin: &str, branch: Option<&str>) {
        let keys = [
            r.ids.doi.as_deref().and_then(doi_key),
            r.ids.arxiv.as_deref().and_then(arxiv_key),
            r.ids.openalex.as_deref().and_then(openalex_key),
            r.ids.url.as_deref().and_then(url_key),
            // The record's URL may itself name an arXiv paper or a DOI.
            r.ids
                .url
                .as_deref()
                .and_then(|u| Ref::from_note_url(u).map(|r| r.key())),
            r.title.as_deref().and_then(title_key),
        ];
        for k in keys.into_iter().flatten() {
            let entry = self.map.entry(k).or_default();
            let item = (r.key.clone(), origin.to_owned(), branch.map(str::to_owned));
            if !entry.contains(&item) {
                entry.push(item);
            }
        }
    }

    pub fn lookup(&self, q: &Query) -> Vec<Hit> {
        let probes = [
            ("doi", q.doi.as_deref().and_then(doi_key)),
            ("arxiv", q.arxiv.as_deref().and_then(arxiv_key)),
            ("openalex", q.openalex.as_deref().and_then(openalex_key)),
            ("url", q.url.as_deref().and_then(url_key)),
            ("title", q.title.as_deref().and_then(title_key)),
        ];
        let mut hits: Vec<Hit> = Vec::new();
        for (by, k) in probes {
            let Some(k) = k else { continue };
            for (key, origin, branch) in self.map.get(&k).into_iter().flatten() {
                if !hits
                    .iter()
                    .any(|h| &h.key == key && &h.origin == origin && &h.branch == branch)
                {
                    hits.push(Hit {
                        key: key.clone(),
                        origin: origin.clone(),
                        by,
                        branch: branch.clone(),
                    });
                }
            }
        }
        sort_hits(&mut hits);
        hits
    }

    /// Matches a resolved arXiv paper against the archive by its journal DOI(s)
    /// (from `paper.doi` or `paper.journal_ref`) and by normalized title, tagging
    /// each hit as `arxiv->doi` or `arxiv->title`. DOI matches win over title
    /// matches for the same `(key, origin)`.
    pub fn lookup_arxiv_paper(&self, paper: &Paper) -> Vec<Hit> {
        let mut probes: Vec<(&'static str, String)> = Vec::new();
        for text in paper.doi.iter().chain(paper.journal_ref.iter()) {
            for token in text.split_whitespace() {
                if let Some(doi) = Doi::parse(token)
                    && doi.arxiv().is_none()
                {
                    let key = Ref::from_doi(doi).key();
                    if !probes.iter().any(|(_, k)| k == &key) {
                        probes.push(("arxiv->doi", key));
                    }
                }
            }
        }
        if let Some(key) = title_key(&paper.title) {
            probes.push(("arxiv->title", key));
        }
        let mut hits: Vec<Hit> = Vec::new();
        for (by, k) in probes {
            for (key, origin, branch) in self.map.get(&k).into_iter().flatten() {
                if !hits
                    .iter()
                    .any(|h| &h.key == key && &h.origin == origin && &h.branch == branch)
                {
                    hits.push(Hit {
                        key: key.clone(),
                        origin: origin.clone(),
                        by,
                        branch: branch.clone(),
                    });
                }
            }
        }
        sort_hits(&mut hits);
        hits
    }
}

fn sort_hits(hits: &mut [Hit]) {
    hits.sort_by(|a, b| {
        key_order(&a.key, &b.key)
            .then_with(|| a.branch.is_some().cmp(&b.branch.is_some()))
            .then_with(|| a.origin.cmp(&b.origin))
    });
}

/// Drops worktree hits whose key already matched in this checkout's local
/// registry (shared history across worktrees), while keeping worktree-only
/// matches and matches under a different key in another worktree.
pub fn suppress_redundant_worktree_hits(hits: Vec<Hit>) -> Vec<Hit> {
    let local_registry_keys: BTreeSet<String> = hits
        .iter()
        .filter(|h| h.branch.is_none() && h.origin == REGISTRY)
        .map(|h| h.key.clone())
        .collect();
    hits.into_iter()
        .filter(|h| h.branch.is_none() || !local_registry_keys.contains(&h.key))
        .collect()
}

/// Looks up `query` in `index`; when it finds nothing and `query` names an
/// arXiv id, fetches that paper's arXiv metadata and matches the archive by
/// its DOI(s) and normalized title.
pub fn lookup_or_resolve(
    index: &Index,
    query: &Query,
    arxiv: &arxiv::Client,
) -> Result<Vec<Hit>, String> {
    let hits = index.lookup(query);
    if !hits.is_empty() {
        return Ok(hits);
    }
    let Some(raw_id) = query.arxiv.as_deref() else {
        return Ok(hits);
    };
    let id = ArxivId::parse(raw_id)?;
    match arxiv
        .fetch(&[id])
        .into_iter()
        .next()
        .expect("one result per arXiv id")
    {
        Ok(paper) => Ok(index.lookup_arxiv_paper(&paper)),
        Err(e) if e.starts_with("not found") || e.starts_with("arXiv error:") => Ok(Vec::new()),
        Err(e) => Err(format!("arXiv lookup failed for {raw_id}: {e}")),
    }
}

/// The identifiers in user input: an arXiv id or URL, a DOI or DOI URL, an
/// SSRN/NBER URL (mapped to its DOI), an OpenAlex work id, or any other
/// http(s) URL.
pub fn parse_input(input: &str) -> Result<Query, String> {
    let url = text::normalize_url(input).map(|_| input.trim().to_owned());
    if let Some(id) = crate::openalex::parse_id(input) {
        return Ok(Query {
            openalex: Some(id),
            url,
            ..Query::default()
        });
    }
    let (doi, arxiv) = match Ref::parse(input) {
        Ok(Ref::Arxiv(id)) => (None, Some(id.id)),
        Ok(Ref::Doi(doi)) => (Some(doi.as_str().to_owned()), None),
        Err(_) if url.is_some() => (None, None),
        Err(e) => return Err(e),
    };
    Ok(Query {
        doi,
        arxiv,
        url,
        ..Query::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index() -> Index {
        let mut a = Reference::new("12".into());
        a.ids.doi = Some("10.1234/ABC.5".into());
        a.title = Some("Widgets: A Survey".into());
        let mut b = Reference::new("13".into());
        b.ids.arxiv = Some("2601.00001".into());
        b.ids.url = Some("https://arxiv.org/abs/2601.00001v2".into());
        let mut c = Reference::new("14".into());
        c.ids.url = Some("https://www.example.org/report/".into());
        let mut i = Index::default();
        i.add(&a, "registry");
        i.add(&b, "registry");
        i.add(&c, "registry");
        i.add(&a, "notes/2026-doe-widgets.md");
        i
    }

    fn keys(i: &Index, input: &str) -> Vec<String> {
        let mut keys: Vec<String> = i
            .lookup(&parse_input(input).unwrap())
            .into_iter()
            .map(|h| h.key)
            .collect();
        keys.dedup();
        keys
    }

    #[test]
    fn arxiv_dois_find_arxiv_entries() {
        let mut by_id = Reference::new("20".into());
        by_id.ids.arxiv = Some("2601.00003".into());
        let mut by_doi = Reference::new("21".into());
        by_doi.ids.doi = Some("10.48550/arXiv.2601.00004".into());
        let mut i = Index::default();
        i.add(&by_id, "registry");
        i.add(&by_doi, "registry");
        assert_eq!(keys(&i, "10.48550/arXiv.2601.00003"), ["20"]);
        assert_eq!(
            keys(&i, "https://doi.org/10.48550/arxiv.2601.00003"),
            ["20"]
        );
        assert_eq!(keys(&i, "arXiv:2601.00004v2"), ["21"]);
    }

    #[test]
    fn finds_by_each_identifier() {
        let i = index();
        assert_eq!(keys(&i, "https://doi.org/10.1234/abc.5"), ["12"]);
        assert_eq!(keys(&i, "doi:10.1234/ABC.5"), ["12"]);
        assert_eq!(keys(&i, "arXiv:2601.00001v1"), ["13"]);
        assert_eq!(keys(&i, "https://arxiv.org/pdf/2601.00001"), ["13"]);
        assert_eq!(keys(&i, "http://example.org/report#s2"), ["14"]);
        assert!(keys(&i, "https://example.org/other").is_empty());
        assert!(parse_input("not an id").is_err());
        let by_title = i.lookup(&Query {
            title: Some("widgets — a survey".into()),
            ..Query::default()
        });
        assert_eq!(by_title.len(), 2, "{by_title:?}");
        assert!(by_title.iter().all(|h| h.key == "12" && h.by == "title"));
    }

    #[test]
    fn registered_gives_registry_entries_only_and_matches_openalex_ids() {
        let mut i = index();
        let mut d = Reference::new("15".into());
        d.ids.openalex = Some("https://openalex.org/W77".into());
        i.add_registered(d);
        let mut e = Reference::new("9".into());
        e.title = Some("Widgets: a survey".into());
        i.add_registered(e);
        let by_id = Query {
            openalex: Some("w77".into()),
            ..Query::default()
        };
        assert_eq!(i.lookup(&by_id)[0].by, "openalex");
        let keys =
            |q: &Query| -> Vec<String> { i.registered(q).iter().map(|r| r.key.clone()).collect() };
        assert_eq!(keys(&by_id), ["15"]);
        // Key 12 is indexed without its record (as a note is), so only 9 is an entry.
        let by_title = Query {
            title: Some("Widgets a Survey".into()),
            ..Query::default()
        };
        assert_eq!(keys(&by_title), ["9"]);
    }

    #[test]
    fn an_openalex_id_in_user_input_finds_its_entry() {
        let mut r = Reference::new("9".into());
        r.ids.openalex = Some("W77".into());
        let mut i = Index::default();
        i.add(&r, REGISTRY);
        let q = parse_input("openalex:w77").unwrap();
        assert_eq!(q.openalex.as_deref(), Some("W77"));
        assert_eq!(i.lookup(&q)[0].by, "openalex");
        let by_url = parse_input("https://openalex.org/W77").unwrap();
        assert_eq!(i.lookup(&by_url)[0].by, "openalex");
    }

    fn atom_feed(entries: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom" xmlns:opensearch="http://a9.com/-/spec/opensearch/1.1/">
  <opensearch:totalResults>1</opensearch:totalResults>
  {entries}
</feed>"#
        )
    }

    fn atom_entry(id: &str, title: &str, doi: Option<&str>, journal_ref: Option<&str>) -> String {
        let doi_tag = doi
            .map(|d| format!("<arxiv:doi>{d}</arxiv:doi>"))
            .unwrap_or_default();
        let jref_tag = journal_ref
            .map(|j| format!("<arxiv:journal_ref>{j}</arxiv:journal_ref>"))
            .unwrap_or_default();
        format!(
            r#"<entry>
    <id>http://arxiv.org/abs/{id}v1</id>
    <published>2025-05-26T00:00:00Z</published>
    <updated>2025-05-26T00:00:00Z</updated>
    <title>{title}</title>
    <summary>A synthetic abstract.</summary>
    <author><name>Ada Example</name></author>
    <arxiv:primary_category term="cs.IR"/>
    {doi_tag}
    {jref_tag}
  </entry>"#
        )
    }

    #[test]
    fn arxiv_lookup_resolves_doi_only_registry_entry_by_doi_and_title() {
        use crate::http::{Http, response, serve};

        let mut hirec = Reference::new("87".into());
        hirec.ids.doi = Some("10.18653/v1/2025.findings-acl.855".into());
        hirec.title = Some(
            "Hierarchical Retrieval with Evidence Curation for Open-Domain Financial QA".into(),
        );
        let mut rare = Reference::new("157".into());
        rare.ids.doi = Some("10.18653/v1/2026.acl-long.923".into());
        rare.title = Some(
            "RARE: Redundancy-Aware Retrieval Evaluation Framework for High-Similarity Corpora"
                .into(),
        );
        let mut jref_only = Reference::new("201".into());
        jref_only.ids.doi = Some("10.5555/journal.2025.42".into());
        jref_only.title = Some("Different Published Title".into());

        let mut idx = Index::default();
        idx.add_registered(hirec);
        idx.add_registered(rare);
        idx.add_registered(jref_only);

        let xml_headers = ["Content-Type: application/atom+xml"];
        let (base, server) = serve(vec![
            // 1. Matches by journal DOI (and title also differs slightly -> arxiv->doi).
            response(
                "200 OK",
                &xml_headers,
                &atom_feed(&atom_entry(
                    "2505.20368",
                    "Hierarchical Retrieval with Evidence Curation for Open-Domain Financial QA",
                    Some("10.18653/v1/2025.findings-acl.855"),
                    None,
                )),
            ),
            // 2. No arXiv DOI; matches by normalized title -> arxiv->title.
            response(
                "200 OK",
                &xml_headers,
                &atom_feed(&atom_entry(
                    "2604.19047",
                    "RARE — Redundancy-Aware Retrieval Evaluation Framework for High-Similarity Corpora!",
                    None,
                    None,
                )),
            ),
            // 3. No arxiv:doi tag, but journal_ref carries the DOI -> arxiv->doi.
            response(
                "200 OK",
                &xml_headers,
                &atom_feed(&atom_entry(
                    "2505.99001",
                    "Preprint Working Title",
                    None,
                    Some("Journal of Widgets 2025, doi:10.5555/journal.2025.42."),
                )),
            ),
            // 4. Truly unregistered paper (exists on arXiv, not in registry).
            response(
                "200 OK",
                &xml_headers,
                &atom_feed(&atom_entry(
                    "2601.88888",
                    "Brand New Unseen Paper",
                    Some("10.5555/unseen.1"),
                    None,
                )),
            ),
            // 5. Unknown arXiv id (empty feed -> not found -> unseen).
            response("200 OK", &xml_headers, &atom_feed("")),
        ]);
        let http = Http::new();
        let endpoint = format!("{base}/api/query");
        let client = arxiv::Client::at(&http, &endpoint);

        // Matched by DOI (deduplicated even though title also matches).
        let hits = lookup_or_resolve(&idx, &parse_input("2505.20368v3").unwrap(), &client).unwrap();
        assert_eq!(
            hits,
            vec![Hit {
                key: "87".into(),
                origin: REGISTRY.into(),
                by: "arxiv->doi",
                branch: None,
            }]
        );

        // Matched by normalized title when arXiv has no DOI.
        let hits = lookup_or_resolve(
            &idx,
            &parse_input("10.48550/arXiv.2604.19047").unwrap(),
            &client,
        )
        .unwrap();
        assert_eq!(
            hits,
            vec![Hit {
                key: "157".into(),
                origin: REGISTRY.into(),
                by: "arxiv->title",
                branch: None,
            }]
        );

        // Matched by DOI embedded in journal_ref.
        let hits = lookup_or_resolve(&idx, &parse_input("2505.99001").unwrap(), &client).unwrap();
        assert_eq!(
            hits,
            vec![Hit {
                key: "201".into(),
                origin: REGISTRY.into(),
                by: "arxiv->doi",
                branch: None,
            }]
        );

        // Truly unregistered arXiv id stays unseen.
        assert!(
            lookup_or_resolve(&idx, &parse_input("2601.88888").unwrap(), &client)
                .unwrap()
                .is_empty()
        );
        assert!(
            lookup_or_resolve(&idx, &parse_input("2601.99999").unwrap(), &client)
                .unwrap()
                .is_empty()
        );

        // Non-arXiv miss makes no HTTP request (queue is now empty).
        assert!(
            lookup_or_resolve(&idx, &parse_input("10.5555/nope.1").unwrap(), &client)
                .unwrap()
                .is_empty()
        );

        assert_eq!(server.join().unwrap().len(), 5);
    }

    #[test]
    fn direct_arxiv_hit_makes_no_network_request_and_transport_errors_propagate() {
        use crate::http::{ATTEMPTS, Http, response, serve};

        let mut direct = Reference::new("10".into());
        direct.ids.arxiv = Some("2601.00001".into());
        let mut idx = Index::default();
        idx.add_registered(direct);

        // Empty server: any request would fail the test.
        let (base, server) = serve(Vec::new());
        let http = Http::new();
        let endpoint = format!("{base}/api/query");
        let client = arxiv::Client::at(&http, &endpoint);
        let hits = lookup_or_resolve(&idx, &parse_input("2601.00001").unwrap(), &client).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].key.as_str(), hits[0].by), ("10", "arxiv"));
        assert!(server.join().unwrap().is_empty());

        // Server error during fallback returns Err rather than silently reporting unseen.
        let busy = || response("503 Service Unavailable", &["Retry-After: 0"], "");
        let (base, server) = serve((0..ATTEMPTS).map(|_| busy()).collect());
        let endpoint = format!("{base}/api/query");
        let client = arxiv::Client::at(&http, &endpoint);
        let err =
            lookup_or_resolve(&idx, &parse_input("2601.77777").unwrap(), &client).unwrap_err();
        assert!(err.contains("arXiv lookup failed for 2601.77777"), "{err}");
        assert_eq!(server.join().unwrap().len(), ATTEMPTS as usize);
    }

    #[test]
    fn worktree_hits_preserve_branch_and_suppress_redundant_local_keys() {
        let mut shared = Reference::new("10".into());
        shared.ids.doi = Some("10.1234/shared.10".into());

        let mut peer_only = Reference::new("891".into());
        peer_only.ids.arxiv = Some("2604.14227".into());

        let mut peer_diff_key = Reference::new("892".into());
        peer_diff_key.ids.doi = Some("10.1234/shared.10".into());

        let mut idx = Index::default();
        idx.add_registered(shared.clone());
        idx.add_worktree_registry("task/peer", &[shared, peer_only, peer_diff_key]);

        // Worktree entries are never treated as local registered entries or notes.
        assert!(
            idx.registered(&parse_input("2604.14227").unwrap())
                .is_empty()
        );
        assert_eq!(idx.note("arxiv:2604.14227"), None);

        // Worktree-only match keeps branch.
        let hits =
            suppress_redundant_worktree_hits(idx.lookup(&parse_input("2604.14227").unwrap()));
        assert_eq!(
            hits,
            vec![Hit {
                key: "891".into(),
                origin: "worktree:task/peer".into(),
                by: "arxiv",
                branch: Some("task/peer".into()),
            }]
        );

        // Shared key 10 from peer is suppressed, while peer's different key 892 stays.
        let hits = suppress_redundant_worktree_hits(
            idx.lookup(&parse_input("10.1234/shared.10").unwrap()),
        );
        assert_eq!(
            hits,
            vec![
                Hit {
                    key: "10".into(),
                    origin: REGISTRY.into(),
                    by: "doi",
                    branch: None,
                },
                Hit {
                    key: "892".into(),
                    origin: "worktree:task/peer".into(),
                    by: "doi",
                    branch: Some("task/peer".into()),
                },
            ]
        );
    }
}
