//! Downloaded PDFs (untrusted data): detection, text extraction, and PDF links
//! on open-access landing pages.

use std::io::{ErrorKind, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::http::{host, resolve};

/// PDF links taken from one landing page.
const MAX_PAGE_LINKS: usize = 3;

/// Content types of a plain download, which say nothing about the file.
const DOWNLOAD_TYPES: [&str; 5] = [
    "application/octet-stream",
    "binary/octet-stream",
    "application/x-download",
    "application/force-download",
    "application/download",
];

/// A real PDF: the `%PDF-` magic bytes, and a content type that names PDF,
/// is one of [`DOWNLOAD_TYPES`] or is missing. Some journal systems send
/// their PDFs as plain downloads, so for those the bytes decide.
pub fn is_pdf(content_type: &str, body: &[u8]) -> bool {
    let content_type = content_type.to_ascii_lowercase();
    let media = content_type.split(';').next().unwrap_or_default().trim();
    (content_type.contains("pdf") || media.is_empty() || DOWNLOAD_TYPES.contains(&media))
        && body.starts_with(b"%PDF-")
}

/// Pages larger than this are real pages, not check interstitials.
const CHALLENGE_PAGE_LIMIT: usize = 64 << 10;

/// Markers of a 200 page that only runs a JavaScript check before serving the
/// content (lowercase): AWS WAF challenge scripts and generic notices. The
/// check pages met so far carry none: figshare's AWS WAF challenge is a 202
/// with an empty body and dblp's Anubis page a 202, both caught by status.
const CHALLENGE_MARKERS: [&str; 6] = [
    "awswaf",
    "challenge.js",
    "javascript is required",
    "enable javascript to continue",
    "javascript must be enabled",
    "requires javascript to",
];

/// Whether a non-PDF reply is a JavaScript check page, the one case where
/// `read` retries in a browser: a 202 HTML reply (the status of AWS WAF's
/// challenge, as on figshare, and of Anubis's, as on dblp) or a small 200 HTML page carrying a challenge marker. Refusals (403, 429,
/// any other status) never are: those hosts block automated clients, and
/// that is reported, not worked around.
pub fn is_js_challenge(status: u16, content_type: &str, body: &[u8]) -> bool {
    if !content_type.to_ascii_lowercase().contains("html") {
        return false;
    }
    match status {
        202 => true,
        200 if body.len() <= CHALLENGE_PAGE_LIMIT => {
            let page = String::from_utf8_lossy(body).to_lowercase();
            CHALLENGE_MARKERS.iter().any(|m| page.contains(m))
        }
        _ => false,
    }
}

/// Extracts the text of a PDF. The parser can panic on malformed input; that
/// is reported as an error rather than aborting.
pub fn extract_text(bytes: &[u8]) -> Result<String, String> {
    let text = guarded(|| pdf_extract::extract_text_from_mem(bytes))?;
    if text.trim().is_empty() {
        return Err("the PDF has no extractable text (scanned images?)".to_owned());
    }
    Ok(text)
}

/// The text of a PDF's first page, as [`extract_text`] gives a whole PDF's.
/// Only that page is extracted.
pub fn first_page_text(bytes: &[u8]) -> Result<String, String> {
    let text = guarded(|| -> Result<String, pdf_extract::OutputError> {
        let mut doc = pdf_extract::Document::load_mem(bytes)?;
        // As pdf-extract does for a whole PDF: an empty user password.
        if doc.is_encrypted() {
            doc.decrypt("")?;
        }
        let mut text = String::new();
        pdf_extract::output_doc_page(&doc, &mut pdf_extract::PlainTextOutput::new(&mut text), 1)?;
        Ok(text)
    })?;
    if text.trim().is_empty() {
        return Err("the PDF's first page has no extractable text".to_owned());
    }
    Ok(text)
}

/// Runs a pdf-extract call, reporting a parser panic as an error.
fn guarded<T, E: std::fmt::Display>(extract: impl FnOnce() -> Result<T, E>) -> Result<T, String> {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = catch_unwind(AssertUnwindSafe(extract));
    std::panic::set_hook(hook);
    match result {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(e)) => Err(format!("PDF text extraction failed: {e}")),
        Err(_) => Err("PDF text extraction failed: the parser panicked on this file".to_owned()),
    }
}

/// Poppler's text extractor, run when pdf-extract cannot read a PDF or its
/// text lacks the paper's title.
pub const PDFTOTEXT: &str = "pdftotext";

/// How long `pdftotext` may run: a crafted PDF can keep it busy forever.
pub const PDFTOTEXT_TIMEOUT: Duration = Duration::from_secs(60);

/// The most text `pdftotext` may print: a crafted PDF can make it print
/// without end.
pub const PDFTOTEXT_MAX_OUTPUT: u64 = 64 << 20;

/// Error output kept from `pdftotext`, for the reason of a failure.
const STDERR_LIMIT: u64 = 16 << 10;

/// Whether `pdftotext` (`program`) can start: runs `program -v`, whose exit
/// status varies between Poppler versions and so is not checked.
pub fn check_pdftotext(program: &str) -> Result<(), String> {
    Command::new(program)
        .arg("-v")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(drop)
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => format!("{program} is not on PATH"),
            _ => format!("{program} could not start: {e}"),
        })
}

