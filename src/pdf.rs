//! Downloaded PDFs (untrusted data): detection, text extraction, and PDF links
//! on open-access landing pages.

use std::collections::BTreeSet;
use std::io::{ErrorKind, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use pdf_extract::{Dictionary, Document, Object, ObjectId, content::Content};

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

/// Counts CJK letters (Han ideographs, kana, and Hangul) in `text`.
pub fn cjk_count(text: &str) -> usize {
    text.chars().filter(|&c| crate::text::is_cjk(c)).count()
}

/// Whether `c` is a Unicode private-use code point (General Category `Co`:
/// BMP PUA `U+E000..=U+F8FF`, Supplementary PUA-A `U+F0000..=U+FFFFD`, or
/// Supplementary PUA-B `U+100000..=U+10FFFD`).
pub fn is_private_use(c: char) -> bool {
    matches!(
        c as u32,
        0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD
    )
}

/// Counts Unicode private-use code points in `text`: `(occurrences, distinct)`.
pub fn private_use_counts(text: &str) -> (usize, usize) {
    let mut total = 0usize;
    let mut distinct = BTreeSet::new();
    for c in text.chars() {
        if is_private_use(c) {
            total += 1;
            distinct.insert(c);
        }
    }
    (total, distinct.len())
}

/// Warning describing private-use code points in extracted text, if any.
pub fn private_use_warning(text: &str) -> Option<String> {
    let (total, distinct) = private_use_counts(text);
    match total {
        0 => None,
        1 => Some(
            "extracted text contains 1 private-use code point (unmapped font glyph)".to_owned(),
        ),
        _ if distinct < total => Some(format!(
            "extracted text contains {total} private-use code points \
             ({distinct} distinct; unmapped font glyphs)"
        )),
        _ => Some(format!(
            "extracted text contains {total} private-use code points (unmapped font glyphs)"
        )),
    }
}

/// Kind of hidden OCR text layer detected in a PDF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OcrLayer {
    /// A `GlyphLessFont` (Tesseract / OCRmyPDF / Archive.org / CADAL).
    GlyphLessFont,
    /// Text drawn predominantly with PDF text rendering mode 3 (`3 Tr`,
    /// invisible text).
    InvisibleText,
}

impl OcrLayer {
    pub fn warning(self) -> &'static str {
        match self {
            OcrLayer::GlyphLessFont => {
                "PDF has a GlyphLessFont (invisible-text) layer; \
                 extracted text is OCR of unknown quality"
            }
            OcrLayer::InvisibleText => {
                "PDF has an invisible-text layer; extracted text is OCR of unknown quality"
            }
        }
    }
}

/// Maximum number of pages inspected for invisible text (`3 Tr`).
const OCR_SAMPLE_PAGES: usize = 20;
/// Maximum Form XObject nesting depth inspected for invisible text.
const MAX_XOBJECT_DEPTH: usize = 4;
/// Maximum recursion depth when checking inline objects for `GlyphLessFont`.
const MAX_FONT_DICT_DEPTH: usize = 16;

/// Detects whether a PDF carries a hidden OCR text layer, either via a
/// `GlyphLessFont` font entry or via text predominantly rendered with PDF text
/// rendering mode 3 (`3 Tr`, invisible text). Returns `None` for normal PDFs
/// or unreadable bytes without failing extraction.
pub fn detect_ocr_layer(bytes: &[u8]) -> Option<OcrLayer> {
    let parsed = guarded(|| -> Result<Option<OcrLayer>, pdf_extract::Error> {
        let mut doc = Document::load_mem(bytes)?;
        if doc.is_encrypted() {
            let _ = doc.decrypt("");
        }
        if doc
            .objects
            .values()
            .any(|obj| obj_has_glyphless_font(&doc, obj, MAX_FONT_DICT_DEPTH))
        {
            return Ok(Some(OcrLayer::GlyphLessFont));
        }
        if has_invisible_text_layer(&doc) {
            return Ok(Some(OcrLayer::InvisibleText));
        }
        Ok(None)
    });
    match parsed {
        Ok(found) => found,
        Err(_) => raw_has_glyphless_font(bytes).then_some(OcrLayer::GlyphLessFont),
    }
}

fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    haystack
        .windows(needle_lower.len())
        .any(|w| w.eq_ignore_ascii_case(needle_lower))
}

/// Fallback check on raw PDF bytes when `lopdf` cannot parse a malformed PDF.
fn raw_has_glyphless_font(bytes: &[u8]) -> bool {
    const NEEDLE: &[u8] = b"glyphlessfont";
    bytes
        .windows(NEEDLE.len() + 1)
        .any(|w| matches!(w[0], b'/' | b'+') && w[1..].eq_ignore_ascii_case(NEEDLE))
}

fn obj_has_glyphless_font(doc: &Document, obj: &Object, depth: usize) -> bool {
    match obj {
        Object::Dictionary(dict) => dict_has_glyphless_font(doc, dict, depth),
        Object::Stream(stream) => dict_has_glyphless_font(doc, &stream.dict, depth),
        Object::Array(items) if depth > 0 => items
            .iter()
            .any(|item| obj_has_glyphless_font(doc, item, depth - 1)),
        _ => false,
    }
}

fn dict_has_glyphless_font(doc: &Document, dict: &Dictionary, depth: usize) -> bool {
    for key in [&b"BaseFont"[..], &b"FontName"[..]] {
        if let Ok(val) = dict.get(key)
            && let Ok((_, Object::Name(name))) = doc.dereference(val)
            && contains_ascii_ci(name, b"glyphlessfont")
        {
            return true;
        }
    }
    depth > 0
        && dict
            .iter()
            .any(|(_, val)| obj_has_glyphless_font(doc, val, depth - 1))
}

#[derive(Default)]
struct TextRenderCounts {
    total: usize,
    invisible: usize,
}

