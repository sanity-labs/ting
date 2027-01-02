//! `tingd peer-stdio`: the narrow, login-account side of SSH federation.
//!
//! This is only a framing bridge. It reads length-prefixed signed peer
//! requests from stdin and POSTs each, unchanged, to one loopback
//! `/v1/peer` URL. It has no registry, keys, environment or flags beyond the
//! socket address, and it never interprets or verifies the signed bytes: the
//! origin daemon and the home daemon do that exactly as they do over HTTPS.
//!
//! Stalls are bounded by one deadline per request, armed at the first byte of
//! the request frame and released after the reply is flushed. An expired
//! deadline ends the process (a blocked std read or write cannot be cancelled),
//! which closes the channel. Reap idle sessions after the home pool would
//! normally have closed them, even if the SSH connection is half-open.
use super::{GREETING, RECEIPT_LIMIT, REPLY_LIMIT, REQUEST_LIMIT};
use anyhow::{Result, anyhow, bail};
use std::{
    io::{self, Read, Write},
    net::SocketAddr,
    sync::mpsc,
    time::{Duration, Instant},
};

/// Home's largest request budget is 30 s and the origin's job limit is 35 s.
const DEADLINE: Duration = Duration::from_secs(40);
const IDLE: Duration = Duration::from_secs(360);
const CONNECT: Duration = Duration::from_secs(2);
const PATH: &str = "/v1/peer";

fn fail() -> anyhow::Error {
    anyhow!("peer stream failed")
}

/// Entry point for `tingd peer-stdio --connect ADDR`.
pub(crate) fn run(connect: SocketAddr) -> Result<()> {
    serve(
        connect,
        io::stdin().lock(),
        io::stdout().lock(),
        DEADLINE,
        || std::process::exit(1),
    )
}

fn check(connect: SocketAddr) -> Result<()> {
    if !connect.ip().is_loopback() || connect.port() == 0 {
        bail!("peer address must be a loopback socket address");
    }
    Ok(())
}

fn serve<R, W, F>(
    connect: SocketAddr,
    mut input: R,
    mut output: W,
    limit: Duration,
    expire: F,
) -> Result<()>
where
    R: Read,
    W: Write,
    F: Fn() + Send + 'static,
{
    // Nothing is written, not even the greeting, for an unacceptable address.
    check(connect)?;
    let url = format!("http://{connect}{PATH}");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .connect_timeout(CONNECT)
        // A fresh loopback connection per RPC: no stale-socket replay.
        .pool_max_idle_per_host(0)
        .build()
        .map_err(|_| fail())?;
    // Current-thread only: all blocking stdio stays on this thread, so there
    // is no runtime stdin task to hang shutdown and no worker-thread pool.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| fail())?;
    let dog = Watchdog::start(expire);

    dog.arm(Instant::now() + limit);
    output.write_all(GREETING).map_err(|_| fail())?;
    output.flush().map_err(|_| fail())?;

    loop {
        dog.arm(Instant::now() + IDLE);
        let mut head = [0u8; 4];
        match first_byte(&mut input).map_err(|_| fail())? {
            None => return Ok(()), // Clean EOF between requests.
            Some(b) => head[0] = b,
        }
        let deadline = Instant::now() + limit;
        dog.arm(deadline);
        input.read_exact(&mut head[1..]).map_err(|_| fail())?;
        let n = u32::from_be_bytes(head) as usize;
        if !(1..=REQUEST_LIMIT).contains(&n) {
            bail!("peer stream failed");
        }
        let mut request = vec![0u8; n];
        input.read_exact(&mut request).map_err(|_| fail())?;
        runtime.block_on(forward(&client, &url, request, deadline, &mut output))?;
        output.flush().map_err(|_| fail())?;
    }
}

