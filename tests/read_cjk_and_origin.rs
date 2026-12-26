//! End-to-end CLI tests for `papers read`: CJK-loss warning and fallback,
//! `--extraction layout --force` override, and preserving the given origin URL
//! across signed/expiring redirects.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::thread;

fn tiny_pdf(text: &str) -> Vec<u8> {
    let stream = format!("BT /F1 12 Tf 72 720 Td ({text}) Tj ET");
    let objs = [
        b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n".to_vec(),
        b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n".to_vec(),
        b"3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >> endobj\n".to_vec(),
        format!("4 0 obj << /Length {} >> stream\n{stream}\nendstream endobj\n", stream.len()).into_bytes(),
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

fn run_papers(dir: &Path, path_env: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_papers"))
        .args(args)
        .current_dir(dir)
        .env("PATH", path_env)
        .output()
        .expect("run papers")
}

fn install_fake_pdftotext(bin_dir: &Path, script: &str) {
    std::fs::create_dir_all(bin_dir).unwrap();
    let path = bin_dir.join("pdftotext");
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn papers_read_warns_on_cjk_loss_and_recovers_text_from_pdftotext() {
    let root = std::env::temp_dir().join(format!("papers-cli-cjk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let bin_dir = root.join("bin");
    // Fake pdftotext returns Ding & Zhao 2024's scale of CJK characters plus the title.
    install_fake_pdftotext(
        &bin_dir,
        r#"if [ "$1" = "-v" ]; then echo "pdftotext fake"; exit 0; fi
printf 'Chinese Classics Study\nLiji 禮記, Lunyu 論語\n'
i=0; while [ $i -lt 25 ]; do printf '禮記論語孟子中庸'; i=$((i+1)); done; printf '\n'"#,
    );
    let pdf = tiny_pdf("Chinese Classics Study, Liji (), Lunyu ()");
    let (base, server) = serve(vec![http_response(
        "200 OK",
        &["Content-Type: application/pdf"],
        &pdf,
    )]);
    std::fs::write(
        root.join("research.toml"),
        "[papers]\nregistry = \"refs.jsonl\"\n",
    )
    .unwrap();
    let url = format!("{base}/j58-7.pdf");
    let entry = format!(
        r#"{{"schema":"rf.reference/1","key":"ding2024","type":"paper","title":"Chinese Classics Study","authors":["Ding"],"year":2024,"venue":null,"ids":{{"doi":null,"arxiv":null,"dblp":null,"openalex":null,"url":"{url}"}},"version":null,"accessed":null,"depth":null,"texts":[],"duplicate_of":null,"source":null,"verified":null}}"#
    );
    std::fs::write(root.join("refs.jsonl"), format!("{entry}\n")).unwrap();

    let out = run_papers(&root, &bin_dir, &["read", "--key", "ding2024", "--record"]);
    server.join().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout={stdout}\nstderr={stderr}");
    assert!(
        stdout.contains("warning:") && stdout.contains("CJK"),
        "expected CJK warning in stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("--extraction layout"),
        "expected --extraction layout hint in stdout:\n{stdout}"
    );
    let saved = std::fs::read_to_string(root.join("sources/text/ding2024.txt")).unwrap();
    assert!(
        saved.contains("禮記") && saved.contains("論語"),
        "expected recovered CJK text in saved file:\n{saved}"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn papers_read_layout_force_and_signed_redirect_origin_end_to_end() {
    let root = std::env::temp_dir().join(format!("papers-cli-origin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let bin_dir = root.join("bin");
    install_fake_pdftotext(
        &bin_dir,
        r#"if [ "$1" = "-v" ]; then echo "pdftotext fake"; exit 0; fi
if [ "$1" = "-layout" ]; then echo "LAYOUT: Ikeda Study"; else echo "Ikeda Study"; fi"#,
    );
    let pdf = tiny_pdf("Ikeda Study");
    let signed_loc = "Location: /compat/data?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Expires=60&X-Amz-Signature=deadbeef";
    let (base, server) = serve(vec![
        http_response("302 Found", &[signed_loc], b""),
        http_response("200 OK", &["Content-Type: application/pdf"], &pdf),
        http_response("302 Found", &[signed_loc], b""),
        http_response("200 OK", &["Content-Type: application/pdf"], &pdf),
    ]);
    std::fs::write(
        root.join("research.toml"),
        "[papers]\nregistry = \"refs.jsonl\"\n",
    )
    .unwrap();
    let given_url = format!("{base}/record/1379/files/AHSUSK_HS_46_29.pdf");
    let entry = format!(
        r#"{{"schema":"rf.reference/1","key":"ikeda2013","type":"paper","title":"Ikeda Study","authors":["Ikeda"],"year":2013,"venue":null,"ids":{{"doi":null,"arxiv":null,"dblp":null,"openalex":null,"url":"{given_url}"}},"version":null,"accessed":null,"depth":null,"texts":[],"duplicate_of":null,"source":null,"verified":null}}"#
    );
    std::fs::write(root.join("refs.jsonl"), format!("{entry}\n")).unwrap();

    // 1. Plain read following a redirect to a signed URL records the given URL.
    let out1 = run_papers(&root, &bin_dir, &["read", "--key", "ikeda2013", "--record"]);
    assert!(
        out1.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out1.stdout),
        String::from_utf8_lossy(&out1.stderr)
    );
    let reg1: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(root.join("refs.jsonl"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(reg1["texts"][0]["extraction"], "plain");
    assert_eq!(reg1["texts"][0]["origin"], given_url);

    // 2. `--extraction layout --force` re-extracts in layout mode and updates the registry.
    let out2 = run_papers(
        &root,
        &bin_dir,
        &[
            "read",
            "--key",
            "ikeda2013",
            "--record",
            "--extraction",
            "layout",
            "--force",
        ],
    );
    server.join().unwrap();
    assert!(
        out2.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out2.stdout),
        String::from_utf8_lossy(&out2.stderr)
    );
    let reg2: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(root.join("refs.jsonl"))
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(reg2["texts"][0]["extraction"], "layout");
    assert_eq!(reg2["texts"][0]["origin"], given_url);
    let txt = std::fs::read_to_string(root.join("sources/text/ikeda2013.txt")).unwrap();
    assert!(txt.contains("LAYOUT: Ikeda Study"), "{txt}");
    std::fs::remove_dir_all(&root).unwrap();
}
