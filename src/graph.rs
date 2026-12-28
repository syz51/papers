//! Citation graph: the works a paper cites (`refs`) and the works citing it
//! (`cited-by`), from OpenAlex (`referenced_works`, the `cites:` filter) with
//! Semantic Scholar as the fallback.

use jiff::civil::Date;
use serde::Deserialize;

use crate::http::{Get, Http, encode};
use crate::openalex;
use crate::refs::Ref;
use crate::sources::{self, Hit, Page};

/// OpenAlex accepts at most 100 values in one OR filter.
const OR_LIMIT: usize = 100;
pub(crate) const S2_PAPER: &str = "https://api.semanticscholar.org/graph/v1/paper";
const S2_HOST: &str = "api.semanticscholar.org";
const S2_GRAPH_FIELDS: &str = "title,year,authors,venue,externalIds,url";
const S2_CITED_BY_FIELDS: &str =
    "title,year,authors,venue,externalIds,url,publicationDate,citationCount";
/// Maximum raw Semantic Scholar citation rows scanned when filtering or sorting
/// client-side (matches the CLI `--max` cap of 1000).
const S2_SCAN_LIMIT: usize = 1000;

/// Sort order for `papers cited-by`, always descending.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum CitedBySort {
    /// Publication date, newest first.
    Date,
    /// Citation count, most cited first.
    Cited,
}

impl CitedBySort {
    pub fn name(self) -> &'static str {
        match self {
            CitedBySort::Date => "date",
            CitedBySort::Cited => "cited",
        }
    }

    fn openalex_param(self) -> &'static str {
        match self {
            CitedBySort::Date => "publication_date:desc",
            CitedBySort::Cited => "cited_by_count:desc",
        }
    }
}

/// Optional date filter and sort order for `cited-by`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CitedByOptions {
    pub since: Option<Date>,
    pub sort: Option<CitedBySort>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Refs,
    CitedBy(CitedByOptions),
}

