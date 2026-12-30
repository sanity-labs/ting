use super::*;
use crate::tree::tests::{A, TING_ID, commit, setup};

fn configure(t: &mut Tree, root: &str) {
    t.mkdir(BASE, true).unwrap();
    t.put(ROOT, root.as_bytes()).unwrap();
}

#[test]
fn adoption_migration_and_revision_recheck() {
    let (_dir, app, r) = setup();
    let open = || Tree::open(&app, &r, TING_ID, A, false).unwrap();
    let mut original = open();
    original.put("/note", b"plain").unwrap();
    original
        .post(vec!["/note".into()], "unstructured".into(), None, None)
        .unwrap();
    commit(&mut original, &r).unwrap();

    let mut stale = open();
    stale.put("/other", b"new").unwrap();
    let mut adopter = open();
    configure(&mut adopter, "note: {$format: json}");
    assert!(commit(&mut adopter, &r).unwrap_err().2.contains("/note"));
    assert!(open().get(ROOT).unwrap().is_none());
    let mut migrate = open();
    configure(&mut migrate, "note: {$format: json}");
    migrate.put("/note", b"{}").unwrap();
    commit(&mut migrate, &r).unwrap();
    assert!(commit(&mut stale, &r).unwrap_err().2.contains("/other"));

    let mut post = open();
    post.post(vec!["/note".into()], "allowed".into(), None, None)
        .unwrap();
    let mut enable = open();
    enable.put(ROOT, b"note: {$addressable: true}").unwrap();
    commit(&mut enable, &r).unwrap();
    commit(&mut post, &r).unwrap();
    let mut delayed = open();
    delayed
        .post(vec!["/note".into()], "blocked".into(), None, None)
        .unwrap();
    let mut disable = open();
    disable.put(ROOT, b"note: {}").unwrap();
    commit(&mut disable, &r).unwrap();
    assert!(
        commit(&mut delayed, &r)
            .unwrap_err()
            .2
            .contains("addressable")
    );
    assert_eq!(
        strings(
            &open().db,
            "SELECT tldr FROM events WHERE type='message' ORDER BY seq",
            []
        )
        .unwrap(),
        ["unstructured", "allowed"]
    );
}

