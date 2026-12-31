//! Conventional HTTP file CRUD and atomic multi-file commits over Tree.
use super::*;
use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, Method, Uri, header},
};
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Condition {
    Any,
    Absent,
    Match(String),
}

#[derive(Debug, Default, PartialEq, Eq)]
enum IfMatch {
    #[default]
    Unconditional,
    Absent,
    Hash(String),
}

fn deserialize_if_match<'de, D>(de: D) -> std::result::Result<IfMatch, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match Option::<String>::deserialize(de)? {
        None => Ok(IfMatch::Absent),
        Some(hash) => Ok(IfMatch::Hash(hash)),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    message: Option<String>,
    changes: Vec<BatchChange>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
enum BatchChange {
    Put {
        path: String,
        content: String,
        #[serde(default, deserialize_with = "deserialize_if_match")]
        if_match: IfMatch,
    },
    Delete {
        path: String,
        #[serde(default, deserialize_with = "deserialize_if_match")]
        if_match: IfMatch,
    },
    Check {
        path: String,
        #[serde(deserialize_with = "deserialize_if_match")]
        if_match: IfMatch,
    },
}

enum BatchOp {
    Put {
        path: String,
        content: String,
        condition: Condition,
    },
    Delete {
        path: String,
        condition: Condition,
    },
    Check {
        path: String,
        condition: Condition,
    },
}

impl BatchOp {
    fn path(&self) -> &str {
        match self {
            Self::Put { path, .. } | Self::Delete { path, .. } | Self::Check { path, .. } => path,
        }
    }
    fn condition(&self) -> &Condition {
        match self {
            Self::Put { condition, .. }
            | Self::Delete { condition, .. }
            | Self::Check { condition, .. } => condition,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum NoneMatch {
    None,
    Any,
    Tags(Vec<String>),
}

impl NoneMatch {
    pub(super) fn matches(&self, digest: &str) -> bool {
        match self {
            Self::None => false,
            Self::Any => true,
            Self::Tags(tags) => tags.iter().any(|t| t.eq_ignore_ascii_case(digest)),
        }
    }
}

fn hex_val(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(invalid("Invalid percent-encoding in path")),
    }
}

fn percent_decode(s: &str) -> Result<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(invalid("Invalid percent-encoding in path"));
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| invalid("Path must be valid UTF-8"))
}

fn validate_file_path(path: &str) -> Result<()> {
    if path == "/" {
        return Err(invalid("Is a directory"));
    }
    if virtual_path(path) {
        return Err(invalid("Reserved virtual path"));
    }
    Ok(())
}

pub(super) fn content_type(path: &str, binary: bool) -> &'static str {
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("ico") => "image/x-icon",
        Some("bmp") => "image/bmp",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("ogg" | "oga") => "audio/ogg",
        Some("flac") => "audio/flac",
        Some("m4a") => "audio/mp4",
        Some("aac") => "audio/aac",
        Some("opus") => "audio/opus",
        Some("weba") => "audio/webm",
        Some("mp4" | "m4v") => "video/mp4",
        Some("webm") => "video/webm",
        Some("ogv") => "video/ogg",
        Some("mov") => "video/quicktime",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        _ if binary => "application/octet-stream",
        _ => "text/plain; charset=utf-8",
    }
}

pub(super) fn is_etagc(b: u8) -> bool {
    b == 0x21 || (0x23..=0x7E).contains(&b)
}

pub(super) fn trim_ows(s: &str) -> &str {
    s.trim_matches(|c| c == ' ' || c == '\t')
}

fn parse_strong_etag(raw: &str) -> Result<String> {
    let s = trim_ows(raw);
    let inner = s
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .filter(|inner| !inner.is_empty() && inner.bytes().all(is_etagc))
        .ok_or_else(|| invalid("Expected one strong ETag in If-Match"))?;
    Ok(inner.to_owned())
}

