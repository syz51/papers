//! End-to-end CLI tests for `papers read`:
//! - local PDF extraction via `--file` (and `--pdf` alias) with `--origin`, `--key`, `--record`
//! - OCR-layer warnings for `GlyphLessFont` and invisible-text (`3 Tr`) PDFs across plain, layout, and docling
//! - private-use code point count warnings across plain, layout, and docling

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;

use sha2::{Digest, Sha256};

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn build_pdf(objs: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offs = Vec::new();
    for obj in objs {
        offs.push(out.len());
        out.extend_from_slice(obj);
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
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

fn tiny_pdf(base_font: &str, stream: &str) -> Vec<u8> {
    let objs = [
        b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n".to_vec(),
        b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n".to_vec(),
        b"3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >> endobj\n".to_vec(),
        format!(
            "4 0 obj << /Length {} >> stream\n{stream}\nendstream endobj\n",
            stream.len()
        )
        .into_bytes(),
        format!(
            "5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /{base_font} >> endobj\n"
        )
        .into_bytes(),
    ];
    build_pdf(&objs)
}

/// Builds a tiny PDF whose `/ToUnicode` CMap maps byte codes `0x01..=0x05` to
/// BMP private-use code points `U+E001..=U+E005`, so `pdf-extract` itself
/// decodes 12 PUA occurrences (5 distinct) without needing any external tool.
fn pua_tounicode_pdf() -> Vec<u8> {
    let cmap = "\
/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CMapName /PuaTest def
/CMapType 2 def
1 begincodespacerange
<00> <FF>
endcodespacerange
5 beginbfchar
<01> <E001>
<02> <E002>
<03> <E003>
<04> <E004>
<05> <E005>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end
";
    // 12 PUA chars across 5 distinct code points (<01>..<05>), plus ASCII title.
    let stream = "BT /F1 12 Tf 72 720 Td (Lin 2015 Study ) Tj <010203040501020304050102> Tj ET";
    let objs = [
        b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n".to_vec(),
        b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n".to_vec(),
        b"3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >> endobj\n".to_vec(),
        format!(
            "4 0 obj << /Length {} >> stream\n{stream}\nendstream endobj\n",
            stream.len()
        )
        .into_bytes(),
        b"5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /ToUnicode 6 0 R >> endobj\n"
            .to_vec(),
        format!(
            "6 0 obj << /Length {} >> stream\n{cmap}endstream endobj\n",
            cmap.len()
        )
        .into_bytes(),
    ];
    build_pdf(&objs)
}

fn serve(responses: Vec<Vec<u8>>) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        for reply in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            stream.write_all(&reply).unwrap();
        }
    });
    (format!("http://{addr}"), handle)
}

