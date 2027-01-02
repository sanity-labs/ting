//! Exceptional single-copy scan receipt. The signed header commits to the
//! exact length and SHA-256 of the HTTP body, to both installations, the
//! deadline and the entire signed request. There is no followable location,
//! reusable download token or cross-request stage. Ordinary frames never grow.
use super::*;
use axum::body::{Body, Bytes};
use std::{
    fs::File,
    io::{self, BufWriter, Seek, Write},
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::{OwnedSemaphorePermit, mpsc},
};

pub(super) const HEADER: &str = "x-ting-scan-receipt";
const TAG: u8 = 4; // Domain-separated from bootstrap, pinned requests and ordinary replies.
pub(super) const MANIFEST: usize = 1024;
const BLOCK: usize = 128 << 10;
// Headroom for an 8 MiB body even at six JSON bytes/byte, 8192 reasons
// (including 32 filters, path and explanation each), and the target envelope.
pub(super) const MAX: usize = 256 << 20;
// Prevent a signed peer using a small JSON byte to allocate a Value node
// millions of times. Strings (body, paths, reasons) do not consume this budget.
const STRUCTURE: usize = 1 << 20;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    bytes: usize,
    digest: [u8; 32],
}

#[derive(Default)]
struct Meter {
    bytes: usize,
    symbols: usize,
    string: bool,
    escape: bool,
    digest: Sha256,
}
impl Meter {
    fn add(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() > MAX - self.bytes {
            return Err(io::Error::other("Large scan byte limit"));
        }
        self.bytes += bytes.len();
        for &b in bytes {
            if self.string {
                if self.escape {
                    self.escape = false;
                } else if b == b'\\' {
                    self.escape = true;
                } else if b == b'"' {
                    self.string = false;
                }
            } else if b == b'"' {
                self.string = true;
            } else if matches!(b, b',' | b':' | b'[' | b']' | b'{' | b'}') {
                self.symbols += 1;
            }
        }
        if self.symbols > STRUCTURE {
            return Err(io::Error::other("Large scan JSON structure limit"));
        }
        self.digest.update(bytes);
        Ok(())
    }
    fn finish(self) -> Manifest {
        Manifest {
            bytes: self.bytes,
            digest: self.digest.finalize().into(),
        }
    }
}
struct Sink(File, Meter);
impl Write for Sink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.1.add(data)?;
        self.0.write_all(data)?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

pub(super) struct Export {
    file: File,
    receipt: String,
    bytes: usize,
    until: i64,
    slot: OwnedSemaphorePermit,
}
pub(super) fn stage(
    key: &Ed25519KeyPair,
    req: &frame::Frame<'_>,
    binding: &frame::Id,
    page: &Value,
    slot: OwnedSemaphorePermit,
) -> Result<Outgoing> {
    if !page["copies"].as_array().is_some_and(|c| c.len() == 1) {
        return Err(oversized());
    }
    let sink = Sink(
        tempfile::tempfile().map_err(|_| unavailable())?,
        Meter::default(),
    );
    let mut out = BufWriter::with_capacity(BLOCK, sink);
    serde_json::to_writer(&mut out, page).map_err(|_| oversized())?;
    let Sink(mut file, meter) = out.into_inner().map_err(|_| oversized())?;
    file.rewind().map_err(|_| unavailable())?;
    let manifest = meter.finish();
    frame::fresh(req.until, now())?;
    let receipt = frame::sign(
        key,
        TAG,
        &req.sender,
        req.until,
        binding,
        &manifest,
        MANIFEST,
    )?;
    Ok(Outgoing::Copy(Export {
        file,
        receipt: STANDARD.encode(receipt),
        bytes: manifest.bytes,
        until: req.until,
        slot,
    }))
}
impl Export {
    pub(super) fn response(self) -> Result<axum::response::Response> {
        let Self {
            file,
            receipt,
            bytes,
            until,
            slot,
        } = self;
        frame::fresh(until, now())?;
        let remaining = Duration::from_millis(until.saturating_sub(now()).max(0) as u64);
        let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(1);
        // A stalled or disconnected reader cannot retain an anonymous file or
        // its slot indefinitely. At most two such producers and one queued
        // block each. No registry, ledger or actor worker is held here.
        tokio::spawn(async move {
            let _slot = slot;
            let _ = tokio::time::timeout(remaining, async move {
                let mut file = tokio::fs::File::from_std(file);
                loop {
                    let mut buf = vec![0; BLOCK];
                    match file.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.truncate(n);
                            if tx.send(Ok(buf.into())).await.is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e)).await;
                            break;
                        }
                    }
                }
            })
            .await;
        });
        axum::response::Response::builder()
            .header(HEADER, receipt)
            .header("content-length", bytes)
            .header("content-type", "application/octet-stream")
            .body(Body::from_stream(
                tokio_stream::wrappers::ReceiverStream::new(rx),
            ))
            .map_err(|_| unavailable())
    }
}