fn first_byte<R: Read>(input: &mut R) -> io::Result<Option<u8>> {
    let mut b = [0u8; 1];
    loop {
        match input.read(&mut b) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(b[0])),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

async fn forward<W: Write>(
    client: &reqwest::Client,
    url: &str,
    request: Vec<u8>,
    deadline: Instant,
    output: &mut W,
) -> Result<()> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(fail());
    }
    let mut response = client
        .post(url)
        .timeout(left)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .body(request)
        .send()
        .await
        .map_err(|_| fail())?;
    // Unsigned failures and redirects are never results; close the channel.
    if response.status() != reqwest::StatusCode::OK {
        return Err(fail());
    }
    let length = response.content_length().ok_or_else(fail)?;
    let mut receipts = response.headers().get_all(super::large::HEADER).iter();
    let receipt: Vec<u8> = match (receipts.next(), receipts.next()) {
        (None, _) => Vec::new(),
        (Some(value), None) => {
            let bytes = value.as_bytes();
            // Only visible ASCII (and space) in a bounded, non-empty header.
            if bytes.is_empty()
                || bytes.len() > RECEIPT_LIMIT
                || !bytes.iter().all(|b| (0x20..=0x7e).contains(b))
            {
                return Err(fail());
            }
            bytes.to_vec()
        }
        _ => return Err(fail()),
    };
    let ceiling = if receipt.is_empty() {
        REPLY_LIMIT as u64
    } else {
        super::large::MAX as u64
    };
    if !(1..=ceiling).contains(&length) {
        return Err(fail());
    }
    let mut prefix = [0u8; 8];
    prefix[..4].copy_from_slice(&(receipt.len() as u32).to_be_bytes());
    prefix[4..].copy_from_slice(&(length as u32).to_be_bytes());
    output.write_all(&prefix).map_err(|_| fail())?;
    output.write_all(&receipt).map_err(|_| fail())?;
    output.flush().map_err(|_| fail())?;
    let mut seen = 0u64;
    while let Some(chunk) = response.chunk().await.map_err(|_| fail())? {
        seen += chunk.len() as u64;
        if seen > length {
            return Err(fail());
        }
        output.write_all(&chunk).map_err(|_| fail())?;
    }
    if seen != length {
        return Err(fail());
    }
    Ok(())
}

/// A thread that fires `expire` when an armed deadline passes. Dropping the
/// handle disconnects the channel and ends the thread.
struct Watchdog(mpsc::Sender<Instant>);

impl Watchdog {
    fn start<F: Fn() + Send + 'static>(expire: F) -> Self {
        let (tx, rx) = mpsc::channel::<Instant>();
        std::thread::spawn(move || {
            let Ok(mut at) = rx.recv() else { return };
            loop {
                match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                    Ok(next) => at = next,
                    Err(mpsc::RecvTimeoutError::Timeout) => return expire(),
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        });
        Self(tx)
    }

    fn arm(&self, at: Instant) {
        let _ = self.0.send(at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Cursor},
        net::TcpListener,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        thread::JoinHandle,
    };

    type Seen = Arc<Mutex<Vec<(String, Vec<(String, String)>, Vec<u8>)>>>;

    /// One-shot-per-connection HTTP fake. Replies are raw bytes per request.
    struct Fake {
        addr: SocketAddr,
        seen: Seen,
        connections: Arc<AtomicUsize>,
        handle: Option<JoinHandle<()>>,
    }

