use super::*;
use crate::tree::tests::{A, TING_ID, setup};

fn call(code: &str, at_ms: i64, resume: Option<Resume>) -> Result<(ExecResult, Option<Pending>)> {
    // Each step has its own database, VFS, interpreter and test runtime. No
    // previous host state can leak across this boundary.
    let (_dir, app, req) = setup();
    let mut t = Tree::open(&app, &req, TING_ID, A, false)?;
    t.put("/tmp/handler.py", code.as_bytes())?;
    t.put("/now", at_ms.to_string().as_bytes())?;
    let fs = Fs(Arc::new(Mutex::new(t)));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = rt.enter();
    handler(&fs, "test", Obj::none(), at_ms, resume)
}

#[test]
fn saves_a_loop_with_python_locals_and_uses_a_fresh_clock_and_fs_on_resume() {
    let script = r#"
from datetime import datetime, timezone
from pathlib import Path
times = []
for i in range(2):
    before = Path('/now').read_text()
    times.append(datetime.now(timezone.utc).second)
    result = decision(
        state={"index": i, "before": before},
        questions={"topic": {"type":"choice","instructions":"Which?","criteria":{"a":"A","b":"B"}}}
    )
    print(i, before, Path('/now').read_text(), result.answers["topic"].probabilities["a"])
print(times)
"#;
    let (r, p) = call(script, 1000, None).unwrap();
    assert_eq!(r.exit_code, 0, "{}", r.stderr);
    assert!(r.stdout.is_empty());
    let mut wait = p.unwrap();
    for i in 0..=1 {
        assert_eq!(wait.operation["kind"], "decision");
        assert_eq!(wait.operation["role"], "decision");
        assert_eq!(wait.operation["state"]["index"], i);
        let resume = Resume {
            checkpoint: wait.checkpoint,
            answer: Ok(json!({"answers":{"topic":{"probabilities":{"a":0.25,"b":0.75}}}})),
        };
        let (r, p) = call(
            "raise RuntimeError('wrong interpreter')",
            2000 + i * 1000,
            Some(resume),
        )
        .unwrap();
        assert_eq!(r.exit_code, 0, "{}", r.stderr);
        if i == 1 {
            assert_eq!(r.stdout.to_string(), "1 2000 3000 0.25\n[1, 2]\n");
            assert!(p.is_none());
            break;
        }
        assert_eq!(r.stdout.to_string(), "0 1000 2000 0.25\n");
        wait = p.unwrap();
    }
}

#[test]
fn resumes_with_a_catchable_host_exception() {
    let (r, p) = call(
        r#"
try:
    custodian(prompt="prompts/librarian.md", role="review", mission="Check references")
except RuntimeError as e:
    print("caught", e)
"#,
        0,
        None,
    )
    .unwrap();
    assert_eq!(r.exit_code, 0, "{}", r.stderr);
    let wait = p.unwrap();
    assert_eq!(wait.operation["mission"], "Check references");
    let (r, p) = call(
        "",
        10,
        Some(Resume {
            checkpoint: wait.checkpoint,
            answer: Err("Unavailable".into()),
        }),
    )
    .unwrap();
    assert_eq!(r.exit_code, 0, "{}", r.stderr);
    assert_eq!(r.stdout.to_string(), "caught Unavailable\n");
    assert!(p.is_none());
}

#[test]
fn shell_can_import_builtins_without_host_modules() {
    let (_dir, app, mut req) = setup();
    let t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
    req.body = json!({"script": r#"monty -c 'from ting import resource
print(resource("/").path)'"#});
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = rt.enter();
    let out = shell::run(t, &req).unwrap();
    assert_eq!(out["exit_code"], 0, "{out}");
    assert_eq!(out["stdout"], "/\n");
}

#[test]
fn memory_limit_still_stops_python() {
    let (r, p) = call("x = 'x' * (34 * 1024 * 1024)", 0, None).unwrap();
    assert_ne!(r.exit_code, 0);
    assert!(r.stderr.contains("MemoryError"), "{}", r.stderr);
    assert!(p.is_none());
}

#[test]
fn handles_missing_files_and_globs_using_the_virtual_root() {
    let (r, p) = call(
        r#"
from pathlib import Path
try:
    Path('/gone').read_text()
except FileNotFoundError:
    print('missing')
print([str(p) for p in Path('/').glob('no?')])
"#,
        0,
        None,
    )
    .unwrap();
    assert_eq!(r.exit_code, 0, "{}", r.stderr);
    assert_eq!(r.stdout.to_string(), "missing\n['/now']\n");
    assert!(p.is_none());
}

#[test]
fn an_unsupported_async_call_cannot_be_masked_by_a_later_shell_command() {
    let (_dir, app, mut req) = setup();
    let t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
    req.body = json!({"script":r#"echo staged > /before; monty -c 'from ting import decision
decision(role="choice", questions={}, state="input")'; true"#});
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _guard = rt.enter();
    let err = shell::run(t, &req).unwrap_err();
    assert!(
        err.2
            .contains("Async operations require a durable invocation"),
        "{err:?}"
    );
    let t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
    assert!(t.original("/before").unwrap().is_none());
}

#[test]
fn rmdir_and_unlink_require_the_right_kind_of_target() {
    let (r, p) = call(
        r#"
from pathlib import Path
file = Path('/now')
folder = Path('/empty')
folder.mkdir()
try:
    file.rmdir()
except NotADirectoryError:
    print(file.read_text())
try:
    folder.unlink()
except IsADirectoryError:
    print(folder.is_dir())
file.unlink()
folder.rmdir()
print(file.exists(), folder.exists())
"#,
        42,
        None,
    )
    .unwrap();
    assert_eq!(r.exit_code, 0, "{}", r.stderr);
    assert_eq!(r.stdout.to_string(), "42\nTrue\nFalse False\n");
    assert!(p.is_none());
}