pub(super) struct Expected {
    pub home: frame::Id,
    pub pin: frame::Id,
    pub until: i64,
    pub binding: frame::Id,
}
impl Expected {
    fn manifest(&self, header: &str) -> Result<Manifest> {
        if header.len() > RECEIPT_LIMIT {
            return Err(lost());
        }
        let raw = STANDARD.decode(header).map_err(|_| lost())?;
        let f = frame::verify(&raw, MANIFEST).map_err(|_| lost())?;
        if f.tag != TAG
            || f.sender != self.pin
            || f.recipient != self.home
            || f.until != self.until
            || f.binding != self.binding
        {
            return Err(lost());
        }
        let m: Manifest = serde_json::from_slice(f.payload).map_err(|_| lost())?;
        if m.bytes == 0 || m.bytes > MAX {
            return Err(lost());
        }
        Ok(m)
    }
}
pub(super) async fn download(mut response: reqwest::Response, expected: Expected) -> Result<File> {
    let manifest = expected.manifest(
        response
            .headers()
            .get(HEADER)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(lost)?,
    )?;
    if response
        .content_length()
        .is_some_and(|n| n != manifest.bytes as u64)
    {
        return Err(lost());
    }
    stage_download(manifest, expected.until, async || {
        response.chunk().await.map_err(|_| lost())
    })
    .await
}

/// Only consume the signed number of bytes, leaving the next exchange on the
/// same SSH stream untouched. Never allocate a buffer sized by the delegate.
pub(super) async fn download_ssh(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    header: &str,
    len: usize,
    expected: Expected,
) -> Result<File> {
    let manifest = expected.manifest(header)?;
    if len != manifest.bytes {
        return Err(lost());
    }
    let mut body = reader.take(len as u64);
    stage_download(manifest, expected.until, async || {
        if body.limit() == 0 {
            return Ok(None);
        }
        let mut block = vec![0; BLOCK.min(body.limit() as usize)];
        body.read_exact(&mut block).await.map_err(|_| lost())?;
        Ok(Some(Bytes::from(block)))
    })
    .await
}

async fn stage_download(
    manifest: Manifest,
    until: i64,
    mut next: impl AsyncFnMut() -> Result<Option<Bytes>>,
) -> Result<File> {
    let file = tokio::task::spawn_blocking(tempfile::tempfile)
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())?;
    let mut file = tokio::fs::File::from_std(file);
    let mut meter = Meter::default();
    // Coalesce small chunks before disk I/O; never reserve the peer's size.
    let mut buf = tokio::io::BufWriter::with_capacity(BLOCK, &mut file);
    while let Some(chunk) = next().await? {
        if chunk.len() > manifest.bytes - meter.bytes {
            return Err(lost());
        }
        meter.add(&chunk).map_err(|_| lost())?;
        buf.write_all(&chunk).await.map_err(|_| unavailable())?;
    }
    let actual = meter.finish();
    if (actual.bytes, actual.digest) != (manifest.bytes, manifest.digest) {
        return Err(lost());
    }
    frame::fresh(until, now()).map_err(|_| lost())?;
    buf.flush().await.map_err(|_| unavailable())?;
    drop(buf);
    file.rewind().await.map_err(|_| unavailable())?;
    Ok(file.into_std().await)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn manifest_is_not_transferable_and_equal_length_damage_is_rejected() {
        let key = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let ex = || Expected {
            home: [8; 32],
            pin: frame::pubid(&key),
            until: 0,
            binding: [42; 32],
        };
        let until = now() + 5000;
        let expected = || Expected { until, ..ex() };
        let m = Manifest {
            bytes: 2,
            digest: Sha256::digest(b"ok").into(),
        };
        let sign = |m: &Manifest| {
            STANDARD.encode(
                frame::sign(&key, TAG, &ex().home, until, &ex().binding, m, MANIFEST).unwrap(),
            )
        };
        let receipt = sign(&m);
        assert!(
            Expected {
                binding: [43; 32],
                ..expected()
            }
            .manifest(&receipt)
            .is_err()
        );
        assert!(
            Expected {
                home: [9; 32],
                ..expected()
            }
            .manifest(&receipt)
            .is_err()
        );
        assert!(
            Expected {
                pin: [9; 32],
                ..expected()
            }
            .manifest(&receipt)
            .is_err()
        );
        assert!(
            expected()
                .manifest(&sign(&Manifest {
                    bytes: MAX + 1,
                    ..m
                }))
                .is_err()
        );
        let mut stream = &b"oknext"[..];
        let mut saved = download_ssh(&mut stream, &receipt, 2, expected())
            .await
            .unwrap();
        let mut content = String::new();
        std::io::Read::read_to_string(&mut saved, &mut content).unwrap();
        assert_eq!(content, "ok");
        assert_eq!(stream, b"next");
        for (bytes, len) in [("no", 2), ("o", 2), ("ok", 3)] {
            assert!(
                download_ssh(&mut bytes.as_bytes(), &receipt, len, expected())
                    .await
                    .is_err()
            );
        }
        let response = axum::http::Response::builder()
            .header(HEADER, receipt)
            .body(b"no".to_vec())
            .unwrap()
            .into();
        assert_eq!(download(response, expected()).await.unwrap_err().0, 502);
    }
}