fn http_response(status: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", body.len());
    for h in headers {
        out.push_str(h);
        out.push_str("\r\n");
    }
    out.push_str("Connection: close\r\n\r\n");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("papers-rf697-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn install_fake_pdftotext(bin_dir: &Path, script: &str) {
    std::fs::create_dir_all(bin_dir).unwrap();
    let path = bin_dir.join("pdftotext");
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn run_papers(dir: &Path, path_env: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_papers"))
        .args(args)
        .current_dir(dir)
        .env("PATH", path_env)
        .output()
        .expect("run papers")
}

#[test]
fn papers_read_local_file_with_origin_key_and_record() {
    let root = temp_dir("local-file");
    let bin_dir = root.join("bin");
    install_fake_pdftotext(
        &bin_dir,
        r#"if [ "$1" = "-v" ]; then echo "pdftotext fake"; exit 0; fi
if [ "$1" = "-layout" ]; then echo "LAYOUT: Liu 2026 Attachment"; else echo "Liu 2026 Attachment"; fi"#,
    );
    let docling_stub = root.join("docling.sh");
    std::fs::write(
        &docling_stub,
        r#"[ "$3" = "--version" ] && { echo '{"docling": "9.9.9"}'; exit 0; }
printf '# Liu 2026 Attachment\n\nDocling body.\n' > "$4"
echo '{"docling": "9.9.9"}'
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("research.toml"),
        format!(
            "[papers]\nregistry = \"refs.jsonl\"\ndocling = [\"/bin/sh\", \"{}\"]\n",
            docling_stub.display()
        ),
    )
    .unwrap();
    // Registry entry with NO doi/arxiv/url (e.g. a chat-attached PDF).
    let entry = r#"{"schema":"rf.reference/1","key":"631","type":"paper","title":"Liu 2026 Attachment","authors":["Liu"],"year":2026,"venue":null,"ids":{"doi":null,"arxiv":null,"dblp":null,"openalex":null,"url":null},"version":null,"accessed":null,"depth":null,"texts":[],"duplicate_of":null,"source":null,"verified":null}"#;
    std::fs::write(root.join("refs.jsonl"), format!("{entry}\n")).unwrap();

    let local_pdf = root.join("incoming/liu2026.pdf");
    std::fs::create_dir_all(local_pdf.parent().unwrap()).unwrap();
    let pdf_bytes = tiny_pdf(
        "Helvetica",
        "BT /F1 12 Tf 72 720 Td (Liu 2026 Attachment) Tj ET",
    );
    std::fs::write(&local_pdf, &pdf_bytes).unwrap();
    let expected_pdf_sha = sha256(&pdf_bytes);
    let origin_url = "https://example.org/papers/liu2026.pdf";

    // 1. Plain extraction via --file --origin --key --record.
    let out = run_papers(
        &root,
        &bin_dir,
        &[
            "read",
            "--file",
            local_pdf.to_str().unwrap(),
            "--origin",
            origin_url,
            "--key",
            "631",
            "--record",
        ],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    // Clean PDF: no OCR or PUA warnings.
    assert!(
        !stdout.contains("warning:"),
        "unexpected warning:\n{stdout}"
    );

    let saved_pdf = root.join("sources/text/631.pdf");
    let saved_txt = root.join("sources/text/631.txt");
    let saved_json = root.join("sources/text/631.json");
    assert_eq!(std::fs::read(&saved_pdf).unwrap(), pdf_bytes);
    let txt_bytes = std::fs::read(&saved_txt).unwrap();
    let expected_txt_sha = sha256(&txt_bytes);
    assert!(String::from_utf8_lossy(&txt_bytes).contains("Liu 2026 Attachment"));

    let manifest: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(manifest["path"], "sources/text/631.txt");
    assert_eq!(manifest["sha256"], expected_txt_sha);
    assert_eq!(manifest["origin"], origin_url);
    assert_eq!(manifest["pdf_sha256"], expected_pdf_sha);
    assert_eq!(manifest["extraction"], "plain");
    assert!(manifest["retrieved"].as_str().is_some());

    let sidecar: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&saved_json).unwrap()).unwrap();
    assert_eq!(sidecar, manifest);

    let reg: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(root.join("refs.jsonl"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(reg["texts"].as_array().unwrap().len(), 1);
    assert_eq!(reg["texts"][0], manifest);

    // 2. `--pdf` alias with `--extraction layout` updates the text in place.
    let out_layout = run_papers(
        &root,
        &bin_dir,
        &[
            "read",
            "--pdf",
            local_pdf.to_str().unwrap(),
            "--origin",
            origin_url,
            "--key",
            "631",
            "--extraction",
            "layout",
            "--record",
        ],
    );
    assert!(
        out_layout.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&out_layout.stdout),
        String::from_utf8_lossy(&out_layout.stderr)
    );
    let reg_layout: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(root.join("refs.jsonl"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(reg_layout["texts"][0]["extraction"], "layout");
    assert_eq!(reg_layout["texts"][0]["pdf_sha256"], expected_pdf_sha);
    assert_eq!(reg_layout["texts"][0]["origin"], origin_url);
    assert!(
        std::fs::read_to_string(&saved_txt)
            .unwrap()
            .contains("LAYOUT: Liu 2026 Attachment")
    );

    // 3. `--extraction docling` with `--file` adds the second text.
    let out_docling = run_papers(
        &root,
        &bin_dir,
        &[
            "read",
            "--file",
            local_pdf.to_str().unwrap(),
            "--origin",
            origin_url,
            "--key",
            "631",
            "--extraction",
            "docling",
            "--record",
        ],
    );
    assert!(
        out_docling.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&out_docling.stdout),
        String::from_utf8_lossy(&out_docling.stderr)
    );
    let reg_docling: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(root.join("refs.jsonl"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(reg_docling["texts"].as_array().unwrap().len(), 2);
    assert_eq!(reg_docling["texts"][1]["extraction"], "docling");
    assert_eq!(reg_docling["texts"][1]["pdf_sha256"], expected_pdf_sha);
    assert_eq!(reg_docling["texts"][1]["origin"], origin_url);

    // 4. Standalone `--file` without `--key` extracts into `--out` with sha256-suffixed stem.
    let out_standalone = run_papers(
        &root,
        &bin_dir,
        &[
            "read",
            "--file",
            local_pdf.to_str().unwrap(),
            "--out",
            "standalone",
        ],
    );
    let st_stdout = String::from_utf8_lossy(&out_standalone.stdout);
    assert!(
        out_standalone.status.success(),
        "stdout={st_stdout}\nstderr={}",
        String::from_utf8_lossy(&out_standalone.stderr)
    );
    let st_manifest: serde_json::Value =
        serde_json::from_str(st_stdout.lines().last().unwrap()).unwrap();
    assert_eq!(st_manifest["pdf_sha256"], expected_pdf_sha);
    assert!(st_manifest["origin"].is_null());
    assert!(
        st_manifest["path"]
            .as_str()
            .unwrap()
            .starts_with("standalone/liu2026_")
    );

    // 5. Validation errors: non-PDF file, missing file, empty --origin, --record without --key.
    let not_pdf = root.join("not.pdf");
    std::fs::write(&not_pdf, b"<html>not a pdf</html>").unwrap();
    let err_not_pdf = run_papers(
        &root,
        &bin_dir,
        &["read", "--file", not_pdf.to_str().unwrap()],
    );
    assert!(!err_not_pdf.status.success());
    assert!(
        String::from_utf8_lossy(&err_not_pdf.stderr).contains("not a PDF"),
        "{}",
        String::from_utf8_lossy(&err_not_pdf.stderr)
    );

    let err_missing = run_papers(&root, &bin_dir, &["read", "--file", "does-not-exist.pdf"]);
    assert!(!err_missing.status.success());

    let err_empty_origin = run_papers(
        &root,
        &bin_dir,
        &[
            "read",
            "--file",
            local_pdf.to_str().unwrap(),
            "--origin",
            "   ",
        ],
    );
    assert!(!err_empty_origin.status.success());

    let err_no_key = run_papers(
        &root,
        &bin_dir,
        &["read", "--file", local_pdf.to_str().unwrap(), "--record"],
    );
    assert!(!err_no_key.status.success());

    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn papers_read_warns_on_glyphless_and_invisible_text_ocr_layers_every_route() {
    let root = temp_dir("ocr-warn");
    let bin_dir = root.join("bin");
    install_fake_pdftotext(
        &bin_dir,
        r#"if [ "$1" = "-v" ]; then echo "pdftotext fake"; exit 0; fi
echo "CADAL Scan OCR Text""#,
    );
    let docling_stub = root.join("docling.sh");
    std::fs::write(
        &docling_stub,
        r#"[ "$3" = "--version" ] && { echo '{"docling": "9.9.9"}'; exit 0; }
printf '# CADAL Scan OCR Text\n\nNoisy OCR.\n' > "$4"
echo '{"docling": "9.9.9"}'
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("research.toml"),
        format!(
            "[papers]\nregistry = \"refs.jsonl\"\ndocling = [\"/bin/sh\", \"{}\"]\n",
            docling_stub.display()
        ),
    )
    .unwrap();

    let glyphless_pdf = tiny_pdf(
        "GlyphLessFont",
        "BT /F1 12 Tf 72 720 Td (CADAL Scan OCR Text) Tj ET",
    );
    let invisible_pdf = tiny_pdf(
        "Helvetica",
        "BT /F1 12 Tf 3 Tr 72 720 Td (CADAL Scan OCR Text) Tj ET",
    );

    // 1. Downloaded GlyphLessFont PDF via HTTP (plain mode).
    let (base, server) = serve(vec![http_response(
        "200 OK",
        &["Content-Type: application/pdf"],
        &glyphless_pdf,
    )]);
    let url = format!("{base}/02073240.cn.pdf");
    let entry = format!(
        r#"{{"schema":"rf.reference/1","key":"cadal","type":"paper","title":"CADAL Scan OCR Text","authors":["Anon"],"year":1920,"venue":null,"ids":{{"doi":null,"arxiv":null,"dblp":null,"openalex":null,"url":"{url}"}},"version":null,"accessed":null,"depth":null,"texts":[],"duplicate_of":null,"source":null,"verified":null}}"#
    );
    std::fs::write(root.join("refs.jsonl"), format!("{entry}\n")).unwrap();

    let out_plain = run_papers(&root, &bin_dir, &["read", "--key", "cadal", "--record"]);
    server.join().unwrap();
    let stdout = String::from_utf8_lossy(&out_plain.stdout);
    assert!(
        out_plain.status.success(),
        "stdout={stdout}\nstderr={}",
        String::from_utf8_lossy(&out_plain.stderr)
    );
    assert!(
        stdout.contains("warning:")
            && stdout.contains("GlyphLessFont")
            && stdout.contains("OCR of unknown quality"),
        "expected GlyphLessFont OCR warning in plain mode:\n{stdout}"
    );

    // 2. Same PDF in layout mode (re-extracted from saved PDF without network).
    let out_layout = run_papers(
        &root,
        &bin_dir,
        &[
            "read",
            "--key",
            "cadal",
            "--extraction",
            "layout",
            "--record",
        ],
    );
    let stdout_layout = String::from_utf8_lossy(&out_layout.stdout);
    assert!(
        out_layout.status.success(),
        "stdout={stdout_layout}\nstderr={}",
        String::from_utf8_lossy(&out_layout.stderr)
    );
    assert!(
        stdout_layout.contains("warning:") && stdout_layout.contains("OCR of unknown quality"),
        "expected OCR warning in layout mode:\n{stdout_layout}"
    );

    // 3. Same PDF in docling mode.
    let out_docling = run_papers(
        &root,
        &bin_dir,
        &[
            "read",
            "--key",
            "cadal",
            "--extraction",
            "docling",
            "--record",
        ],
    );
    let stdout_docling = String::from_utf8_lossy(&out_docling.stdout);
    assert!(
        out_docling.status.success(),
        "stdout={stdout_docling}\nstderr={}",
        String::from_utf8_lossy(&out_docling.stderr)
    );
    assert!(
        stdout_docling.contains("warning:") && stdout_docling.contains("OCR of unknown quality"),
        "expected OCR warning in docling mode:\n{stdout_docling}"
    );

    // 4. Invisible-text (3 Tr) PDF without GlyphLessFont via --file.
    let inv_path = root.join("invisible.pdf");
    std::fs::write(&inv_path, &invisible_pdf).unwrap();
    let out_inv = run_papers(
        &root,
        &bin_dir,
        &["read", "--file", inv_path.to_str().unwrap()],
    );
    let stdout_inv = String::from_utf8_lossy(&out_inv.stdout);
    assert!(
        out_inv.status.success(),
        "stdout={stdout_inv}\nstderr={}",
        String::from_utf8_lossy(&out_inv.stderr)
    );
    assert!(
        stdout_inv.contains("warning:")
            && stdout_inv.contains("invisible-text")
            && stdout_inv.contains("OCR of unknown quality"),
        "expected invisible-text OCR warning:\n{stdout_inv}"
    );

    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn papers_read_warns_with_private_use_code_point_count_every_route() {
    let root = temp_dir("pua-warn");
    let bin_dir = root.join("bin");
    // Fake pdftotext prints 12 PUA chars across 5 distinct code points (U+E001..U+E005).
    install_fake_pdftotext(
        &bin_dir,
        r#"if [ "$1" = "-v" ]; then echo "pdftotext fake"; exit 0; fi
printf 'Lin 2015 Study \356\200\201\356\200\202\356\200\203\356\200\204\356\200\205\356\200\201\356\200\202\356\200\203\356\200\204\356\200\205\356\200\201\356\200\202\n'"#,
    );
    let docling_stub = root.join("docling.sh");
    std::fs::write(
        &docling_stub,
        r#"[ "$3" = "--version" ] && { echo '{"docling": "9.9.9"}'; exit 0; }
printf '# Lin 2015 Study\n\n\356\200\201\356\200\202\356\200\201\n' > "$4"
echo '{"docling": "9.9.9"}'
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("research.toml"),
        format!(
            "[papers]\nregistry = \"refs.jsonl\"\ndocling = [\"/bin/sh\", \"{}\"]\n",
            docling_stub.display()
        ),
    )
    .unwrap();
    let entry = r#"{"schema":"rf.reference/1","key":"lin2015","type":"paper","title":"Lin 2015 Study","authors":["Lin"],"year":2015,"venue":null,"ids":{"doi":null,"arxiv":null,"dblp":null,"openalex":null,"url":null},"version":null,"accessed":null,"depth":null,"texts":[],"duplicate_of":null,"source":null,"verified":null}"#;
    std::fs::write(root.join("refs.jsonl"), format!("{entry}\n")).unwrap();

    let pua_pdf = pua_tounicode_pdf();
    let pdf_path = root.join("lin2015.pdf");
    std::fs::write(&pdf_path, &pua_pdf).unwrap();

    // 1. Plain mode (decoded directly by pdf-extract via /ToUnicode CMap): 12 PUA, 5 distinct.
    let out_plain = run_papers(
        &root,
        &bin_dir,
        &[
            "read",
            "--file",
            pdf_path.to_str().unwrap(),
            "--key",
            "lin2015",
            "--record",
        ],
    );
    let stdout_plain = String::from_utf8_lossy(&out_plain.stdout);
    assert!(
        out_plain.status.success(),
        "stdout={stdout_plain}\nstderr={}",
        String::from_utf8_lossy(&out_plain.stderr)
    );
    assert!(
        stdout_plain.contains("warning:")
            && stdout_plain.contains("12 private-use code points")
            && stdout_plain.contains("5 distinct"),
        "expected PUA count warning in plain mode:\n{stdout_plain}"
    );

    // 2. Layout mode.
    let out_layout = run_papers(
        &root,
        &bin_dir,
        &[
            "read",
            "--file",
            pdf_path.to_str().unwrap(),
            "--key",
            "lin2015",
            "--extraction",
            "layout",
            "--record",
        ],
    );
    let stdout_layout = String::from_utf8_lossy(&out_layout.stdout);
    assert!(
        out_layout.status.success(),
        "stdout={stdout_layout}\nstderr={}",
        String::from_utf8_lossy(&out_layout.stderr)
    );
    assert!(
        stdout_layout.contains("warning:")
            && stdout_layout.contains("12 private-use code points")
            && stdout_layout.contains("5 distinct"),
        "expected PUA count warning in layout mode:\n{stdout_layout}"
    );

    // 3. Docling mode (3 PUA chars, 2 distinct).
    let out_docling = run_papers(
        &root,
        &bin_dir,
        &[
            "read",
            "--file",
            pdf_path.to_str().unwrap(),
            "--key",
            "lin2015",
            "--extraction",
            "docling",
            "--record",
        ],
    );
    let stdout_docling = String::from_utf8_lossy(&out_docling.stdout);
    assert!(
        out_docling.status.success(),
        "stdout={stdout_docling}\nstderr={}",
        String::from_utf8_lossy(&out_docling.stderr)
    );
    assert!(
        stdout_docling.contains("warning:")
            && stdout_docling.contains("3 private-use code points")
            && stdout_docling.contains("2 distinct"),
        "expected PUA count warning in docling mode:\n{stdout_docling}"
    );

    std::fs::remove_dir_all(&root).unwrap();
}
