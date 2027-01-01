//! Enrolment against a stand-in HTTP server on localhost.

use std::io::{Read, Write};
use std::net::TcpListener;

use mock_provider::enrol::enrol;
use mock_provider::keys::MockKeys;

/// Reads one whole request: the headers, then `Content-Length` bytes of body.
fn read_request(s: &mut std::net::TcpStream) -> String {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = s.read(&mut buf).unwrap();
        data.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&data).to_string();
        if let Some(i) = text.find("\r\n\r\n") {
            let len = text[..i]
                .to_lowercase()
                .lines()
                .find_map(|l| {
                    l.strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap_or(0))
                })
                .unwrap_or(0usize);
            if data.len() >= i + 4 + len {
                return text;
            }
        }
        assert!(n > 0, "connection closed early");
    }
}

#[test]
fn enrolment_signs_with_the_mocks_own_keys_and_returns_the_iam() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let t = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let req = read_request(&mut s);
        let body = r#"{"actor_id":"iam-k2p9x","joined":[]}"#;
        write!(
            s,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        req
    });
    let dir = tempfile::tempdir().unwrap();
    let keys = MockKeys::load_or_create(&dir.path().join("mock.key")).unwrap();
    let iam = enrol(&format!("http://{addr}"), "tok-abc", "mock:m", "m", &keys).unwrap();
    assert_eq!(iam, "iam-k2p9x");
    let req = t.join().unwrap();
    let lower = req.to_lowercase();
    assert!(req.starts_with("POST /v1/iam "), "{req}");
    assert!(lower.contains("authorization: bearer tok-abc"));
    assert!(lower.contains("x-ting-identity: mock:m"));
    // The IAM is enrolled with the mock's keys: its login proof will match.
    assert!(lower.contains(&format!("x-ting-keys: {}", keys.public().to_lowercase())));
    assert!(lower.contains("signature-input:") && lower.contains("content-digest:"));
}

#[test]
fn a_refusal_is_an_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut buf = vec![0u8; 16384];
        let _ = s.read(&mut buf).unwrap();
        let body = r#"{"error":"unauthorized"}"#;
        let _ = write!(
            s,
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    });
    let dir = tempfile::tempdir().unwrap();
    let keys = MockKeys::load_or_create(&dir.path().join("k")).unwrap();
    assert!(enrol(&format!("http://{addr}"), "t", "mock:m", "m", &keys).is_err());
}