pub(super) fn parse_if_none_match_get(raw: Option<&str>) -> Result<NoneMatch> {
    let Some(raw) = raw else {
        return Ok(NoneMatch::None);
    };
    let mut rest = trim_ows(raw);
    if rest == "*" {
        return Ok(NoneMatch::Any);
    }
    let mut tags = Vec::new();
    loop {
        rest = trim_ows(rest);
        if let Some(after_weak) = rest.strip_prefix("W/") {
            rest = after_weak;
        }
        let after_open = rest
            .strip_prefix('"')
            .ok_or_else(|| invalid("Invalid If-None-Match header"))?;
        let end = after_open
            .find('"')
            .ok_or_else(|| invalid("Invalid If-None-Match header"))?;
        let tag = &after_open[..end];
        if tag.is_empty() || !tag.bytes().all(is_etagc) {
            return Err(invalid("Invalid If-None-Match header"));
        }
        tags.push(tag.to_owned());
        rest = trim_ows(&after_open[end + 1..]);
        if rest.is_empty() {
            return Ok(NoneMatch::Tags(tags));
        }
        rest = rest
            .strip_prefix(',')
            .ok_or_else(|| invalid("Invalid If-None-Match header"))?;
    }
}

fn parse_put_condition(if_match: Option<&str>, if_none_match: Option<&str>) -> Result<Condition> {
    match (if_match, if_none_match) {
        (Some(_), Some(_)) => Err(invalid("Cannot combine If-Match and If-None-Match")),
        (Some(raw), None) => Ok(Condition::Match(parse_strong_etag(raw)?)),
        (None, Some(raw)) => {
            if trim_ows(raw) == "*" {
                Ok(Condition::Absent)
            } else {
                Err(invalid("PUT only supports If-None-Match: *"))
            }
        }
        (None, None) => Ok(Condition::Any),
    }
}

fn validate_hash(s: &str) -> Result<String> {
    if blake3::Hash::from_hex(s).is_err() {
        return Err(invalid("Expected 64 hexadecimal digits per BLAKE3 digest"));
    }
    Ok(s.to_ascii_lowercase())
}

fn check_condition(path: &str, condition: &Condition, existing: Option<&Node>) -> Option<Value> {
    let actual = existing
        .and_then(|n| n.file.as_ref())
        .map(|f| f.digest.as_str());
    let revision = existing.map(|n| n.rev);
    match condition {
        Condition::Any => None,
        Condition::Absent => existing.map(|_| {
            json!({
                "path": path,
                "expected": Value::Null,
                "actual": actual,
                "revision": revision,
            })
        }),
        Condition::Match(expected) => {
            if actual.is_some_and(|a| a.eq_ignore_ascii_case(expected)) {
                None
            } else {
                Some(json!({
                    "path": path,
                    "expected": expected,
                    "actual": actual,
                    "revision": revision,
                }))
            }
        }
    }
}

fn precondition_failed(failed: Vec<Value>) -> Error {
    Error(412, "precondition_failed", json!(failed).to_string())
}

fn raw_digest(req: &Call, bytes: &[u8]) -> String {
    let body_hash = hex(&Sha256::digest(bytes));
    hex(&hash(
        &json!([
            "file",
            req.method,
            req.path,
            body_hash,
            req.if_match,
            req.if_none_match,
            hex(&hash(&req.token)),
        ])
        .to_string(),
    ))
}

fn put_response(out: Value) -> Result<Response> {
    let digest = out["blake3"].as_str().ok_or_else(unavailable)?.to_owned();
    let mut response = Json(out).into_response();
    response.headers_mut().insert(
        header::ETAG,
        format!("\"{digest}\"").parse().map_err(|_| unavailable())?,
    );
    Ok(response)
}

fn split_route(raw_path: &str) -> Result<(&str, &str)> {
    let rest = raw_path.strip_prefix("/v1/tings/").ok_or_else(missing)?;
    let (ting, tail) = rest.split_once("/files/").ok_or_else(missing)?;
    if ting.is_empty() || ting.contains('/') {
        return Err(missing());
    }
    Ok((ting, tail))
}

impl Tree {
    fn ensure_parent(&mut self, p: &str) -> Result<()> {
        let dir = parent(p);
        if dir == "/" {
            return Ok(());
        }
        let mut ancestor = dir;
        loop {
            if let Some(n) = self.get(ancestor)? {
                if !n.dir() {
                    return Err(invalid("Parent is not a directory"));
                }
                break;
            }
            if ancestor == "/" {
                break;
            }
            ancestor = parent(ancestor);
        }
        self.mkdir(dir, true)
    }

