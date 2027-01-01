use super::*;
use bashkit::{
    DirEntry, FileSystem, FileSystemExt, FileType, Metadata, ReadCharge, ReadHandle,
    Result as FsResult,
};
use std::io;

#[derive(Clone)]
pub(super) struct Fs(pub Arc<Mutex<Tree>>);

struct TextReader {
    // Retains the snapshot pin and the request's shared read allowance.
    fs: Fs,
    path: String,
    size: u64,
    reader: Box<dyn blob::ReadSeek>,
}

#[async_trait::async_trait]
impl ReadHandle for TextReader {
    fn size(&self) -> u64 {
        self.size
    }
    fn is_text(&self) -> bool {
        true
    }
    async fn read_at(&mut self, offset: u64, dst: &mut [u8]) -> FsResult<usize> {
        if offset >= self.size || dst.is_empty() {
            return Ok(0);
        }
        // Reserve before releasing the tree lock. A short final block may
        // answer the command, so only fail if it asks for another byte.
        let wanted = (self.size - offset).min(dst.len() as u64);
        let n = self
            .fs
            .run(|t| t.reserve_read(&self.path, wanted, ReadMode::Segmented))?;
        let result = self
            .reader
            .seek(io::SeekFrom::Start(offset))
            .and_then(|_| self.reader.read_exact(&mut dst[..n]))
            .map_err(blob::storage);
        self.fs.storage(result)?;
        Ok(n)
    }
}