impl Direction {
    pub fn command(self) -> &'static str {
        match self {
            Direction::Refs => "refs",
            Direction::CitedBy(_) => "cited-by",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum GraphSource {
    /// OpenAlex, then Semantic Scholar when OpenAlex has no record or no links.
    Auto,
    Openalex,
    S2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum RefsSource {
    /// OpenAlex, then Semantic Scholar, then the registered paper's local text.
    Auto,
    Openalex,
    S2,
    /// Local text's structure sidecar only (no network request).
    Local,
}

/// A work named on the command line.
#[derive(Debug, Clone, PartialEq)]
pub enum Work {
    Ref(Ref),
    /// OpenAlex short id, `W123`.
    OpenAlex(String),
}

impl Work {
    pub fn parse(input: &str) -> Result<Work, String> {
        if let Some(id) = openalex::parse_id(input) {
            return Ok(Work::OpenAlex(id));
        }
        Ref::parse(input)
            .map(Work::Ref)
            .map_err(|e| format!("{e}; or an OpenAlex work id (W123)"))
    }

    /// The Semantic Scholar paper id form (`DOI:…`, `ARXIV:…`), if any.
    fn s2_id(&self) -> Option<String> {
        match self {
            Work::Ref(Ref::Arxiv(id)) => Some(format!("ARXIV:{}", id.id)),
            Work::Ref(Ref::Doi(doi)) => Some(format!("DOI:{doi}")),
            Work::OpenAlex(_) => None,
        }
    }
}

/// The links found and where they came from.
pub struct Links {
    pub source: &'static str,
    /// The work as the source names it (`W123`, `ARXIV:…`).
    pub work: String,
    pub page: Page,
    /// Optional note explaining why a fallback source was not tried or had no record.
    pub fallback_note: Option<String>,
}

/// An authoritative 0-results reply from a source that answered 200, kept so
/// callers without a local fallback can still report the 0-results response
/// cleanly and exit 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmptyReply {
    pub source: &'static str,
    pub work: String,
    pub total: Option<u64>,
    pub fallback_note: Option<String>,
}

impl EmptyReply {
    pub fn into_links(self) -> Links {
        Links {
            source: self.source,
            work: self.work,
            page: (self.total, Vec::new()),
            fallback_note: self.fallback_note,
        }
    }
}

/// Outcome of an `Auto` API lookup when neither OpenAlex nor Semantic Scholar
/// had links for the work (as opposed to an HTTP or parse error).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoApiLinks {
    pub reason: String,
    /// OpenAlex work id discovered during lookup, if any (`W123`).
    pub openalex: Option<String>,
    /// DOI discovered from OpenAlex during lookup, if any.
    pub doi: Option<String>,
    /// Set when a source answered 200 with an empty list, rather than all
    /// sources returning 404 or failing, so callers without a local fallback
    /// can report the 0-results response cleanly and exit 0.
    pub empty_reply: Option<EmptyReply>,
}

/// Result of [`links_checked`]: either API hits or an API-empty outcome that
/// may fall back to a local text.
pub enum LinksResult {
    Found(Links),
    Empty(NoApiLinks),
}

pub(crate) fn links_with(
    http: &Http,
    openalex_endpoint: Option<&str>,
    s2_paper: &str,
    work: &Work,
    direction: Direction,
    source: GraphSource,
    max: usize,
) -> Result<Links, String> {
    match links_checked_with(
        http,
        openalex_endpoint,
        s2_paper,
        work,
        direction,
        source,
        max,
    )? {
        LinksResult::Found(links) => Ok(links),
        LinksResult::Empty(no) => match no.empty_reply {
            Some(reply) => Ok(reply.into_links()),
            None => Err(no.reason),
        },
    }
}

pub(crate) fn links_checked_with(
    http: &Http,
    openalex_endpoint: Option<&str>,
    s2_paper: &str,
    work: &Work,
    direction: Direction,
    source: GraphSource,
    max: usize,
) -> Result<LinksResult, String> {
    let mut s2_id = work.s2_id();
    let mut oa_id = match work {
        Work::OpenAlex(id) => Some(id.clone()),
        Work::Ref(_) => None,
    };
    let mut oa_doi = match work {
        Work::Ref(Ref::Doi(doi)) => Some(doi.as_str().to_owned()),
        _ => None,
    };
    let mut oa_empty: Option<(String, Option<u64>)> = None;
    if source != GraphSource::S2 {
        #[cfg(test)]
        let client = match openalex_endpoint {
            Some(ep) => openalex::Client::at(http, ep),
            None => openalex::Client::new(http),
        };
        #[cfg(not(test))]
        let client = {
            let _ = openalex_endpoint;
            openalex::Client::new(http)
        };
        let found = match work {
            Work::OpenAlex(id) => client.by_id(id)?,
            Work::Ref(Ref::Doi(doi)) => client.by_doi(doi)?,
            Work::Ref(Ref::Arxiv(id)) => {
                let doi = crate::refs::Doi::parse(&format!("10.48550/arXiv.{}", id.id))
                    .expect("arXiv DOIs parse");
                client.by_doi(&doi)?
            }
        };
        match found {
            Some(w) => {
                oa_id = Some(w.id.clone());
                if let Some(d) = &w.doi {
                    oa_doi = Some(d.as_str().to_owned());
                    if s2_id.is_none() {
                        s2_id = Some(format!("DOI:{d}"));
                    }
                }
                let page = openalex_links(&client, &w, direction, max)?;
                // When `--since` filtered a work that OpenAlex already knows has
                // citations, 0 matches is a real empty filtered result rather
                // than missing links in OpenAlex.
                let filtered_empty = matches!(direction, Direction::CitedBy(opts) if opts.since.is_some())
                    && w.cited_by_count.is_some_and(|n| n > 0);
                if !page.1.is_empty() || source == GraphSource::Openalex || filtered_empty {
                    return Ok(LinksResult::Found(Links {
                        source: "openalex",
                        work: w.id,
                        page,
                        fallback_note: None,
                    }));
                }
                oa_empty = Some((w.id.clone(), page.0));
                if s2_id.is_some() {
                    eprintln!(
                        "papers: OpenAlex lists no {} for {}; trying Semantic Scholar",
                        what(direction),
                        w.id
                    );
                }
            }
            None if source == GraphSource::Openalex => {
                return Err("OpenAlex has no record of this work".to_owned());
            }
            None => {
                if s2_id.is_some() {
                    eprintln!(
                        "papers: OpenAlex has no record of this work; trying Semantic Scholar"
                    );
                }
            }
        }
    }
    let Some(id) = s2_id else {
        let reason = if oa_empty.is_none() && source == GraphSource::Auto {
            "OpenAlex has no record of this work; Semantic Scholar needs a DOI or arXiv id for this work"
                .to_owned()
        } else {
            "Semantic Scholar needs a DOI or arXiv id for this work".to_owned()
        };
        let empty_reply = oa_empty.map(|(work, total)| EmptyReply {
            source: "openalex",
            work,
            total,
            fallback_note: Some("Semantic Scholar not tried: no DOI or arXiv id".to_owned()),
        });
        return match source {
            GraphSource::Auto => Ok(LinksResult::Empty(NoApiLinks {
                reason,
                openalex: oa_id,
                doi: oa_doi,
                empty_reply,
            })),
            _ => Err(reason),
        };
    };
    let Some(page) = s2_links_at(http, s2_paper, &id, direction, max)? else {
        let reason = format!("Semantic Scholar has no paper {id}");
        let empty_reply = oa_empty.map(|(work, total)| EmptyReply {
            source: "openalex",
            work,
            total,
            fallback_note: Some(reason.clone()),
        });
        return match source {
            GraphSource::Auto => Ok(LinksResult::Empty(NoApiLinks {
                reason,
                openalex: oa_id,
                doi: oa_doi,
                empty_reply,
            })),
            _ => Err(reason),
        };
    };
    if page.1.is_empty() && source == GraphSource::Auto && matches!(direction, Direction::Refs) {
        return Ok(LinksResult::Empty(NoApiLinks {
            reason: format!("Semantic Scholar lists no references for {id}"),
            openalex: oa_id,
            doi: oa_doi,
            empty_reply: Some(EmptyReply {
                source: "s2",
                work: id,
                total: None,
                fallback_note: None,
            }),
        }));
    }
    Ok(LinksResult::Found(Links {
        source: "s2",
        work: id,
        page,
        fallback_note: None,
    }))
}

fn what(direction: Direction) -> &'static str {
    match direction {
        Direction::Refs => "references",
        Direction::CitedBy(_) => "citing works",
    }
}