fn sample_page_ids(doc: &Document) -> Vec<ObjectId> {
    let pages: Vec<ObjectId> = doc.get_pages().into_values().collect();
    if pages.len() <= OCR_SAMPLE_PAGES {
        return pages;
    }
    let mut picked = Vec::with_capacity(OCR_SAMPLE_PAGES);
    // Always inspect the first 5 pages, then sample evenly across the rest so
    // a visible cover sheet followed by scanned pages is still caught.
    let head = 5;
    picked.extend_from_slice(&pages[..head]);
    let rest = &pages[head..];
    let slots = OCR_SAMPLE_PAGES - head;
    for i in 0..slots {
        let idx = i * rest.len() / slots;
        picked.push(rest[idx]);
    }
    picked
}

fn has_invisible_text_layer(doc: &Document) -> bool {
    let mut total_units = 0usize;
    let mut invisible_units = 0usize;
    let mut pages_with_text = 0usize;
    let mut invisible_pages = 0usize;

    for page_id in sample_page_ids(doc) {
        let Ok(content_bytes) = doc.get_page_content(page_id) else {
            continue;
        };
        let Ok(content) = Content::decode(&content_bytes) else {
            continue;
        };
        let resources = page_resource_dicts(doc, page_id);
        let mut page_counts = TextRenderCounts::default();
        let mut tr = 0i64;
        count_content_ops(doc, &content, &resources, &mut tr, 0, &mut page_counts);
        total_units += page_counts.total;
        invisible_units += page_counts.invisible;
        if page_counts.total > 0 {
            pages_with_text += 1;
            if page_counts.invisible * 5 >= page_counts.total * 4 {
                invisible_pages += 1;
            }
        }
    }

    invisible_units > 0
        && (invisible_units * 2 >= total_units
            || (pages_with_text > 0 && invisible_pages * 2 >= pages_with_text))
}

fn page_resource_dicts(doc: &Document, page_id: ObjectId) -> Vec<&Dictionary> {
    let mut dicts = Vec::new();
    if let Ok((inline, ids)) = doc.get_page_resources(page_id) {
        if let Some(d) = inline {
            dicts.push(d);
        }
        for id in ids {
            if let Ok(d) = doc.get_dictionary(id) {
                dicts.push(d);
            }
        }
    }
    dicts
}

fn lookup_xobject<'a>(
    doc: &'a Document,
    resources: &[&'a Dictionary],
    name: &[u8],
) -> Option<&'a pdf_extract::Stream> {
    for res in resources {
        let Ok(xobj_entry) = res.get(b"XObject") else {
            continue;
        };
        let Ok((_, Object::Dictionary(xobjs))) = doc.dereference(xobj_entry) else {
            continue;
        };
        let Ok(target) = xobjs.get(name) else {
            continue;
        };
        if let Ok((_, Object::Stream(stream))) = doc.dereference(target)
            && matches!(stream.dict.get(b"Subtype"), Ok(Object::Name(s)) if s == b"Form")
        {
            return Some(stream);
        }
    }
    None
}

