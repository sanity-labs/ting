//! Upload provenance: which host and git checkout a `ting cp` upload came from.
//! Stored per uploaded file in the custom metadata field `provenance` as one
//! JSON document that travels in the upload manifest, so it commits with the
//! content and a later upload replaces all of it. The server adds the
//! authenticated uploader and the content digest.
use super::*;
use std::{
    collections::{BTreeMap as Map, BTreeSet as Set},
    env,
    path::{Path, PathBuf},
};
use ting_skills::resources::Entry;

pub const FIELD: &str = "provenance";

#[derive(Debug, PartialEq)]
pub struct Git {
    pub remote: Option<String>,
    pub path: String,
    pub sha: Option<String>,
    pub branch: Option<String>,
    pub dirty: bool,
}

fn plain(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._~/%+:@[]".contains(c))
}

/// Reduce a git remote to a representable origin: `scheme://host[:port]/path`
/// or scp-style `user@host:path`. Credentials, queries and fragments are dropped
/// and anything else (helpers, odd forms) is omitted rather than recorded.
/// `ssh://git@host` and `git@host:x` keep a plain account name.
pub fn strip_credentials(url: &str) -> Option<String> {
    let url = url.trim();
    if let Some((scheme, rest)) = url.split_once("://") {
        if !["https", "http", "ssh", "git"].contains(&scheme.to_ascii_lowercase().as_str()) {
            return None;
        }
        let rest = rest.split(['?', '#']).next().unwrap_or_default();
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let (user, host) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, authority),
        };
        let keep = user.filter(|u| scheme.eq_ignore_ascii_case("ssh") && !u.contains(':'));
        if host.is_empty()
            || !plain(host)
            || host.contains('@')
            || !(path.is_empty() || plain(path))
        {
            return None;
        }
        return Some(match keep {
            Some(u) if plain(u) => format!("{scheme}://{u}@{host}{path}"),
            _ => format!("{scheme}://{host}{path}"),
        });
    }
    // scp-style: user@host:path
    if let Some((left, path)) = url.split_once(':')
        && let Some((user, host)) = left.split_once('@')
        && plain(user)
        && plain(host)
        && !user.contains(['@', ':'])
        && !path.is_empty()
        && !path.contains(['?', '#'])
        && plain(path)
    {
        return Some(url.to_owned());
    }
    // A local path is representable when it is plain.
    (url.starts_with('/') && plain(url)).then(|| url.to_owned())
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    out.status.success().then(|| {
        String::from_utf8_lossy(&out.stdout)
            .trim_end_matches('\n')
            .to_owned()
    })
}

/// Repository-wide facts, read once per checkout.
#[derive(Clone)]
struct Repo {
    remote: Option<String>,
    sha: Option<String>,
    branch: Option<String>,
}

fn repo_of(dir: &Path) -> Repo {
    Repo {
        remote: git(dir, &["config", "--get", "remote.origin.url"])
            .and_then(|s| strip_credentials(&s)),
        sha: git(dir, &["rev-parse", "HEAD"]).filter(|s| !s.is_empty()),
        branch: git(dir, &["branch", "--show-current"]).filter(|s| !s.is_empty()),
    }
}

fn git_z(dir: &Path, args: &[&str]) -> Option<Vec<String>> {
    let out = std::process::Command::new("git")
        .arg("--literal-pathspecs")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    out.status.success().then(|| {
        String::from_utf8_lossy(&out.stdout)
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    })
}

