//! Upload provenance: which host and git checkout a `ting cp` upload came from.
//! Stored per uploaded file in the custom metadata field `provenance` as one
//! JSON document that travels in the upload manifest, so it commits with the
//! content and a later upload replaces all of it. The server adds the
//! authenticated uploader and the content digest.
use super::*;
use std::{env, path::Path};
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

/// Remove credentials from a remote URL. `ssh://git@host/x` and scp-style
/// `git@host:x` keep their plain user name, which is an account and not a secret.
pub fn strip_credentials(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let Some((userinfo, host)) = authority.rsplit_once('@') else {
        return url.to_owned();
    };
    if scheme.eq_ignore_ascii_case("ssh") && !userinfo.contains(':') {
        return url.to_owned();
    }
    format!("{scheme}://{host}{tail}")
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

/// Git context of a local file, or None outside a git work tree.
pub fn git_context(file: &Path) -> Option<Git> {
    let dir = file
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = file.file_name()?.to_str()?;
    git(dir, &["rev-parse", "--is-inside-work-tree"]).filter(|s| s == "true")?;
    let prefix = git(dir, &["rev-parse", "--show-prefix"])?;
    let tracked = git(dir, &["ls-files", "--error-unmatch", "--", name]).is_some();
    let changed = git(dir, &["status", "--porcelain", "--", name]).is_some_and(|s| !s.is_empty());
    Some(Git {
        remote: git(dir, &["config", "--get", "remote.origin.url"])
            .filter(|s| !s.is_empty())
            .map(|s| strip_credentials(&s)),
        path: format!("{prefix}{name}"),
        sha: git(dir, &["rev-parse", "HEAD"]).filter(|s| !s.is_empty()),
        branch: git(dir, &["branch", "--show-current"]).filter(|s| !s.is_empty()),
        dirty: !tracked || changed,
    })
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
/// overwrite replaces it.
pub fn annotate(entries: &mut [Entry], root: Option<&Path>) {
    let host = hostname();
    let mut git_calls = 0;
    for e in entries.iter_mut().filter(|e| !e.dir) {
        // Bound the git calls on large trees. Skip repository internals.
        let internal = Path::new(&e.path)
            .components()
            .any(|c| c.as_os_str() == ".git");
        let git = match root {
            Some(root) if !internal && git_calls < 200 => {
                git_calls += 1;
                git_context(&if e.path.is_empty() {
                    root.to_path_buf()
                } else {
                    root.join(&e.path)
                })
            }
            _ => None,
        };
        e.provenance = Some(document(&host, git.as_ref()));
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
    if let Some(id) = doc["by"].as_str().map(str::to_owned)
        && let Ok(actors) = c.call("GET", "actors?filter=all", Value::Null)
        && let Some(row) = actors["items"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["id"] == id.as_str()))
    {
        doc["by"] = row["id"].clone();
        if let Some(name) = row["name"].as_str() {
            doc["by"] = json!(ting_skills::actor(&id, Some(name)))
        }
    }
    meta["provenance"] = doc;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_stripped_from_remotes() {
        for (raw, clean) in [
            (
                "https://user:pw@example.com/o/r.git",
                "https://example.com/o/r.git",
            ),
            (
                "https://ghp_token@github.com/o/r.git",
                "https://github.com/o/r.git",
            ),
            ("http://u:p@host:8080/r", "http://host:8080/r"),
            ("https://example.com/o/r.git", "https://example.com/o/r.git"),
            (
                "ssh://git@example.com/o/r.git",
                "ssh://git@example.com/o/r.git",
            ),
            (
                "ssh://git:secret@example.com/o/r.git",
                "ssh://example.com/o/r.git",
            ),
            ("git@github.com:o/r.git", "git@github.com:o/r.git"),
            ("/srv/git/r.git", "/srv/git/r.git"),
            ("https://u:p@h/p?x=a@b", "https://h/p?x=a@b"),
        ] {
            assert_eq!(strip_credentials(raw), clean, "{raw}");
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