fn count_content_ops<'a>(
    doc: &'a Document,
    content: &Content,
    resources: &[&'a Dictionary],
    tr: &mut i64,
    depth: usize,
    counts: &mut TextRenderCounts,
) {
    let mut stack: Vec<i64> = Vec::new();
    for op in &content.operations {
        match op.operator.as_str() {
            "q" => {
                if stack.len() < 64 {
                    stack.push(*tr);
                }
            }
            "Q" => {
                if let Some(prev) = stack.pop() {
                    *tr = prev;
                }
            }
            "Tr" => {
                if let Some(mode) = op.operands.first().and_then(pdf_int) {
                    *tr = mode;
                }
            }
            "Tj" | "'" | "\"" => {
                let len: usize = op
                    .operands
                    .iter()
                    .filter_map(|o| match o {
                        Object::String(bytes, _) => Some(bytes.len()),
                        _ => None,
                    })
                    .sum();
                counts.total += len;
                if *tr == 3 {
                    counts.invisible += len;
                }
            }
            "TJ" => {
                let len: usize = op
                    .operands
                    .iter()
                    .filter_map(|o| match o {
                        Object::Array(items) => Some(
                            items
                                .iter()
                                .filter_map(|item| match item {
                                    Object::String(bytes, _) => Some(bytes.len()),
                                    _ => None,
                                })
                                .sum::<usize>(),
                        ),
                        _ => None,
                    })
                    .sum();
                counts.total += len;
                if *tr == 3 {
                    counts.invisible += len;
                }
            }
            "Do" if depth < MAX_XOBJECT_DEPTH => {
                if let Some(Object::Name(name)) = op.operands.first()
                    && let Some(form) = lookup_xobject(doc, resources, name)
                {
                    let form_bytes = form
                        .decompressed_content()
                        .unwrap_or_else(|_| form.content.clone());
                    if let Ok(form_content) = Content::decode(&form_bytes) {
                        let mut form_resources: Vec<&Dictionary> = Vec::new();
                        if let Ok(res_obj) = form.dict.get(b"Resources")
                            && let Ok((_, Object::Dictionary(d))) = doc.dereference(res_obj)
                        {
                            form_resources.push(d);
                        }
                        form_resources.extend_from_slice(resources);
                        let mut form_tr = *tr;
                        count_content_ops(
                            doc,
                            &form_content,
                            &form_resources,
                            &mut form_tr,
                            depth + 1,
                            counts,
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

fn pdf_int(obj: &Object) -> Option<i64> {
    match obj {
        Object::Integer(n) => Some(*n),
        Object::Real(f) if (*f - f.round()).abs() < 1e-6 => Some(f.round() as i64),
        _ => None,
    }
}

/// Minimum extra CJK characters in `pdftotext` over `pdf-extract` to flag loss.
const CJK_LOSS_MIN_CHARS: usize = 50;
/// Minimum percentage increase (10%) in `pdftotext` over `pdf-extract` to flag loss.
const CJK_LOSS_MIN_PERCENT: usize = 10;

/// True when `reference` (`pdftotext`) has at least [`CJK_LOSS_MIN_CHARS`] and
/// at least [`CJK_LOSS_MIN_PERCENT`]% more CJK characters than `extracted`.
pub fn has_cjk_loss(extracted_cjk: usize, reference_cjk: usize) -> bool {
    let lost = reference_cjk.saturating_sub(extracted_cjk);
    lost >= CJK_LOSS_MIN_CHARS
        && (lost as u128) * 100 >= (extracted_cjk as u128) * (CJK_LOSS_MIN_PERCENT as u128)
}

/// Counts empty bracket pairs (allowing only whitespace inside) that suggest
/// CJK text was dropped: `(cjk_brackets, ascii_parens)`. ASCII `()` preceded by
/// an ASCII identifier character (such as `foo()`) is ignored.
fn empty_bracket_pairs(text: &str) -> (usize, usize) {
    let mut cjk = 0usize;
    let mut ascii = 0usize;
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let close = match chars[i] {
            '（' => Some(('）', true)),
            '「' => Some(('」', true)),
            '『' => Some(('』', true)),
            '《' => Some(('》', true)),
            '〈' => Some(('〉', true)),
            '【' => Some(('】', true)),
            '〔' => Some(('〕', true)),
            '(' => {
                let ident_before =
                    i > 0 && (chars[i - 1].is_ascii_alphanumeric() || chars[i - 1] == '_');
                (!ident_before).then_some((')', false))
            }
            _ => None,
        };
        if let Some((expected, is_cjk_pair)) = close {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && chars[j] == expected {
                if is_cjk_pair {
                    cjk += 1;
                } else {
                    ascii += 1;
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    (cjk, ascii)
}

/// Fallback warning when `pdftotext` could not run to compare CJK counts, based
/// on empty bracket pairs that commonly remain when CJK runs are dropped.
fn empty_bracket_warning(text: &str, program: &str) -> Option<String> {
    let (cjk, ascii) = empty_bracket_pairs(text);
    if cjk >= 5 || ascii >= 10 {
        Some(format!(
            "plain extraction left {} empty bracket pairs (possible CJK character loss; \
             {program} unavailable to compare); re-run with --extraction layout",
            cjk + ascii
        ))
    } else {
        None
    }
}

/// Whether `url` is a short-lived signed or pre-authenticated download URL
/// (S3 / S3-compatible `X-Amz-*`, Oracle Object Storage pre-authenticated
/// requests `/p/<token>/n/.../b/.../o/...`, GCS `X-Goog-*`, Azure SAS,
/// CloudFront, OSS/COS, or generic signed expiring query parameters).
pub fn is_signed_url(url: &str) -> bool {
    let without_fragment = url.split('#').next().unwrap_or(url);
    let (before_query, query) = match without_fragment.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (without_fragment, None),
    };
    if is_oracle_par_path(before_query) {
        return true;
    }
    let Some(query) = query else {
        return false;
    };
    let mut has_expiry = false;
    let mut has_sig = false;
    let mut has_azure_sig = false;
    let mut has_azure_se = false;
    let mut has_azure_sv = false;
    let mut has_azure_sp = false;
    let mut has_policy = false;
    for pair in query.split('&') {
        let key = pair.split('=').next().unwrap_or_default().trim();
        if key.is_empty() {
            continue;
        }
        let k = key.to_ascii_lowercase();
        if k.starts_with("x-amz-")
            || k.starts_with("x-goog-")
            || matches!(
                k.as_str(),
                "awsaccesskeyid"
                    | "googleaccessid"
                    | "key-pair-id"
                    | "x-oss-signature"
                    | "x-oss-expires"
                    | "ossaccesskeyid"
                    | "q-signature"
                    | "q-sign-time"
                    | "q-key-time"
                    | "hdnts"
                    | "hdnea"
            )
        {
            return true;
        }
        match k.as_str() {
            "expires" | "exp" | "expire" | "expiry" | "valid_until" | "validuntil" => {
                has_expiry = true;
            }
            "signature" | "sig" | "token" | "hmac" | "auth" | "mac" | "accesskeyid" | "jwt" => {
                has_sig = true;
                if k == "sig" {
                    has_azure_sig = true;
                }
            }
            "policy" => has_policy = true,
            "se" => has_azure_se = true,
            "sv" => has_azure_sv = true,
            "sp" => has_azure_sp = true,
            _ => {}
        }
    }
    (has_expiry && has_sig)
        || (has_policy && has_sig)
        || (has_azure_sig && (has_azure_se || (has_azure_sv && has_azure_sp)))
}

/// Oracle Cloud Object Storage pre-authenticated request (PAR) path:
/// `https://objectstorage.<region>.oraclecloud.com/p/<token>/n/<ns>/b/<bucket>/o/<obj>`
/// or `<ns>.objectstorage.<region>.oci.customer-oci.com/p/<token>/n/<ns>/b/<bucket>/o/<obj>`.
fn is_oracle_par_path(url_without_query: &str) -> bool {
    let Ok(h) = host(url_without_query) else {
        return false;
    };
    if !(h.contains("objectstorage")
        || h.ends_with(".oraclecloud.com")
        || h.ends_with(".oci.customer-oci.com"))
    {
        return false;
    }
    let after_scheme = url_without_query
        .split_once("://")
        .map_or(url_without_query, |(_, rest)| rest);
    let Some((_, path)) = after_scheme.split_once('/') else {
        return false;
    };
    let mut segs = path.split('/');
    matches!(
        (
            segs.next(),
            segs.next(),
            segs.next(),
            segs.next(),
            segs.next(),
            segs.next(),
            segs.next()
        ),
        (
            Some("p"),
            Some(tok),
            Some("n"),
            Some(ns),
            Some("b"),
            Some(bucket),
            Some("o")
        ) if !tok.is_empty() && !ns.is_empty() && !bucket.is_empty()
    )
}

/// Returns the origin URL to record for a request to `given` that ended at
/// `final_url`: keeps `given` when `final_url` is a signed/expiring redirect,
/// otherwise uses `final_url`.
pub fn stable_origin<'a>(given: &'a str, final_url: &'a str) -> &'a str {
    if is_signed_url(final_url) {
        given
    } else {
        final_url
    }
}

/// The text chosen for a PDF.
#[derive(Debug, PartialEq)]
pub struct Chosen<'a> {
    pub text: String,
    /// The program that extracted `text`.
    pub extractor: &'a str,
    /// Why `program` ran and what came of it; `None` when it did not run.
    pub note: Option<String>,
    /// Extraction quality warning to show the user, if any.
    pub warning: Option<String>,
}

/// Chooses the text to save for the PDF at `path`, given pdf-extract's result
/// `extracted`. Runs `program` (`pdftotext`) when pdf-extract failed, when its
/// text lacks `title`, or to check for silent CJK character loss against the
/// PDF's text layer. When `pdftotext` recovers at least 10% and 50 more CJK
/// characters than pdf-extract, falls back to `pdftotext` (unless pdf-extract
/// held a title that `pdftotext` lacks) and returns a warning naming the loss
/// and suggesting `--extraction layout`. Errs with both reasons when neither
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
    let cjk_fallback_warning = |plain_cjk: usize, other_cjk: usize| {
        let lost = other_cjk - plain_cjk;
        format!(
            "pdf-extract dropped {lost} of {other_cjk} CJK characters ({plain_cjk} kept); \
             used {program} instead (re-run with --extraction layout to preserve layout)"
        )
    };
    match extracted {
        Ok(text) if has_title(&text, title) => match run() {
            Ok(other) => {
                let plain_cjk = cjk_count(&text);
                let other_cjk = cjk_count(&other);
                if has_cjk_loss(plain_cjk, other_cjk) {
                    let lost = other_cjk - plain_cjk;
                    if has_title(&other, title) {
                        Ok(Chosen {
                            text: other,
                            extractor: program,
                            note: Some(format!(
                                "pdf-extract dropped {lost} of {other_cjk} CJK characters; used {program}"
                            )),
                            warning: Some(cjk_fallback_warning(plain_cjk, other_cjk)),
                        })
                    } else {
                        Ok(Chosen {
                            text,
                            extractor: "pdf-extract",
                            note: None,
                            warning: Some(format!(
                                "plain extraction dropped {lost} of {other_cjk} CJK characters \
                                 ({plain_cjk} kept vs {other_cjk} in {program}); re-run with --extraction layout"
                            )),
                        })
                    }
                } else {
                    Ok(Chosen {
                        text,
                        extractor: "pdf-extract",
                        note: None,
                        warning: None,
                    })
                }
            }
            Err(_) => {
                let warning = empty_bracket_warning(&text, program);
                Ok(Chosen {
                    text,
                    extractor: "pdf-extract",
                    note: None,
                    warning,
                })
            }
        },
        Ok(text) => {
            let (text, extractor, note, warning) = match run() {
                Ok(other) => {
                    let plain_cjk = cjk_count(&text);
                    let other_cjk = cjk_count(&other);
                    let cjk_lost = has_cjk_loss(plain_cjk, other_cjk);
                    if has_title(&other, title) {
                        let warning = cjk_lost.then(|| cjk_fallback_warning(plain_cjk, other_cjk));
                        (
                            other,
                            program,
                            format!("pdf-extract's text lacks the title; used {program}"),
                            warning,
                        )
                    } else if cjk_lost {
                        let lost = other_cjk - plain_cjk;
                        (
                            other,
                            program,
                            format!(
                                "pdf-extract's text lacks the title, and so does {program}'s, \
                                 but pdf-extract dropped {lost} of {other_cjk} CJK characters; used {program}"
                            ),
                            Some(cjk_fallback_warning(plain_cjk, other_cjk)),
                        )
                    } else {
                        (
                            text,
                            "pdf-extract",
                            format!("pdf-extract's text lacks the title, and so does {program}'s"),
                            None,
                        )
                    }
                }
                Err(e) => {
                    let warning = empty_bracket_warning(&text, program);
                    (
                        text,
                        "pdf-extract",
                        format!("pdf-extract's text lacks the title; {e}"),
                        warning,
                    )
                }
            };
            Ok(Chosen {
                text,
                extractor,
                note: Some(note),
                warning,
            })
        }
        Err(e) => match run() {
            Ok(text) => Ok(Chosen {
                text,
                extractor: program,
                note: Some(format!(
                    "pdf-extract could not read it ({e}); used {program}"
                )),
                warning: None,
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
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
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
    #[cfg(unix)]
    let pgid = child.id();
    // Read on other threads so a full pipe cannot block the child. The output
    // reader stops at its limit and closes its pipe, which ends a runaway
    // child. Standard error is read to its end, so a chatty program, such as
    // Docling with its progress bars, never meets a closed pipe; only its
    // last `STDERR_LIMIT` bytes are kept.
    // Written on another thread, so a program that prints before it has read
    // everything cannot block on a full output pipe. A program that exits
    // without reading it all ends the write with a broken pipe, which is not
    // an error here: its exit status says how it went.
    let writer = input.map(|bytes| write_input(child.stdin.take(), bytes));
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
    let drain_deadline = Instant::now() + Duration::from_secs(2);
    let joined = |stream: &str, reader: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>| {
        let wait = drain_deadline.saturating_duration_since(Instant::now());
        match reader.recv_timeout(wait) {
            Ok(res) => res.map_err(|e| format!("{program} {stream}: {e}")),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                #[cfg(unix)]
                let _ = kill_process_group(pgid);
                Err(format!(
                    "{program} exited ({status}), but a child process held its {stream} pipe open past 2s"
                ))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err(format!("{program} {stream} reader disconnected"))
            }
        }
    };
    if let Some(writer) = writer {
        let wait = drain_deadline.saturating_duration_since(Instant::now());
        match writer.recv_timeout(wait) {
            Ok(()) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                #[cfg(unix)]
                let _ = kill_process_group(pgid);
                return Err(format!(
                    "{program} exited ({status}), but a child process held its stdin pipe open past 2s"
                ));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(format!("{program} stdin writer disconnected"));
            }
        }
    }
    let (out, err) = (joined("stdout", stdout)?, joined("stderr", stderr)?);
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

/// Writes `bytes` to a child's piped standard input on a new thread, closing
/// the pipe before signalling completion.
fn write_input(
    pipe: Option<impl std::io::Write + Send + 'static>,
    bytes: Vec<u8>,
) -> std::sync::mpsc::Receiver<()> {
    let mut pipe = pipe.expect("stdin is piped when input is given");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = pipe.write_all(&bytes);
        drop(pipe);
        let _ = tx.send(());
    });
    rx
}

/// Reads at most `limit` bytes of a child's piped output on a new thread.
fn read_limited(
    pipe: Option<impl Read + Send + 'static>,
    limit: u64,
) -> std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>> {
    let pipe = pipe.expect("the pipe is set up when the child is spawned");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let res = pipe.take(limit).read_to_end(&mut out).map(|_| out);
        let _ = tx.send(res);
    });
    rx
}

/// Reads a child's piped output to its end on a new thread, keeping the last
/// `limit` bytes.
fn read_tail(
    pipe: Option<impl Read + Send + 'static>,
    limit: usize,
) -> std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>> {
    let mut pipe = pipe.expect("the pipe is set up when the child is spawned");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut buf = [0; 8192];
        let res = loop {
            let n = match pipe.read(&mut buf) {
                Ok(0) => {
                    out.drain(..out.len().saturating_sub(limit));
                    break Ok(out);
                }
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => break Err(e),
            };
            out.extend_from_slice(&buf[..n]);
            if out.len() > 2 * limit {
                out.drain(..out.len() - limit);
            }
        };
        let _ = tx.send(res);
    });
    rx
}

/// Sends `SIGKILL` to the Unix process group `pgid` (ignoring `0`, which would
/// signal our own process group).
#[cfg(unix)]
fn kill_process_group(pgid: u32) -> std::io::Result<()> {
    if pgid == 0 {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "refusing to signal process group 0",
        ));
    }
    let status = Command::new("/bin/kill")
        .args(["-KILL", "--", &format!("-{pgid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "/bin/kill -KILL -- -{pgid} exited with {status}"
        )))
    }
}

/// Kills and reaps `child` (and its Unix process group); says how that went,
/// as the end of a message.
fn stop(child: &mut Child) -> String {
    #[cfg(unix)]
    let kill_res = match kill_process_group(child.id()) {
        Ok(()) => {
            let _ = child.kill();
            Ok(())
        }
        Err(_) => child.kill(),
    };
    #[cfg(not(unix))]
    let kill_res = child.kill();
    match kill_res.and_then(|()| child.wait()) {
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
    const FAKE_PROGRAMS: [(&str, &str); 11] = [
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
        // Titled output with 60 CJK characters (more than 50).
        (
            "cjk_titled",
            "printf 'On Readable Titles: A Study\\n'; i=0; while [ $i -lt 15 ]; do printf '禮記論語'; i=$((i+1)); done; printf '\\n'",
        ),
        // Untitled output with 60 CJK characters.
        (
            "cjk_notitle",
            "i=0; while [ $i -lt 15 ]; do printf '禮記論語'; i=$((i+1)); done; printf '\\n'",
        ),
        // Ding & Zhao 2024 shape: title plus 3,033 CJK characters.
        (
            "cjk_ding_zhao",
            "printf 'On Readable Titles: A Study\\nLiji 禮記, Lunyu 論語\\n'; i=0; while [ $i -lt 757 ]; do printf '禮記論語'; i=$((i+1)); done; printf '道\\n'",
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

    #[test]
    fn cjk_count_and_loss_thresholds() {
        // Unified Ideographs, Ext A, Compatibility, Ext B, Kana, Hangul.
        assert_eq!(cjk_count("Liji 禮記, Lunyu 論語"), 4);
        assert_eq!(cjk_count("\u{3400}\u{F900}\u{20000}かなカタ한글"), 9);
        assert_eq!(cjk_count("Plain English 123 ()"), 0);

        // Ding & Zhao 2024: 1,492 in pdf-extract vs 3,033 in pdftotext.
        assert!(has_cjk_loss(1492, 3033));
        // Exact boundary: >= 50 and >= 10% more.
        assert!(has_cjk_loss(0, 50));
        assert!(!has_cjk_loss(0, 49));
        assert!(has_cjk_loss(1000, 1100));
        assert!(!has_cjk_loss(1000, 1099));
        assert!(!has_cjk_loss(3000, 3000));
        assert!(!has_cjk_loss(3000, 2900));
    }

    #[test]
    fn choose_text_detects_cjk_loss_warns_and_falls_back() {
        // 1. Ding & Zhao 2024 shape: title present in both, 1,492 vs 3,033 CJK chars.
        let ding_zhao = fake_program("cjk_ding_zhao");
        let plain_1492 = format!(
            "On Readable Titles: A Study\n{}",
            "禮記論語".repeat(373) // 1,492 CJK chars
        );
        assert_eq!(cjk_count(&plain_1492), 1492);
        let chosen = choose(Ok(&plain_1492), &ding_zhao, Duration::from_secs(10)).unwrap();
        assert_eq!(chosen.extractor, ding_zhao);
        assert_eq!(cjk_count(&chosen.text), 3033);
        let warning = chosen.warning.expect("must warn on CJK loss");
        assert!(warning.contains("1541"), "{warning}");
        assert!(warning.contains("3033"), "{warning}");
        assert!(warning.contains("--extraction layout"), "{warning}");

        // 2. Chinese PDF where pdf-extract dropped all CJK and kept the English title.
        let cjk_titled = fake_program("cjk_titled");
        let chosen = choose(
            Ok("On Readable Titles: A Study\n, Liji (), Lunyu (),"),
            &cjk_titled,
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(chosen.extractor, cjk_titled);
        assert_eq!(cjk_count(&chosen.text), 60);
        let warning = chosen.warning.expect("must warn on CJK loss");
        assert!(warning.contains("60"), "{warning}");
        assert!(warning.contains("--extraction layout"), "{warning}");

        // 3. pdftotext has the CJK characters but lacks the title that pdf-extract had:
        //    keeps pdf-extract's text and still warns with --extraction layout.
        let cjk_notitle = fake_program("cjk_notitle");
        let chosen = choose(
            Ok("On Readable Titles: A Study\nonly ASCII"),
            &cjk_notitle,
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(chosen.extractor, "pdf-extract");
        let warning = chosen.warning.expect("must warn even without fallback");
        assert!(warning.contains("60"), "{warning}");
        assert!(warning.contains("--extraction layout"), "{warning}");

        // 4. Neither extractor has the title (e.g. English registry title on a Chinese PDF),
        //    yet pdftotext recovers dropped CJK characters.
        let chosen = choose(Ok("empty () ()"), &cjk_notitle, Duration::from_secs(10)).unwrap();
        assert_eq!(chosen.extractor, cjk_notitle);
        assert_eq!(cjk_count(&chosen.text), 60);
        let warning = chosen.warning.expect("must warn on CJK loss");
        assert!(warning.contains("--extraction layout"), "{warning}");

        // 5. Healthy CJK text (no loss): keeps pdf-extract with no warning.
        let healthy = format!("On Readable Titles: A Study\n{}", "禮記論語".repeat(15));
        let chosen = choose(Ok(&healthy), &cjk_titled, Duration::from_secs(10)).unwrap();
        assert_eq!(chosen.extractor, "pdf-extract");
        assert_eq!(chosen.note, None);
        assert_eq!(chosen.warning, None);

        // 6. When pdftotext is absent, empty bracket pairs still trigger a warning,
        //    while ordinary code function calls like foo() do not.
        let absent = fake_program("absent");
        let stripped = format!("On Readable Titles: A Study\n{}", "see （） ".repeat(5));
        let chosen = choose(Ok(&stripped), &absent, Duration::from_secs(10)).unwrap();
        let warning = chosen.warning.expect("empty CJK brackets must warn");
        assert!(warning.contains("CJK"), "{warning}");
        assert!(warning.contains("--extraction layout"), "{warning}");

        let code = format!(
            "On Readable Titles: A Study\n{}",
            "call foo() and bar() ".repeat(10)
        );
        let chosen = choose(Ok(&code), &absent, Duration::from_secs(10)).unwrap();
        assert_eq!(chosen.warning, None);
    }

    #[test]
    fn detects_signed_and_expiring_urls_and_keeps_given_origin() {
        let signed = [
            // S3 SigV4
            "https://s3.ap-northeast-1.amazonaws.com/bucket/ikeda.pdf?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Expires=60&X-Amz-Signature=deadbeef",
            // Oracle S3-compatible (actual ksu.repo.nii.ac.jp redirect shape)
            "https://nrjjxl1nnwb4.compat.objectstorage.ap-tokyo-1.oraclecloud.com/contents/ksu_repo_nii_ac_jp/16/e0/data?response-content-type=application%2Fpdf&X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=abc&X-Amz-Date=20261226T180259Z&X-Amz-Expires=60&X-Amz-SignedHeaders=host&X-Amz-Signature=deadbeef",
            // Oracle native Pre-Authenticated Request (PAR)
            "https://objectstorage.ap-tokyo-1.oraclecloud.com/p/secretPARtoken123/n/myns/b/mybucket/o/AHSUSK_HS_46_29.pdf",
            "https://myns.objectstorage.us-ashburn-1.oci.customer-oci.com/p/secretPARtoken123/n/myns/b/mybucket/o/paper.pdf?download=1",
            // S3 SigV2
            concat!(
                "https://bucket.s3.amazonaws.com/paper.pdf?AWSAccessKeyId=",
                "AKIA",
                "IOSFODNN7EXAMPLE&Expires=1799999999&Signature=abc"
            ),
            // Google Cloud Storage SigV4 and SigV2
            "https://storage.googleapis.com/bucket/paper.pdf?X-Goog-Algorithm=GOOG4-RSA-SHA256&X-Goog-Expires=300&X-Goog-Signature=abc",
            "https://storage.googleapis.com/bucket/paper.pdf?GoogleAccessId=svc@proj.iam.gserviceaccount.com&Expires=1799999999&Signature=abc",
            // Azure Blob SAS
            "https://acct.blob.core.windows.net/papers/a.pdf?sv=2022-11-02&se=2026-12-27T00:00:00Z&sr=b&sp=r&sig=abc",
            // CloudFront
            "https://d111111abcdef8.cloudfront.net/paper.pdf?Expires=1799999999&Signature=abc&Key-Pair-Id=APKA",
            // Alibaba OSS / Tencent COS / Akamai
            "https://b.oss-cn-hangzhou.aliyuncs.com/a.pdf?OSSAccessKeyId=abc&Expires=1799999999&Signature=xyz",
            "https://b.cos.ap-tokyo.myqcloud.com/a.pdf?q-sign-algorithm=sha1&q-signature=abc&q-key-time=1;2",
            "https://cdn.example.org/a.pdf?hdnts=exp=1799999999~hmac=abc",
            // Generic expiring signed query params
            "https://cdn.example.org/paper.pdf?expires=1799999999&signature=deadbeef",
            "https://cdn.example.org/paper.pdf?exp=1799999999&token=deadbeef",
        ];
        let given = "https://ksu.repo.nii.ac.jp/record/1379/files/AHSUSK_HS_46_29.pdf";
        for url in signed {
            assert!(is_signed_url(url), "expected signed: {url}");
            assert_eq!(stable_origin(given, url), given, "{url}");
        }

        let clean = [
            "https://ksu.repo.nii.ac.jp/record/1379/files/AHSUSK_HS_46_29.pdf",
            "https://arxiv.org/pdf/2401.12345",
            "https://files.osf.io/v1/resources/2dxu5/providers/osfstorage/12345",
            "https://journals.uni-lj.si/as/article/download/14873/15279?inline=1",
            "https://objectstorage.ap-tokyo-1.oraclecloud.com/n/myns/b/public/o/paper.pdf",
            "https://example.org/paper.pdf?exp=1&version=2",
            "https://example.org/paper.pdf?token=public",
        ];
        for url in clean {
            assert!(!is_signed_url(url), "expected clean: {url}");
            assert_eq!(stable_origin(given, url), url, "{url}");
        }
    }

    fn build_pdf(objs: &[Vec<u8>]) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offs = Vec::new();
        for obj in objs {
            offs.push(out.len());
            out.extend_from_slice(obj);
        }
        let xref = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes(),
        );
        for off in offs {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer << /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objs.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    fn single_page_pdf(font_obj: &[u8], stream: &str) -> Vec<u8> {
        let objs = [
            b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n".to_vec(),
            b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n".to_vec(),
            b"3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >> endobj\n".to_vec(),
            format!(
                "4 0 obj << /Length {} >> stream\n{stream}\nendstream endobj\n",
                stream.len()
            )
            .into_bytes(),
            font_obj.to_vec(),
        ];
        build_pdf(&objs)
    }

    #[test]
    fn detects_glyphless_font_and_invisible_text_ocr_layers() {
        // Normal visible Helvetica PDF: no OCR layer.
        let normal = single_page_pdf(
            b"5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n",
            "BT /F1 12 Tf 72 720 Td (Normal born-digital paper text) Tj ET",
        );
        assert_eq!(detect_ocr_layer(&normal), None);

        // Tesseract / Archive.org / CADAL GlyphLessFont.
        let glyphless = single_page_pdf(
            b"5 0 obj << /Type /Font /Subtype /Type0 /BaseFont /GlyphLessFont >> endobj\n",
            "BT /F1 12 Tf 72 720 Td (OCR text) Tj ET",
        );
        assert_eq!(detect_ocr_layer(&glyphless), Some(OcrLayer::GlyphLessFont));
        assert!(
            OcrLayer::GlyphLessFont
                .warning()
                .contains("OCR of unknown quality")
        );

        // Subset-prefixed GlyphLessFont in a FontDescriptor.
        let subset_glyphless = single_page_pdf(
            b"5 0 obj << /Type /FontDescriptor /FontName /ABCDEF+GlyphLessFont >> endobj\n",
            "BT /F1 12 Tf 72 720 Td (OCR text) Tj ET",
        );
        assert_eq!(
            detect_ocr_layer(&subset_glyphless),
            Some(OcrLayer::GlyphLessFont)
        );

        // Inline font dictionary (not an indirect object).
        let inline_glyphless = build_pdf(&[
            b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n".to_vec(),
            b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n".to_vec(),
            b"3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /GlyphLessFont >> >> >> >> endobj\n".to_vec(),
            b"4 0 obj << /Length 36 >> stream\nBT /F1 12 Tf 72 720 Td (OCR) Tj ET\nendstream endobj\n".to_vec(),
        ]);
        assert_eq!(
            detect_ocr_layer(&inline_glyphless),
            Some(OcrLayer::GlyphLessFont)
        );

        // Invisible text rendering mode (3 Tr) with a standard font (ABBYY / Acrobat OCR).
        let invisible = single_page_pdf(
            b"5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n",
            "BT /F1 12 Tf 3 Tr 72 720 Td [(Scanned ) -10 (OCR layer)] TJ ET",
        );
        assert_eq!(detect_ocr_layer(&invisible), Some(OcrLayer::InvisibleText));
        assert!(
            OcrLayer::InvisibleText
                .warning()
                .contains("OCR of unknown quality")
        );

        // Invisible text inside a Form XObject invoked via Do.
        let form_stream = "BT /F1 12 Tf 3 Tr 72 720 Td (Hidden OCR in Form) Tj ET";
        let form_pdf = build_pdf(&[
            b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n".to_vec(),
            b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n".to_vec(),
            b"3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /XObject << /Fm1 5 0 R >> >> >> endobj\n".to_vec(),
            b"4 0 obj << /Length 12 >> stream\nq /Fm1 Do Q\nendstream endobj\n".to_vec(),
            format!(
                "5 0 obj << /Type /XObject /Subtype /Form /BBox [0 0 612 792] /Resources << /Font << /F1 6 0 R >> >> /Length {} >> stream\n{form_stream}\nendstream endobj\n",
                form_stream.len()
            )
            .into_bytes(),
            b"6 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n".to_vec(),
        ]);
        assert_eq!(detect_ocr_layer(&form_pdf), Some(OcrLayer::InvisibleText));

        // Born-digital PDF with a tiny invisible watermark (q 3 Tr ... Q): must NOT warn.
        let watermark = single_page_pdf(
            b"5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n",
            "q BT /F1 10 Tf 3 Tr (wm) Tj ET Q BT /F1 12 Tf 72 720 Td (This is a normal born-digital paper with plenty of visible text.) Tj ET",
        );
        assert_eq!(detect_ocr_layer(&watermark), None);

        // Malformed PDF bytes carrying /GlyphLessFont still fall back cleanly.
        assert_eq!(
            detect_ocr_layer(b"%PDF-1.4\n/BaseFont /GlyphLessFont\nnot a valid xref"),
            Some(OcrLayer::GlyphLessFont)
        );
        assert_eq!(detect_ocr_layer(b"not a pdf"), None);
    }

    #[test]
    fn counts_and_warns_on_private_use_code_points() {
        assert_eq!(private_use_counts("plain text 禮記論語"), (0, 0));
        assert_eq!(private_use_warning("plain text 禮記論語"), None);

        // Exact boundaries of BMP PUA, PUA-A, PUA-B; noncharacters and neighbors excluded.
        assert!(!is_private_use('\u{D7FF}'));
        assert!(is_private_use('\u{E000}'));
        assert!(is_private_use('\u{F8FF}'));
        assert!(!is_private_use('\u{F900}'));
        assert!(!is_private_use('\u{EFFFF}'));
        assert!(is_private_use('\u{F0000}'));
        assert!(is_private_use('\u{FFFFD}'));
        assert!(!is_private_use('\u{FFFFE}'));
        assert!(is_private_use('\u{100000}'));
        assert!(is_private_use('\u{10FFFD}'));
        assert!(!is_private_use('\u{10FFFE}'));

        // Singular.
        let one = private_use_warning("before \u{E001} after").unwrap();
        assert!(one.contains("1 private-use code point"), "{one}");

        // 林宏佳 2015 shape: 12 occurrences of 5 distinct BMP PUA characters.
        let sample = "\u{E001}\u{E002}\u{E003}\u{E004}\u{E005}\
                      \u{E001}\u{E002}\u{E003}\u{E004}\u{E005}\
                      \u{E001}\u{E002} normal text";
        assert_eq!(private_use_counts(sample), (12, 5));
        let warn = private_use_warning(sample).unwrap();
        assert!(warn.contains("12 private-use code points"), "{warn}");
        assert!(warn.contains("5 distinct"), "{warn}");

        // Supplementary planes counted too.
        let supp = "a \u{F0000} b \u{10FFFD}";
        assert_eq!(private_use_counts(supp), (2, 2));
        let warn = private_use_warning(supp).unwrap();
        assert!(warn.contains("2 private-use code points"), "{warn}");
        assert!(!warn.contains("distinct"), "{warn}");
    }

    #[cfg(unix)]
    #[test]
    fn run_with_input_bounds_grandchild_holding_stdout() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "(sleep 30) & echo partial"]);
        let start = Instant::now();
        let err = run_with_input(
            "stub-pdftotext",
            cmd,
            None,
            Duration::from_secs(10),
            1024 * 1024,
        )
        .unwrap_err();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(6),
            "expected bounded drain, took {elapsed:?}"
        );
        assert!(err.contains("pipe"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn run_with_input_bounds_grandchild_holding_stdin() {
        let mut cmd = Command::new("sh");
        // POSIX `sh` redirects stdin of `&` jobs to `/dev/null` before
        // explicit redirections, so duplicate stdin to fd 3 first so the
        // grandchild genuinely inherits the stdin pipe while closing stdout
        // and stderr.
        cmd.args([
            "-c",
            "exec 3<&0; (exec sleep 10) <&3 3<&- >/dev/null 2>&1 &",
        ]);
        let start = Instant::now();
        let err = run_with_input(
            "stub-agy",
            cmd,
            Some(vec![b'x'; 2 * 1024 * 1024]),
            Duration::from_secs(10),
            1024 * 1024,
        )
        .unwrap_err();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(6),
            "expected bounded stdin drain, took {elapsed:?}"
        );
        assert!(err.contains("stdin"), "{err}");
        assert!(err.contains("pipe"), "{err}");
    }

    #[cfg(unix)]
    struct PidFile {
        path: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl PidFile {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("papers-test-{label}-{}.pid", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(path.with_extension("pid.tmp"));
            Self { path }
        }

        fn read_pid(&self) -> u32 {
            let raw = std::fs::read_to_string(&self.path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", self.path.display()));
            let pid: u32 = raw
                .trim()
                .parse()
                .unwrap_or_else(|e| panic!("invalid pid {raw:?}: {e}"));
            assert!(pid > 0 && pid != std::process::id(), "unexpected pid {pid}");
            pid
        }
    }

    #[cfg(unix)]
    impl Drop for PidFile {
        fn drop(&mut self) {
            if let Ok(raw) = std::fs::read_to_string(&self.path)
                && let Ok(pid) = raw.trim().parse::<u32>()
                && pid > 0
                && pid != std::process::id()
            {
                let _ = Command::new("/bin/kill")
                    .args(["-KILL", "--", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_file(self.path.with_extension("pid.tmp"));
        }
    }

    #[cfg(unix)]
    fn pid_is_alive(pid: u32) -> bool {
        Command::new("/bin/kill")
            .args(["-0", "--", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[cfg(unix)]
    fn wait_until_pid_exits(pid: u32, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            if !pid_is_alive(pid) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_with_input_kills_grandchild_on_execution_timeout() {
        let pidfile = PidFile::new("exec-timeout");
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"sleep 30 & echo $! > "$1.tmp" && mv "$1.tmp" "$1"; wait"#,
            "_",
        ])
        .arg(&pidfile.path);
        let err = run_with_input(
            "stub-timeout",
            cmd,
            None,
            Duration::from_millis(500),
            1024 * 1024,
        )
        .unwrap_err();
        assert!(
            err.ends_with("timed out after 500ms and was stopped"),
            "{err}"
        );
        let grandchild = pidfile.read_pid();
        assert!(
            wait_until_pid_exits(grandchild, Duration::from_secs(2)),
            "grandchild {grandchild} survived execution timeout"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_with_input_kills_grandchild_on_stdout_drain_timeout() {
        let pidfile = PidFile::new("stdout-drain");
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"sleep 30 & echo $! > "$1.tmp" && mv "$1.tmp" "$1"; echo partial"#,
            "_",
        ])
        .arg(&pidfile.path);
        let start = Instant::now();
        let err = run_with_input(
            "stub-stdout",
            cmd,
            None,
            Duration::from_secs(10),
            1024 * 1024,
        )
        .unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "expected bounded stdout drain, took {:?}",
            start.elapsed()
        );
        assert!(err.contains("stdout") && err.contains("pipe"), "{err}");
        let grandchild = pidfile.read_pid();
        assert!(
            wait_until_pid_exits(grandchild, Duration::from_secs(2)),
            "grandchild {grandchild} survived stdout drain timeout"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_with_input_kills_grandchild_on_stderr_drain_timeout() {
        let pidfile = PidFile::new("stderr-drain");
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"sleep 30 >/dev/null & echo $! > "$1.tmp" && mv "$1.tmp" "$1""#,
            "_",
        ])
        .arg(&pidfile.path);
        let start = Instant::now();
        let err = run_with_input(
            "stub-stderr",
            cmd,
            None,
            Duration::from_secs(10),
            1024 * 1024,
        )
        .unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "expected bounded stderr drain, took {:?}",
            start.elapsed()
        );
        assert!(err.contains("stderr") && err.contains("pipe"), "{err}");
        let grandchild = pidfile.read_pid();
        assert!(
            wait_until_pid_exits(grandchild, Duration::from_secs(2)),
            "grandchild {grandchild} survived stderr drain timeout"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_with_input_kills_grandchild_on_stdin_drain_timeout() {
        let pidfile = PidFile::new("stdin-drain");
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"exec 3<&0; sleep 30 <&3 3<&- >/dev/null 2>&1 & echo $! > "$1.tmp" && mv "$1.tmp" "$1""#,
            "_",
        ])
        .arg(&pidfile.path);
        let start = Instant::now();
        let err = run_with_input(
            "stub-stdin",
            cmd,
            Some(vec![b'x'; 2 * 1024 * 1024]),
            Duration::from_secs(10),
            1024 * 1024,
        )
        .unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "expected bounded stdin drain, took {:?}",
            start.elapsed()
        );
        assert!(err.contains("stdin") && err.contains("pipe"), "{err}");
        let grandchild = pidfile.read_pid();
        assert!(
            wait_until_pid_exits(grandchild, Duration::from_secs(2)),
            "grandchild {grandchild} survived stdin drain timeout"
        );
    }
}