#[test]
fn pending_workflow_start_observes_concurrent_rule_changes() {
    use ting_skills::workflow::Workflow;
    let (_dir, app, r) = setup();
    let open = || Tree::open(&app, &r, TING_ID, A, false).unwrap();
    let mut init = open();
    configure(&mut init, "note: {$workflows: [task]}");
    init.put("/note", b"").unwrap();
    commit(&mut init, &r).unwrap();

    let mut pending = open();
    pending
        .workflow(Workflow::Start {
            target: "/note".into(),
            options: Default::default(),
        })
        .unwrap();
    let mut disable = open();
    disable.put(ROOT, b"note: {}").unwrap();
    commit(&mut disable, &r).unwrap();
    let error = commit(&mut pending, &r).unwrap_err();
    assert_eq!(error.1, "structure");
    assert!(error.2.contains("$workflows: [task]"));
    assert!(
        strings(&open().db, "SELECT id FROM workflow_versions", [])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn concurrent_removals_cannot_empty_a_required_pattern() {
    let (_dir, app, r) = setup();
    let open = || Tree::open(&app, &r, TING_ID, A, false).unwrap();
    let mut init = open();
    configure(
        &mut init,
        "'{slug}.md': {$presence: required}\nindex.md: {}",
    );
    init.put(&child(BASE, "patterns.yaml"), b"slug: '[a-z]+'")
        .unwrap();
    for p in ["/a.md", "/b.md", "/index.md"] {
        init.put(p, b"").unwrap()
    }
    commit(&mut init, &r).unwrap();
    let mut a = open();
    let mut b = open();
    a.stage("/a.md", None).unwrap();
    b.stage("/b.md", None).unwrap();
    commit(&mut a, &r).unwrap();
    let e = commit(&mut b, &r).unwrap_err();
    assert_eq!(e.1, "structure");
    assert!(e.2.contains("{slug}.md"));
    assert!(open().node("/b.md").is_ok());
}

#[test]
fn optional_indirect_recursion_terminates_and_required_cycles_fail() {
    let (_dir, app, r) = setup();
    let open = || Tree::open(&app, &r, TING_ID, A, false).unwrap();
    let mut init = open();
    configure(&mut init, "kb/: {$use: knowledge}");
    init.put(
        &child(BASE, "knowledge.yaml"),
        b"collection/: {$use: collection, $presence: required}",
    )
    .unwrap();
    let collection = child(BASE, "collection.yaml");
    init.put(&collection, b"topic/:\n  kb/: {$use: knowledge}")
        .unwrap();
    init.mkdir("/kb/collection/topic/kb/collection", true)
        .unwrap();
    commit(&mut init, &r).unwrap();
    let mut cycle = open();
    cycle
        .put(
            &collection,
            b"topic/:\n  $presence: required\n  kb/: {$use: knowledge, $presence: required}",
        )
        .unwrap();
    assert!(
        commit(&mut cycle, &r)
            .unwrap_err()
            .2
            .contains("recursive_requirement")
    );
    let mut missing = open();
    missing
        .mkdir("/kb/collection/topic/kb/collection/topic/kb", true)
        .unwrap();
    assert!(
        commit(&mut missing, &r)
            .unwrap_err()
            .2
            .contains("/topic/kb/collection")
    );
}

#[test]
fn ambiguity_literal_priority_and_whole_segments() {
    let (_dir, app, r) = setup();
    let open = || Tree::open(&app, &r, TING_ID, A, false).unwrap();
    let mut init = open();
    configure(
        &mut init,
        "'{word}.md': {}\n'{slug}.md': {}\nindex.md: {$addressable: true}",
    );
    init.put(
        &child(BASE, "patterns.yaml"),
        b"word: '[a-z]+'\nslug: '[a-z0-9]+'",
    )
    .unwrap();
    init.put("/index.md", b"").unwrap();
    init.put("/abc1.md", b"").unwrap();
    init.post(vec!["/index.md".into()], "literal".into(), None, None)
        .unwrap();
    commit(&mut init, &r).unwrap();
    let mut bad = open();
    for p in ["/topic.md", "/topic.md.old", "/1xmd", "/.config/unexpected"] {
        bad.put(p, b"").unwrap()
    }
    let err = commit(&mut bad, &r).unwrap_err();
    let report: Value = serde_json::from_str(&err.2).unwrap();
    assert_eq!(report["findings"].as_array().unwrap().len(), 3);
    assert!(err.2.contains("ambiguous"));
    assert!(!err.2.contains("/.config/unexpected"));
}

#[test]
fn invalid_definitions_are_rejected_before_any_instance_exists() {
    let (_dir, app, r) = setup();
    for root in [
        "$additional: yes",
        "$workflows: task",
        "$workflows: null",
        "x: {$workflows: [1]}",
        "x: {$workflows: [task, task]}",
        "x: {$use: file, $workflows: [taks]}",
        "bad: {$format: xml}",
        "$unknown: true",
        "x/: {$use: ghost}",
        "'{missing}': {}",
        "x: {$presence: maybe}",
        "x: {$kind: folder}",
        "x: {$schema: s.json}",
        "x: {$format: json, $schema: ../outside.json}",
        "x: {$format: markdown, $frontmatter: missing.yaml}",
        "a: {}\na: {}",
        "x/: {$use: file}",
        "x: {$format: json, $schema: s.json}",
    ] {
        let mut t = Tree::open(&app, &r, TING_ID, A, false).unwrap();
        configure(&mut t, root);
        t.put(&child(BASE, "file.yaml"), b"$kind: file").unwrap();
        t.put(&child(BASE, "s.json"), br#"{"$ref":"file:///etc/hosts"}"#)
            .unwrap();
        assert_eq!(commit(&mut t, &r).expect_err(root).1, "structure", "{root}");
    }
}

#[test]
fn incompatible_definitions_name_the_entry_and_keyword() {
    let (_dir, app, r) = setup();
    for (root, expect) in [
        (
            "x: {$kind: file, y: {}}",
            "x: Files cannot have child entries or $additional (y found)",
        ),
        ("x: {$kind: file, $additional: true}", "$kind: file"),
        ("x/: {$kind: file}", "x/: $kind: file contradicts the key"),
        ("x/: {$format: json}", "x/: Folders cannot have $format"),
        (
            "x/: {$schema: s.json, $frontmatter: f.yaml}",
            "Folders cannot have $schema, $frontmatter",
        ),
        (
            "$presence: required",
            "$presence belong on an entry inside a folder",
        ),
        ("$use: file", "$use belong on an entry inside a folder"),
        (
            "d/: {README.md: {$use: file, $format: json}}",
            "d/README.md: $use cannot be combined with $format",
        ),
        (
            "d/: {README.md: {$use: file, extra: {}}}",
            "$use cannot be combined with extra",
        ),
    ] {
        let mut t = Tree::open(&app, &r, TING_ID, A, false).unwrap();
        configure(&mut t, root);
        t.put(&child(BASE, "file.yaml"), b"$kind: file").unwrap();
        let err = commit(&mut t, &r).expect_err(root);
        assert_eq!(err.1, "structure", "{root}");
        assert!(err.2.contains(expect), "{root}: {}", err.2);
    }
}

#[test]
fn identical_schema_revision_reuses_compiled_rules_and_rollback_is_isolated() {
    let (_dir, app, r) = setup();
    let open = || Tree::open(&app, &r, TING_ID, A, false).unwrap();
    let mut init = open();
    configure(&mut init, "data: {$format: yaml, $schema: fields.yaml}");
    let schema = child(BASE, "fields.yaml");
    init.put(&schema, b"type: integer\nminimum: 10").unwrap();
    init.put("/data", b"15").unwrap();
    commit(&mut init, &r).unwrap();
    let cached = || app.structures.0.lock().unwrap()[TING_ID].1.clone();
    let first = cached();
    let mut edit = open();
    edit.put("/data", b"16").unwrap();
    commit(&mut edit, &r).unwrap();
    assert!(Arc::ptr_eq(&first, &cached()));
    let mut broken = open();
    broken.put(&schema, b"type: boolean").unwrap();
    assert!(commit(&mut broken, &r).unwrap_err().2.contains("boolean"));
    let mut edit = open();
    edit.put("/data", b"17").unwrap();
    commit(&mut edit, &r).unwrap();
    let mut bad = open();
    bad.put("/data", b"5").unwrap();
    let e = commit(&mut bad, &r).unwrap_err();
    assert!(e.2.contains("10"));
}

#[test]
fn schema_rejection_and_address_suggestion_share_the_final_tree() {
    let (_dir, app, r) = setup();
    let mut t = Tree::open(&app, &r, TING_ID, A, false).unwrap();
    configure(
        &mut t,
        "issues/:\n  $addressable: true\n  issue.md: {$format: markdown, $frontmatter: schema.json}",
    );
    t.put(
        &child(BASE, "schema.json"),
        br#"{"required":["title"],"properties":{"status":{"enum":["open","closed"]}}}"#,
    )
    .unwrap();
    t.mkdir("/issues", false).unwrap();
    t.put("/issues/issue.md", b"---\r\nstatus: done\r\n---\r\n")
        .unwrap();
    t.post(vec!["/issues/issue.md".into()], "no".into(), None, None)
        .unwrap();
    let err = commit(&mut t, &r).unwrap_err();
    for s in [
        "/title",
        "/status",
        "open",
        "closed",
        "done",
        "--to /issues",
    ] {
        assert!(err.2.contains(s), "{s}: {}", err.2)
    }
    assert!(
        Tree::open(&app, &r, TING_ID, A, false)
            .unwrap()
            .get("/issues")
            .unwrap()
            .is_none()
    );
}