/// Extracts the text of the PDF at `path` with `pdftotext` (`program`), as
/// UTF-8, keeping the page layout when `layout` is set (`-layout`). A run
/// longer than `timeout` is stopped, and more output than `max_output` bytes
/// is refused; both are reported as errors.
pub fn pdftotext(
    program: &str,
    path: &Path,
    layout: bool,
    timeout: Duration,
    max_output: u64,
) -> Result<String, String> {
    let options: &[&str] = if layout { &["-layout"] } else { &[] };
    pdftotext_with(program, path, options, timeout, max_output)
}

/// [`pdftotext`]'s plain text of the PDF's first page only.
pub fn pdftotext_first_page(
    program: &str,
    path: &Path,
    timeout: Duration,
    max_output: u64,
) -> Result<String, String> {
    pdftotext_with(program, path, &["-f", "1", "-l", "1"], timeout, max_output)
}

fn pdftotext_with(
    program: &str,
    path: &Path,
    options: &[&str],
    timeout: Duration,
    max_output: u64,
) -> Result<String, String> {
    let mut command = Command::new(program);
    command
        .args(options)
        .args(["-enc", "UTF-8"])
        .arg(path)
        .arg("-");
    let out = run(program, command, timeout, max_output)?;
    let text = String::from_utf8(out)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    if text.trim().is_empty() {
        return Err(format!("{program} found no text"));
    }
    Ok(text)
}

/// `text` without the C0 control characters an extractor can emit, such as
/// NUL from duplicated glyph runs, which make `grep` treat the file as binary.
/// Tab, newline and form feed stay: a form feed ends a page.
pub fn drop_controls(text: String) -> String {
    let dropped = |c: char| c < ' ' && !matches!(c, '\t' | '\n' | '\u{c}');
    if text.contains(dropped) {
        text.replace(dropped, "")
    } else {
        text
    }
}

/// Whether `text` contains `title`, ignoring case, punctuation and spacing.
pub fn has_title(text: &str, title: &str) -> bool {
    crate::text::key(text).contains(&crate::text::key(title))
}

/// The text chosen for a PDF.
#[derive(Debug, PartialEq)]
pub struct Chosen<'a> {
    pub text: String,
    /// The program that extracted `text`.
    pub extractor: &'a str,
    /// Why `program` ran and what came of it; `None` when it did not run.
    pub note: Option<String>,
}

/// Chooses the text to save for the PDF at `path`, given pdf-extract's result
/// `extracted`. Runs `program` (`pdftotext`) when pdf-extract failed, or when
/// its text lacks `title`: garbled text, such as glyphs from a font without a
/// Unicode map, fails that check. In the second case pdftotext's text is kept
/// only when it contains the title. Errs with both reasons when neither
/// extractor gives text.
pub fn choose_text<'a>(
    extracted: Result<String, String>,
    path: &Path,
    title: &str,
    program: &'a str,
    timeout: Duration,
    max_output: u64,
) -> Result<Chosen<'a>, String> {
    let run = || pdftotext(program, path, false, timeout, max_output);
    match extracted {
        Ok(text) if has_title(&text, title) => Ok(Chosen {
            text,
            extractor: "pdf-extract",
            note: None,
        }),
        Ok(text) => {
            let (text, extractor, note) = match run() {
                Ok(other) if has_title(&other, title) => (
                    other,
                    program,
                    format!("pdf-extract's text lacks the title; used {program}"),
                ),
                Ok(_) => (
                    text,
                    "pdf-extract",
                    format!("pdf-extract's text lacks the title, and so does {program}'s"),
                ),
                Err(e) => (
                    text,
                    "pdf-extract",
                    format!("pdf-extract's text lacks the title; {e}"),
                ),
            };
            Ok(Chosen {
                text,
                extractor,
                note: Some(note),
            })
        }
        Err(e) => match run() {
            Ok(text) => Ok(Chosen {
                text,
                extractor: program,
                note: Some(format!(
                    "pdf-extract could not read it ({e}); used {program}"
                )),
            }),
            Err(fallback) => Err(format!("{e}; {fallback}")),
        },
    }
}

/// Runs `command` (its program named `program` in messages) with no input
/// and gives its standard output. A run longer than `timeout` is stopped,
/// more output than `max_output` bytes is refused, and a non-zero exit is an
/// error with the last line the program wrote to standard error.
pub fn run(
    program: &str,
    command: Command,
    timeout: Duration,
    max_output: u64,
) -> Result<Vec<u8>, String> {
    run_with_input(program, command, None, timeout, max_output)
}