/// Git context for files that share a directory, using a few git calls for the
/// whole batch. Names are file names inside `dir`. `None` means outside git.
fn git_batch(dir: &Path, names: &[String], repos: &mut Map<String, Repo>) -> Vec<Option<Git>> {
    let Some(top) = git(dir, &["rev-parse", "--show-toplevel", "--show-prefix"]) else {
        return names.iter().map(|_| None).collect();
    };
    let mut lines = top.lines();
    let (toplevel, prefix) = (
        lines.next().unwrap_or_default().to_owned(),
        lines.next().unwrap_or_default().to_owned(),
    );
    if git(dir, &["rev-parse", "--is-inside-work-tree"]).as_deref() != Some("true") {
        return names.iter().map(|_| None).collect();
    }
    let repo = repos
        .entry(toplevel)
        .or_insert_with(|| repo_of(dir))
        .clone();
    let mut tracked = Set::new();
    let mut changed = Set::new();
    for chunk in names.chunks(100) {
        let mut ls = vec!["ls-files", "-z", "--"];
        ls.extend(chunk.iter().map(String::as_str));
        tracked.extend(git_z(dir, &ls).unwrap_or_default());
        let mut st = vec!["status", "--porcelain", "-z", "--"];
        st.extend(chunk.iter().map(String::as_str));
        let entries = git_z(dir, &st).unwrap_or_default();
        let mut it = entries.iter();
        while let Some(e) = it.next() {
            if e.len() > 3 {
                changed.insert(e[3..].to_owned());
                if e.starts_with(['R', 'C']) {
                    it.next();
                }
            }
        }
    }
    names
        .iter()
        .map(|name| {
            let full = format!("{prefix}{name}");
            Some(Git {
                remote: repo.remote.clone(),
                path: full.clone(),
                sha: repo.sha.clone(),
                branch: repo.branch.clone(),
                dirty: !tracked.contains(name) || changed.contains(&full),
            })
        })
        .collect()
}

/// Git context of a local file, or None outside a git work tree.
#[cfg(test)]
pub fn git_context(file: &Path) -> Option<Git> {
    let dir = file
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = file.file_name()?.to_str()?.to_owned();
    git_batch(dir, &[name], &mut Map::new()).pop().flatten()
}

pub fn hostname() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| env::var("HOSTNAME").ok())
        .or_else(|| env::var("COMPUTERNAME").ok())
        .unwrap_or_else(|| "unknown".into())
}

/// What the client claims about an upload. The server adds `by` and `digest`.
pub fn document(host: &str, git: Option<&Git>) -> Value {
    json!({
        "host": host,
        "git": git.map(|g| json!({
            "remote": g.remote, "path": g.path, "sha": g.sha,
            "branch": g.branch, "dirty": g.dirty,
        })),
    })
}

/// Add the provenance document to every file entry of a local upload. It travels
/// in the upload manifest, so it commits atomically with the content and an
/// overwrite replaces it. Git is queried once per directory, never cut off.
pub fn annotate(entries: &mut [Entry], root: Option<&Path>) {
    let host = hostname();
    let mut dirs: Map<PathBuf, Vec<usize>> = Map::new();
    if let Some(root) = root {
        for (i, e) in entries.iter().enumerate().filter(|(_, e)| !e.dir) {
            // Skip repository internals.
            if Path::new(&e.path)
                .components()
                .any(|c| c.as_os_str() == ".git")
            {
                continue;
            }
            let file = if e.path.is_empty() {
                root.to_path_buf()
            } else {
                root.join(&e.path)
            };
            if let (Some(dir), Some(_)) = (file.parent(), file.file_name().and_then(|n| n.to_str()))
            {
                let dir = if dir.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    dir.to_path_buf()
                };
                dirs.entry(dir).or_default().push(i);
            }
        }
    }
    let mut found: Map<usize, Git> = Map::new();
    let mut repos = Map::new();
    for (dir, idx) in dirs {
        let names: Vec<String> = idx
            .iter()
            .map(|&i| {
                let e = &entries[i];
                let file = if e.path.is_empty() {
                    root.unwrap().to_path_buf()
                } else {
                    root.unwrap().join(&e.path)
                };
                file.file_name().unwrap().to_string_lossy().into_owned()
            })
            .collect();
        for (i, g) in idx.into_iter().zip(git_batch(&dir, &names, &mut repos)) {
            if let Some(g) = g {
                found.insert(i, g);
            }
        }
    }
    for (i, e) in entries.iter_mut().enumerate().filter(|(_, e)| !e.dir) {
        e.provenance = Some(document(&host, found.get(&i)));
    }
}

