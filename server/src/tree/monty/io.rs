//! Resolve virtual paths through the same, revocable filesystem as the shell.
//! The only nonstandard module offered is the compiled-in Ting prelude.
use super::*;
use bashkit::{ExecutionBudgetLease, FileType, Result as FsResult};
use monty_types::{
    FileMode, MontyFileHandle, MontyPath, OsFunctionCall as Op, ScanArgs, dir_stat, file_stat,
    scan::{EntryInfo, ScanEntry, scan_reply},
};
use std::{collections::VecDeque, io};

pub(super) struct Read {
    available: usize,
    budget: Option<ExecutionBudget>,
    used: Mutex<(usize, Vec<ExecutionBudgetLease>)>,
}

impl Read {
    pub fn new(meter: &Meter, budget: Option<ExecutionBudget>) -> Self {
        Self {
            available: MEMORY.saturating_sub(meter.live),
            budget,
            used: Mutex::new((0, Vec::new())),
        }
    }
    fn charge(&self, n: usize) -> FsResult<()> {
        let mut used = self
            .used
            .lock()
            .map_err(|_| io::Error::other("Read interrupted"))?;
        if n > self.available - used.0 {
            return Err(io::Error::other("Monty read exceeds available memory").into());
        }
        used.0 += n;
        if let Some(b) = &self.budget {
            b.consume_input(n)?;
            used.1.push(b.lease_bytes(n)?);
        }
        Ok(())
    }
}