    fn fake(replies: Vec<Vec<u8>>) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Seen = Default::default();
        let connections = Arc::new(AtomicUsize::new(0));
        let (s, c) = (seen.clone(), connections.clone());
        let handle = std::thread::spawn(move || {
            for reply in replies {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                c.fetch_add(1, Ordering::SeqCst);
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    return; // Test finished without sending an HTTP request.
                }
                let mut headers = Vec::new();
                let mut size = 0usize;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    let h = h.trim_end();
                    if h.is_empty() {
                        break;
                    }
                    let (k, v) = h.split_once(':').unwrap();
                    let (k, v) = (k.to_ascii_lowercase(), v.trim().to_string());
                    if k == "content-length" {
                        size = v.parse().unwrap();
                    }
                    headers.push((k, v));
                }
                let mut body = vec![0; size];
                reader.read_exact(&mut body).unwrap();
                s.lock()
                    .unwrap()
                    .push((line.trim_end().into(), headers, body));
                let _ = stream.write_all(&reply);
            }
        });
        Fake {
            addr,
            seen,
            connections,
            handle: Some(handle),
        }
    }

    impl Fake {
        fn finish(mut self) -> Seen {
            // Unblock an accept loop that did not receive all its requests.
            if self.connections.load(Ordering::SeqCst) == 0 {
                let _ = std::net::TcpStream::connect(self.addr);
            }
            self.handle.take().unwrap().join().unwrap();
            self.seen.clone()
        }
    }

    fn http(status: &str, headers: &[(&str, String)], body: &[u8]) -> Vec<u8> {
        let mut out = format!("HTTP/1.1 {status}\r\nConnection: close\r\n").into_bytes();
        for (k, v) in headers {
            out.extend(format!("{k}: {v}\r\n").into_bytes());
        }
        out.extend(b"\r\n");
        out.extend(body);
        out
    }

    fn ok(body: &[u8]) -> Vec<u8> {
        http(
            "200 OK",
            &[("Content-Length", body.len().to_string())],
            body,
        )
    }

    fn frame(body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u32).to_be_bytes().to_vec();
        out.extend(body);
        out
    }

    fn drive(addr: SocketAddr, input: Vec<u8>) -> (Result<()>, Vec<u8>) {
        let mut out = Vec::new();
        let r = serve(
            addr,
            Cursor::new(input),
            &mut out,
            Duration::from_secs(5),
            || {},
        );
        (r, out)
    }

    fn greeting() -> Vec<u8> {
        GREETING.to_vec()
    }

    #[test]
    fn bridges_frames_on_one_session_and_posts_exact_bytes() {
        let big = vec![7u8; 300_000];
        let f = fake(vec![ok(b"first"), ok(&[9; 10])]);
        let mut input = frame(b"one\n\r\n");
        input.extend(frame(&big));
        let (r, out) = drive(f.addr, input);
        assert!(r.is_ok(), "{r:?}");
        let mut want = greeting();
        want.extend([0, 0, 0, 0, 0, 0, 0, 5]);
        want.extend(b"first");
        want.extend([0, 0, 0, 0, 0, 0, 0, 10]);
        want.extend([9; 10]);
        assert_eq!(out, want);
        let seen = f.finish();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].0, "POST /v1/peer HTTP/1.1");
        assert_eq!(seen[0].2, b"one\n\r\n");
        assert_eq!(seen[1].2, big);
        for (_, headers, _) in seen.iter() {
            let names: Vec<&str> = headers.iter().map(|h| h.0.as_str()).collect();
            for n in &names {
                assert!(
                    ["host", "content-type", "content-length", "accept"].contains(n),
                    "unexpected header {n}"
                );
            }
            assert!(headers.contains(&("content-type".into(), "application/octet-stream".into())));
        }
    }

    #[test]
    fn bounds_the_scan_receipt_and_streams_the_large_body() {
        let receipt = "r".repeat(RECEIPT_LIMIT);
        let body = vec![3u8; 1 << 20];
        let f = fake(vec![http(
            "200 OK",
            &[
                ("Content-Length", body.len().to_string()),
                (super::super::large::HEADER, receipt.clone()),
            ],
            &body,
        )]);
        let (r, out) = drive(f.addr, frame(b"x"));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(&out[..8], GREETING);
        assert_eq!(&out[8..12], &(RECEIPT_LIMIT as u32).to_be_bytes());
        assert_eq!(&out[12..16], &(body.len() as u32).to_be_bytes());
        assert_eq!(&out[16..16 + RECEIPT_LIMIT], receipt.as_bytes());
        assert_eq!(&out[16 + RECEIPT_LIMIT..], &body[..]);
        f.finish();
    }

    #[test]
    fn rejects_bad_replies_without_forwarding_any_reply_bytes() {
        let header = super::super::large::HEADER;
        let cases: Vec<Vec<u8>> = vec![
            http(
                "302 Found",
                &[
                    ("Location", "http://127.0.0.1:1/x".into()),
                    ("Content-Length", "1".into()),
                ],
                b"x",
            ),
            http(
                "500 Internal Server Error",
                &[("Content-Length", "1".into())],
                b"x",
            ),
            http("401 Unauthorized", &[("Content-Length", "1".into())], b"x"),
            ok(b""),
            // Unknown length.
            http(
                "200 OK",
                &[("Transfer-Encoding", "chunked".into())],
                b"1\r\nx\r\n0\r\n\r\n",
            ),
            // Empty, oversize, non-ASCII and repeated receipts.
            http(
                "200 OK",
                &[("Content-Length", "1".into()), (header, String::new())],
                b"x",
            ),
            http(
                "200 OK",
                &[
                    ("Content-Length", "1".into()),
                    (header, "r".repeat(RECEIPT_LIMIT + 1)),
                ],
                b"x",
            ),
            http(
                "200 OK",
                &[
                    ("Content-Length", "1".into()),
                    (header, "a".into()),
                    (header, "b".into()),
                ],
                b"x",
            ),
            // Truncated body.
            b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 10\r\n\r\nabc".to_vec(),
        ];
        for reply in cases {
            let f = fake(vec![reply.clone()]);
            let (r, out) = drive(f.addr, frame(b"x"));
            assert!(r.is_err(), "{}", String::from_utf8_lossy(&reply));
            // Only the greeting, plus at most a header/partial body of a
            // truncated reply that the receiver will treat as a closed channel.
            assert!(out.starts_with(GREETING));
            if !reply.windows(3).any(|w| w == b"abc") {
                assert_eq!(out, greeting(), "{}", String::from_utf8_lossy(&reply));
            }
            f.finish();
        }
    }

    #[test]
    fn a_redirect_is_never_followed() {
        let target = fake(vec![ok(b"secret")]);
        let hop = fake(vec![http(
            "307 Temporary Redirect",
            &[
                ("Location", format!("http://{}/v1/peer", target.addr)),
                ("Content-Length", "0".into()),
            ],
            b"",
        )]);
        let (r, out) = drive(hop.addr, frame(b"x"));
        assert!(r.is_err());
        assert_eq!(out, greeting());
        assert_eq!(target.connections.load(Ordering::SeqCst), 0);
        hop.finish();
        // Unblock the target's accept without counting it as a redirect.
        target.finish();
    }

    #[test]
    fn rejects_bad_lengths_and_short_streams_before_any_request() {
        let mut cases: Vec<Vec<u8>> = vec![
            0u32.to_be_bytes().to_vec(),
            ((REQUEST_LIMIT + 1) as u32).to_be_bytes().to_vec(),
            u32::MAX.to_be_bytes().to_vec(),
            vec![0, 0],                           // Partial header.
            [&[0, 0, 0, 5][..], b"abc"].concat(), // Partial body.
        ];
        cases.push(b"GET / HTTP/1.1\r\n\r\n".to_vec()); // Not a frame.
        for input in cases {
            let f = fake(vec![ok(b"must not be asked")]);
            let (r, out) = drive(f.addr, input);
            assert!(r.is_err());
            assert_eq!(out, greeting());
            assert_eq!(f.connections.load(Ordering::SeqCst), 0);
            f.finish();
        }
    }

    #[test]
    fn maximum_request_is_accepted_and_clean_eof_is_ok() {
        let body = vec![1u8; REQUEST_LIMIT];
        let f = fake(vec![ok(b"k")]);
        let (r, out) = drive(f.addr, frame(&body));
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(out.len(), 8 + 8 + 1);
        assert_eq!(f.finish().lock().unwrap()[0].2.len(), REQUEST_LIMIT);
        let (r, out) = drive("127.0.0.1:1".parse().unwrap(), Vec::new());
        assert!(r.is_ok());
        assert_eq!(out, greeting());
    }

    #[test]
    fn non_loopback_and_invalid_addresses_fail_before_any_output() {
        for a in [
            "192.0.2.1:7744",
            "0.0.0.0:7744",
            "10.0.0.1:7744",
            "[::]:7744",
            "[2001:db8::1]:7744",
            "[::ffff:127.0.0.1]:7744",
            "127.0.0.1:0",
        ] {
            let (r, out) = drive(a.parse().unwrap(), frame(b"x"));
            let e = r.unwrap_err().to_string();
            assert!(out.is_empty(), "{a}");
            assert!(!e.contains(a), "{e}");
        }
        assert!(check("127.0.0.2:7744".parse().unwrap()).is_ok());
        assert!(check("[::1]:7744".parse().unwrap()).is_ok());
    }

    #[test]
    fn an_unreachable_origin_is_a_generic_closed_channel() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        drop(l);
        let (r, out) = drive(addr, frame(b"secret-looking-request"));
        let e = format!("{:?}", r.unwrap_err());
        assert_eq!(out, greeting());
        assert_eq!(e, "peer stream failed"); // No address, URL or request bytes.
    }

    #[test]
    fn a_stalled_origin_hits_the_request_deadline() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let hold = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            std::thread::sleep(Duration::from_secs(2));
            drop(s);
        });
        let mut out = Vec::new();
        let start = Instant::now();
        let r = serve(
            addr,
            Cursor::new(frame(b"x")),
            &mut out,
            Duration::from_millis(300),
            || {},
        );
        assert!(r.is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(out, greeting());
        hold.join().unwrap();
    }

    #[test]
    fn the_watchdog_fires_only_for_an_expired_armed_deadline() {
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let dog = Watchdog::start(move || {
            h.fetch_add(1, Ordering::SeqCst);
        });
        dog.arm(Instant::now() + Duration::from_millis(50));
        dog.arm(Instant::now() + IDLE);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        dog.arm(Instant::now() + Duration::from_millis(50));
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_stalled_input_frame_is_cut_off_by_the_watchdog() {
        // A reader that delivers a partial header, then blocks.
        struct Stall(u8);
        impl Read for Stall {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    self.0 = 1;
                    buf[0] = 0;
                    return Ok(1);
                }
                std::thread::sleep(Duration::from_millis(600));
                Err(io::ErrorKind::TimedOut.into())
            }
        }
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let mut out = Vec::new();
        let r = serve(
            "127.0.0.1:1".parse().unwrap(),
            Stall(0),
            &mut out,
            Duration::from_millis(100),
            move || {
                h.fetch_add(1, Ordering::SeqCst);
            },
        );
        assert!(r.is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(out, greeting());
    }
}