/// Add a `provenance` object to a meta reply: the stored upload document with
/// the uploader's name and whether the content changed since. Replies without
/// the field are left unchanged.
pub fn attach(c: &Client, meta: &mut Value) {
    let Some(mut doc) = meta["fields"][FIELD]
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(Value::is_object)
    else {
        return;
    };
    doc["changed_since"] = json!(doc["digest"] != meta["blake3"]);
    // The server drops `by` when the uploader is not visible to this reader.
    // `by` stays the stable actor id; the name is looked up separately.
    if let Some(id) = doc["by"]
        .as_str()
        .filter(|id| id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        .map(str::to_owned)
        && let Ok(actors) = c.call_read("GET", &format!("actors?filter=all&id={id}"), Value::Null)
        && let Some(name) = actors["items"][0]["name"]
            .as_str()
            .filter(|n| !n.is_empty())
    {
        doc["by_name"] = json!(name);
    }
    meta["provenance"] = doc;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remotes_are_reduced_to_an_allowlist() {
        for (raw, clean) in [
            (
                "https://user:pw@example.com/o/r.git",
                Some("https://example.com/o/r.git"),
            ),
            (
                "https://ghp_token@github.com/o/r.git",
                Some("https://github.com/o/r.git"),
            ),
            ("http://u:p@host:8080/r", Some("http://host:8080/r")),
            (
                "https://example.com/o/r.git",
                Some("https://example.com/o/r.git"),
            ),
            (
                "ssh://git@example.com/o/r.git",
                Some("ssh://git@example.com/o/r.git"),
            ),
            (
                "ssh://git:secret@example.com/o/r.git",
                Some("ssh://example.com/o/r.git"),
            ),
            ("git@github.com:o/r.git", Some("git@github.com:o/r.git")),
            ("/srv/git/r.git", Some("/srv/git/r.git")),
            ("https://h/p?sig=SENTINEL#frag", Some("https://h/p")),
            ("https://h?token=SENTINEL", Some("https://h")),
            ("ext::sh -c SENTINEL", None),
            ("helper::SENTINEL", None),
            ("user:SENTINEL@host:o/r", None),
            ("file:///x", None),
        ] {
            assert_eq!(strip_credentials(raw).as_deref(), clean, "{raw}");
        }
    }

    fn run(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.email=t@example.com", "-c", "user.name=t"])
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn git_context_reports_repo_state() {
        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(git_context(&root.join("outside.txt")), None);
        run(root, &["init", "-q", "-b", "main"]);
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/a.md"), "one\n").unwrap();
        std::fs::write(root.join("loose.md"), "x\n").unwrap();
        run(root, &["add", "docs/a.md"]);
        run(root, &["commit", "-qm", "first"]);
        run(
            root,
            &[
                "remote",
                "add",
                "origin",
                "https://user:pw@example.com/o/r.git",
            ],
        );
        let clean = git_context(&root.join("docs/a.md")).unwrap();
        assert_eq!(clean.path, "docs/a.md");
        assert_eq!(clean.remote.as_deref(), Some("https://example.com/o/r.git"));
        assert_eq!(clean.branch.as_deref(), Some("main"));
        assert_eq!(clean.sha.as_deref().map(str::len), Some(40));
        assert!(!clean.dirty);
        std::fs::write(root.join("docs/a.md"), "two\n").unwrap();
        assert!(git_context(&root.join("docs/a.md")).unwrap().dirty);
        // Untracked files are not in the commit.
        assert!(git_context(&root.join("loose.md")).unwrap().dirty);
    }

    #[test]
    fn document_replaces_whole_record() {
        let plain = document("host", None);
        assert_eq!(plain["git"], Value::Null);
        let git = Git {
            remote: None,
            path: "a".into(),
            sha: Some("abc".into()),
            branch: None,
            dirty: true,
        };
        assert_eq!(document("h", Some(&git))["git"]["dirty"], true);
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    #[test]
    fn large_trees_keep_git_context_for_every_file() {
        if std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let run = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(root)
                    .args(["-c", "user.email=t@example.com", "-c", "user.name=t"])
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        run(&["init", "-q", "-b", "main"]);
        std::fs::create_dir(root.join("d")).unwrap();
        for i in 0..201 {
            std::fs::write(root.join(format!("d/f{i}.md")), "x\n").unwrap();
        }
        run(&["add", "."]);
        run(&["commit", "-qm", "c"]);
        std::fs::write(root.join("d/f200.md"), "y\n").unwrap();
        let mut entries: Vec<Entry> = (0..201)
            .map(|i| Entry {
                path: format!("d/f{i}.md"),
                dir: false,
                size: None,
                digest: None,
                provenance: None,
            })
            .collect();
        annotate(&mut entries, Some(root));
        for (i, e) in entries.iter().enumerate() {
            let p = e.provenance.as_ref().unwrap();
            assert_eq!(p["git"]["path"], format!("d/f{i}.md"), "{i}");
            assert_eq!(p["git"]["dirty"], i == 200, "{i}");
        }
    }
}
