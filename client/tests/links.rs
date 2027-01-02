//! Invitation and link commands against a disposable loopback server.
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

const SECRET: &str = "inv_SECRET-0123456789";

/// Serves each scripted reply once, in order. `None` drops the connection
/// after reading the request, like a lost response. Records request heads and bodies.
fn serve(replies: Vec<Option<&'static str>>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    thread::spawn(move || {
        for reply in replies {
            let Ok((mut s, _)) = listener.accept() else {
                return;
            };
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = s.read(&mut buf).unwrap_or(0);
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw).into_owned();
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    if n == 0 { break } else { continue }
                };
                let want = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if body.len() >= want || n == 0 {
                    break;
                }
            }
            log.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&raw).into_owned());
            if let Some(json) = reply {
                let (code, json) = json.split_once(' ').unwrap();
                let _ = write!(
                    s,
                    "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
            }
        }
    });
    (url, seen)
}

struct Out {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn ting(url: &str, args: &[&str], stdin: &str) -> Out {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ting"))
        .args(args)
        .env_clear()
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("TING_URL", url)
        .env("TING_TOKEN", "user-token")
        .env("TING_NO_UPDATE_CHECK", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    Out {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

#[test]
fn invite_prints_only_the_secret_on_stdout() {
    let (url, seen) = serve(vec![Some(
        "200 {\"invite\":\"inv_abc\",\"expires_ms\":4102444800000}",
    )]);
    let out = ting(&url, &["invite", "eng"], "");
    assert!(out.ok, "{}", out.stderr);
    assert_eq!(out.stdout, "inv_abc\n");
    assert!(out.stderr.contains("once"), "{}", out.stderr);
    let req = &seen.lock().unwrap()[0];
    assert!(req.starts_with("POST /v1/tings/eng/invitations "), "{req}");
    assert!(!req.to_lowercase().contains("x-ting-identity"), "{req}");
}

#[test]
fn invite_json_is_the_raw_response() {
    let body = "{\"invite\":\"inv_abc\",\"expires_ms\":4102444800000}";
    let (url, _) = serve(vec![Some(Box::leak(
        format!("200 {body}").into_boxed_str(),
    ))]);
    let out = ting(&url, &["--json", "invite", "eng"], "");
    assert!(out.ok, "{}", out.stderr);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(out.stdout.trim()).unwrap(),
        serde_json::from_str::<serde_json::Value>(body).unwrap()
    );
}

#[test]
fn link_reads_the_secret_from_stdin_and_sends_it_only_in_the_body() {
    let (url, seen) = serve(vec![Some(
        "200 {\"id\":\"t-12345\",\"slug\":\"acme\",\"link\":{\"id\":\"lnk-1\"}}",
    )]);
    let out = ting(
        &url,
        &[
            "link",
            "https://ting.example.org",
            "--invite",
            "-",
            "--as",
            "acme",
        ],
        &format!("{SECRET}\n"),
    );
    assert!(out.ok, "{}", out.stderr);
    assert!(
        out.stdout.contains("Linked acme (t-12345)"),
        "{}",
        out.stdout
    );
    assert!(!out.stdout.contains(SECRET) && !out.stderr.contains(SECRET));
    let req = &seen.lock().unwrap()[0];
    let (head, body) = req.split_once("\r\n\r\n").unwrap();
    assert!(head.starts_with("POST /v1/links "), "{head}");
    assert!(!head.contains(SECRET));
    let v: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(v["url"], "https://ting.example.org");
    assert_eq!(v["invite"], SECRET);
    assert_eq!(v["slug"], "acme");
}

#[test]
fn link_failures_never_print_the_invitation() {
    // Server echoes the secret: the client scrubs it.
    let (url, _) = serve(vec![Some(
        "400 {\"error\":\"bad invitation inv_SECRET-0123456789\",\"kind\":\"invalid\"}",
    )]);
    let out = ting(&url, &["link", "https://x.org", "--invite", SECRET], "");
    assert!(!out.ok);
    assert!(!out.stderr.contains(SECRET), "{}", out.stderr);
    // Bad URL is refused locally without contacting the server or echoing input.
    let out = ting(
        "http://127.0.0.1:9",
        &["link", "https://u:pw@x.org", "--invite", SECRET],
        "",
    );
    assert!(!out.ok);
    assert!(
        !out.stderr.contains("pw@") && !out.stderr.contains(SECRET),
        "{}",
        out.stderr
    );
}

#[test]
fn ambiguous_mutations_are_not_retried() {
    for args in [
        vec!["link", "https://x.org", "--invite", SECRET],
        vec!["invite", "eng"],
        vec!["revoke-link", "lnk-1"],
        vec!["unlink", "acme"],
    ] {
        let (url, seen) = serve(vec![None, Some("200 {}"), Some("200 {}")]);
        let out = ting(&url, &args, "");
        assert!(!out.ok, "{args:?}");
        assert!(!out.stderr.contains(SECRET), "{}", out.stderr);
        assert!(
            out.stderr.to_lowercase().contains("unknown") || out.stderr.contains("Check"),
            "{}",
            out.stderr
        );
        assert_eq!(seen.lock().unwrap().len(), 1, "{args:?} was retried");
    }
}

#[test]
fn links_revoke_and_unlink_use_the_documented_routes() {
    let (url, seen) = serve(vec![
        Some(
            "200 {\"items\":[{\"id\":\"lnk-1\",\"peer\":\"abc=\",\"revoked_ms\":null},{\"id\":\"lnk-2\",\"peer\":\"def=\",\"revoked_ms\":9}]}",
        ),
        Some("200 {\"id\":\"lnk-1\",\"revoked_ms\":10}"),
        Some("200 {\"id\":\"t-12345\"}"),
    ]);
    let out = ting(&url, &["links", "--in", "eng"], "");
    assert!(out.ok, "{}", out.stderr);
    assert_eq!(out.stdout, "lnk-1  active  abc=\nlnk-2  revoked  def=\n");
    let out = ting(&url, &["revoke-link", "lnk-1"], "");
    assert!(
        out.ok && out.stdout.contains("Revoked lnk-1"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    let out = ting(&url, &["unlink", "acme"], "");
    assert!(
        out.ok && out.stdout.contains("Unlinked t-12345"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    let seen = seen.lock().unwrap();
    for (n, line) in [
        "GET /v1/tings/eng/links ",
        "DELETE /v1/links/lnk-1 ",
        "DELETE /v1/tings/acme/link ",
    ]
    .iter()
    .enumerate()
    {
        assert!(seen[n].starts_with(line), "{}", seen[n]);
    }
}