    pub(super) fn file_batch(&mut self, body: &Value) -> Result {
        let batch: Batch = serde_json::from_value(body.clone())
            .map_err(|e| invalid(format!("Invalid file batch: {e}")))?;
        if let Some(m) = &batch.message {
            check_text(m, 1024, "Commit message")?;
        }
        if batch.changes.is_empty() {
            return Err(invalid("Expected at least one change"));
        }
        if batch.changes.len() > ITEMS {
            return Err(invalid("More than 8192 changes in batch"));
        }
        let mut seen = Set::new();
        let mut ops = Vec::with_capacity(batch.changes.len());
        for change in batch.changes {
            let op = match change {
                BatchChange::Put {
                    path,
                    content,
                    if_match,
                } => {
                    let path = clean(&path)?;
                    validate_file_path(&path)?;
                    let condition = match if_match {
                        IfMatch::Unconditional => Condition::Any,
                        IfMatch::Absent => Condition::Absent,
                        IfMatch::Hash(h) => Condition::Match(validate_hash(&h)?),
                    };
                    BatchOp::Put {
                        path,
                        content,
                        condition,
                    }
                }
                BatchChange::Delete { path, if_match } => {
                    let path = clean(&path)?;
                    validate_file_path(&path)?;
                    let condition = match if_match {
                        IfMatch::Unconditional => Condition::Any,
                        IfMatch::Absent => {
                            return Err(invalid("delete does not accept null if_match"));
                        }
                        IfMatch::Hash(h) => Condition::Match(validate_hash(&h)?),
                    };
                    BatchOp::Delete { path, condition }
                }
                BatchChange::Check { path, if_match } => {
                    let path = clean(&path)?;
                    validate_file_path(&path)?;
                    let condition = match if_match {
                        IfMatch::Unconditional => {
                            return Err(invalid("check requires if_match"));
                        }
                        IfMatch::Absent => Condition::Absent,
                        IfMatch::Hash(h) => Condition::Match(validate_hash(&h)?),
                    };
                    BatchOp::Check { path, condition }
                }
            };
            if !seen.insert(op.path().to_owned()) {
                return Err(invalid(format!("Duplicate path in batch: {}", op.path())));
            }
            ops.push(op);
        }

        // Phase 1: evaluate every condition against the request snapshot before staging anything.
        let mut failed = Vec::new();
        let mut evaluated = Vec::with_capacity(ops.len());
        for op in ops {
            let existing = self.get(op.path())?;
            if existing.as_ref().is_some_and(Node::dir) {
                return Err(invalid(format!("{}: Is a directory", op.path())));
            }
            if let Some(mismatch) = check_condition(op.path(), op.condition(), existing.as_ref()) {
                failed.push(mismatch);
            }
            evaluated.push((op, existing));
        }
        if !failed.is_empty() {
            return Err(precondition_failed(failed));
        }
        for (op, existing) in &evaluated {
            if matches!(op, BatchOp::Delete { .. }) && existing.is_none() {
                return Err(Error(404, "not_found", format!("Not found: {}", op.path())));
            }
        }

        // Phase 2: stage all mutations and record baseline per-file metadata.
        let mut files = Vec::new();
        for (op, existing) in evaluated {
            match op {
                BatchOp::Check { .. } => {}
                BatchOp::Put { path, content, .. } => {
                    if content.len() > BUDGET.saturating_sub(self.bytes) {
                        return Err(invalid(format!(
                            "{path} exceeds the 8 MiB staging limit. Use transfers instead."
                        )));
                    }
                    let existing_rev = existing.as_ref().map_or(0, |n| n.rev);
                    if existing.is_none() {
                        self.ensure_parent(&path)?;
                    }
                    self.put(&path, content.as_bytes())?;
                    let n = self.node(&path)?;
                    let digest = n.file.as_ref().ok_or_else(unavailable)?.digest.clone();
                    files.push(json!({
                        "path": path,
                        "id": n.id,
                        "revision": existing_rev,
                        "blake3": digest,
                    }));
                }
                BatchOp::Delete { path, .. } => {
                    let n = existing.ok_or_else(missing)?;
                    self.stage(&path, None)?;
                    files.push(json!({
                        "path": path,
                        "id": n.id,
                        "revision": n.rev,
                        "blake3": Value::Null,
                    }));
                }
            }
        }
        Ok(json!({ "files": files }))
    }
}