/// [`run`], with `input` written to the program's standard input (closed
/// after it); with `None`, the program reads nothing.
pub fn run_with_input(
    program: &str,
    mut command: Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
    max_output: u64,
) -> Result<Vec<u8>, String> {
    let mut child = command
        .stdin(match input {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => format!("{program} is not on PATH"),
            _ => format!("{program} could not start: {e}"),
        })?;
    // Read on other threads so a full pipe cannot block the child. The output
    // reader stops at its limit and closes its pipe, which ends a runaway
    // child. Standard error is read to its end, so a chatty program, such as
    // Docling with its progress bars, never meets a closed pipe; only its
    // last `STDERR_LIMIT` bytes are kept.
    // Written on another thread, so a program that prints before it has read
    // everything cannot block on a full output pipe. A program that exits
    // without reading it all ends the write with a broken pipe, which is not
    // an error here: its exit status says how it went.
    let writer = input.map(|bytes| {
        let mut stdin = child
            .stdin
            .take()
            .expect("stdin is piped when input is given");
        std::thread::spawn(move || {
            let _ = std::io::Write::write_all(&mut stdin, &bytes);
        })
    });
    let stdout = read_limited(child.stdout.take(), max_output + 1);
    let stderr = read_tail(child.stderr.take(), STDERR_LIMIT as usize);
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                return Err(format!(
                    "{program} timed out after {timeout:?}{}",
                    stop(&mut child)
                ));
            }
            Err(e) => return Err(format!("{program}: {e}{}", stop(&mut child))),
        }
    };
    let joined = |reader: JoinHandle<std::io::Result<Vec<u8>>>| {
        reader
            .join()
            .expect("a reader thread does not panic")
            .map_err(|e| format!("{program} output: {e}"))
    };
    if let Some(writer) = writer {
        writer.join().expect("the writer thread does not panic");
    }
    let (out, err) = (joined(stdout)?, joined(stderr)?);
    if out.len() as u64 > max_output {
        return Err(format!("{program} printed more than {max_output} bytes"));
    }
    if !status.success() {
        let err = String::from_utf8_lossy(&err);
        return Err(match err.lines().rev().find(|l| !l.trim().is_empty()) {
            Some(reason) => format!("{program} failed ({status}): {}", reason.trim()),
            None => format!("{program} failed ({status})"),
        });
    }
    Ok(out)
}

/// Reads at most `limit` bytes of a child's piped output on a new thread.
fn read_limited(
    pipe: Option<impl Read + Send + 'static>,
    limit: u64,
) -> JoinHandle<std::io::Result<Vec<u8>>> {
    let pipe = pipe.expect("the pipe is set up when the child is spawned");
    std::thread::spawn(move || {
        let mut out = Vec::new();
        pipe.take(limit).read_to_end(&mut out).map(|_| out)
    })
}

/// Reads a child's piped output to its end on a new thread, keeping the last
/// `limit` bytes.
fn read_tail(
    pipe: Option<impl Read + Send + 'static>,
    limit: usize,
) -> JoinHandle<std::io::Result<Vec<u8>>> {
    let mut pipe = pipe.expect("the pipe is set up when the child is spawned");
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut buf = [0; 8192];
        loop {
            let n = match pipe.read(&mut buf) {
                Ok(0) => {
                    out.drain(..out.len().saturating_sub(limit));
                    return Ok(out);
                }
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            out.extend_from_slice(&buf[..n]);
            if out.len() > 2 * limit {
                out.drain(..out.len() - limit);
            }
        }
    })
}

/// Kills and reaps `child`; says how that went, as the end of a message.
fn stop(child: &mut Child) -> String {
    match child.kill().and_then(|()| child.wait()) {
        Ok(_) => " and was stopped".to_owned(),
        Err(e) => format!("; stopping it failed: {e}"),
    }
}

/// Download paths of open repositories whose file links lack a `.pdf` suffix.
const DOWNLOAD_PATHS: [&str; 1] = ["/ndownloader/files/"]; // figshare

/// A PDF link on a landing page.
#[derive(Debug, PartialEq)]
pub struct PageLink {
    pub url: String,
    /// Named by the page's `citation_pdf_url` meta tag, so the page's own
    /// PDF. Another link can be any of the site's PDFs, such as a help sheet.
    pub cited: bool,
}

/// Direct PDF download URL (`https://osf.io/download/<id>/`) for an OSF
/// landing page or OSF DOI (`osf.io/<id>`, `osf.io/<id>_vN`,
/// `osf.io/preprints/<provider>/<id>`, `doi.org/10.<reg>/osf.io/<id>`, or a
/// bare `10.<reg>/osf.io/<id>`). Returns `None` for non-OSF URLs, non-item
/// OSF routes, and URLs already on `/download/<id>/`.
pub fn osf_download_url(input: &str) -> Option<String> {
    let s = input.trim();
    if let Some(doi) = crate::refs::Doi::parse(s) {
        return doi.osf_download_url();
    }
    let rest = if let Some(after) =
        crate::refs::strip_ci(s, "https://").or_else(|| crate::refs::strip_ci(s, "http://"))
    {
        after
    } else if s
        .split(['/', '?', '#'])
        .next()
        .is_some_and(|head| head.contains(':'))
    {
        return None;
    } else {
        s
    };
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (host, path) = rest.split_once('/')?;
    if !host.eq_ignore_ascii_case("osf.io") && !host.eq_ignore_ascii_case("www.osf.io") {
        return None;
    }
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        return None;
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments.iter().any(|seg| seg.is_empty()) {
        return None;
    }
    let id = match segments.as_slice() {
        [id] => *id,
        [id, tail] if tail.eq_ignore_ascii_case("download") => *id,
        [preprints, provider, id]
            if preprints.eq_ignore_ascii_case("preprints") && is_osf_provider(provider) =>
        {
            *id
        }
        [preprints, provider, id, tail]
            if preprints.eq_ignore_ascii_case("preprints")
                && is_osf_provider(provider)
                && tail.eq_ignore_ascii_case("download") =>
        {
            *id
        }
        _ => return None,
    };
    crate::refs::is_osf_id(id)
        .then(|| format!("https://osf.io/download/{}/", id.to_ascii_lowercase()))
}