fn path(p: &Path) -> Result<String> {
    clean(
        bashkit::normalize_path(p)
            .to_str()
            .ok_or_else(|| invalid("Non UTF-8 path"))?,
    )
}
fn meta(path: &str, n: Node) -> Metadata {
    // The tree stores content, not Unix permissions. Moving a text file
    // into or out of the command directory changes its executable bit.
    let command = parent(path) == shell::COMMAND_DIR && n.file.as_ref().is_some_and(|f| !f.binary);
    Metadata {
        file_type: if n.dir() {
            FileType::Directory
        } else {
            FileType::File
        },
        size: n.file.as_ref().map_or(0, |f| f.size),
        modified: UNIX_EPOCH + Duration::from_millis(n.updated as u64),
        created: UNIX_EPOCH + Duration::from_millis(n.created as u64),
        mode: if n.dir() || command { 0o755 } else { 0o644 },
        ..Default::default()
    }
}
impl Fs {
    // Disk I/O runs outside the lock. Pass failures through the same path
    // as database errors so a caught error cannot publish partial work.
    fn storage<T>(&self, result: Result<T>) -> FsResult<T> {
        result.or_else(|err| self.run(|_| Err(err)))
    }
    fn input(&self, p: &Path, mode: ReadMode) -> FsResult<(String, FileData, PathBuf)> {
        self.run(|t| {
            let p = path(p)?;
            let n = t.node(&p)?;
            let size = t.text_size(&n, &p)?;
            if let ReadMode::Whole = mode {
                t.reserve_read(&p, size, mode)?;
            }
            Ok((p, t.file(&n)?, t.blob_dir()))
        })
    }
    fn run<T>(&self, f: impl FnOnce(&mut Tree) -> Result<T>) -> FsResult<T> {
        let mut tree = self
            .0
            .lock()
            .map_err(|_| io::Error::other("Execution stopped"))?;
        f(&mut tree).map_err(|e| {
            if e.0 >= 500 {
                tree.failed = Some(e.2.clone());
            }
            io::Error::new(
                if e.0 == 404 {
                    io::ErrorKind::NotFound
                } else {
                    io::ErrorKind::Other
                },
                e.2,
            )
            .into()
        })
    }
    fn list(&self, p: &Path, max: usize, charge: ReadCharge<'_>) -> FsResult<Vec<DirEntry>> {
        let list = self.run(|t| {
            let paths = t.children(&path(p)?)?;
            if paths.len() > max {
                return t.fail("Directory entry limit exceeded");
            }
            paths
                .into_iter()
                .map(|p| {
                    Ok(DirEntry {
                        name: name(&p).into(),
                        metadata: meta(&p, t.node(&p)?),
                    })
                })
                .collect::<Result<Vec<_>>>()
        })?;
        if let Some(f) = charge {
            f(list.iter().map(|e| e.name.len() + 128).sum())?
        }
        Ok(list)
    }
}
impl FileSystemExt for Fs {}
#[async_trait::async_trait]
impl FileSystem for Fs {
    async fn open_read(&self, p: &Path) -> FsResult<Option<Box<dyn ReadHandle>>> {
        let (path, file, dir) = self.input(p, ReadMode::Segmented)?;
        let reader = self.storage(file.reader(&dir))?;
        Ok(Some(Box::new(TextReader {
            fs: self.clone(),
            path,
            size: file.size,
            reader,
        })))
    }
    async fn read_file(&self, p: &Path) -> FsResult<Vec<u8>> {
        self.read_file_bounded(p, None).await
    }
    async fn read_file_bounded(&self, p: &Path, charge: ReadCharge<'_>) -> FsResult<Vec<u8>> {
        let (_, file, dir) = self.input(p, ReadMode::Whole)?;
        if let Some(f) = charge {
            f(file.size as usize)?
        }
        self.storage(file.read(&dir))
    }
    async fn stat(&self, p: &Path) -> FsResult<Metadata> {
        self.run(|t| {
            let p = path(p)?;
            Ok(meta(&p, t.node(&p)?))
        })
    }
    async fn exists(&self, p: &Path) -> FsResult<bool> {
        self.run(|t| {
            let p = path(p)?;
            // Force Bashkit's documented direct write fallback for sed -i.
            // The overlay already provides atomic replacement.
            if name(&p).starts_with(".bashkit-sed-") && p.ends_with(".tmp") {
                return Err(invalid("Reserved temporary name"));
            }
            Ok(t.get(&p)?.is_some())
        })
    }
    async fn read_dir(&self, p: &Path) -> FsResult<Vec<DirEntry>> {
        self.list(p, ITEMS, None)
    }
    async fn read_dir_limited(&self, p: &Path, max: usize) -> FsResult<Vec<DirEntry>> {
        self.list(p, max, None)
    }
    async fn read_dir_bounded(&self, p: &Path, charge: ReadCharge<'_>) -> FsResult<Vec<DirEntry>> {
        self.list(p, ITEMS, charge)
    }
    async fn write_file(&self, p: &Path, data: &[u8]) -> FsResult<()> {
        self.run(|t| t.put(&path(p)?, data))
    }
    async fn append_file(&self, p: &Path, data: &[u8]) -> FsResult<()> {
        self.run(|t| {
            let p = path(p)?;
            t.writable(&p)?;
            let mut bytes = if let Some(n) = t.get(&p)? {
                let size = t.text_size(&n, &p)?;
                t.check_staging(&p, size.saturating_add(data.len() as u64))?;
                t.read_file(&n, &p)?
            } else {
                vec![]
            };
            bytes.extend(data);
            t.put(&p, &bytes)
        })
    }
    async fn mkdir(&self, p: &Path, recursive: bool) -> FsResult<()> {
        self.run(|t| t.mkdir(&path(p)?, recursive))
    }
    async fn remove(&self, p: &Path, recursive: bool) -> FsResult<()> {
        self.run(|t| {
            let p = path(p)?;
            if p == "/" {
                return Err(invalid("Cannot remove root"));
            }
            t.writable(&p)?;
            let mut nodes = vec![];
            t.walk(&p, &mut nodes)?;
            if nodes.len() > 1 && !recursive {
                return Err(invalid("Directory not empty"));
            }
            for (path, _) in nodes {
                t.stage(&path, None)?
            }
            Ok(())
        })
    }
    async fn rename(&self, from: &Path, to: &Path) -> FsResult<()> {
        self.run(|t| {
            let (src, dst) = (path(from)?, path(to)?);
            if src == dst {
                return Ok(());
            }
            t.writable(&src)?;
            t.writable(&dst)?;
            if below(&dst, &src) || below(&src, &dst) {
                return Err(invalid("Overlapping move"));
            }
            let n = t.node(&src)?;
            if !t.node(parent(&dst))?.dir() {
                return Err(invalid("Parent is not a directory"));
            }
            if let Some(d) = t.get(&dst)?
                && (d.dir() != n.dir() || (d.dir() && !t.children(&dst)?.is_empty()))
            {
                return Err(invalid("Incompatible destination"));
            }
            let mut nodes = vec![];
            t.walk(&src, &mut nodes)?;
            let moved = nodes
                .into_iter()
                .map(|(p, n)| {
                    let target = clean(&format!("{}{}", dst, &p[src.len()..]))?;
                    Ok((p, target, n))
                })
                .collect::<Result<Vec<_>>>()?;
            for (p, target, n) in moved {
                t.stage(&p, None)?;
                t.stage(&target, Some(n))?
            }
            Ok(())
        })
    }
    async fn copy(&self, src: &Path, dst: &Path) -> FsResult<()> {
        self.run(|t| t.copy(&path(src)?, &path(dst)?, false))
    }
    async fn chmod(&self, p: &Path, mode: u32) -> FsResult<()> {
        if self.stat(p).await?.mode == mode {
            Ok(())
        } else {
            Err(io::Error::other("Modes are fixed").into())
        }
    }
    async fn symlink(&self, _: &Path, _: &Path) -> FsResult<()> {
        Err(io::Error::other("Links unsupported").into())
    }
    async fn read_link(&self, _: &Path) -> FsResult<PathBuf> {
        Err(io::Error::new(io::ErrorKind::InvalidInput, "Not a link").into())
    }
}