pub(super) async fn answer(
    op: Op,
    ctx: &BuiltinContext<'_>,
    meter: &mut Meter,
    read: &Read,
) -> ExtFunctionResult {
    if let Op::Import(args) = op {
        return if args.module == "ting" {
            ExtFunctionResult::ModuleFile(monty_types::ModuleFile {
                path: "/<ting>/ting.py".to_string(),
                source: format!(
                    "from _ting_bindings import {}\n{PRELUDE}",
                    BINDINGS.join(", ")
                ),
            })
        } else if args.module == "_ting_bindings" {
            Obj::module(
                args.module,
                monty_types::MontyUuid::from_random_bytes(OsRng.r#gen()),
                BINDINGS
                    .iter()
                    .map(|&name| (Obj::string(name), Obj::function(name, None))),
            )
            .into()
        } else {
            ExtFunctionResult::NotFound(args.module)
        };
    }
    match request(op, ctx, meter, read).await {
        Ok(value) => value.into(),
        Err(e) => {
            let original = e.to_string();
            let text = original.to_ascii_lowercase();
            let ty = if matches!(&e, bashkit::Error::Io(err) if err.kind() == io::ErrorKind::NotFound)
                || text.contains("not found")
                || text.contains("no such file")
            {
                ExcType::FileNotFoundError
            } else if text.contains("is a directory") {
                ExcType::IsADirectoryError
            } else if text.contains("not a directory") {
                ExcType::NotADirectoryError
            } else if text.contains("already exists") {
                ExcType::FileExistsError
            } else {
                ExcType::OSError
            };
            meter.run(|| MontyException::new(ty, Some(original.clone())).into())
        }
    }
}

async fn request(
    op: Op,
    ctx: &BuiltinContext<'_>,
    meter: &mut Meter,
    read: &Read,
) -> FsResult<Obj> {
    let fs = &ctx.fs;
    let resolve = |p: &MontyPath| {
        if p.is_empty() {
            PathBuf::new()
        } else {
            ctx.cwd.join(p.as_str())
        }
    };
    let charge = |n| read.charge(n);
    let text = matches!(op, Op::ReadText(_));
    let rmdir = matches!(op, Op::Rmdir(_));
    Ok(match op {
        Op::Getenv(args) => meter.run(|| {
            ctx.env
                .get(&args.key)
                .map(Obj::string)
                .unwrap_or_else(|| args.default.clone())
        }),
        Op::GetEnviron => meter.run(|| {
            Obj::dict(
                ctx.env
                    .iter()
                    .map(|(k, v)| (Obj::string(k), Obj::string(v))),
            )
        }),
        Op::Open(a) => {
            let path = resolve(&a.path);
            match a.mode {
                FileMode::Write(_) | FileMode::WriteUpdate(_) => fs.write_file(&path, b"").await?,
                FileMode::Append(_) | FileMode::AppendUpdate(_) if !fs.exists(&path).await? => {
                    fs.write_file(&path, b"").await?
                }
                _ if fs.stat(&path).await?.file_type.is_dir() => {
                    return Err(io::Error::other("is a directory").into());
                }
                _ => (),
            }
            meter.run(|| {
                Obj::file_handle(MontyFileHandle {
                    path: path.to_string_lossy().into_owned(),
                    mode: a.mode,
                    position: 0,
                })
            })
        }
        Op::Exists(p) => Obj::bool(fs.exists(&resolve(&p)).await.unwrap_or(false)),
        Op::IsDir(p) => Obj::bool(
            fs.stat(&resolve(&p))
                .await
                .is_ok_and(|m| m.file_type.is_dir()),
        ),
        Op::IsFile(p) => Obj::bool(
            fs.stat(&resolve(&p))
                .await
                .is_ok_and(|m| m.file_type.is_file()),
        ),
        Op::IsSymlink(_) => Obj::bool(false),
        Op::ReadText(p) | Op::ReadBytes(p) => {
            let bytes = fs.read_file_bounded(&resolve(&p), Some(&charge)).await?;
            charge(bytes.len() + 256)?;
            if text {
                let s = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
                meter.run(|| Obj::string(s))
            } else {
                meter.run(|| Obj::bytes(bytes.as_slice()))
            }
        }
        Op::WriteText(a) => {
            fs.write_file(&resolve(&a.path), a.data.as_bytes()).await?;
            Obj::int(a.data.chars().count() as i64)
        }
        Op::AppendText(a) => {
            fs.append_file(&resolve(&a.path), a.data.as_bytes()).await?;
            Obj::int(a.data.chars().count() as i64)
        }
        Op::WriteBytes(a) => {
            fs.write_file(&resolve(&a.path), &a.data).await?;
            Obj::int(a.data.len() as i64)
        }
        Op::AppendBytes(a) => {
            fs.append_file(&resolve(&a.path), &a.data).await?;
            Obj::int(a.data.len() as i64)
        }
        Op::Mkdir(a) => {
            let path = resolve(&a.path);
            if !(a.exist_ok && fs.stat(&path).await.is_ok_and(|m| m.file_type.is_dir())) {
                fs.mkdir(&path, a.parents).await?;
            }
            Obj::none()
        }
        Op::Unlink(p) | Op::Rmdir(p) => {
            if p.is_empty() {
                return Err(io::Error::from(io::ErrorKind::NotFound).into());
            }
            // The shell's nonrecursive remove accepts both files and empty
            // directories. Python requires the operation to match the target.
            let path = resolve(&p);
            let is_dir = fs.stat(&path).await?.file_type.is_dir();
            if rmdir && !is_dir {
                return Err(io::Error::other("not a directory").into());
            }
            if !rmdir && is_dir {
                return Err(io::Error::other("is a directory").into());
            }
            fs.remove(&path, false).await?;
            Obj::none()
        }
        Op::Rename(a) => {
            if a.src.is_empty() || a.dst.is_empty() {
                return Err(io::Error::from(io::ErrorKind::NotFound).into());
            }
            let dst = resolve(&a.dst);
            fs.rename(&resolve(&a.src), &dst).await?;
            meter.run(|| Obj::path(dst.to_string_lossy().to_string()))
        }
        Op::Stat(p) => {
            let m = fs.stat(&resolve(&p)).await?;
            let at = m
                .modified
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64();
            if m.file_type.is_dir() {
                dir_stat(m.mode.into(), at)
            } else {
                file_stat(m.mode.into(), m.size as i64, at)
            }
        }
        Op::Absolute(p) | Op::Resolve(p) => {
            meter.run(|| Obj::path(resolve(&p).to_string_lossy().into_owned()))
        }
        Op::Iterdir(p) => {
            let dir = resolve(&p);
            let entries = fs.read_dir_bounded(&dir, Some(&charge)).await?;
            for e in &entries {
                charge((dir.as_os_str().len() + e.name.len()) * 6 + 1024)?;
            }
            meter.run(|| {
                Obj::list(
                    entries
                        .iter()
                        .map(|e| Obj::path(dir.join(&e.name).to_string_lossy().into_owned())),
                )
            })
        }
        Op::Scan(args) => {
            let entries = scan(&args, resolve(&args.path), ctx, read).await?;
            meter.run(|| {
                scan_reply(entries.iter().map(|e| ScanEntry {
                    path: e.path.clone(),
                    info: e.info,
                }))
            })
        }
        other => {
            return Err(io::Error::other(format!("{} unavailable in Ting", other.name())).into());
        }
    })
}

async fn scan(
    args: &ScanArgs,
    root: PathBuf,
    ctx: &BuiltinContext<'_>,
    read: &Read,
) -> FsResult<Vec<ScanEntry>> {
    let info = |kind: FileType| EntryInfo {
        is_dir: kind.is_dir(),
        is_file: kind.is_file(),
        is_symlink: false,
    };
    let root_info = info(ctx.fs.stat(&root).await?.file_type);
    let mut items = vec![ScanEntry {
        path: String::new(),
        info: root_info,
    }];
    let mut dirs = VecDeque::new();
    if root_info.is_dir {
        dirs.push_back((String::new(), 0));
    }
    while let Some((prefix, depth)) = dirs.pop_front() {
        if args.max_depth.is_some_and(|max| depth >= max) {
            continue;
        }
        for e in ctx
            .fs
            .read_dir_bounded(&root.join(&prefix), Some(&|n| read.charge(n)))
            .await?
        {
            if items.len() >= 100_000 {
                return Err(io::Error::other("Monty directory scan limit exceeded").into());
            }
            read.charge((prefix.len() + e.name.len() + root.as_os_str().len()) * 8 + 1024)?;
            let path = if prefix.is_empty() {
                e.name
            } else {
                format!("{prefix}/{}", e.name)
            };
            let info = info(e.metadata.file_type);
            if info.is_dir {
                dirs.push_back((path.clone(), depth + 1));
            }
            items.push(ScanEntry { path, info });
        }
    }
    Ok(items)
}