fn cited_by_filter(work_id: &str, since: Option<Date>) -> String {
    match since {
        Some(date) => format!("cites:{work_id},from_publication_date:{date}"),
        None => format!("cites:{work_id}"),
    }
}

fn openalex_links(
    client: &openalex::Client,
    w: &openalex::Work,
    direction: Direction,
    max: usize,
) -> Result<Page, String> {
    match direction {
        Direction::CitedBy(opts) => {
            let filter = cited_by_filter(&w.id, opts.since);
            let sort = opts.sort.map(CitedBySort::openalex_param);
            let (total, works) = client.list(&filter, sort, max)?;
            Ok((total, works.into_iter().map(Hit::from).collect()))
        }
        Direction::Refs => {
            let wanted: Vec<&String> = w.referenced_works.iter().take(max).collect();
            let mut works: Vec<openalex::Work> = Vec::new();
            for chunk in wanted.chunks(OR_LIMIT) {
                let ids: Vec<&str> = chunk.iter().map(|s| s.as_str()).collect();
                let (_, got) =
                    client.list(&format!("openalex:{}", ids.join("|")), None, chunk.len())?;
                works.extend(got);
            }
            // Keep OpenAlex's reference order; the filter returns its own order.
            works.sort_by_key(|x| wanted.iter().position(|id| **id == x.id));
            Ok((
                Some(w.referenced_works.len() as u64),
                works.into_iter().map(Hit::from).collect(),
            ))
        }
    }
}

#[derive(Deserialize)]
struct S2LinkPage {
    #[serde(default)]
    data: Vec<S2Link>,
    next: Option<u64>,
}

#[derive(Deserialize)]
struct S2Link {
    #[serde(rename = "citedPaper")]
    cited: Option<serde_json::Value>,
    #[serde(rename = "citingPaper")]
    citing: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
struct S2Entry {
    hit: Hit,
    /// `YYYY-MM-DD` from S2's `publicationDate`, when present and valid.
    publication_date: Option<Date>,
    /// Citation count from S2's `citationCount`, when present.
    citation_count: Option<u64>,
}

impl S2Entry {
    /// True when the work was published on or after `since`: compares exact
    /// `publicationDate` when present, falling back to `year` when absent.
    fn on_or_after(&self, since: Date) -> bool {
        match self.publication_date {
            Some(date) => date >= since,
            None => self.hit.year.is_some_and(|y| y >= i64::from(since.year())),
        }
    }

