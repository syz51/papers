# Sources, rate limits, and citation styles

This page covers `papers`'s HTTP client, rate-limit cooldowns, academic API providers, and the `ipsj` reference-list style used by `papers cite`.

## Network client and rate-limit cooldown

Network access happens only in the commands that need it. Every request goes through one client, which:

- spaces requests per host across processes;
- retries 429, 5xx and transport errors with backoff (5, 10, 20, 40 s, honouring `Retry-After`);
- after a 429 from an API, stops every `papers` process from sending that host requests until a cooldown ends (see below);
- identifies itself as `papers/<version>`;
- sends no email address or other personal data;
- keeps credentials out of its messages: values of `appid`, `api_key`, `key` and `token` query parameters are printed as `<redacted>`, and API-key headers are dropped when a redirect leaves the host or falls back from https to http.

A batch of arXiv ids whose request still fails after these retries is not split up: the batch fails, and the remaining batches are reported as not attempted. Only a response that cannot be read as a feed is split in half to find the id behind it.

### Rate-limit cooldown

A 429 from an API starts a cooldown for that host. The cooldown is shared by every `papers` process of the user. It is kept as `<host>.cooldown` beside the throttle lock files (see `PAPERS_LOCK_DIR` in [configuration.md](configuration.md#environment-variables)).

- After a first 429, the cooldown lasts for the server's `Retry-After` (at most 300 s) when it sends one, else 30 s.
- Each further 429 in a row doubles it: 60 s, 120 s and so on, up to 1 hour. A longer `Retry-After` (at most 300 s) replaces the doubled cooldown; a shorter one does not shorten it.
- So a host sends at most three 429s in a row before `papers` stops sending it requests: the third starts a cooldown of at least 120 s, too long to wait. This also holds when every 429 asks for a short `Retry-After`, such as 5 s.
- A host that sends no 429 for 1 hour after its cooldown ends starts again at 30 s.
- During a cooldown, no request goes to the host. A request waits when the cooldown ends within 60 s.
- A longer cooldown fails the request at once, such as `export.arxiv.org is rate-limiting papers (HTTP 429, 3 in a row): no requests to it until 14:05:09 JST (in 240s)`. Cached responses still work.
- The first successful reply from the host clears its cooldown. To clear it by hand, delete the `.cooldown` file.

Downloads of PDFs and landing pages report a 429 without retrying it, so they start no cooldown.

### arXiv fallback

When the arXiv export API is rate-limiting `papers`, id lookups (`fetch`, `verify`, `registry abstracts`) fall back to arXiv's OAI-PMH interface (`oaipmh.arxiv.org`). It takes one request per paper, 3 s apart, and `papers` prints the count first. The fallback gives the latest version only: a pinned older version still fails. Authors come from arXivRaw's author string: affiliations in parentheses are dropped and TeX accents are decoded. A name written oddly there can differ from the Atom API's form. Searches have no fallback.

## Sources and rate limits

The documentation listed here was checked on 2026-11-07. Behaviour marked "live" was confirmed by requests that day.

| Source | Spacing in `papers` | What the provider documents |
| --- | --- | --- |
| arXiv API (`export.arxiv.org`) | 3 s | arXiv's API terms of use (https://info.arxiv.org/help/api/tou.html) ask for one request every three seconds. The page was not re-read in this session. In November 2026 the API answered every request with HTTP 429 `Rate exceeded.` for at least a day, even at this spacing. |
| arXiv OAI-PMH (`oaipmh.arxiv.org`) | 3 s | The same terms. `papers` uses it for version histories and as the fallback for id lookups. |
| Crossref (`api.crossref.org`) | 1 s | Not re-checked in this session. |
| OpenAlex (`api.openalex.org`) | 1 s | https://help.openalex.org/api/authentication/ and https://help.openalex.org/api/llm-quick-reference/ (pages dated 2026-11-03; docs.openalex.org redirects there). See the notes below the table. |
| Semantic Scholar (`api.semanticscholar.org`) | 1 s | https://www.semanticscholar.org/product/api documents 1000 requests per second shared by all unauthenticated users, and 1 request per second with an introductory key. See the notes below the table. |
| DBLP (`dblp.org`, `sparql.dblp.org`) | 1 s | Not retrievable. See the notes below the table. |
| CiNii Research OpenSearch (`cir.nii.ac.jp`) | 1 s | https://support.nii.ac.jp/en/cir/r_opensearch (updated 2025-11-25). See the notes below the table. |

### OpenAlex

- Limits: 10 requests/s without a key, 30 with a free key. The daily budget is $0.10 without a key and $1 with one. List calls cost $0.0001 and searches $0.001.
- 429 responses carry `Retry-After`. An OR filter takes at most 100 values. `per_page` is at most 100.
- Live: `cites:W…` lists citing works, `referenced_works` holds URL-form ids, and `/works/doi:10.48550/arxiv.<id>` resolves arXiv papers.

### Semantic Scholar

- Unauthenticated requests often got 429 in practice; the backoff retries succeeded.
- The `/paper/search`, `/paper/{ARXIV:id|DOI:doi}/references` and `/citations` endpoints were confirmed live. The API reference pages did not load (navigation shell, then 429).

### DBLP

- The search API FAQ (https://dblp.org/faq/How+to+use+the+dblp+search+API.html) and the API itself (`dblp.org` and `dblp.uni-trier.de`) answered with an Anubis bot challenge (HTTP 202 for the API).
- `papers` does not solve the challenge. The parser follows dblp's published JSON format (`result.hits.hit[].info`) but is unverified against a live response.
- When the search API answers with HTTP 202 or an HTML page, `papers` sends one title query to the SPARQL endpoint `https://sparql.dblp.org/sparql` (QLever) instead. It has no retry.
- The fallback query matches titles only. Every word of the query must be a case-insensitive substring of the title. Of dblp's search syntax, `a|b` matches either word. Quotes and a trailing `$` are dropped, so a phrase matches its words in any order and an exact word matches as a substring. The results are newest first, at most `--max`, with the `dblp:<key>` ids, year, venue and DOI of the API path. They have no author list and no total: an ordered author list needs a join that timed out on the endpoint.
- `search` then prints `papers: the dblp.org search API answered with a bot check, so the search ran on sparql.dblp.org: …` on stderr. The search log entry records the same text in `params.fallback`.
- When the SPARQL query fails too, `search` fails with an error that names both attempts. QLever reports a query timeout as HTTP 429 with an `exception`; the error gives that reason. A reply that is not JSON is reported as a likely bot check on the endpoint.
- On 2026-11-13 a two-word title query took 12 to 14 s.

### CiNii Research OpenSearch

- Endpoint: `/opensearch/articles` with `q`, `count` (1–200), `from=YYYY` and `format=json`.
- The page marks `appid` as required. Register at https://support.nii.ac.jp/en/cinii/api/developer. The server answered without one on 2026-11-07, but `papers` still requires `CINII_APPID`.
- No request rate is documented. The Web API usage regulations PDF was not read.
- Live: items carry `@id`, `title`, `dc:creator`, `prism:publicationName`, `prism:publicationDate` and DOIs in `dc:identifier` (`cir:DOI`).

## Citation style: `ipsj`

The `ipsj` style used by [`papers cite`](commands.md#citations-cite) follows the IPSJ Journal author guidance (情報処理学会論文誌 原稿執筆案内) at https://www.ipsj.or.jp/journal/submit/ronbun_j_prms.html, including its appendix 付録 参考文献の記載方法. The page was accessed on 2026-11-07; a test pins that date.

| Entry | Form |
| --- | --- |
| Journal | `Family, I.: Title, Journal (online), DOI: … (Year).` |
| Conference | `Family, I.: Title, Proc. Name (Year).` |
| Book | `Family, I.: Title, Publisher (Year).` |
| Web, software, dataset | `Author: Page title, Site (online), available from <URL>(accessed YYYY-MM-DD).` |
| Preprint | `Family, I.: Title, arXiv:ID (online), DOI: 10.48550/arXiv.ID (Year).` |

Names and author lists:

- English names are `Family, I.`. Japanese and organization names are given as written.
- One to three authors are listed in full, as `A, B and C`.
- Four or more authors, or a list marked `authors_truncated`, show the first three followed by `, et al.` (Japanese: ほか). The guidance permits this shortening; it does not require it.

Punctuation:

- Entries with Japanese titles use full-width punctuation: `，` `：` `．` `（2005）` `（オンライン）` `入手先<URL>（参照YYYY-MM-DD）`.
- English entries use half-width punctuation.

Known gaps:

- **No volume, issue or pages.** The registry has no fields for them, so entries never print `Vol.`, `No.` or `pp.`.
- **DOI on conference papers.** The guidance prints a DOI only for electronic journals. `papers` also adds a DOI to conference papers that have one.
- **No preprint rule.** The guidance has no rule for preprints or technical reports. The preprint form above extends its electronic-journal form, with the DOI that arXiv registers. Treat the preprint form as unverified.
