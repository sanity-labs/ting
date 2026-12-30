//! Synthetic Bashkit file reads. See bashkit-reads.md for build and run instructions.
use bashkit::{
    Bash, DirEntry, ExecutionLimits, FileSystem, FileSystemExt, FileType, Metadata, Result,
    ShellFeatures,
};
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const LINE: &[u8] = b"123456789abcdef\n";
struct Log(usize);

impl FileSystemExt for Log {}
#[async_trait::async_trait]
impl FileSystem for Log {
    async fn read_file(&self, path: &Path) -> Result<Vec<u8>> {
        if path != Path::new("/log") {
            return Err(io::Error::from(io::ErrorKind::NotFound).into());
        }
        eprintln!("read_file({}) -> {} bytes", path.display(), self.0);
        let mut data = LINE.repeat(self.0 / LINE.len());
        data[..6].copy_from_slice(b"needle");
        Ok(data)
    }
    async fn stat(&self, p: &Path) -> Result<Metadata> {
        match p.to_str() {
            Some("/") => Ok(Metadata {
                file_type: FileType::Directory,
                ..Default::default()
            }),
            Some("/log") => Ok(Metadata {
                size: self.0 as u64,
                ..Default::default()
            }),
            _ => Err(io::Error::from(io::ErrorKind::NotFound).into()),
        }
    }
    async fn exists(&self, p: &Path) -> Result<bool> {
        Ok(self.stat(p).await.is_ok())
    }
    async fn read_dir(&self, p: &Path) -> Result<Vec<DirEntry>> {
        assert_eq!(p, Path::new("/"));
        Ok(vec![DirEntry {
            name: "log".into(),
            metadata: self.stat(Path::new("/log")).await?,
        }])
    }
    async fn write_file(&self, _: &Path, _: &[u8]) -> Result<()> {
        unreachable!()
    }
    async fn append_file(&self, _: &Path, _: &[u8]) -> Result<()> {
        unreachable!()
    }
    async fn mkdir(&self, _: &Path, _: bool) -> Result<()> {
        unreachable!()
    }
    async fn remove(&self, _: &Path, _: bool) -> Result<()> {
        unreachable!()
    }
    async fn rename(&self, _: &Path, _: &Path) -> Result<()> {
        unreachable!()
    }
    async fn copy(&self, _: &Path, _: &Path) -> Result<()> {
        unreachable!()
    }
    async fn symlink(&self, _: &Path, _: &Path) -> Result<()> {
        unreachable!()
    }
    async fn read_link(&self, _: &Path) -> Result<PathBuf> {
        unreachable!()
    }
    async fn chmod(&self, _: &Path, _: u32) -> Result<()> {
        unreachable!()
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mib = match args.next().as_deref() {
        Some("1") => 1,
        Some("16") => 16,
        _ => panic!("expected 1 or 16 MiB"),
    };
    let (script, expected) = match args.next().as_deref() {
        Some("base") => ("echo ok", "ok\n"),
        Some("head") => ("head -n 1 /log", "needle789abcdef\n"),
        Some("tail") => ("tail -n 1 /log", "123456789abcdef\n"),
        Some("byte") => ("tail -c 1 /log", "\n"),
        Some("quiet") => ("rg -q needle /log", ""),
        Some("number") => ("rg -n needle /log", "1:needle789abcdef\n"),
        Some("count") => ("rg -c needle /log", "1\n"),
        _ => panic!("expected base, head, tail, byte, quiet, number or count"),
    };
    let limits = ExecutionLimits::new()
        .timeout(Duration::from_secs(5))
        .max_aggregate_input_bytes(32 << 20)
        .max_live_intermediate_bytes(32 << 20)
        .max_stdout_bytes(1 << 20)
        .max_stderr_bytes(128 << 10);
    let mut bash = Bash::builder()
        .fs(Arc::new(Log(mib << 20)))
        .cwd("/")
        .limits(limits)
        .rootfs(false)
        .follow_symlinks(false)
        .shell_features(ShellFeatures::none().file_redirects(true))
        .build();
    let r = bash.exec(script).await?;
    assert_eq!(r.exit_code, 0, "{}", r.stderr);
    assert!(r.stderr.is_empty(), "{}", r.stderr);
    assert_eq!(r.stdout.to_string(), expected);
    eprintln!("{mib} MiB {script} -> {} output bytes", r.stdout.len());
    Ok(())
}
