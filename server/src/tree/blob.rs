//! Payloads are immutable. Only the space database publishes a reference.
use super::*;
use std::io::{Read, Write};
use tempfile::NamedTempFile;

#[derive(Clone, PartialEq)]
pub(super) struct FileData {
    pub size: u64,
    pub digest: String,
    pub binary: bool,
    // Absent for lazy SQLite reads and installed blobs.
    pub data: Option<Arc<[u8]>>,
}
pub(super) fn storage(e: std::io::Error) -> Error {
    eprintln!("File storage: {e}");
    Error(
        507,
        "storage",
        "File storage unavailable. Check disk space and permissions.".into(),
    )
}
fn durable_dir(dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        let parent = dir.parent().ok_or_else(unavailable)?;
        durable_dir(parent)?;
        fs::create_dir_all(dir).map_err(storage)?;
        sync_dir(parent)?;
    }
    Ok(())
}
fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(storage)?;
    Ok(())
}
impl FileData {
    pub fn row(r: &rusqlite::Row, offset: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            size: r.get(offset)?,
            digest: r.get(offset + 1)?,
            binary: r.get(offset + 2)?,
            data: None,
        })
    }
    pub fn new(bytes: &[u8]) -> Self {
        Self {
            size: bytes.len() as u64,
            digest: blake3::hash(bytes).to_hex().to_string(),
            binary: bytes.contains(&0) || std::str::from_utf8(bytes).is_err(),
            data: Some(bytes.into()),
        }
    }
    pub fn kind(&self) -> &'static str {
        if self.binary { "binary" } else { "text" }
    }
    pub fn blob(&self) -> bool {
        self.binary || self.size > FILE as u64
    }
    pub fn inline(&self) -> Option<&str> {
        if self.blob() {
            None
        } else {
            std::str::from_utf8(self.data.as_deref()?).ok()
        }
    }
    fn path(&self, dir: &Path) -> PathBuf {
        dir.join("blobs").join(&self.digest[..2]).join(&self.digest)
    }
    pub fn reader(&self, dir: &Path) -> Result<Box<dyn ReadSeek>> {
        if let Some(data) = &self.data {
            return Ok(Box::new(std::io::Cursor::new(data.clone())));
        }
        let f = fs::File::open(self.path(dir)).map_err(storage)?;
        if f.metadata().map_err(storage)?.len() != self.size {
            return Err(unavailable());
        }
        Ok(Box::new(f))
    }
    pub fn read(&self, dir: &Path) -> Result<Vec<u8>> {
        if let Some(bytes) = &self.data {
            return Ok(bytes.to_vec());
        }
        let mut buf = vec![0; self.size as usize];
        self.reader(dir)?.read_exact(&mut buf).map_err(storage)?;
        if blake3::hash(&buf).to_hex().as_str() != self.digest {
            return Err(unavailable());
        }
        Ok(buf)
    }
    pub fn install(&mut self, dir: &Path) -> Result<()> {
        if self.blob()
            && let Some(data) = self.data.take()
        {
            let mut spool = Spool::default();
            spool.append(dir, &data)?;
            *self = spool.finish(dir)?;
        }
        Ok(())
    }
    pub fn describe(&self, v: &mut Value) {
        v["size"] = json!(self.size);
        v["format"] = json!(self.kind());
        v["storage"] = json!(if self.blob() { "blob" } else { "inline" });
        v["blake3"] = json!(self.digest);
    }
}
pub(super) trait ReadSeek: Read + std::io::Seek + Send {}
impl<T: Read + std::io::Seek + Send> ReadSeek for T {}

// Validate across arbitrary HTTP frame and resume boundaries.
#[derive(Default)]
struct Classification {
    binary: bool,
    tail: Vec<u8>,
}
impl Classification {
    fn push(&mut self, mut bytes: &[u8]) {
        if self.binary || bytes.contains(&0) {
            self.binary = true;
            return;
        }
        while !self.tail.is_empty() && !bytes.is_empty() {
            self.tail.push(bytes[0]);
            bytes = &bytes[1..];
            match std::str::from_utf8(&self.tail) {
                Ok(_) => self.tail.clear(),
                Err(e) if e.error_len().is_some() => {
                    self.binary = true;
                    return;
                }
                _ => {}
            }
        }
        if let Err(e) = std::str::from_utf8(bytes) {
            self.binary = e.error_len().is_some();
            if !self.binary {
                self.tail.extend_from_slice(&bytes[e.valid_up_to()..]);
            }
        }
    }
}
#[derive(Default)]
pub(super) struct Spool {
    pub len: u64,
    hash: blake3::Hasher,
    class: Classification,
    buf: Vec<u8>,
    temp: Option<NamedTempFile>,
}
impl Spool {
    pub fn append(&mut self, dir: &Path, bytes: &[u8]) -> Result<()> {
        let next = self
            .len
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| invalid("File size overflow"))?;
        if next > FILE as u64 && self.temp.is_none() {
            self.spill(dir)?;
        }
        if let Some(t) = &mut self.temp {
            if self.len == 0 || self.len >> 22 != next >> 22 {
                reserve(dir, bytes.len())?;
            }
            t.write_all(bytes).map_err(storage)?;
        } else {
            self.buf.extend_from_slice(bytes);
        }
        self.class.push(bytes);
        self.hash.update(bytes);
        self.len = next;
        Ok(())
    }
    fn spill(&mut self, dir: &Path) -> Result<()> {
        let stage = dir.join("stage");
        durable_dir(&stage)?;
        reserve(dir, self.buf.len())?;
        let mut t = NamedTempFile::new_in(stage).map_err(storage)?;
        t.write_all(&self.buf).map_err(storage)?;
        self.buf.clear();
        self.temp = Some(t);
        Ok(())
    }
    pub fn finish(mut self, dir: &Path) -> Result<FileData> {
        let mut f = FileData {
            size: self.len,
            digest: self.hash.finalize().to_hex().to_string(),
            binary: self.class.binary || !self.class.tail.is_empty(),
            data: None,
        };
        if !f.blob() {
            f.data = Some(self.buf.into());
            return Ok(f);
        }
        if self.temp.is_none() {
            self.spill(dir)?;
        }
        let tmp = self.temp.ok_or_else(unavailable)?;
        tmp.as_file().sync_all().map_err(storage)?;
        let dest = f.path(dir);
        let parent = dest.parent().ok_or_else(unavailable)?;
        durable_dir(parent)?;
        match tmp.persist_noclobber(&dest) {
            Ok(_) => {}
            Err(e)
                if e.error.kind() == std::io::ErrorKind::AlreadyExists
                    && fs::metadata(&dest).map_err(storage)?.len() == f.size => {}
            Err(e) => return Err(storage(e.error)),
        }
        sync_dir(parent)?;
        Ok(f)
    }
}
fn reserve(dir: &Path, n: usize) -> Result<()> {
    if fs2::available_space(dir).map_err(storage)? < 64 * 1024 * 1024 + n as u64 {
        return Err(Error(
            507,
            "storage",
            "Insufficient space. Leave 64 MiB free for the database.".into(),
        ));
    }
    Ok(())
}
