# Security policy

## Reporting a vulnerability

Report vulnerabilities privately through GitHub:
[open a security advisory](https://github.com/syz51/papers/security/advisories/new).
Please do not open a public issue, pull request or discussion for them.

Include what an attacker can do, the affected command or input, the version or commit
(`papers --version`), and minimal steps to reproduce. Leave out private documents or
secrets; synthetic examples are enough.

This is a one-maintainer project. Expect an acknowledgement within a week, and a fix or a
plan once the report is confirmed. You will be credited in the advisory unless you ask not
to be.

## Supported versions

Only the latest release, and `main`, get fixes while the project is pre-1.0.

## Scope

`papers` queries academic APIs (arXiv, Crossref, OpenAlex, Semantic Scholar, DBLP, CiNii
Research), downloads open-access PDFs and landing pages, optionally invokes external tools
(`pdftotext`, Docling, headless Chromium, `agy`), and reads and writes local project files.
Issues involving credential or API-key leakage (headers on cross-host or HTTPS-to-HTTP
redirects, logs, cache files, or error messages), symlink or path traversal outside the
project root (`registry attach`, `cite --out`), integrity-hash bypasses (`sha256`,
`pdf_sha256`), command-argument injection into external tools, or unbounded memory/CPU
blowups on crafted inputs are in scope.
