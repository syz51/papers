//! End-to-end CLI tests verifying that `papers read` no-PDF messages point to
//! `papers registry attach` (and `papers read --file` for local PDFs) across:
//! - plain/layout `read` when no candidate yields a PDF
//! - `--extraction docling` `read` when no candidate yields a PDF
//! - rejected linked-PDF errors (`no PDF of ... found`)

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::thread;

const ATTACH_HINT: &str = "papers registry attach --key <KEY> --text <PATH> --origin <URL>";
const LOCAL_PDF_HINT: &str = "papers read --file <PATH> --key <KEY> --origin <URL> --record";

fn http_response(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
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

fn tiny_pdf(text: &str) -> Vec<u8> {
    let stream = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
    let objs = [
        b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n".to_vec(),
        b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n".to_vec(),
        b"3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >> endobj\n".to_vec(),
        format!(
            "4 0 obj << /Length {} >> stream\n{stream}\nendstream endobj\n",
            stream.len()
        )
        .into_bytes(),
        b"5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n".to_vec(),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offs = Vec::new();
    for obj in &objs {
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

fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("papers-no-pdf-hint-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_papers(dir: &PathBuf, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_papers"))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run papers")
}

#[test]
fn read_plain_no_candidate_pdf_points_to_registry_attach() {
    let dir = temp_dir("plain");
    let html = b"<html><body><p>Abstract only, no PDF linked.</p></body></html>";
    let (base, server) = serve(vec![http_response("200 OK", "text/html", html)]);
    let url = format!("{base}/article");

    let out = run_papers(&dir, &["read", &url, "--no-browser"]);
    server.join().unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("no candidate yielded a PDF; open the landing page in a browser"),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains(ATTACH_HINT),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains(LOCAL_PDF_HINT),
        "stdout={stdout}\nstderr={stderr}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn read_docling_no_candidate_pdf_points_to_registry_attach() {
    let dir = temp_dir("docling");
    let stub = dir.join("docling.sh");
    std::fs::write(
        &stub,
        "[ \"$3\" = \"--version\" ] && { echo '{\"docling\": \"9.9.9\"}'; exit 0; }\nexit 1\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("research.toml"),
        format!(
            "[papers]\nregistry = \"refs.jsonl\"\ndocling = [\"sh\", {:?}]\n",
            stub.display().to_string()
        ),
    )
    .unwrap();
    std::fs::write(dir.join("refs.jsonl"), "").unwrap();

    let html = b"<html><body><p>Abstract only, no PDF linked.</p></body></html>";
    let (base, server) = serve(vec![http_response("200 OK", "text/html", html)]);
    let url = format!("{base}/article");

    let out = run_papers(
        &dir,
        &["read", &url, "--extraction", "docling", "--no-browser"],
    );
    server.join().unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("no candidate yielded a PDF; open the landing page in a browser"),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains(ATTACH_HINT),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stdout.contains(LOCAL_PDF_HINT),
        "stdout={stdout}\nstderr={stderr}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn read_rejected_linked_pdf_points_to_registry_attach() {
    let dir = temp_dir("rejected");
    let html = b"<html><body><a href=\"/resources/help.pdf\">Help</a></body></html>";
    let wrong_pdf = tiny_pdf("Unrelated Export Format Guide");
    let (base, server) = serve(vec![
        http_response("200 OK", "text/html", html),
        http_response("200 OK", "application/pdf", &wrong_pdf),
    ]);
    let entry = format!(
        r#"{{"schema":"rf.reference/1","key":"1","type":"paper","title":"Synthetic Target Paper","authors":["Ann Lee"],"year":2026,"venue":null,"ids":{{"doi":null,"arxiv":null,"dblp":null,"openalex":null,"url":"{base}/article"}},"version":null,"accessed":null,"depth":null,"texts":[],"duplicate_of":null,"source":null,"verified":null}}"#
    );
    std::fs::write(
        dir.join("research.toml"),
        "[papers]\nregistry = \"refs.jsonl\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("refs.jsonl"), format!("{entry}\n")).unwrap();

    let out = run_papers(&dir, &["read", "--key", "1", "--record", "--no-browser"]);
    server.join().unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stderr.contains("no PDF of"),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stderr.contains(ATTACH_HINT),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(
        stderr.contains(LOCAL_PDF_HINT),
        "stdout={stdout}\nstderr={stderr}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