    fn date_sort_key(&self) -> (Option<i64>, Option<Date>) {
        let year = self
            .publication_date
            .map(|d| i64::from(d.year()))
            .or(self.hit.year);
        (year, self.publication_date)
    }
}

fn sort_s2_entries(entries: &mut [S2Entry], sort: CitedBySort) {
    match sort {
        CitedBySort::Date => entries.sort_by_key(|a| std::cmp::Reverse(a.date_sort_key())),
        CitedBySort::Cited => entries.sort_by_key(|a| std::cmp::Reverse(a.citation_count)),
    }
}

fn parse_s2_entries(json: &str) -> Result<(Vec<S2Entry>, Option<u64>), String> {
    let page: S2LinkPage =
        serde_json::from_str(json).map_err(|e| format!("invalid Semantic Scholar JSON: {e}"))?;
    let mut entries = Vec::new();
    for link in page.data {
        let Some(paper) = link.cited.or(link.citing) else {
            continue;
        };
        if paper.get("paperId").is_none_or(serde_json::Value::is_null) {
            continue;
        }
        let publication_date = paper
            .get("publicationDate")
            .and_then(serde_json::Value::as_str)
            .and_then(|s| s.parse::<Date>().ok());
        let citation_count = paper
            .get("citationCount")
            .and_then(serde_json::Value::as_u64);
        let one = serde_json::json!({"total": null, "data": [paper]}).to_string();
        for hit in sources::parse_s2(&one)?.1 {
            entries.push(S2Entry {
                hit,
                publication_date,
                citation_count,
            });
        }
    }
    Ok((entries, page.next))
}

/// Parses one page of `/references` or `/citations`; links to papers Semantic
/// Scholar could not resolve (no paper id) are dropped.
#[cfg(test)]
pub fn parse_s2_links(json: &str) -> Result<(Vec<Hit>, Option<u64>), String> {
    let (entries, next) = parse_s2_entries(json)?;
    Ok((entries.into_iter().map(|e| e.hit).collect(), next))
}

fn s2_links_at(
    http: &Http,
    s2_paper: &str,
    id: &str,
    direction: Direction,
    max: usize,
) -> Result<Option<Page>, String> {
    let (endpoint, fields, opts) = match direction {
        Direction::Refs => ("references", S2_GRAPH_FIELDS, None),
        Direction::CitedBy(opts) => ("citations", S2_CITED_BY_FIELDS, Some(opts)),
    };
    let headers = sources::s2_headers();
    let encoded_id = encode(id, b":/");
    let mut entries: Vec<S2Entry> = Vec::new();
    let mut offset = 0u64;
    let scan_cap = S2_SCAN_LIMIT.max(max) as u64;
    loop {
        let limit = match opts {
            // Fixed 100-item raw pages for cited-by so cached pages are reused
            // cleanly across different --since/--sort/--max runs.
            Some(_) => 100,
            None => (max.saturating_sub(entries.len())).min(100),
        };
        if limit == 0 {
            break;
        }
        let url = format!(
            "{s2_paper}/{encoded_id}/{endpoint}?fields={fields}&offset={offset}&limit={limit}"
        );
        let reply = http.get(&Get {
            headers: &headers,
            headers_host: S2_HOST,
            ..Get::api(&url, &[200, 404])
        })?;
        if reply.status == 404 {
            return Ok(None);
        }
        let (got, next) = parse_s2_entries(&reply.text())?;
        if let Some(since) = opts.and_then(|o| o.since) {
            entries.extend(got.into_iter().filter(|e| e.on_or_after(since)));
        } else {
            entries.extend(got);
        }
        let sorting = opts.is_some_and(|o| o.sort.is_some());
        if !sorting && entries.len() >= max {
            break;
        }
        match next {
            Some(n) if n > offset && (opts.is_none() || n < scan_cap) => offset = n,
            _ => break,
        }
    }
    if let Some(sort) = opts.and_then(|o| o.sort) {
        sort_s2_entries(&mut entries, sort);
    }
    entries.truncate(max);
    Ok(Some((None, entries.into_iter().map(|e| e.hit).collect())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http;

    fn date(s: &str) -> Date {
        s.parse().unwrap()
    }

    fn oa_work_json(id: &str, cited_by_count: u64) -> String {
        format!(
            r#"{{"id":"https://openalex.org/{id}","doi":"https://doi.org/10.5555/anchor","title":"Anchor Work","publication_year":2024,"cited_by_count":{cited_by_count}}}"#
        )
    }

    fn oa_list_json(count: u64, items: &[(&str, &str, i64)]) -> String {
        let rows: Vec<String> = items
            .iter()
            .map(|(id, title, year)| {
                format!(
                    r#"{{"id":"https://openalex.org/{id}","title":"{title}","publication_year":{year}}}"#
                )
            })
            .collect();
        format!(
            r#"{{"meta":{{"count":{count}}},"results":[{}]}}"#,
            rows.join(",")
        )
    }

    fn temp_cache_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "papers-graph-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn parses_work_arguments() {
        assert_eq!(Work::parse("W123").unwrap(), Work::OpenAlex("W123".into()));
        assert_eq!(
            Work::parse("openalex:W42").unwrap(),
            Work::OpenAlex("W42".into())
        );
        assert_eq!(
            Work::parse("https://openalex.org/W42").unwrap(),
            Work::OpenAlex("W42".into())
        );
        assert!(matches!(
            Work::parse("2601.00001"),
            Ok(Work::Ref(Ref::Arxiv(_)))
        ));
        assert!(matches!(
            Work::parse("10.1234/w1"),
            Ok(Work::Ref(Ref::Doi(_)))
        ));
        assert_eq!(
            Work::parse("arXiv:2601.00001v2")
                .unwrap()
                .s2_id()
                .as_deref(),
            Some("ARXIV:2601.00001")
        );
        assert!(Work::parse("Wonder").is_err());
    }

    #[test]
    fn parses_semantic_scholar_links() {
        let json = r#"{"offset":0,"next":3,"data":[
          {"citedPaper":{"paperId":"a1","title":"Synthetic Widgets","year":2024,"authors":[{"name":"Ann Lee"}],"externalIds":{"DOI":"10.1234/W"}}},
          {"citedPaper":{"paperId":null,"title":"Unresolved reference"}},
          {"citingPaper":{"paperId":"b2","title":"Gadgets","year":2026,"authors":[],"externalIds":{"ArXiv":"2601.00001"}}}]}"#;
        let (hits, next) = parse_s2_links(json).unwrap();
        assert_eq!(next, Some(3));
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].id, "s2:a1");
        assert_eq!(hits[0].doi.as_deref(), Some("10.1234/w"));
        assert_eq!(hits[1].arxiv.as_deref(), Some("2601.00001"));
    }

    #[test]
    fn openalex_cited_by_builds_filter_sort_urls_and_isolates_cache() {
        let ok =
            |body: String| http::response("200 OK", &["Content-Type: application/json"], &body);
        let (base, server) = http::serve(vec![
            // Lookup of W4415797292 (cached across all 4 queries below).
            ok(oa_work_json("W4415797292", 537)),
            // 1. Default (no --since, no --sort).
            ok(oa_list_json(537, &[("W10", "Most Cited 2024", 2024)])),
            // 2. --since 2025-01-01 (default sort).
            ok(oa_list_json(512, &[("W20", "Most Cited 2025", 2025)])),
            // 3. --since 2025-01-01 --sort date.
            ok(oa_list_json(512, &[("W30", "Newest 2026", 2026)])),
            // 4. --sort cited (explicit).
            ok(oa_list_json(537, &[("W40", "Explicit Cited", 2024)])),
        ]);
        let oa_endpoint = format!("{base}/works");
        let cache_dir = temp_cache_dir("oa-cache");
        let http = Http::new().with_cache(http::Cache {
            dir: cache_dir.clone(),
            refresh: false,
        });
        let work = Work::OpenAlex("W4415797292".into());
        let run = |opts: CitedByOptions| {
            links_with(
                &http,
                Some(&oa_endpoint),
                "http://127.0.0.1:9/unused",
                &work,
                Direction::CitedBy(opts),
                GraphSource::Openalex,
                5,
            )
            .unwrap()
        };

        let r_default = run(CitedByOptions::default());
        let r_since = run(CitedByOptions {
            since: Some(date("2025-01-01")),
            sort: None,
        });
        let r_since_date = run(CitedByOptions {
            since: Some(date("2025-01-01")),
            sort: Some(CitedBySort::Date),
        });
        let r_cited = run(CitedByOptions {
            since: None,
            sort: Some(CitedBySort::Cited),
        });

        assert_eq!(r_default.page.0, Some(537));
        assert_eq!(r_default.page.1[0].id, "openalex:W10");
        assert_eq!(r_since.page.0, Some(512));
        assert_eq!(r_since.page.1[0].id, "openalex:W20");
        assert_eq!(r_since_date.page.0, Some(512));
        assert_eq!(r_since_date.page.1[0].id, "openalex:W30");
        assert_eq!(r_cited.page.0, Some(537));
        assert_eq!(r_cited.page.1[0].id, "openalex:W40");

        // Re-running every combination hits the cache (server only expects 5 requests).
        assert_eq!(run(CitedByOptions::default()).page.1[0].id, "openalex:W10");
        assert_eq!(
            run(CitedByOptions {
                since: Some(date("2025-01-01")),
                sort: None,
            })
            .page
            .1[0]
                .id,
            "openalex:W20"
        );
        assert_eq!(
            run(CitedByOptions {
                since: Some(date("2025-01-01")),
                sort: Some(CitedBySort::Date),
            })
            .page
            .1[0]
                .id,
            "openalex:W30"
        );
        assert_eq!(
            run(CitedByOptions {
                since: None,
                sort: Some(CitedBySort::Cited),
            })
            .page
            .1[0]
                .id,
            "openalex:W40"
        );

        let heads = server.join().unwrap();
        let _ = std::fs::remove_dir_all(&cache_dir);
        assert_eq!(heads.len(), 5);
        assert!(
            heads[1].starts_with("GET /works?filter=cites:W4415797292&per_page=5&page=1 "),
            "{}",
            heads[1]
        );
        assert!(
            heads[2].starts_with(
                "GET /works?filter=cites:W4415797292,from_publication_date:2025-01-01&per_page=5&page=1 "
            ),
            "{}",
            heads[2]
        );
        assert!(
            heads[3].starts_with(
                "GET /works?filter=cites:W4415797292,from_publication_date:2025-01-01&sort=publication_date:desc&per_page=5&page=1 "
            ),
            "{}",
            heads[3]
        );
        assert!(
            heads[4].starts_with(
                "GET /works?filter=cites:W4415797292&sort=cited_by_count:desc&per_page=5&page=1 "
            ),
            "{}",
            heads[4]
        );
    }

    #[test]
    fn openalex_filtered_empty_does_not_fall_back_when_work_has_citations() {
        let ok =
            |body: String| http::response("200 OK", &["Content-Type: application/json"], &body);
        let (base, server) =
            http::serve(vec![ok(oa_work_json("W42", 12)), ok(oa_list_json(0, &[]))]);
        let oa_endpoint = format!("{base}/works");
        let work = Work::parse("10.5555/anchor").unwrap();
        let got = links_with(
            &Http::new(),
            Some(&oa_endpoint),
            "http://127.0.0.1:9/unused",
            &work,
            Direction::CitedBy(CitedByOptions {
                since: Some(date("2026-12-01")),
                sort: Some(CitedBySort::Date),
            }),
            GraphSource::Auto,
            5,
        )
        .unwrap();
        assert_eq!(got.source, "openalex");
        assert_eq!(got.page.0, Some(0));
        assert!(got.page.1.is_empty());
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[test]
    fn s2_cited_by_filters_sorts_and_reuses_cached_raw_pages() {
        // Two raw S2 pages served ONCE; subsequent queries with different
        // --since and --sort options reuse the exact cached raw pages without
        // leaking each other's filtered/sorted output.
        let page1 = r#"{"offset":0,"next":4,"data":[
          {"citingPaper":{"paperId":"old24","title":"Old 2024","year":2024,"publicationDate":"2024-11-20","citationCount":90,"authors":[]}},
          {"citingPaper":{"paperId":"early25","title":"Early 2025","year":2025,"publicationDate":"2025-02-10","citationCount":40,"authors":[]}},
          {"citingPaper":{"paperId":"nodate25","title":"Undated 2025","year":2025,"publicationDate":null,"citationCount":5,"authors":[]}},
          {"citingPaper":{"paperId":"nullall","title":"No Date Or Count","year":null,"publicationDate":null,"citationCount":null,"authors":[]}}
        ]}"#;
        let page2 = r#"{"offset":4,"next":null,"data":[
          {"citingPaper":{"paperId":"late25","title":"Late 2025","year":2025,"publicationDate":"2025-08-15","citationCount":12,"authors":[]}},
          {"citingPaper":{"paperId":"new26","title":"New 2026","year":2026,"publicationDate":"2026-03-01","citationCount":40,"authors":[]}}
        ]}"#;
        let ok = |body: &str| http::response("200 OK", &["Content-Type: application/json"], body);
        let (base, server) = http::serve(vec![ok(page1), ok(page2)]);
        let s2_paper = format!("{base}/paper");
        let cache_dir = temp_cache_dir("s2-cache");
        let http = Http::new().with_cache(http::Cache {
            dir: cache_dir.clone(),
            refresh: false,
        });
        let work = Work::parse("10.1234/anchor").unwrap();
        let ids = |opts: CitedByOptions, max: usize| -> Vec<String> {
            let got = links_with(
                &http,
                Some("http://127.0.0.1:9/unused"),
                &s2_paper,
                &work,
                Direction::CitedBy(opts),
                GraphSource::S2,
                max,
            )
            .unwrap();
            assert_eq!(got.source, "s2");
            assert_eq!(got.page.0, None);
            got.page.1.into_iter().map(|h| h.id).collect()
        };

        // 1. --sort date scans both pages, ranks newest first (undated 2025
        //    after dated 2025 and before 2024; undated/no-year last).
        assert_eq!(
            ids(
                CitedByOptions {
                    since: None,
                    sort: Some(CitedBySort::Date),
                },
                10,
            ),
            [
                "s2:new26",
                "s2:late25",
                "s2:early25",
                "s2:nodate25",
                "s2:old24",
                "s2:nullall",
            ]
        );

        // 2. Default order (no --since, no --sort) preserves raw S2 order and
        //    truncates to max, reading straight from the cached raw page.
        assert_eq!(
            ids(CitedByOptions::default(), 3),
            ["s2:old24", "s2:early25", "s2:nodate25"]
        );

        // 3. --since 2025-06-01 filters exact publicationDate (drops early25 &
        //    old24 & nullall; keeps nodate25 via year fallback, late25, new26)
        //    while preserving S2 order when --sort is omitted.
        assert_eq!(
            ids(
                CitedByOptions {
                    since: Some(date("2025-06-01")),
                    sort: None,
                },
                10,
            ),
            ["s2:nodate25", "s2:late25", "s2:new26"]
        );

        // 4. --sort cited orders descending by citationCount, preserving S2
        //    order on ties (early25 before new26, both 40) and putting None last.
        assert_eq!(
            ids(
                CitedByOptions {
                    since: None,
                    sort: Some(CitedBySort::Cited),
                },
                10,
            ),
            [
                "s2:old24",
                "s2:early25",
                "s2:new26",
                "s2:late25",
                "s2:nodate25",
                "s2:nullall",
            ]
        );

        // 5. Combined --since + --sort cited + --max 2 truncates after sort.
        assert_eq!(
            ids(
                CitedByOptions {
                    since: Some(date("2025-06-01")),
                    sort: Some(CitedBySort::Cited),
                },
                2,
            ),
            ["s2:new26", "s2:late25"]
        );

        let heads = server.join().unwrap();
        let _ = std::fs::remove_dir_all(&cache_dir);
        // Only the 2 raw pages were ever requested from the server.
        assert_eq!(heads.len(), 2);
        assert!(
            heads[0].contains(&format!(
                "/paper/DOI:10.1234/anchor/citations?fields={S2_CITED_BY_FIELDS}&offset=0&limit=100 "
            )),
            "{}",
            heads[0]
        );
        assert!(
            heads[1].contains(&format!(
                "/paper/DOI:10.1234/anchor/citations?fields={S2_CITED_BY_FIELDS}&offset=4&limit=100 "
            )),
            "{}",
            heads[1]
        );
    }

    #[test]
    fn auto_fallback_from_missing_openalex_work_filters_and_sorts_on_s2() {
        let s2_body = r#"{"offset":0,"next":null,"data":[
          {"citingPaper":{"paperId":"a","title":"Earlier","year":2024,"publicationDate":"2024-05-01","citationCount":50,"authors":[]}},
          {"citingPaper":{"paperId":"b","title":"Later","year":2025,"publicationDate":"2025-09-10","citationCount":3,"authors":[]}}
        ]}"#;
        let (base, server) = http::serve(vec![
            http::response("404 Not Found", &[], ""),
            http::response("200 OK", &["Content-Type: application/json"], s2_body),
        ]);
        let work = Work::parse("10.1234/missing").unwrap();
        let got = links_with(
            &Http::new(),
            Some(&format!("{base}/works")),
            &format!("{base}/paper"),
            &work,
            Direction::CitedBy(CitedByOptions {
                since: Some(date("2025-01-01")),
                sort: Some(CitedBySort::Date),
            }),
            GraphSource::Auto,
            10,
        )
        .unwrap();
        assert_eq!(got.source, "s2");
        assert_eq!(got.page.1.len(), 1);
        assert_eq!(got.page.1[0].id, "s2:b");
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[test]
    fn openalex_true_zero_without_s2_id_succeeds_for_refs_and_cited_by() {
        let ok = |body: &str| http::response("200 OK", &["Content-Type: application/json"], body);
        let oa_no_doi = r#"{"id":"https://openalex.org/W2345273518","doi":null,"title":"Chen 2012","publication_year":2012,"cited_by_count":0,"referenced_works":[]}"#;

        // 1. refs: OpenAlex returns 0 references, no DOI -> LinksResult::Empty
        //    with OpenAlex EmptyReply noting Semantic Scholar was not tried.
        let (base, server) = http::serve(vec![ok(oa_no_doi)]);
        let work = Work::OpenAlex("W2345273518".into());
        let checked = links_checked_with(
            &Http::new(),
            Some(&format!("{base}/works")),
            "http://127.0.0.1:9/unused",
            &work,
            Direction::Refs,
            GraphSource::Auto,
            50,
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 1);
        match checked {
            LinksResult::Empty(no) => {
                assert_eq!(no.openalex.as_deref(), Some("W2345273518"));
                assert_eq!(no.doi, None);
                assert_eq!(
                    no.empty_reply,
                    Some(EmptyReply {
                        source: "openalex",
                        work: "W2345273518".into(),
                        total: Some(0),
                        fallback_note: Some(
                            "Semantic Scholar not tried: no DOI or arXiv id".into()
                        ),
                    })
                );
            }
            LinksResult::Found(_) => panic!("expected Empty so refs can still try local text"),
        }

        // 2. unfiltered cited-by: OpenAlex returns 0 citing works, no DOI -> Ok(Links).
        let (base, server) = http::serve(vec![ok(oa_no_doi), ok(&oa_list_json(0, &[]))]);
        let got = links_with(
            &Http::new(),
            Some(&format!("{base}/works")),
            "http://127.0.0.1:9/unused",
            &work,
            Direction::CitedBy(CitedByOptions::default()),
            GraphSource::Auto,
            50,
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
        assert_eq!(got.source, "openalex");
        assert_eq!(got.work, "W2345273518");
        assert_eq!(got.page.0, Some(0));
        assert!(got.page.1.is_empty());
        assert_eq!(
            got.fallback_note.as_deref(),
            Some("Semantic Scholar not tried: no DOI or arXiv id")
        );

        // 3. cited-by --since with cited_by_count 0 and no DOI also exits 0 and
        //    reports Semantic Scholar not tried.
        let (base, server) = http::serve(vec![ok(oa_no_doi), ok(&oa_list_json(0, &[]))]);
        let got = links_with(
            &Http::new(),
            Some(&format!("{base}/works")),
            "http://127.0.0.1:9/unused",
            &work,
            Direction::CitedBy(CitedByOptions {
                since: Some(date("2025-01-01")),
                sort: None,
            }),
            GraphSource::Auto,
            50,
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
        assert_eq!(got.source, "openalex");
        assert!(got.page.1.is_empty());
        assert_eq!(
            got.fallback_note.as_deref(),
            Some("Semantic Scholar not tried: no DOI or arXiv id")
        );
    }

    #[test]
    fn openalex_zero_with_s2_404_succeeds_but_missing_work_or_http_error_fails() {
        let ok = |body: &str| http::response("200 OK", &["Content-Type: application/json"], body);
        let oa_with_doi = r#"{"id":"https://openalex.org/W42","doi":"https://doi.org/10.5555/zero","title":"Zero","publication_year":2024,"cited_by_count":0,"referenced_works":[]}"#;

        // OpenAlex 200 (0 citing works) + S2 404 -> Ok(Links) from openalex naming S2 404.
        let (base, server) = http::serve(vec![
            ok(oa_with_doi),
            ok(&oa_list_json(0, &[])),
            http::response("404 Not Found", &[], ""),
        ]);
        let work = Work::parse("10.5555/zero").unwrap();
        let got = links_with(
            &Http::new(),
            Some(&format!("{base}/works")),
            &format!("{base}/paper"),
            &work,
            Direction::CitedBy(CitedByOptions::default()),
            GraphSource::Auto,
            10,
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 3);
        assert_eq!(got.source, "openalex");
        assert_eq!(got.work, "W42");
        assert_eq!(got.page.0, Some(0));
        assert!(got.page.1.is_empty());
        assert_eq!(
            got.fallback_note.as_deref(),
            Some("Semantic Scholar has no paper DOI:10.5555/zero")
        );

        // OpenAlex 404 with no DOI -> Err (work not found, not a true zero).
        let (base, server) = http::serve(vec![http::response("404 Not Found", &[], "")]);
        let missing = Work::OpenAlex("W999999999".into());
        let err = links_with(
            &Http::new(),
            Some(&format!("{base}/works")),
            "http://127.0.0.1:9/unused",
            &missing,
            Direction::Refs,
            GraphSource::Auto,
            10,
        )
        .err()
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 1);
        assert!(err.contains("OpenAlex has no record"), "{err}");
        assert!(err.contains("Semantic Scholar needs a DOI"), "{err}");

        // Explicit --source s2 on an OpenAlex id -> Err.
        let err = links_with(
            &Http::new(),
            Some("http://127.0.0.1:9/unused"),
            "http://127.0.0.1:9/unused",
            &missing,
            Direction::Refs,
            GraphSource::S2,
            10,
        )
        .err()
        .unwrap();
        assert!(err.contains("Semantic Scholar needs a DOI"), "{err}");

        // OpenAlex 404 + S2 404 -> Err.
        let (base, server) = http::serve(vec![
            http::response("404 Not Found", &[], ""),
            http::response("404 Not Found", &[], ""),
        ]);
        let err = links_with(
            &Http::new(),
            Some(&format!("{base}/works")),
            &format!("{base}/paper"),
            &work,
            Direction::CitedBy(CitedByOptions::default()),
            GraphSource::Auto,
            10,
        )
        .err()
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
        assert!(err.contains("Semantic Scholar has no paper"), "{err}");

        // Failed request (HTTP 400 on OpenAlex) -> Err.
        let (base, server) = http::serve(vec![http::response("400 Bad Request", &[], "")]);
        let err = links_with(
            &Http::new(),
            Some(&format!("{base}/works")),
            "http://127.0.0.1:9/unused",
            &missing,
            Direction::Refs,
            GraphSource::Auto,
            10,
        )
        .err()
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 1);
        assert!(err.contains("400"), "{err}");

        // Failed S2 request (HTTP 400) after OpenAlex 0 -> Err (keep exit 2 for failed request).
        let (base, server) = http::serve(vec![
            ok(oa_with_doi),
            http::response("400 Bad Request", &[], ""),
        ]);
        let err = links_with(
            &Http::new(),
            Some(&format!("{base}/works")),
            &format!("{base}/paper"),
            &work,
            Direction::Refs,
            GraphSource::Auto,
            10,
        )
        .err()
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
        assert!(err.contains("400"), "{err}");
    }
}