fn is_osf_provider(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// PDF links on an HTML landing page at `base`: the `citation_pdf_url` meta tag,
/// any repository-specific download URL for `base` (such as OSF's
/// `/download/<id>/`), then `href`s on the page's own host that end in `.pdf`
/// or are a known repository download path. At most a few, deduplicated.
pub fn page_pdf_links(html: &str, base: &str) -> Vec<PageLink> {
    let Ok(base_host) = host(base) else {
        return Vec::new();
    };
    let mut links: Vec<PageLink> = Vec::new();
    // `raw` is already entity-decoded.
    let mut push = |raw: &str, cited: bool| {
        if let Some(url) = resolve(base, raw)
            && (cited || host(&url).is_ok_and(|h| h == base_host))
            && !links.iter().any(|l| l.url == url)
            && links.len() < MAX_PAGE_LINKS
        {
            links.push(PageLink { url, cited });
        }
    };
    for (name, content) in meta_tags(html) {
        if name.eq_ignore_ascii_case("citation_pdf_url") {
            push(&content, true);
        }
    }
    if let Some(url) = osf_download_url(base) {
        push(&url, true);
    }
    let lower = html.to_ascii_lowercase();
    for (start, _) in lower.match_indices("href=") {
        let Some(value) = quoted(&html[start + 5..]) else {
            continue;
        };
        let path = value.split(['?', '#']).next().unwrap_or_default();
        let path = path.to_ascii_lowercase();
        if path.ends_with(".pdf") || DOWNLOAD_PATHS.iter().any(|p| path.contains(p)) {
            push(&unescape(value), false);
        }
    }
    links
}

/// Meta tags that publishers and repositories use for a page's DOI.
const DOI_META: &[&str] = &[
    "citation_doi",
    "dc.identifier",
    "dc.identifier.doi",
    "prism.doi",
    "bepress_citation_doi",
];

/// The DOI an HTML landing page names in its metadata (`citation_doi`,
/// `dc.identifier` and similar), if any.
pub fn page_doi(html: &str) -> Option<crate::refs::Doi> {
    meta_tags(html).into_iter().find_map(|(name, content)| {
        DOI_META
            .iter()
            .any(|m| name.eq_ignore_ascii_case(m))
            .then(|| crate::refs::Doi::parse(&content))
            .flatten()
    })
}

/// The `<meta>` tags of a page that have a name (`name` or `property`) and a
/// `content`, with the content entity-decoded.
fn meta_tags(html: &str) -> Vec<(&str, String)> {
    // ASCII lowercasing keeps byte offsets, so indices into `lower` slice `html`.
    let lower = html.to_ascii_lowercase();
    lower
        .match_indices("<meta")
        .filter_map(|(start, _)| {
            let end = lower[start..].find('>').map_or(lower.len(), |e| start + e);
            let tag = &html[start..end];
            let name = attr(tag, "name").or_else(|| attr(tag, "property"))?;
            Some((name, unescape(attr(tag, "content")?)))
        })
        .collect()
}

/// Decodes the HTML entities that occur in attribute values. `&amp;` goes
/// last so that `&amp;lt;` stays the text `&lt;`.
fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Value of `name="..."` (or single-quoted) inside a tag.
fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{name}=");
    lower
        .match_indices(&needle)
        .filter(|(i, _)| *i > 0 && tag.as_bytes()[i - 1].is_ascii_whitespace())
        .find_map(|(i, _)| quoted(&tag[i + needle.len()..]))
}