pub(crate) async fn file(
    State(app): State<App>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response> {
    let mut req = api::parse_raw(
        &app,
        method.clone(),
        uri.clone(),
        headers,
        Map::new(),
        &bytes,
    )?;
    let permit = app
        .dispatch
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| unavailable())?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut slugs = slugs::Resolver::default();
        let result = (|| -> Result<Response> {
            let (ting_seg, tail) = split_route(uri.path())?;
            let ting_id = slugs
                .resolve(&app, &req, ting_seg)?
                .unwrap_or(ting_seg)
                .to_owned();
            let actor = {
                let db = app.db()?;
                auth::user(&db, &req)?;
                sessions::resolve(&db, &req, false)?.0
            };
            let is_write = matches!(method, Method::PUT | Method::DELETE);
            policy::require(
                req.auth.policy.actions.allows("resource.read")
                    && (!is_write || req.auth.policy.actions.allows("resource.write")),
            )?;
            let decoded = percent_decode(tail)?;
            let path = clean(&format!("/{decoded}"))?;
            validate_file_path(&path)?;
            req.path = format!("tings/{ting_id}/files{path}");

            match method {
                Method::GET | Method::HEAD => {
                    if req.if_match.is_some() {
                        return Err(invalid("GET does not accept If-Match"));
                    }
                    let none_match = parse_if_none_match_get(req.if_none_match.as_deref())?;
                    let mut tree = Tree::open(&app, &req, &ting_id, &actor, true)?;
                    let n = tree.node(&path)?;
                    if n.dir() {
                        return Err(invalid("Is a directory"));
                    }
                    let f = tree.file(&n)?;
                    if f.size > BUDGET as u64 {
                        return Err(invalid(format!(
                            "{path} exceeds the 8 MiB file route limit. Use transfers instead."
                        )));
                    }
                    let etag = format!("\"{}\"", f.digest);
                    if none_match.matches(&f.digest) {
                        tree.db.execute_batch("ROLLBACK")?;
                        drop(tree.pin);
                        app.workers.recycle(tree.ting, tree.db);
                        access(&*app.db()?, &req, &ting_id, &actor)?;
                        return Response::builder()
                            .status(StatusCode::NOT_MODIFIED)
                            .header(header::ETAG, etag)
                            .header(header::CACHE_CONTROL, "no-store")
                            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                            .body(Body::empty())
                            .map_err(|_| unavailable());
                    }
                    let data = if method == Method::GET {
                        f.read(&tree.blob_dir())?
                    } else {
                        Vec::new()
                    };
                    tree.db.execute_batch("ROLLBACK")?;
                    drop(tree.pin);
                    app.workers.recycle(tree.ting, tree.db);
                    access(&*app.db()?, &req, &ting_id, &actor)?;
                    let ctype = content_type(&path, f.binary);
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, ctype)
                        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                        .header(header::ETAG, etag)
                        .header(header::CONTENT_LENGTH, f.size)
                        .header(header::CACHE_CONTROL, "no-store")
                        .body(Body::from(data))
                        .map_err(|_| unavailable())
                }
                Method::PUT => {
                    let condition =
                        parse_put_condition(req.if_match.as_deref(), req.if_none_match.as_deref())?;
                    if !req.key.is_empty() {
                        check_text(&req.key, 160, "Idempotency-Key")?;
                    }
                    if bytes.len() > BUDGET {
                        return Err(invalid(format!(
                            "{path} exceeds the 8 MiB staging limit. Use transfers instead."
                        )));
                    }
                    req.digest = Some(raw_digest(&req, &bytes));
                    let mut tree = Tree::open(&app, &req, &ting_id, &actor, false)?;
                    if let Some(saved) = tree.receipt(&tree.db, &req)? {
                        tree.db.execute_batch("ROLLBACK")?;
                        app.workers.recycle(tree.ting, tree.db);
                        return put_response(saved);
                    }
                    let existing = tree.get(&path)?;
                    if existing.as_ref().is_some_and(Node::dir) {
                        return Err(invalid("Is a directory"));
                    }
                    if let Some(mismatch) = check_condition(&path, &condition, existing.as_ref()) {
                        return Err(precondition_failed(vec![mismatch]));
                    }
                    let existing_rev = existing.as_ref().map_or(0, |n| n.rev);
                    if existing.is_none() {
                        tree.ensure_parent(&path)?;
                    }
                    tree.put(&path, &bytes)?;
                    let n = tree.node(&path)?;
                    let digest = n.file.as_ref().ok_or_else(unavailable)?.digest.clone();
                    let out = json!({
                        "path": path,
                        "id": n.id,
                        "revision": existing_rev,
                        "blake3": digest,
                    });
                    let result = tree.finish(&req, out);
                    app.workers.recycle(tree.ting, tree.db);
                    put_response(result?)
                }
                Method::DELETE => {
                    if req.if_none_match.is_some() {
                        return Err(invalid("DELETE does not accept If-None-Match"));
                    }
                    let condition = match req.if_match.as_deref() {
                        Some(raw) => Condition::Match(parse_strong_etag(raw)?),
                        None => Condition::Any,
                    };
                    if !req.key.is_empty() {
                        check_text(&req.key, 160, "Idempotency-Key")?;
                    }
                    req.digest = Some(raw_digest(&req, &bytes));
                    let mut tree = Tree::open(&app, &req, &ting_id, &actor, false)?;
                    if let Some(saved) = tree.receipt(&tree.db, &req)? {
                        tree.db.execute_batch("ROLLBACK")?;
                        app.workers.recycle(tree.ting, tree.db);
                        return Ok(Json(saved).into_response());
                    }
                    let existing = tree.get(&path)?;
                    if existing.as_ref().is_some_and(Node::dir) {
                        return Err(invalid("Is a directory"));
                    }
                    if let Some(mismatch) = check_condition(&path, &condition, existing.as_ref()) {
                        return Err(precondition_failed(vec![mismatch]));
                    }
                    let n = existing.ok_or_else(missing)?;
                    tree.stage(&path, None)?;
                    let out = json!({
                        "path": path,
                        "id": n.id,
                        "revision": n.rev,
                        "blake3": Value::Null,
                    });
                    let result = tree.finish(&req, out);
                    app.workers.recycle(tree.ting, tree.db);
                    Ok(Json(result?).into_response())
                }
                _ => Err(missing()),
            }
        })();
        let mut response = result.into_response();
        slugs.headers(&mut response);
        Ok(response)
    })
    .await
    .map_err(|_| unavailable())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::{A, TING_ID, setup};

    #[test]
    fn percent_decode_decodes_once_and_rejects_bad_escapes() {
        assert_eq!(
            percent_decode("hello%20world.txt").unwrap(),
            "hello world.txt"
        );
        assert_eq!(percent_decode("a%2520b.txt").unwrap(), "a%20b.txt");
        assert_eq!(percent_decode("caf%C3%A9.txt").unwrap(), "café.txt");
        assert_eq!(percent_decode("a+b%231.txt").unwrap(), "a+b#1.txt");
        assert!(percent_decode("bad%2").is_err());
        assert!(percent_decode("bad%ZZ").is_err());
        assert!(percent_decode("bad%FF").is_err());
    }

    #[test]
    fn etag_and_condition_parsers() {
        assert_eq!(parse_strong_etag("\"abc\"").unwrap(), "abc");
        assert_eq!(parse_strong_etag("  \"abc\" \t").unwrap(), "abc");
        assert!(parse_strong_etag("W/\"abc\"").is_err());
        assert!(parse_strong_etag("*").is_err());
        assert!(parse_strong_etag("\"a\", \"b\"").is_err());
        assert!(parse_strong_etag("abc").is_err());
        assert!(parse_strong_etag("\"\"").is_err());

        assert_eq!(parse_put_condition(None, None).unwrap(), Condition::Any);
        assert_eq!(
            parse_put_condition(None, Some("*")).unwrap(),
            Condition::Absent
        );
        assert_eq!(
            parse_put_condition(Some("\"abc\""), None).unwrap(),
            Condition::Match("abc".into())
        );
        assert!(parse_put_condition(Some("\"abc\""), Some("*")).is_err());
        assert!(parse_put_condition(None, Some("\"abc\"")).is_err());

        assert_eq!(parse_if_none_match_get(None).unwrap(), NoneMatch::None);
        assert_eq!(parse_if_none_match_get(Some("*")).unwrap(), NoneMatch::Any);
        let list = parse_if_none_match_get(Some("\"aaa\", W/\"BBB\", \"ccc\"")).unwrap();
        assert!(list.matches("aaa"));
        assert!(list.matches("bbb"));
        assert!(list.matches("ccc"));
        assert!(!list.matches("ddd"));
        assert!(parse_if_none_match_get(Some("w/\"bbb\"")).is_err());
        assert!(parse_if_none_match_get(Some("\"aaa\",")).is_err());
        assert!(parse_if_none_match_get(Some("*, \"aaa\"")).is_err());

        let h = blake3::hash(b"upper").to_hex().to_string();
        assert_eq!(validate_hash(&h.to_ascii_uppercase()).unwrap(), h);
    }

    #[test]
    fn batch_if_match_distinguishes_absent_null_and_hash() {
        let h = blake3::hash(b"ok").to_hex().to_string();
        let batch: Batch = serde_json::from_value(json!({
            "changes": [
                {"op": "put", "path": "/a", "content": "1"},
                {"op": "put", "path": "/b", "content": "2", "if_match": null},
                {"op": "put", "path": "/c", "content": "3", "if_match": h},
                {"op": "check", "path": "/d", "if_match": null},
                {"op": "check", "path": "/e", "if_match": h},
                {"op": "delete", "path": "/f"}
            ]
        }))
        .unwrap();
        assert!(matches!(
            &batch.changes[0],
            BatchChange::Put {
                if_match: IfMatch::Unconditional,
                ..
            }
        ));
        assert!(matches!(
            &batch.changes[1],
            BatchChange::Put {
                if_match: IfMatch::Absent,
                ..
            }
        ));
        assert!(matches!(
            &batch.changes[2],
            BatchChange::Put {
                if_match: IfMatch::Hash(_),
                ..
            }
        ));
        assert!(matches!(
            &batch.changes[3],
            BatchChange::Check {
                if_match: IfMatch::Absent,
                ..
            }
        ));
        assert!(matches!(
            &batch.changes[4],
            BatchChange::Check {
                if_match: IfMatch::Hash(_),
                ..
            }
        ));
        assert!(matches!(
            &batch.changes[5],
            BatchChange::Delete {
                if_match: IfMatch::Unconditional,
                ..
            }
        ));
        // check requires if_match
        assert!(
            serde_json::from_value::<Batch>(json!({
                "changes": [{"op": "check", "path": "/d"}]
            }))
            .is_err()
        );
    }

    #[test]
    fn batch_noop_mixed_revisions_412_and_409_race() {
        let (_dir, app, mut req) = setup();
        req.method = "POST".into();
        req.path = format!("tings/{TING_ID}/files");

        // Create two files atomically, creating missing parent folder /todos.
        req.body = json!({
            "message": "init",
            "changes": [
                {"op": "put", "path": "/todos/a.json", "content": "one", "if_match": null},
                {"op": "put", "path": "/settings.json", "content": "cfg", "if_match": null}
            ]
        });
        let r1 = request(&app, &req, TING_ID, A, "files").unwrap();
        assert_eq!(r1["version"], 1);
        assert_eq!(r1["files"][0]["revision"], 1);
        assert_eq!(r1["files"][1]["revision"], 1);
        let id_a = r1["files"][0]["id"].as_str().unwrap().to_owned();
        let hash_a = r1["files"][0]["blake3"].as_str().unwrap().to_owned();
        let hash_s = r1["files"][1]["blake3"].as_str().unwrap().to_owned();

        // Mixed batch: /todos/a.json is a no-op (keeps rev 1), /todos/b.json is created (rev 2),
        // /settings.json is checked (not in files).
        req.body = json!({
            "changes": [
                {"op": "put", "path": "/todos/a.json", "content": "one", "if_match": hash_a},
                {"op": "put", "path": "/todos/b.json", "content": "two", "if_match": null},
                {"op": "check", "path": "/settings.json", "if_match": hash_s}
            ]
        });
        let r2 = request(&app, &req, TING_ID, A, "files").unwrap();
        assert_eq!(r2["version"], 2);
        assert_eq!(r2["files"].as_array().unwrap().len(), 2);
        assert_eq!(r2["files"][0]["id"], id_a);
        assert_eq!(r2["files"][0]["revision"], 1);
        assert_eq!(r2["files"][1]["revision"], 2);

        // Pure no-op batch commits nothing and omits version/commit.
        req.body = json!({
            "changes": [
                {"op": "put", "path": "/todos/a.json", "content": "one", "if_match": hash_a},
                {"op": "check", "path": "/settings.json", "if_match": hash_s}
            ]
        });
        let r3 = request(&app, &req, TING_ID, A, "files").unwrap();
        assert!(r3.get("version").is_none());
        assert!(r3.get("commit").is_none());
        assert_eq!(r3["files"][0]["revision"], 1);

        // Multiple failed conditions return 412 with every failed path and commit nothing.
        let wrong = blake3::hash(b"wrong").to_hex().to_string();
        req.body = json!({
            "changes": [
                {"op": "put", "path": "/todos/a.json", "content": "bad", "if_match": wrong},
                {"op": "put", "path": "/todos/b.json", "content": "bad", "if_match": null},
                {"op": "check", "path": "/missing.json", "if_match": wrong}
            ]
        });
        let err = request(&app, &req, TING_ID, A, "files").unwrap_err();
        assert_eq!(err.0, 412);
        assert_eq!(err.1, "precondition_failed");
        let failed: Value = serde_json::from_str(&err.2).unwrap();
        assert_eq!(failed.as_array().unwrap().len(), 3);
        assert_eq!(failed[0]["path"], "/todos/a.json");
        assert_eq!(failed[0]["expected"], wrong);
        assert_eq!(failed[0]["actual"], hash_a);
        assert_eq!(failed[0]["revision"], 1);
        assert_eq!(failed[1]["path"], "/todos/b.json");
        assert!(failed[1]["expected"].is_null());
        assert_eq!(failed[1]["revision"], 2);
        assert_eq!(failed[2]["path"], "/missing.json");
        assert!(failed[2]["actual"].is_null());
        assert!(failed[2]["revision"].is_null());

        // Concurrent write race on a checked path returns 409 edit_conflict.
        let mut t1 = Tree::open(&app, &req, TING_ID, A, false).unwrap();
        let batch_body = json!({
            "changes": [
                {"op": "check", "path": "/settings.json", "if_match": hash_s},
                {"op": "put", "path": "/todos/c.json", "content": "three"}
            ]
        });
        let out = t1.file_batch(&batch_body).unwrap();
        // Another writer commits /settings.json before t1 commits.
        let mut t2 = Tree::open(&app, &req, TING_ID, A, false).unwrap();
        t2.put("/settings.json", b"changed").unwrap();
        t2.finish(&req, json!({})).unwrap();
        let race = t1.finish(&req, out).unwrap_err();
        assert_eq!(race.0, 409);
        assert_eq!(race.1, "edit_conflict");
        assert!(race.2.contains("/settings.json"));
        // Verify /todos/c.json was not committed.
        let mut check = Tree::open(&app, &req, TING_ID, A, true).unwrap();
        assert!(check.get("/todos/c.json").unwrap().is_none());
    }

    #[test]
    fn duplicate_paths_reserved_paths_and_folders_rejected() {
        let (_dir, app, mut req) = setup();
        req.method = "POST".into();
        req.path = format!("tings/{TING_ID}/files");

        // Duplicate after clean()
        req.body = json!({
            "changes": [
                {"op": "put", "path": "/a/b.txt", "content": "1"},
                {"op": "put", "path": "/a/./b.txt", "content": "2"}
            ]
        });
        assert_eq!(request(&app, &req, TING_ID, A, "files").unwrap_err().0, 422);

        // Reserved virtual paths
        for p in ["/tmp", "/tmp/x", "/.actors", "/.actors/iam-abcde", "/"] {
            req.body = json!({"changes": [{"op": "put", "path": p, "content": "1"}]});
            assert_eq!(request(&app, &req, TING_ID, A, "files").unwrap_err().0, 422);
        }

        // Folder target rejected
        let mut t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
        t.mkdir("/dir", false).unwrap();
        t.finish(&req, json!({})).unwrap();
        for change in [
            json!({"op": "put", "path": "/dir", "content": "x"}),
            json!({"op": "delete", "path": "/dir"}),
            json!({"op": "check", "path": "/dir", "if_match": null}),
        ] {
            req.body = json!({"changes": [change]});
            assert_eq!(request(&app, &req, TING_ID, A, "files").unwrap_err().0, 422);
        }
    }

    #[test]
    fn receipt_digest_distinguishes_method_content_and_conditions() {
        let (_dir, _app, req) = setup();
        let mut r1 = req.clone();
        r1.method = "PUT".into();
        r1.path = format!("tings/{TING_ID}/files/a.txt");
        let mut r2 = r1.clone();
        r2.method = "DELETE".into();
        let mut r3 = r1.clone();
        r3.if_match = Some("\"abc\"".into());
        let mut r4 = r1.clone();
        r4.if_none_match = Some("*".into());

        let d1 = raw_digest(&r1, b"");
        let d2 = raw_digest(&r2, b"");
        let d3 = raw_digest(&r3, b"");
        let d4 = raw_digest(&r4, b"");
        let d5 = raw_digest(&r1, b"x");
        assert_ne!(d1, d2);
        assert_ne!(d1, d3);
        assert_ne!(d1, d4);
        assert_ne!(d1, d5);
        assert_ne!(d3, d4);
    }

    #[test]
    fn duplicate_condition_headers_rejected_without_proof() {
        let (_dir, app, _req) = setup();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer key.test".parse().unwrap());
        headers.insert("x-ting-identity", "test".parse().unwrap());
        headers.append("if-match", "\"aaa\"".parse().unwrap());
        headers.append("if-match", "\"bbb\"".parse().unwrap());
        let uri: Uri = format!("/v1/tings/{TING_ID}/files/a.txt").parse().unwrap();
        let Err(err) = api::parse_raw(&app, Method::PUT, uri, headers, Map::new(), b"hi") else {
            panic!("expected duplicate condition header error");
        };
        assert_eq!(err.0, 422);
    }

    #[test]
    fn archived_resource_and_active_workflow_guards_apply_to_file_batch() {
        let (_dir, app, mut req) = setup();
        req.method = "POST".into();
        req.path = format!("tings/{TING_ID}/files");
        req.body = json!({
            "changes": [
                {"op": "put", "path": "/frozen.txt", "content": "v1"},
                {"op": "put", "path": "/task.md", "content": "work"}
            ]
        });
        request(&app, &req, TING_ID, A, "files").unwrap();

        // Archive /frozen.txt and start a workflow on /task.md.
        req.path = format!("tings/{TING_ID}/resources");
        req.body = json!({"op": "archive", "target": "/frozen.txt"});
        request(&app, &req, TING_ID, A, "resources").unwrap();
        req.body = json!({"op": "workflow", "query": {"kind": "start", "target": "/task.md"}});
        request(&app, &req, TING_ID, A, "resources").unwrap();

        // Overwriting or deleting an archived file fails with 422.
        req.path = format!("tings/{TING_ID}/files");
        req.body = json!({"changes": [{"op": "put", "path": "/frozen.txt", "content": "v2"}]});
        assert_eq!(request(&app, &req, TING_ID, A, "files").unwrap_err().0, 422);
        req.body = json!({"changes": [{"op": "delete", "path": "/frozen.txt"}]});
        assert_eq!(request(&app, &req, TING_ID, A, "files").unwrap_err().0, 422);

        // Deleting a file with an active workflow fails with 409 and commits nothing.
        req.body = json!({
            "changes": [
                {"op": "put", "path": "/collateral.txt", "content": "nope"},
                {"op": "delete", "path": "/task.md"}
            ]
        });
        assert_eq!(request(&app, &req, TING_ID, A, "files").unwrap_err().0, 409);
        let mut check = Tree::open(&app, &req, TING_ID, A, true).unwrap();
        assert!(check.get("/collateral.txt").unwrap().is_none());
        assert!(check.get("/task.md").unwrap().is_some());
    }
}