fn quoted(s: &str) -> Option<&str> {
    let quote = s.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let rest = &s[1..];
    rest.find(quote).map(|end| &rest[..end])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn only_javascript_check_pages_count_as_challenges() {
        let html = "text/html; charset=utf-8";
        let notice = b"<html><body>JavaScript is required to view this page.</body></html>";
        assert!(is_js_challenge(
            202,
            html,
            b"<html><script src=x></script></html>"
        ));
        assert!(is_js_challenge(
            200,
            html,
            b"<script src=\"https://x.awswaf.com/challenge.js\">"
        ));
        assert!(is_js_challenge(200, html, notice));
        // Bot blocks and rate limits are reported, never retried in a browser.
        assert!(!is_js_challenge(403, html, notice));
        assert!(!is_js_challenge(429, html, notice));
        assert!(!is_js_challenge(
            200,
            html,
            b"<html><body>An ordinary landing page</body></html>"
        ));
        assert!(!is_js_challenge(200, "application/json", notice));
        let big = format!(
            "<html>{}JavaScript is required</html>",
            " ".repeat(CHALLENGE_PAGE_LIMIT)
        );
        assert!(!is_js_challenge(200, html, big.as_bytes()));
    }

    /// The shapes of real check pages that plain requests got on 2026-11-13
    /// (hand-written, not copies). Each is told apart by its status; none
    /// carries a [`CHALLENGE_MARKERS`] marker.
    #[test]
    fn captured_check_page_shapes() {
        // figshare (AWS WAF, `x-amzn-waf-action: challenge`): 202, empty body.
        assert!(is_js_challenge(202, "text/html; charset=UTF-8", b""));
        // dblp (Anubis): 202, a small page that runs a proof-of-work script.
        let anubis = br#"<!doctype html><html><head><title>Making sure you&#39;re not a bot!</title>
            <script id="anubis_challenge" type="application/json">{"rules":{"difficulty":4}}</script>
            <script async type="module" src="/.within.website/x/cmd/anubis/static/js/main.mjs"></script>
            </head><body><h1>Making sure you&#39;re not a bot!</h1></body></html>"#;
        assert!(is_js_challenge(202, "text/html; charset=utf-8", anubis));
        // As a 200 it would not count: it carries no marker.
        assert!(!is_js_challenge(200, "text/html; charset=utf-8", anubis));
        // SSRN (Cloudflare, `cf-mitigated: challenge`): a 403 is a refusal,
        // reported and never retried in a browser.
        let cloudflare = br#"<!DOCTYPE html><html><head><title>Just a moment...</title></head>
            <body><noscript><span id="challenge-error-text">Enable JavaScript and cookies to continue</span></noscript>
            <script src="/cdn-cgi/challenge-platform/h/g/orchestrate/chl_page/v1"></script></body></html>"#;
        assert!(!is_js_challenge(
            403,
            "text/html; charset=UTF-8",
            cloudflare
        ));
        // Nor would a 200 copy: no marker matches its notice.
        assert!(!is_js_challenge(
            200,
            "text/html; charset=UTF-8",
            cloudflare
        ));
    }

    #[test]
    fn detects_pdfs_by_type_and_magic() {
        assert!(is_pdf("application/pdf", b"%PDF-1.7\n..."));
        assert!(is_pdf("Application/PDF; charset=binary", b"%PDF-1.4"));
        assert!(!is_pdf("text/html", b"%PDF-1.4"));
        assert!(!is_pdf("application/pdf", b"<!DOCTYPE html>"));
        // A generic or missing type: the bytes decide.
        assert!(is_pdf("application/octet-stream", b"%PDF-1.6"));
        assert!(is_pdf(
            "Application/Octet-Stream; charset=binary",
            b"%PDF-1.6"
        ));
        assert!(is_pdf("", b"%PDF-1.6"));
        assert!(!is_pdf("application/octet-stream", b"PK\x03\x04"));
        assert!(!is_pdf("", b"<!DOCTYPE html>"));
        assert!(is_pdf("binary/octet-stream", b"%PDF-1.6"));
        assert!(is_pdf("application/x-download", b"%PDF-1.6"));
        assert!(is_pdf("text/plain; name=\"paper.pdf\"", b"%PDF-1.6"));
        assert!(!is_pdf("application/zip", b"%PDF-1.6"));
    }

    #[test]
    fn rejects_non_pdf_bytes() {
        assert!(extract_text(b"not a pdf").is_err());
    }

    /// Shell scripts standing in for `pdftotext`, by name. All are written
    /// before any runs: on Linux, writing one while another test spawns a
    /// process can fail the spawn with "text file busy".
    const FAKE_PROGRAMS: [(&str, &str); 8] = [
        // Echoes its arguments, so the call's arguments are checked too.
        ("prints", r#"echo "text of $3 with $1 $2 $4""#),
        (
            "fails",
            "echo 'Syntax Error: Couldn'\\''t read xref table' >&2; exit 1",
        ),
        ("blank", "echo '  '"),
        ("hangs", "exec sleep 30"),
        ("floods", "exec yes"),
        ("invalid", r"printf 'caf\351 text\n'"),
        ("titled", "echo 'On Readable Titles: A Study'"),
        // NUL and other C0 controls, as in duplicated glyph runs.
        (
            "controls",
            r"printf 'which\000which there\033\000\r\n\tcol\fpage two\n'",
        ),
    ];

    #[test]
    fn drop_controls_keeps_tab_newline_and_form_feed() {
        assert_eq!(
            drop_controls("which\0which there\u{1b}\0\r\n\tcol\u{c}page two\n".to_owned()),
            "whichwhich there\n\tcol\u{c}page two\n"
        );
        let clean = "caf\u{e9}\ttext\n\u{c}\n".to_owned();
        assert_eq!(drop_controls(clean.clone()), clean);
    }

    /// The path of a fake program. Every test that runs one gets its path
    /// here first. A name not in `FAKE_PROGRAMS` is a path that does not exist.
    pub(crate) fn fake_program(name: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
        let dir = DIR.get_or_init(|| {
            // Next to the test binary, inside the target directory.
            let exe = std::env::current_exe().unwrap();
            let dir = exe.with_file_name("papers-fake-pdftotext");
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            for (name, body) in FAKE_PROGRAMS {
                let path = dir.join(name);
                std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            dir
        });
        dir.join(name).to_str().unwrap().to_owned()
    }

    fn run_fake(name: &str, timeout: Duration) -> Result<String, String> {
        pdftotext(
            &fake_program(name),
            Path::new("/x/a.pdf"),
            false,
            timeout,
            1 << 20,
        )
    }

    #[test]
    fn pdftotext_returns_the_text_it_prints() {
        let timeout = Duration::from_secs(10);
        assert_eq!(
            run_fake("prints", timeout),
            Ok("text of /x/a.pdf with -enc UTF-8 -\n".to_owned())
        );
        assert_eq!(
            run_fake("invalid", timeout),
            Ok("caf\u{fffd} text\n".to_owned())
        );
        assert_eq!(
            pdftotext(
                &fake_program("prints"),
                Path::new("/x/a.pdf"),
                true,
                timeout,
                1 << 20
            ),
            Ok("text of UTF-8 with -layout -enc /x/a.pdf\n".to_owned())
        );
    }

    #[test]
    fn pdftotext_reports_failure_and_empty_output() {
        let timeout = Duration::from_secs(10);
        let failed = run_fake("fails", timeout).unwrap_err();
        assert!(
            failed.ends_with("failed (exit status: 1): Syntax Error: Couldn't read xref table"),
            "{failed}"
        );
        let empty = run_fake("blank", timeout).unwrap_err();
        assert!(empty.ends_with("found no text"), "{empty}");
    }

    #[test]
    fn pdftotext_that_is_not_installed_is_reported() {
        let err = run_fake("absent", Duration::from_secs(1)).unwrap_err();
        assert!(err.ends_with("absent is not on PATH"), "{err}");
        let err = check_pdftotext(&fake_program("absent")).unwrap_err();
        assert!(err.ends_with("absent is not on PATH"), "{err}");
        assert_eq!(check_pdftotext(&fake_program("prints")), Ok(()));
        assert_eq!(check_pdftotext(&fake_program("fails")), Ok(()));
    }

    #[test]
    fn pdftotext_that_hangs_is_stopped() {
        let start = Instant::now();
        let err = run_fake("hangs", Duration::from_millis(200)).unwrap_err();
        assert!(
            err.ends_with("timed out after 200ms and was stopped"),
            "{err}"
        );
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    const TITLE: &str = "On readable titles - a study";

    fn choose<'a>(
        extracted: Result<&str, &str>,
        program: &'a str,
        timeout: Duration,
    ) -> Result<Chosen<'a>, String> {
        let extracted = extracted.map(str::to_owned).map_err(str::to_owned);
        choose_text(
            extracted,
            Path::new("/x/a.pdf"),
            TITLE,
            program,
            timeout,
            1 << 20,
        )
    }

    #[test]
    fn pdf_extract_text_with_the_title_is_kept_without_pdftotext() {
        let program = fake_program("titled");
        let chosen = choose(
            Ok("ON READABLE TITLES: A STUDY\nbody"),
            &program,
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(chosen.extractor, "pdf-extract");
        assert_eq!(chosen.text, "ON READABLE TITLES: A STUDY\nbody");
        assert_eq!(chosen.note, None);
    }

    #[test]
    fn pdftotext_text_with_the_title_replaces_pdf_extract_text_without_it() {
        let program = fake_program("titled");
        let chosen = choose(
            Ok("\u{1}\u{2} glyph soup"),
            &program,
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(chosen.extractor, program);
        assert_eq!(chosen.text, "On Readable Titles: A Study\n");
        let note = chosen.note.unwrap();
        assert!(
            note.ends_with(&format!("lacks the title; used {program}")),
            "{note}"
        );
    }

    #[test]
    fn pdf_extract_text_is_kept_when_pdftotext_text_lacks_the_title_too() {
        let program = fake_program("prints");
        let chosen = choose(Ok("glyph soup"), &program, Duration::from_secs(10)).unwrap();
        assert_eq!(chosen.extractor, "pdf-extract");
        assert_eq!(chosen.text, "glyph soup");
        // save_pdf still warns: the kept text lacks the title.
        assert!(!has_title(&chosen.text, TITLE));
        let note = chosen.note.unwrap();
        assert!(
            note.ends_with(&format!("and so does {program}'s")),
            "{note}"
        );
    }

    #[test]
    fn pdf_extract_text_is_kept_when_pdftotext_fails_or_hangs() {
        for (name, timeout) in [
            ("fails", Duration::from_secs(10)),
            ("hangs", Duration::from_millis(200)),
            ("absent", Duration::from_secs(1)),
        ] {
            let program = fake_program(name);
            let chosen = choose(Ok("glyph soup"), &program, timeout).unwrap();
            assert_eq!(chosen.extractor, "pdf-extract", "{name}");
            assert_eq!(chosen.text, "glyph soup", "{name}");
            let note = chosen.note.unwrap();
            assert!(
                note.starts_with("pdf-extract's text lacks the title; "),
                "{note}"
            );
        }
    }

    #[test]
    fn pdftotext_text_is_used_when_pdf_extract_fails() {
        let program = fake_program("prints");
        let chosen = choose(Err("no text"), &program, Duration::from_secs(10)).unwrap();
        assert_eq!(chosen.extractor, program);
        assert!(!has_title(&chosen.text, TITLE));
        let err = choose(
            Err("no text"),
            &fake_program("fails"),
            Duration::from_secs(10),
        )
        .unwrap_err();
        assert!(err.starts_with("no text; "), "{err}");
    }

    #[test]
    fn pdftotext_that_prints_too_much_is_refused() {
        let err = run_fake("floods", Duration::from_secs(10)).unwrap_err();
        assert!(err.ends_with("printed more than 1048576 bytes"), "{err}");
    }

    #[test]
    fn a_program_that_writes_much_to_stderr_is_read_to_its_end() {
        // 200 KiB of progress to standard error, then the reason. A reader that
        // closed the pipe at its limit would end the program with SIGPIPE.
        let script = "i=0; while [ $i -lt 3200 ]; do \
                      printf '%064d\\n' $i >&2; i=$((i+1)); done; \
                      echo done; echo 'the reason' >&2; exit 3";
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        let e = run("sh", command, Duration::from_secs(30), 1 << 20).unwrap_err();
        assert!(e.ends_with("the reason"), "{e}");
        let mut command = Command::new("sh");
        command.args(["-c", &script.replace("exit 3", "exit 0")]);
        let out = run("sh", command, Duration::from_secs(30), 1 << 20).unwrap();
        assert_eq!(out, b"done\n");
    }

    #[test]
    fn finds_landing_page_pdf_links() {
        let html = r#"<html><head>
            <meta name="citation_title" content="X">
            <meta content="https://cdn.example.org/x.pdf" name="citation_pdf_url" />
            </head><body>
            <a href="/wp-content/uploads/2026/04/sap2026-13.pdf">PDF</a>
            <a href='https://other.org/elsewhere.pdf'>off-site</a>
            <a href="report.PDF?download=1&amp;x=2">rel</a>
            <a href="/page">not a pdf</a>
            <a href="javascript:x.pdf">bad</a>
            <a href="/wp-content/uploads/2026/04/sap2026-13.pdf">dup</a>
            </body></html>"#;
        let links = page_pdf_links(
            html,
            "https://www.example.org/2026/04/staff-analytical-paper-2026-13/",
        );
        let links: Vec<(&str, bool)> = links.iter().map(|l| (l.url.as_str(), l.cited)).collect();
        assert_eq!(
            links,
            [
                ("https://cdn.example.org/x.pdf", true),
                (
                    "https://www.example.org/wp-content/uploads/2026/04/sap2026-13.pdf",
                    false
                ),
                (
                    "https://www.example.org/2026/04/staff-analytical-paper-2026-13/report.PDF?download=1&x=2",
                    false
                ),
            ]
        );
        assert!(page_pdf_links(html, "not a url").is_empty());
    }

    #[test]
    fn finds_repository_download_links() {
        let html = r#"<a href="https://figshare.com/ndownloader/files/52627142/1">Download</a>
            <a href="https://figshare.com/articles/x/25886773">item</a>"#;
        assert_eq!(
            page_pdf_links(html, "https://figshare.com/articles/x/25886773"),
            [PageLink {
                url: "https://figshare.com/ndownloader/files/52627142/1".into(),
                cited: false
            }]
        );
    }

    #[test]
    fn finds_a_landing_page_doi() {
        let doi = |html: &str| page_doi(html).map(|d| d.as_str().to_owned());
        assert_eq!(
            doi(
                r#"<meta name="citation_title" content="X"><meta name="citation_doi" content="10.1016/J.X.2024.1">"#
            ),
            Some("10.1016/j.x.2024.1".into())
        );
        // A non-DOI identifier is skipped in favour of a later DOI one.
        assert_eq!(
            doi(
                r#"<meta name="DC.identifier" content="ISSN 1234-5678"><meta name="dc.identifier" content="https://doi.org/10.5555/abc">"#
            ),
            Some("10.5555/abc".into())
        );
        assert_eq!(
            doi(r#"<meta property="prism.doi" content="doi:10.1016/x.1">"#),
            Some("10.1016/x.1".into())
        );
        assert_eq!(
            doi(r#"<meta name="description" content="10.1016/x.1">"#),
            None
        );
        // Entities in the attribute are decoded, as browsers do.
        assert_eq!(
            doi(
                r#"<meta name="citation_doi" content="10.1002/(SICI)1097-4571(199806)49:8&lt;693::AID-ASI4&gt;3.0.CO;2-O">"#
            ),
            Some("10.1002/(sici)1097-4571(199806)49:8<693::aid-asi4>3.0.co;2-o".into())
        );
        assert_eq!(unescape("a&amp;lt;b&amp;c"), "a&lt;b&c");
        assert_eq!(doi("<html>no metadata</html>"), None);
    }

    #[test]
    fn resolves_osf_landing_pages_and_dois_to_download_urls() {
        for (input, expected) in [
            ("osf.io/2dxu5", "https://osf.io/download/2dxu5/"),
            ("osf.io/2dxu5/", "https://osf.io/download/2dxu5/"),
            (
                "osf.io/2dxu5?next=https://example.org",
                "https://osf.io/download/2dxu5/",
            ),
            ("https://osf.io/2dxu5", "https://osf.io/download/2dxu5/"),
            ("https://osf.io/2dxu5/", "https://osf.io/download/2dxu5/"),
            ("http://osf.io/2dxu5", "https://osf.io/download/2dxu5/"),
            ("https://www.osf.io/2dxu5", "https://osf.io/download/2dxu5/"),
            (
                "https://osf.io/2dxu5_v1",
                "https://osf.io/download/2dxu5_v1/",
            ),
            (
                "https://osf.io/2dxu5_v12/",
                "https://osf.io/download/2dxu5_v12/",
            ),
            (
                "https://OSF.IO/2DXU5_V1?foo=1#top",
                "https://osf.io/download/2dxu5_v1/",
            ),
            (
                "https://osf.io/2dxu5_v1/download",
                "https://osf.io/download/2dxu5_v1/",
            ),
            (
                "https://osf.io/preprints/psyarxiv/2dxu5",
                "https://osf.io/download/2dxu5/",
            ),
            (
                "https://osf.io/preprints/metaarxiv/2dxu5_v1/",
                "https://osf.io/download/2dxu5_v1/",
            ),
            (
                "https://osf.io/preprints/osf/2dxu5_v1/download",
                "https://osf.io/download/2dxu5_v1/",
            ),
            ("10.31219/osf.io/2dxu5", "https://osf.io/download/2dxu5/"),
            (
                "10.31219/osf.io/2dxu5_v1",
                "https://osf.io/download/2dxu5_v1/",
            ),
            ("10.31235/osf.io/d5yx2", "https://osf.io/download/d5yx2/"),
            (
                "https://doi.org/10.31219/osf.io/2dxu5",
                "https://osf.io/download/2dxu5/",
            ),
            (
                "https://dx.doi.org/10.31219/osf.io/2dxu5_v2",
                "https://osf.io/download/2dxu5_v2/",
            ),
        ] {
            assert_eq!(
                osf_download_url(input).as_deref(),
                Some(expected),
                "{input:?}"
            );
        }

        for rejected in [
            "https://osf.io/",
            "https://osf.io/download/2dxu5/",
            "https://osf.io/download/2dxu5",
            "https://osf.io/download/download",
            "https://osf.io/search",
            "https://osf.io/login",
            "https://osf.io/preprints",
            "https://osf.io/preprints/psyarxiv",
            "https://osf.io/2dxu5/files",
            "https://osf.io/2dxu5/wiki/home",
            "https://osf.io/api/v2/nodes/2dxu5",
            "https://osf.io//2dxu5",
            "https://files.osf.io/v1/resources/2dxu5",
            "https://notosf.io/2dxu5",
            "https://osf.io.example.com/2dxu5",
            "https://osf.io/ab12",
            "https://osf.io/2dxu5_v0",
            "https://osf.io/2dxu5_v01",
            "https://osf.io/2dxu5_v",
            "https://osf.io/2dxu5_x1",
            "https://osf.io/2dxu5_v1_v2",
            "https://osf.io/2dxu5.pdf",
            "ftp://osf.io/2dxu5",
            "10.1016/j.jfe.2024.01.001",
            "https://example.org/2dxu5",
        ] {
            assert_eq!(osf_download_url(rejected), None, "{rejected:?}");
        }
    }

    #[test]
    fn page_pdf_links_includes_osf_download_url_for_landing_pages() {
        let spa = "<html><head><title>OSF Preprints</title></head><body><div id='app'></div></body></html>";
        assert_eq!(
            page_pdf_links(spa, "https://osf.io/2dxu5"),
            [PageLink {
                url: "https://osf.io/download/2dxu5/".into(),
                cited: true,
            }]
        );
        assert_eq!(
            page_pdf_links(spa, "https://osf.io/2dxu5_v1"),
            [PageLink {
                url: "https://osf.io/download/2dxu5_v1/".into(),
                cited: true,
            }]
        );
        assert_eq!(
            page_pdf_links(spa, "https://osf.io/preprints/metaarxiv/2dxu5_v1"),
            [PageLink {
                url: "https://osf.io/download/2dxu5_v1/".into(),
                cited: true,
            }]
        );
        // Already a /download/<id>/ page (e.g. a non-PDF node returning HTML): no self-loop.
        assert!(page_pdf_links(spa, "https://osf.io/download/swz75/").is_empty());
        // Deduplicated when citation_pdf_url already names the same download URL.
        let with_meta = r#"<html><head><meta name="citation_pdf_url" content="https://osf.io/download/2dxu5/"></head></html>"#;
        assert_eq!(
            page_pdf_links(with_meta, "https://osf.io/2dxu5"),
            [PageLink {
                url: "https://osf.io/download/2dxu5/".into(),
                cited: true,
            }]
        );
    }
}
