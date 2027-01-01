// Slice 4 (invoke and lookup) tests — included by `server/src/services/tests.rs`.

#[allow(clippy::too_many_arguments)]
fn signed_headers_with_key(
    addr: SocketAddr,
    method: &str,
    target: &str,
    token: &str,
    identity: &str,
    key: &Ed25519KeyPair,
    idempotency_key: Option<&str>,
    body: &[u8],
) -> Vec<(String, String)> {
    let keys = ting_proof::public_keys(key, [7u8; 32]);
    let auth = format!("Bearer {token}");
    let created = now() as u64 / 1000;
    let nonce = random_nonce();
    let mut map = BTreeMap::from([
        ("authorization", auth),
        ("x-ting-identity", identity.to_owned()),
        ("x-ting-keys", keys),
        ("content-digest", ting_proof::digest_header(body)),
    ]);
    if let Some(ik) = idempotency_key {
        map.insert("idempotency-key", ik.to_owned());
    }
    let req = ting_proof::Request {
        method,
        authority: &addr.to_string(),
        target,
    };
    let (input, sig) = req.sign(|k| map.get(k).map(String::as_str), key, created, &nonce);
    let mut headers: Vec<(String, String)> =
        map.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    headers.push(("signature-input".into(), input));
    headers.push(("signature".into(), sig));
    headers
}

impl WsClient {
    async fn assert_no_frame(&mut self, wait: Duration) {
        let res = tokio::time::timeout(wait, self.recv_event()).await;
        assert!(
            res.is_err(),
            "expected ZERO frames on service socket, but received {:?}",
            res.unwrap()
        );
    }
}

fn spawn_command_declare_json(id: u64) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "declare",
        "params": {
            "commands": [
                {
                    "name": "spawn",
                    "doc": "Start an agent with a brief.\n\nReplies at once.",
                    "params": [
                        {"name": "name", "type": "text", "required": true},
                        {"name": "brief", "type": "text", "required": true},
                        {"name": "role", "type": "enum", "required": false, "values": ["worker", "reviewer"]},
                        {"name": "priority", "type": "number", "required": false},
                        {"name": "dry-run", "type": "flag", "required": false}
                    ]
                },
                {
                    "name": "status",
                    "doc": "Check agent status.",
                    "params": [
                        {"name": "name", "type": "text", "required": true}
                    ]
                }
            ]
        }
    })
    .to_string()
}

async fn declare_default(ws: &mut WsClient, id: u64) -> String {
    ws.send_text(&spawn_command_declare_json(id)).await;
    let ack = ws.recv_json().await;
    assert_eq!(ack["id"], id);
    ack["result"]["revision"].as_str().unwrap().to_owned()
}

fn assert_payload_free_504(status: u16, body: &Value) {
    assert_eq!(status, 504, "expected 504 outcome_unknown, got {status}: {body}");
    let obj = body.as_object().expect("504 body must be JSON object");
    assert_eq!(obj.len(), 2, "504 body must be payload-free: {body}");
    assert_eq!(obj.get("error").and_then(Value::as_str), Some("outcome_unknown"));
    assert!(obj.get("message").and_then(Value::as_str).is_some_and(|s| !s.is_empty()));
    assert!(obj.get("service").is_none());
    assert!(obj.get("state").is_none());
    assert!(obj.get("text").is_none());
    assert!(obj.get("command").is_none());
}

fn invoke_body(ting: &str, service: &str, cmd: &str, rev: &str, args: Value) -> Vec<u8> {
    json!({
        "ref": format!("{ting}/{service}/{cmd}@{rev}"),
        "args": args,
    })
    .to_string()
    .into_bytes()
}

const KEY_1: &str = "Qm3vT8kLp2XcR7nW4yZa9B";
const KEY_2: &str = "Hn7pW2mKv5YdQ8xB3cJf4E";

async fn post_invoke_signed(
    addr: SocketAddr,
    ting: &str,
    token: &str,
    identity: &str,
    kp: &Ed25519KeyPair,
    key: &str,
    body: &[u8],
) -> (u16, String, Vec<u8>, Value) {
    let path = format!("/v1/tings/{ting}/commands");
    let hdrs = signed_headers_with_key(addr, "POST", &path, token, identity, kp, Some(key), body);
    http_raw(addr, "POST", &path, &hdrs, body).await
}

async fn get_lookup_signed(
    addr: SocketAddr,
    ting: &str,
    service: &str,
    key: &str,
    token: &str,
    identity: &str,
    kp: &Ed25519KeyPair,
) -> (u16, String, Vec<u8>, Value) {
    let path = format!("/v1/tings/{ting}/services/{service}/calls/{key}");
    let hdrs = signed_headers(addr, "GET", &path, token, identity, kp, b"");
    http_raw(addr, "GET", &path, &hdrs, b"").await
}

#[tokio::test]
async fn invoke_and_lookup_happy_paths_errors_refusals_slugs_and_privacy() {
    let (h, svc_kp, caller_kp) = start().await;
    let caller_kp = Arc::new(caller_kp);

    // Give t-12345 a slug and rename it so `old-ting` is a deprecated slug.
    {
        let db = h.app.db().unwrap();
        db.execute("UPDATE tings SET slug='new-ting' WHERE id='t-12345'", [])
            .unwrap();
        db.execute(
            "INSERT INTO ting_slugs(slug,ting_id,created_ms) VALUES('old-ting','t-12345',1),('new-ting','t-12345',2)",
            [],
        )
        .unwrap();
        // Add a legacy unkeyed caller IAM joined to t-12345.
        db.execute(
            "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys)
             VALUES('legacy-1','iam-leg01','default','identity','legacy:caller-1','Legacy','','agent',NULL)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO joined_tings(agent_id,ting_id,epoch) VALUES('iam-leg01','t-12345','ep-leg-1')",
            [],
        )
        .unwrap();
        // Add an archived ting where both caller & service are joined.
        db.execute(
            "INSERT INTO tings(id,title,description,state,slug) VALUES('t-arch1','Archived','','archived','arch-ting')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO ting_slugs(slug,ting_id,created_ms) VALUES('arch-ting','t-arch1',1)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO joined_tings(agent_id,ting_id,epoch)
             VALUES('iam-def23','t-arch1','ep-a1'),('iam-k2p9x','t-arch1','ep-a2')",
            [],
        )
        .unwrap();
        // Add a second live ting where only caller is joined (service is NOT a member).
        db.execute(
            "INSERT INTO tings(id,title,description,state) VALUES('t-other','Other','','live')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO joined_tings(agent_id,ting_id,epoch) VALUES('iam-def23','t-other','ep-o1')",
            [],
        )
        .unwrap();
    }

    let mut ws = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    let rev = declare_default(&mut ws, 1).await;

    // 1. All 5 CallResult states (accepted, done, started, failed, stranded) + monotone IDs
    let call_states = [
        json!({"state": "accepted", "command": "spawn", "text": "Starting nova."}),
        json!({"state": "done", "command": "spawn", "text": "Completed nova."}),
        json!({"state": "started", "command": "spawn"}),
        json!({"state": "failed", "command": "spawn", "step": "launch", "text": "Disk full"}),
        json!({"state": "stranded", "command": "spawn"}),
    ];
    let mut expected_rpc_id = 0u64;
    for reply_val in &call_states {
        expected_rpc_id += 1;
        let body = invoke_body(
            "t-12345",
            "iam-k2p9x",
            "spawn",
            &rev,
            json!({"name": "nova", "brief": "Summarize /README.md", "role": "reviewer", "priority": 2, "dry-run": true}),
        );
        let addr = h.addr;
        let kp_seed = caller_kp.clone();
        let req_task = tokio::spawn(async move {
            post_invoke_signed(addr, "t-12345", TOK_2, "claude:caller-1", &kp_seed, KEY_1, &body).await
        });
        let rpc = ws.recv_json().await;
        assert_eq!(rpc["jsonrpc"], "2.0");
        assert_eq!(rpc["id"], expected_rpc_id);
        assert_eq!(rpc["method"], "invoke");
        assert_eq!(rpc["params"]["ting"], "t-12345");
        assert_eq!(rpc["params"]["caller"], "iam-def23");
        assert_eq!(rpc["params"]["key"], KEY_1);
        assert_eq!(rpc["params"]["command"], "spawn");
        assert_eq!(rpc["params"]["revision"], rev);
        assert_eq!(rpc["params"]["args"]["name"], "nova");
        assert_eq!(rpc["params"]["args"]["priority"], 2);
        assert_eq!(rpc["params"]["args"]["dry-run"], true);
        ws.send_text(
            &json!({"jsonrpc": "2.0", "id": expected_rpc_id, "result": reply_val}).to_string(),
        )
        .await;
        let (st, _, _, resp) = req_task.await.unwrap();
        assert_eq!(st, 200);
        assert_eq!(resp, *reply_val);
    }

    // 2. All 5 LookupResult states (started, done, failed, stranded, none)
    let lookup_states = [
        json!({"state": "started", "command": "spawn"}),
        json!({"state": "done", "command": "spawn", "text": "Finished."}),
        json!({"state": "failed", "command": "spawn", "step": "run", "text": "Timeout"}),
        json!({"state": "stranded", "command": "spawn"}),
        json!({"state": "none"}),
    ];
    for reply_val in &lookup_states {
        expected_rpc_id += 1;
        let addr = h.addr;
        let kp_seed = caller_kp.clone();
        let req_task = tokio::spawn(async move {
            get_lookup_signed(
                addr,
                "t-12345",
                "iam-k2p9x",
                KEY_1,
                TOK_2,
                "claude:caller-1",
                &kp_seed,
            )
            .await
        });
        let rpc = ws.recv_json().await;
        assert_eq!(rpc["id"], expected_rpc_id);
        assert_eq!(rpc["method"], "lookup");
        assert_eq!(
            rpc["params"],
            json!({"ting": "t-12345", "caller": "iam-def23", "key": KEY_1})
        );
        ws.send_text(
            &json!({"jsonrpc": "2.0", "id": expected_rpc_id, "result": reply_val}).to_string(),
        )
        .await;
        let (st, head, _, resp) = req_task.await.unwrap();
        assert_eq!(st, 200);
        assert!(
            head.to_ascii_lowercase().contains("cache-control: no-store"),
            "lookup response must set Cache-Control: no-store, got:\n{head}"
        );
        assert_eq!(resp, *reply_val);
    }

    // 2b. Signed non-empty lookup body is refused with 422 invalid_input before handoff
    // (without deserializing into Call.body), restricted tokens still get 403, and ordinary
    // empty-body lookup continues working.
    {
        let handoffs_before = h.app.services.handoff_count_for_test();
        let lookup_path = format!("/v1/tings/t-12345/services/iam-k2p9x/calls/{KEY_1}");
        for payload in [
            br#"{"huge":[1,2,3,4,5]}"#.as_slice(),
            b"not-even-json".as_slice(),
        ] {
            let hdrs = signed_headers(
                h.addr,
                "GET",
                &lookup_path,
                TOK_2,
                "claude:caller-1",
                &caller_kp,
                payload,
            );
            let (st, head, _, resp) = http_raw(h.addr, "GET", &lookup_path, &hdrs, payload).await;
            assert_eq!(st, 422, "non-empty lookup body must be 422: {resp}");
            assert_eq!(resp["error"], "invalid_input");
            assert!(
                head.to_ascii_lowercase().contains("cache-control: no-store"),
                "lookup error response must also set Cache-Control: no-store, got:\n{head}"
            );
        }
        // Restricted token with signed non-empty lookup body must still get 403 forbidden.
        let rtok_body = issue_restricted_token(
            h.addr,
            TOK_2,
            json!({"tings": ["t-12345"], "identity": "claude:caller-1"}),
        )
        .await;
        let payload = br#"{"nested":{"a":1}}"#;
        let rhdrs = signed_headers(
            h.addr,
            "GET",
            &lookup_path,
            &rtok_body,
            "claude:caller-1",
            &caller_kp,
            payload,
        );
        let (st_r, _, _, resp_r) = http_raw(h.addr, "GET", &lookup_path, &rhdrs, payload).await;
        assert_eq!(st_r, 403, "restricted lookup with body must stay 403: {resp_r}");
        assert_eq!(resp_r["error"], "forbidden");
        assert_eq!(
            h.app.services.handoff_count_for_test(),
            handoffs_before,
            "non-empty lookup bodies must never reach writer handoff"
        );
        ws.assert_no_frame(Duration::from_millis(60)).await;

        // Ordinary empty-body lookup continues working normally afterward.
        expected_rpc_id += 1;
        let addr = h.addr;
        let kp_seed = caller_kp.clone();
        let ok_task = tokio::spawn(async move {
            get_lookup_signed(addr, "t-12345", "iam-k2p9x", KEY_1, TOK_2, "claude:caller-1", &kp_seed)
                .await
        });
        let rpc = ws.recv_json().await;
        assert_eq!(rpc["id"], expected_rpc_id);
        assert_eq!(rpc["method"], "lookup");
        ws.send_text(
            &json!({"jsonrpc": "2.0", "id": expected_rpc_id, "result": {"state": "none"}})
                .to_string(),
        )
        .await;
        let (st_ok, head_ok, _, resp_ok) = ok_task.await.unwrap();
        assert_eq!(st_ok, 200);
        assert!(head_ok.to_ascii_lowercase().contains("cache-control: no-store"));
        assert_eq!(resp_ok, json!({"state": "none"}));
    }

    // 3. Service errors (1001, 1002, 1003, 2001, and -32602 with current pin) -> HTTP 502 service_error
    let service_errors = [
        json!({"code": 1001, "message": "Claim store is unavailable", "data": {"name": "claims_unavailable"}}),
        json!({"code": 1002, "message": "Key already used with other arguments", "data": {"name": "key_reused"}}),
        json!({"code": 1003, "message": "Claim store is full", "data": {"name": "claims_full"}}),
        json!({"code": 2001, "message": "No agent named vega", "data": {"name": "no_such_agent"}}),
        json!({"code": -32602, "message": "Invalid invoke parameters"}),
    ];
    for err_val in &service_errors {
        expected_rpc_id += 1;
        let body = invoke_body("t-12345", "iam-k2p9x", "status", &rev, json!({"name": "vega"}));
        let addr = h.addr;
        let kp_seed = caller_kp.clone();
        let req_task = tokio::spawn(async move {
            post_invoke_signed(addr, "t-12345", TOK_2, "claude:caller-1", &kp_seed, KEY_2, &body).await
        });
        let rpc = ws.recv_json().await;
        assert_eq!(rpc["id"], expected_rpc_id);
        ws.send_text(
            &json!({"jsonrpc": "2.0", "id": expected_rpc_id, "error": err_val}).to_string(),
        )
        .await;
        let (st, _, _, resp) = req_task.await.unwrap();
        assert_eq!(st, 502, "expected 502 for {err_val}: {resp}");
        assert_eq!(resp["error"], "service_error");
        assert_eq!(resp["service"], *err_val);
    }

    // 4. Legacy unkeyed caller IAM can invoke and lookup without proof (spec §3).
    {
        expected_rpc_id += 1;
        let body = invoke_body("t-12345", "iam-k2p9x", "status", &rev, json!({"name": "nova"}));
        let addr = h.addr;
        let req_task = tokio::spawn(async move {
            http_raw(
                addr,
                "POST",
                "/v1/tings/t-12345/commands",
                &[
                    ("Authorization".into(), format!("Bearer {TOK_2}")),
                    ("X-Ting-Identity".into(), "legacy:caller-1".into()),
                    ("Idempotency-Key".into(), KEY_1.into()),
                ],
                &body,
            )
            .await
        });
        let rpc = ws.recv_json().await;
        assert_eq!(rpc["id"], expected_rpc_id);
        assert_eq!(rpc["params"]["caller"], "iam-leg01");
        ws.send_text(
            &json!({"jsonrpc": "2.0", "id": expected_rpc_id, "result": {"state": "done", "command": "status", "text": "ok"}}).to_string(),
        )
        .await;
        let (st, _, _, resp) = req_task.await.unwrap();
        assert_eq!(st, 200);
        assert_eq!(resp["state"], "done");
    }

    // 5. Deprecated slug works on invoke/lookup (warning on 200, suppressed on error).
    {
        expected_rpc_id += 1;
        let body = invoke_body("t-12345", "iam-k2p9x", "status", &rev, json!({"name": "nova"}));
        let addr = h.addr;
        let kp_seed = caller_kp.clone();
        let req_task = tokio::spawn(async move {
            post_invoke_signed(addr, "old-ting", TOK_2, "claude:caller-1", &kp_seed, KEY_1, &body).await
        });
        let rpc = ws.recv_json().await;
        assert_eq!(rpc["id"], expected_rpc_id);
        assert_eq!(rpc["params"]["ting"], "t-12345");
        ws.send_text(
            &json!({"jsonrpc": "2.0", "id": expected_rpc_id, "result": {"state": "done", "command": "status", "text": "ok"}}).to_string(),
        )
        .await;
        let (st, head, _, _) = req_task.await.unwrap();
        assert_eq!(st, 200);
        assert!(head.to_ascii_lowercase().contains("x-ting-warning:"));

        // On 409 error via deprecated slug, x-ting-warning is suppressed.
        let stale_body = invoke_body(
            "t-12345",
            "iam-k2p9x",
            "status",
            "Kp9mN2xQr4Ts7Vw1Yz3BcD",
            json!({"name": "nova"}),
        );
        let (st, head, _, resp) = post_invoke_signed(
            h.addr,
            "old-ting",
            TOK_2,
            "claude:caller-1",
            &caller_kp,
            KEY_1,
            &stale_body,
        )
        .await;
        assert_eq!(st, 409);
        assert_eq!(resp["error"], "declaration_changed");
        assert!(!head.to_ascii_lowercase().contains("x-ting-warning:"));
    }

    // 6. All pre-send refusals (assert ZERO frames sent to service socket!):
    // 6a. Restricted token -> 403 forbidden even with malformed JSON or deprecated slug (fixture 40)
    let rtok = issue_restricted_token(
        h.addr,
        TOK_2,
        json!({"tings": "*", "actions": "*", "identity": "*"}),
    )
    .await;
    let (st, head, _, resp) = post_invoke_signed(
        h.addr,
        "old-ting",
        &rtok,
        "claude:caller-1",
        &caller_kp,
        KEY_1,
        b"{not valid json",
    )
    .await;
    assert_eq!(st, 403);
    assert_eq!(resp["error"], "forbidden");
    assert!(!head.to_ascii_lowercase().contains("x-ting-warning:"));

    let (st, _, _, resp) = get_lookup_signed(
        h.addr,
        "old-ting",
        "iam-k2p9x",
        KEY_1,
        &rtok,
        "claude:caller-1",
        &caller_kp,
    )
    .await;
    assert_eq!(st, 403);
    assert_eq!(resp["error"], "forbidden");

    // 6b. 404 not_found: absent ting, archived ting (and via slug), unjoined service, offline service, unknown command (fixture 41)
    for (path_ting, ref_ting, svc_id, cmd) in [
        ("t-99999", "t-99999", "iam-k2p9x", "status"),
        ("t-arch1", "t-arch1", "iam-k2p9x", "status"),
        ("arch-ting", "t-arch1", "iam-k2p9x", "status"),
        ("t-other", "t-other", "iam-k2p9x", "status"),
        ("t-12345", "t-12345", "iam-ghost", "status"),
        ("t-12345", "t-12345", "iam-k2p9x", "no-such-cmd"),
    ] {
        let b = invoke_body(ref_ting, svc_id, cmd, &rev, json!({"name": "nova"}));
        let (st, head, _, resp) = post_invoke_signed(
            h.addr,
            path_ting,
            TOK_2,
            "claude:caller-1",
            &caller_kp,
            KEY_1,
            &b,
        )
        .await;
        assert_eq!(st, 404, "expected 404 for ({path_ting}, {svc_id}, {cmd}): {resp}");
        assert_eq!(resp["error"], "not_found");
        assert!(!head.to_ascii_lowercase().contains("x-ting-warning:"));
    }
    let (st, _, _, resp) = get_lookup_signed(
        h.addr,
        "t-arch1",
        "iam-k2p9x",
        KEY_1,
        TOK_2,
        "claude:caller-1",
        &caller_kp,
    )
    .await;
    assert_eq!(st, 404);
    assert_eq!(resp["error"], "not_found");

    // 6c. 413 too_large: encoded invoke frame > 128 KiB (fixture 43)
    let big_brief = "a".repeat(ting_services::MAX_FRAME_BYTES);
    let big_body = invoke_body(
        "t-12345",
        "iam-k2p9x",
        "spawn",
        &rev,
        json!({"name": "nova", "brief": big_brief}),
    );
    let (st, _, _, resp) = post_invoke_signed(
        h.addr,
        "t-12345",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        KEY_1,
        &big_body,
    )
    .await;
    assert_eq!(st, 413);
    assert_eq!(resp["error"], "too_large");

    // 6d. 422 invalid_args: enum (lists allowed values!), missing required, unknown param, wrong type,
    //     duplicate key inside args, unsafe/beyond-range integer inside args (fixtures 44, 45, 46, 57)
    let bad_enum = invoke_body(
        "t-12345",
        "iam-k2p9x",
        "spawn",
        &rev,
        json!({"name": "nova", "brief": "hi", "role": "admin"}),
    );
    let (st, _, _, resp) = post_invoke_signed(
        h.addr,
        "t-12345",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        KEY_1,
        &bad_enum,
    )
    .await;
    assert_eq!(st, 422);
    assert_eq!(resp["error"], "invalid_args");
    let msg = resp["message"].as_str().unwrap();
    assert!(msg.contains("worker") && msg.contains("reviewer"), "enum error must list values: {msg}");

    for raw_bad_args in [
        invoke_body("t-12345", "iam-k2p9x", "spawn", &rev, json!({"name": "nova"})),
        invoke_body("t-12345", "iam-k2p9x", "spawn", &rev, json!({"name": "nova", "brief": "hi", "extra": 1})),
        invoke_body("t-12345", "iam-k2p9x", "spawn", &rev, json!({"name": "nova", "brief": "hi", "dry-run": "yes"})),
        format!(r#"{{"ref":"t-12345/iam-k2p9x/spawn@{rev}","args":{{"name":"nova","name":"vega","brief":"hi"}}}}"#).into_bytes(),
        format!(r#"{{"ref":"t-12345/iam-k2p9x/spawn@{rev}","args":{{"name":"nova","brief":"hi","priority":9007199254740993}}}}"#).into_bytes(),
        format!(r#"{{"ref":"t-12345/iam-k2p9x/spawn@{rev}","args":{{"name":"nova","brief":"hi","priority":18446744073709551617}}}}"#).into_bytes(),
    ] {
        let (st, _, _, resp) = post_invoke_signed(
            h.addr,
            "t-12345",
            TOK_2,
            "claude:caller-1",
            &caller_kp,
            KEY_1,
            &raw_bad_args,
        )
        .await;
        assert_eq!(st, 422, "expected 422 invalid_args for {}: {resp}", String::from_utf8_lossy(&raw_bad_args));
        assert_eq!(resp["error"], "invalid_args");
    }

    // 6e. 422 invalid_input: bad key, bad lookup key, duplicate key header (unsigned & signed),
    //     path mismatch, malformed JSON, duplicate top-level key, unknown top-level field (fixtures 47-52)
    let ok_body = invoke_body("t-12345", "iam-k2p9x", "status", &rev, json!({"name": "nova"}));
    let (st, _, _, resp) = post_invoke_signed(
        h.addr,
        "t-12345",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        "too-short",
        &ok_body,
    )
    .await;
    assert_eq!(st, 422);
    assert_eq!(resp["error"], "invalid_input");

    let (st, _, _, resp) = get_lookup_signed(
        h.addr,
        "t-12345",
        "iam-k2p9x",
        "Qm3vT8kLp2XcR7nW4yZa9!",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
    )
    .await;
    assert_eq!(st, 422);
    assert_eq!(resp["error"], "invalid_input");

    // Duplicate Idempotency-Key header (unsigned legacy caller AND signed keyed caller!)
    let (st, _, _, resp) = http_raw(
        h.addr,
        "POST",
        "/v1/tings/t-12345/commands",
        &[
            ("Authorization".into(), format!("Bearer {TOK_2}")),
            ("X-Ting-Identity".into(), "legacy:caller-1".into()),
            ("Idempotency-Key".into(), KEY_1.into()),
            ("Idempotency-Key".into(), KEY_2.into()),
        ],
        &ok_body,
    )
    .await;
    assert_eq!(st, 422);
    assert_eq!(resp["error"], "invalid_input");

    let mut dup_signed_hdrs = signed_headers_with_key(
        h.addr,
        "POST",
        "/v1/tings/t-12345/commands",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        Some(KEY_1),
        &ok_body,
    );
    dup_signed_hdrs.push(("idempotency-key".into(), KEY_2.into()));
    let (st, _, _, resp) = http_raw(
        h.addr,
        "POST",
        "/v1/tings/t-12345/commands",
        &dup_signed_hdrs,
        &ok_body,
    )
    .await;
    assert_eq!(st, 422);
    assert_eq!(resp["error"], "invalid_input");

    for raw_bad_input in [
        invoke_body("t-99999", "iam-k2p9x", "status", &rev, json!({"name": "nova"})),
        b"{broken json".to_vec(),
        b"[1, 2, 3]".to_vec(),
        format!(r#"{{"ref":"t-12345/iam-k2p9x/status@{rev}","ref":"t-12345/iam-k2p9x/spawn@{rev}","args":{{"name":"nova"}}}}"#).into_bytes(),
        format!(r#"{{"ref":"t-12345/iam-k2p9x/status@{rev}","args":{{"name":"nova"}},"extra":true}}"#).into_bytes(),
    ] {
        let (st, _, _, resp) = post_invoke_signed(
            h.addr,
            "t-12345",
            TOK_2,
            "claude:caller-1",
            &caller_kp,
            KEY_1,
            &raw_bad_input,
        )
        .await;
        assert_eq!(st, 422, "expected 422 invalid_input for {}: {resp}", String::from_utf8_lossy(&raw_bad_input));
        assert_eq!(resp["error"], "invalid_input");
    }

    // Assert NONE of the refusals sent any frame to the service socket.
    ws.assert_no_frame(Duration::from_millis(80)).await;

    // 7. Privacy: calls never create ting messages or events (spec §7).
    let (st, _, _, msgs) = http_raw(
        h.addr,
        "GET",
        "/v1/tings/t-12345/messages",
        &signed_headers(
            h.addr,
            "GET",
            "/v1/tings/t-12345/messages",
            TOK_2,
            "claude:caller-1",
            &caller_kp,
            b"",
        ),
        b"",
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(msgs["items"].as_array().unwrap().len(), 0);

    assert_eq!(h.app.services.pending_counts_for_test(), (0, 0, 0, 0));
    assert_eq!(h.app.services.active_pending_len("iam-k2p9x"), 0);
    drop(ws);
}

#[tokio::test]
async fn invalid_replies_unambiguous_id_correlation_late_duplicate_timeout_and_disconnect() {
    let (h, svc_kp, caller_kp) = start_with(TestConfig {
        service: ServiceConfig {
            call_timeout: Duration::from_millis(250),
            ..ServiceConfig::default()
        },
        live: live::LiveLimits::default(),
    })
    .await;
    let caller_kp = Arc::new(caller_kp);

    let mut ws = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    let rev = declare_default(&mut ws, 1).await;

    // 1. Invalid invoke replies (wrong command, disallowed state 'none', missing step,
    //    extra field, disallowed error code 9999, 1001 missing data.name, both result & error) -> 504
    let bad_invoke_replies = [
        r#"{"jsonrpc":"2.0","id":ID,"result":{"state":"done","command":"status","text":"wrong"}}"#,
        r#"{"jsonrpc":"2.0","id":ID,"result":{"state":"none"}}"#,
        r#"{"jsonrpc":"2.0","id":ID,"result":{"state":"failed","command":"spawn","text":"no step"}}"#,
        r#"{"jsonrpc":"2.0","id":ID,"result":{"state":"done","command":"spawn","text":"ok","extra":1}}"#,
        r#"{"jsonrpc":"2.0","id":ID,"error":{"code":9999,"message":"bad code"}}"#,
        r#"{"jsonrpc":"2.0","id":ID,"error":{"code":1001,"message":"no data"}}"#,
        r#"{"jsonrpc":"2.0","id":ID,"result":{"state":"done","command":"spawn","text":"ok"},"error":{"code":-32602,"message":"both"}}"#,
    ];
    for template in bad_invoke_replies {
        let body = invoke_body(
            "t-12345",
            "iam-k2p9x",
            "spawn",
            &rev,
            json!({"name": "nova", "brief": "hi"}),
        );
        let addr = h.addr;
        let kp_seed = caller_kp.clone();
        let req_task = tokio::spawn(async move {
            post_invoke_signed(addr, "t-12345", TOK_2, "claude:caller-1", &kp_seed, KEY_1, &body).await
        });
        let rpc = ws.recv_json().await;
        let id = rpc["id"].as_u64().unwrap();
        ws.send_text(&template.replace("ID", &id.to_string())).await;
        let (st, _, _, resp) = req_task.await.unwrap();
        assert_payload_free_504(st, &resp);
    }

    // 2. Invalid lookup reply: state 'accepted' not allowed on lookup (fixture 56) -> 504
    {
        let addr = h.addr;
        let kp_seed = caller_kp.clone();
        let req_task = tokio::spawn(async move {
            get_lookup_signed(addr, "t-12345", "iam-k2p9x", KEY_1, TOK_2, "claude:caller-1", &kp_seed)
                .await
        });
        let rpc = ws.recv_json().await;
        let id = rpc["id"].as_u64().unwrap();
        ws.send_text(
            &json!({"jsonrpc":"2.0","id":id,"result":{"state":"accepted","command":"spawn","text":"bad"}}).to_string(),
        )
        .await;
        let (st, _, _, resp) = req_task.await.unwrap();
        assert_payload_free_504(st, &resp);
    }

    // 3. Unambiguous-ID correlation vs duplicate-ID drop across two concurrent calls!
    {
        let body = invoke_body("t-12345", "iam-k2p9x", "status", &rev, json!({"name": "a"}));
        let (addr, s1, s2) = (h.addr, caller_kp.clone(), caller_kp.clone());
        let b1 = body.clone();
        let b2 = body.clone();
        let t1 = tokio::spawn(async move {
            post_invoke_signed(addr, "t-12345", TOK_2, "claude:caller-1", &s1, KEY_1, &b1).await
        });
        let rpc1 = ws.recv_json().await;
        let id1 = rpc1["id"].as_u64().unwrap();
        let t2 = tokio::spawn(async move {
            post_invoke_signed(addr, "t-12345", TOK_2, "claude:caller-1", &s2, KEY_2, &b2).await
        });
        let rpc2 = ws.recv_json().await;
        let id2 = rpc2["id"].as_u64().unwrap();
        assert!(id2 > id1);

        // Send a response with DUPLICATE top-level "id" (ambiguous!) -> must be dropped
        // without corrupting EITHER id1 or id2.
        ws.send_text(&format!(
            r#"{{"jsonrpc":"2.0","id":{id1},"id":{id2},"result":{{"state":"done","command":"status","text":"ambiguous"}}}}"#
        ))
        .await;
        // Send an unknown ID response -> silently dropped.
        ws.send_text(
            r#"{"jsonrpc":"2.0","id":999999,"result":{"state":"done","command":"status","text":"ghost"}}"#,
        )
        .await;

        // Send a duplicate-key response inside `result` with UNAMBIGUOUS `id: id1` ->
        // resolves ONLY id1 as 504, leaving id2 intact!
        ws.send_text(&format!(
            r#"{{"jsonrpc":"2.0","id":{id1},"result":{{"state":"done","state":"done","command":"status","text":"dup"}}}}"#
        ))
        .await;
        let (st1, _, _, r1) = t1.await.unwrap();
        assert_payload_free_504(st1, &r1);

        // Send valid reply for id2 PLUS a duplicate second reply for id2 -> id2 succeeds once!
        ws.send_text(
            &json!({"jsonrpc":"2.0","id":id2,"result":{"state":"done","command":"status","text":"winner"}}).to_string(),
        )
        .await;
        ws.send_text(
            &json!({"jsonrpc":"2.0","id":id2,"result":{"state":"done","command":"status","text":"late-dup"}}).to_string(),
        )
        .await;
        let (st2, _, _, r2) = t2.await.unwrap();
        assert_eq!(st2, 200);
        assert_eq!(r2["text"], "winner");
    }

    // 4. Call timeout (fixture 54) -> payload-free 504, late reply dropped, counts return to 0.
    {
        let body = invoke_body("t-12345", "iam-k2p9x", "status", &rev, json!({"name": "slow"}));
        let addr = h.addr;
        let kp_seed = caller_kp.clone();
        let req_task = tokio::spawn(async move {
            post_invoke_signed(addr, "t-12345", TOK_2, "claude:caller-1", &kp_seed, KEY_1, &body).await
        });
        let rpc = ws.recv_json().await;
        let id = rpc["id"].as_u64().unwrap();
        let (st, _, _, resp) = req_task.await.unwrap();
        assert_payload_free_504(st, &resp);
        // Late reply arrives after timeout -> silently dropped, socket remains healthy.
        ws.send_text(
            &json!({"jsonrpc":"2.0","id":id,"result":{"state":"done","command":"status","text":"too late"}}).to_string(),
        )
        .await;
        wait_for(Duration::from_secs(2), || {
            h.app.services.pending_counts_for_test() == (0, 0, 0, 0)
                && h.app.services.active_pending_len("iam-k2p9x") == 0
        })
        .await;
    }

    // 5. Service disconnect mid-call -> immediate payload-free 504, counts reclaimed.
    {
        let body = invoke_body("t-12345", "iam-k2p9x", "status", &rev, json!({"name": "drop"}));
        let addr = h.addr;
        let kp_seed = caller_kp.clone();
        let req_task = tokio::spawn(async move {
            post_invoke_signed(addr, "t-12345", TOK_2, "claude:caller-1", &kp_seed, KEY_1, &body).await
        });
        let _rpc = ws.recv_json().await;
        drop(ws);
        let (st, _, _, resp) = req_task.await.unwrap();
        assert_payload_free_504(st, &resp);
        wait_for(Duration::from_secs(2), || {
            h.app.services.pending_counts_for_test() == (0, 0, 0, 0)
                && h.app.services.active_count() == 0
        })
        .await;
    }
}

#[tokio::test]
async fn crossed_redeclaration_serializes_wire_and_withholds_result_and_error() {
    let (h, svc_kp, caller_kp) = start().await;
    let caller_kp = Arc::new(caller_kp);
    let mut ws = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    let rev_a = declare_default(&mut ws, 1).await;

    // Case 15: crossed redeclare where provider dispatches rev A and replies `accepted` -> 504.
    let body = invoke_body(
        "t-12345",
        "iam-k2p9x",
        "spawn",
        &rev_a,
        json!({"name": "nova", "brief": "Summarize /README.md"}),
    );
    let addr = h.addr;
    let kp_seed = caller_kp.clone();
    let b1 = body.clone();
    let t1 = tokio::spawn(async move {
        post_invoke_signed(addr, "t-12345", TOK_2, "claude:caller-1", &kp_seed, KEY_1, &b1).await
    });
    let rpc1 = ws.recv_json().await;
    let id1 = rpc1["id"].as_u64().unwrap();
    assert_eq!(rpc1["params"]["revision"], rev_a);

    // Service redeclares to rev B BEFORE replying to id1.
    let rev_b = declare_default(&mut ws, 2).await;
    assert_ne!(rev_a, rev_b);

    // Now service replies `accepted` to id1; tingd MUST withhold it at Step 4!
    ws.send_text(
        &json!({"jsonrpc":"2.0","id":id1,"result":{"state":"accepted","command":"spawn","text":"Starting nova."}}).to_string(),
    )
    .await;
    let (st, _, _, resp) = t1.await.unwrap();
    assert_payload_free_504(st, &resp);

    // Case 16: crossed redeclare where provider refuses rev B with JSON-RPC -32602 ->
    // tingd MUST ALSO withhold the service error at Step 4 and return payload-free 504!
    let body_b = invoke_body(
        "t-12345",
        "iam-k2p9x",
        "spawn",
        &rev_b,
        json!({"name": "nova", "brief": "Summarize /README.md"}),
    );
    let kp_seed2 = caller_kp.clone();
    let t2 = tokio::spawn(async move {
        post_invoke_signed(addr, "t-12345", TOK_2, "claude:caller-1", &kp_seed2, KEY_2, &body_b).await
    });
    let rpc2 = ws.recv_json().await;
    let id2 = rpc2["id"].as_u64().unwrap();
    let rev_c = declare_default(&mut ws, 3).await;
    assert_ne!(rev_b, rev_c);
    ws.send_text(
        &json!({"jsonrpc":"2.0","id":id2,"error":{"code":-32602,"message":"Revision is no longer available"}}).to_string(),
    )
    .await;
    let (st2, _, _, resp2) = t2.await.unwrap();
    assert_payload_free_504(st2, &resp2);

    // Subsequent lookup recovers state even across yet another redeclaration (rev C -> rev D)!
    let kp_seed3 = caller_kp.clone();
    let t_lookup = tokio::spawn(async move {
        get_lookup_signed(addr, "t-12345", "iam-k2p9x", KEY_1, TOK_2, "claude:caller-1", &kp_seed3).await
    });
    let rpc3 = ws.recv_json().await;
    assert_eq!(rpc3["method"], "lookup");
    let id3 = rpc3["id"].as_u64().unwrap();
    let rev_d = declare_default(&mut ws, 4).await;
    ws.send_text(
        &json!({"jsonrpc":"2.0","id":id3,"result":{"state":"started","command":"spawn"}}).to_string(),
    )
    .await;
    let (st3, _, _, resp3) = t_lookup.await.unwrap();
    assert_eq!(st3, 200);
    assert_eq!(resp3, json!({"state": "started", "command": "spawn"}));

    // Concurrent crossed-in-flight race: hand off invoke for rev_d without reading from ws,
    // immediately send `declare` id=5 on ws, and verify the wire strictly delivers the
    // invoke frame BEFORE the declare ack, while withholding the reply as payload-free 504.
    let handoffs_before = h.app.services.handoff_count_for_test();
    let body_d = invoke_body(
        "t-12345",
        "iam-k2p9x",
        "spawn",
        &rev_d,
        json!({"name": "nova", "brief": "Crossed in flight"}),
    );
    let kp_seed4 = caller_kp.clone();
    let t4 = tokio::spawn(async move {
        post_invoke_signed(addr, "t-12345", TOK_2, "claude:caller-1", &kp_seed4, KEY_2, &body_d).await
    });
    wait_for(Duration::from_secs(2), || {
        h.app.services.handoff_count_for_test() == handoffs_before + 1
    })
    .await;
    // Send redeclaration while invoke frame is still sitting unread in the writer/socket path.
    ws.send_text(&spawn_command_declare_json(5)).await;
    let frame1 = ws.recv_json().await;
    let frame2 = ws.recv_json().await;
    assert_eq!(
        frame1["method"], "invoke",
        "handed-off invoke must precede subsequent declare ack on the wire: frame1={frame1}, frame2={frame2}"
    );
    assert_eq!(frame1["params"]["revision"], rev_d);
    assert_eq!(frame2["id"], 5);
    assert_ne!(frame2["result"]["revision"], rev_d);
    let id4 = frame1["id"].as_u64().unwrap();
    ws.send_text(
        &json!({"jsonrpc":"2.0","id":id4,"result":{"state":"accepted","command":"spawn","text":"Started"}}).to_string(),
    )
    .await;
    let (st4, _, _, resp4) = t4.await.unwrap();
    assert_payload_free_504(st4, &resp4);

    drop(ws);
}

#[derive(Clone, Copy, Debug)]
enum Invalidation {
    RevokeCallerToken,
    RevokeServiceToken,
    RevokeAll,
    CloseAndRebindCallerIam,
    CloseAndRebindServiceIam,
    CallerLeave,
    CallerLeaveAndRejoin,
    ServiceLeave,
    ServiceLeaveAndRejoin,
    ArchiveTing,
    ReplaceServiceSocket,
    SameSocketRedeclare,
}

async fn apply_invalidation(
    h: &Harness,
    svc_kp: &Ed25519KeyPair,
    ws: &mut WsClient,
    kind: Invalidation,
) -> Option<WsClient> {
    match kind {
        Invalidation::RevokeCallerToken => {
            let (st, _, _, _) = http_raw(
                h.addr,
                "DELETE",
                &format!("/v1/admin/tokens/{TOK_2_ID}"),
                &[("Authorization".into(), format!("Bearer {ADMIN_TOKEN}"))],
                b"",
            )
            .await;
            assert_eq!(st, 200);
            None
        }
        Invalidation::RevokeServiceToken => {
            let (st, _, _, _) = http_raw(
                h.addr,
                "DELETE",
                &format!("/v1/admin/tokens/{TOK_1_ID}"),
                &[("Authorization".into(), format!("Bearer {ADMIN_TOKEN}"))],
                b"",
            )
            .await;
            assert_eq!(st, 200);
            None
        }
        Invalidation::RevokeAll => {
            let (st, _, _, _) = http_raw(
                h.addr,
                "POST",
                "/v1/admin/tokens/revoke-all",
                &[("Authorization".into(), format!("Bearer {ADMIN_TOKEN}"))],
                b"",
            )
            .await;
            assert_eq!(st, 200);
            None
        }
        Invalidation::CloseAndRebindCallerIam => {
            let (new_kp, _) = new_keypair();
            let new_keys = ting_proof::public_keys(&new_kp, [9u8; 32]);
            let db = h.app.db().unwrap();
            db.execute(
                "UPDATE agents SET closed_ms=?, reason='rotated' WHERE agent_id='iam-def23'",
                [now()],
            )
            .unwrap();
            db.execute(
                "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys)
                 VALUES('rebound-c','iam-rebc1','default','identity','claude:caller-1','Rebound','','agent',?)",
                [new_keys],
            )
            .unwrap();
            db.execute(
                "INSERT INTO joined_tings(agent_id,ting_id,epoch) VALUES('iam-rebc1','t-12345','ep-rebc-1')",
                [],
            )
            .unwrap();
            None
        }
        Invalidation::CloseAndRebindServiceIam => {
            let (new_kp, _) = new_keypair();
            let new_keys = ting_proof::public_keys(&new_kp, [8u8; 32]);
            let db = h.app.db().unwrap();
            db.execute(
                "UPDATE agents SET closed_ms=?, reason='rotated' WHERE agent_id='iam-k2p9x'",
                [now()],
            )
            .unwrap();
            db.execute(
                "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys)
                 VALUES('rebound-s','iam-rebs1','default','identity','service:example-1','ReboundSvc','','agent',?)",
                [new_keys],
            )
            .unwrap();
            db.execute(
                "INSERT INTO joined_tings(agent_id,ting_id,epoch) VALUES('iam-rebs1','t-12345','ep-rebs-1')",
                [],
            )
            .unwrap();
            None
        }
        Invalidation::CallerLeave => {
            let db = h.app.db().unwrap();
            db.execute(
                "DELETE FROM joined_tings WHERE agent_id='iam-def23' AND ting_id='t-12345'",
                [],
            )
            .unwrap();
            None
        }
        Invalidation::CallerLeaveAndRejoin => {
            let db = h.app.db().unwrap();
            db.execute(
                "UPDATE joined_tings SET epoch='ep-caller-rejoined' WHERE agent_id='iam-def23' AND ting_id='t-12345'",
                [],
            )
            .unwrap();
            None
        }
        Invalidation::ServiceLeave => {
            let db = h.app.db().unwrap();
            db.execute(
                "DELETE FROM joined_tings WHERE agent_id='iam-k2p9x' AND ting_id='t-12345'",
                [],
            )
            .unwrap();
            None
        }
        Invalidation::ServiceLeaveAndRejoin => {
            let db = h.app.db().unwrap();
            db.execute(
                "UPDATE joined_tings SET epoch='ep-svc-rejoined' WHERE agent_id='iam-k2p9x' AND ting_id='t-12345'",
                [],
            )
            .unwrap();
            None
        }
        Invalidation::ArchiveTing => {
            let db = h.app.db().unwrap();
            db.execute("UPDATE tings SET state='archived' WHERE id='t-12345'", [])
                .unwrap();
            None
        }
        Invalidation::ReplaceServiceSocket => {
            let mut ws2 = open_signed_service(h.addr, TOK_1, "service:example-1", svc_kp).await;
            let _ = declare_default(&mut ws2, 1).await;
            Some(ws2)
        }
        Invalidation::SameSocketRedeclare => {
            let _ = declare_default(ws, 99).await;
            None
        }
    }
}

#[tokio::test]
async fn barrier_before_handoff_blocks_every_invalidation_with_zero_frames() {
    let cases = [
        Invalidation::RevokeCallerToken,
        Invalidation::RevokeServiceToken,
        Invalidation::RevokeAll,
        Invalidation::CloseAndRebindCallerIam,
        Invalidation::CloseAndRebindServiceIam,
        Invalidation::CallerLeave,
        Invalidation::CallerLeaveAndRejoin,
        Invalidation::ServiceLeave,
        Invalidation::ServiceLeaveAndRejoin,
        Invalidation::ArchiveTing,
        Invalidation::ReplaceServiceSocket,
        Invalidation::SameSocketRedeclare,
    ];

    for kind in cases {
        for is_lookup in [false, true] {
            let (h, svc_kp, caller_kp) = start().await;
            let caller_kp = Arc::new(caller_kp);
            let mut ws = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
            let rev = declare_default(&mut ws, 1).await;

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            h.app.services.hooks.lock().unwrap().before_handoff = Some((entered_tx, release_rx));

            let addr = h.addr;
            let kp_seed = caller_kp.clone();
            let body = invoke_body("t-12345", "iam-k2p9x", "status", &rev, json!({"name": "nova"}));
            let req_task = tokio::spawn(async move {
                if is_lookup {
                    get_lookup_signed(addr, "t-12345", "iam-k2p9x", KEY_1, TOK_2, "claude:caller-1", &kp_seed).await
                } else {
                    post_invoke_signed(addr, "t-12345", TOK_2, "claude:caller-1", &kp_seed, KEY_1, &body).await
                }
            });

            // Wait until Step 1 has completed and handler is paused before Step 3.
            entered_rx.await.unwrap();
            let mut ws2 = apply_invalidation(&h, &svc_kp, &mut ws, kind).await;
            let _ = release_tx.send(());

            if is_lookup && matches!(kind, Invalidation::SameSocketRedeclare) {
                // Lookup is UNAFFECTED by same-socket redeclaration!
                let rpc = ws.recv_json().await;
                assert_eq!(rpc["method"], "lookup");
                ws.send_text(
                    &json!({"jsonrpc":"2.0","id":rpc["id"],"result":{"state":"none"}}).to_string(),
                )
                .await;
                let (st, _, _, resp) = req_task.await.unwrap();
                assert_eq!(st, 200, "lookup should succeed after redeclare: {resp}");
                assert_eq!(resp["state"], "none");
            } else {
                let (st, _, _, resp) = req_task.await.unwrap();
                if !is_lookup && matches!(kind, Invalidation::SameSocketRedeclare) {
                    assert_eq!(st, 409, "expected 409 for invoke + {kind:?}: {resp}");
                    assert_eq!(resp["error"], "declaration_changed");
                } else {
                    assert_eq!(
                        st, 404,
                        "expected 404 for is_lookup={is_lookup} + {kind:?}: {resp}"
                    );
                    assert_eq!(resp["error"], "not_found");
                }
                // Assert ZERO invoke/lookup frames were handed off across ALL cases
                // (including RevokeServiceToken, RevokeAll, and ReplaceServiceSocket)!
                assert_eq!(
                    h.app.services.handoff_count_for_test(),
                    0,
                    "expected zero handoffs for is_lookup={is_lookup} + {kind:?}"
                );
                if let Some(ref mut replacement) = ws2 {
                    replacement.assert_no_frame(Duration::from_millis(60)).await;
                } else if !matches!(
                    kind,
                    Invalidation::RevokeServiceToken | Invalidation::RevokeAll
                ) {
                    ws.assert_no_frame(Duration::from_millis(60)).await;
                }
            }

            assert_eq!(h.app.services.pending_counts_for_test(), (0, 0, 0, 0));
            drop(ws2);
            drop(ws);
        }
    }
}

#[tokio::test]
async fn barrier_before_release_withholds_results_and_service_errors_as_payload_free_504() {
    let cases = [
        Invalidation::RevokeCallerToken,
        Invalidation::RevokeServiceToken,
        Invalidation::RevokeAll,
        Invalidation::CloseAndRebindCallerIam,
        Invalidation::CloseAndRebindServiceIam,
        Invalidation::CallerLeave,
        Invalidation::CallerLeaveAndRejoin,
        Invalidation::ServiceLeave,
        Invalidation::ServiceLeaveAndRejoin,
        Invalidation::ArchiveTing,
        Invalidation::ReplaceServiceSocket,
        Invalidation::SameSocketRedeclare,
    ];

    for kind in cases {
        for (is_lookup, reply_is_error) in [(false, false), (false, true), (true, false), (true, true)] {
            let (h, svc_kp, caller_kp) = start().await;
            let caller_kp = Arc::new(caller_kp);
            let mut ws = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
            let rev = declare_default(&mut ws, 1).await;

            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            h.app.services.hooks.lock().unwrap().before_release = Some((entered_tx, release_rx));

            let addr = h.addr;
            let kp_seed = caller_kp.clone();
            let body = invoke_body("t-12345", "iam-k2p9x", "status", &rev, json!({"name": "nova"}));
            let req_task = tokio::spawn(async move {
                if is_lookup {
                    get_lookup_signed(addr, "t-12345", "iam-k2p9x", KEY_1, TOK_2, "claude:caller-1", &kp_seed).await
                } else {
                    post_invoke_signed(addr, "t-12345", TOK_2, "claude:caller-1", &kp_seed, KEY_1, &body).await
                }
            });

            let rpc = ws.recv_json().await;
            let rpc_id = rpc["id"].as_u64().unwrap();
            let reply_frame = if reply_is_error {
                json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "error": {"code": 2001, "message": "secret error detail", "data": {"name": "secret_err"}}
                })
            } else {
                json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "result": {"state": "done", "command": "status", "text": "secret result payload"}
                })
            };
            ws.send_text(&reply_frame.to_string()).await;

            // Wait until reply has been received and handler is paused right before Step 4 release.
            let paused_id = entered_rx.await.unwrap();
            assert_eq!(paused_id, rpc_id);

            let ws2 = apply_invalidation(&h, &svc_kp, &mut ws, kind).await;
            let _ = release_tx.send(());

            let (st, _, raw_bytes, resp) = req_task.await.unwrap();
            if is_lookup && matches!(kind, Invalidation::SameSocketRedeclare) {
                // Lookup release is UNAFFECTED by same-socket redeclaration!
                if reply_is_error {
                    assert_eq!(st, 502, "lookup error should release after redeclare: {resp}");
                    assert_eq!(resp["error"], "service_error");
                } else {
                    assert_eq!(st, 200, "lookup result should release after redeclare: {resp}");
                    assert_eq!(resp["state"], "done");
                }
            } else {
                assert_payload_free_504(st, &resp);
                let raw_text = String::from_utf8_lossy(&raw_bytes);
                assert!(
                    !raw_text.contains("secret"),
                    "withheld payload leaked into 504 response for is_lookup={is_lookup}, err={reply_is_error}, {kind:?}: {raw_text}"
                );
            }

            assert_eq!(h.app.services.pending_counts_for_test(), (0, 0, 0, 0));
            drop(ws2);
            drop(ws);
        }
    }
}

#[tokio::test]
async fn pending_tier_limits_reclamation_cancellation_writer_stall_and_dispatch_progress() {
    // 1. Every tier limit isolated (per_caller=2, per_service=3, caller-side & service-side
    //    per_token=4, same-token deduplication, global=6) + cancellation reclamation.
    {
        let (h, svc1_kp, caller1_kp) = start_with(TestConfig {
            service: ServiceConfig {
                pending_limits: PendingLimits {
                    per_caller: 2,
                    per_service: 3,
                    per_token: 4,
                    global: 6,
                },
                ..ServiceConfig::default()
            },
            live: live::LiveLimits::default(),
        })
        .await;

        let caller1_kp = Arc::new(caller1_kp);
        let caller2_kp = Arc::new(new_keypair().0);
        let caller3_kp = Arc::new(new_keypair().0);
        let caller4_kp = Arc::new(new_keypair().0);
        let caller5_kp = Arc::new(new_keypair().0);
        let (svc2_kp, _) = new_keypair();
        let (svc3_kp, _) = new_keypair();
        let tok3_id = "tok-3333333333333333";
        let tok3 = "tok-3333333333333333.secret3";
        let tok4_id = "tok-4444444444444444";
        let tok4 = "tok-4444444444444444.secret4";
        {
            let db = h.app.db().unwrap();
            db.execute(
                "INSERT INTO tokens VALUES(?1,?2,'t3',0,0,NULL)",
                params![tok3_id, hash("secret3").as_slice()],
            )
            .unwrap();
            db.execute(
                "INSERT INTO tokens VALUES(?1,?2,'t4',0,0,NULL)",
                params![tok4_id, hash("secret4").as_slice()],
            )
            .unwrap();
            for (sid, aid, id_str, kp) in [
                ("s-c2", "iam-cal02", "claude:caller-2", caller2_kp.as_ref()),
                ("s-c3", "iam-cal03", "claude:caller-3", caller3_kp.as_ref()),
                ("s-c4", "iam-cal04", "claude:caller-4", caller4_kp.as_ref()),
                ("s-c5", "iam-cal05", "claude:caller-5", caller5_kp.as_ref()),
                ("s-s2", "iam-svc02", "service:example-2", &svc2_kp),
                ("s-s3", "iam-svc03", "service:example-3", &svc3_kp),
            ] {
                let keys = ting_proof::public_keys(kp, [7u8; 32]);
                db.execute(
                    "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys)
                     VALUES(?,?,'default','identity',?,'T','','agent',?)",
                    params![sid, aid, id_str, keys],
                )
                .unwrap();
                db.execute(
                    "INSERT INTO joined_tings(agent_id,ting_id,epoch) VALUES(?,'t-12345','ep-x')",
                    [aid],
                )
                .unwrap();
            }
        }

        let mut ws1 = open_signed_service(h.addr, TOK_1, "service:example-1", &svc1_kp).await;
        let rev1 = declare_default(&mut ws1, 1).await;
        let mut ws2 = open_signed_service(h.addr, tok3, "service:example-2", &svc2_kp).await;
        let rev2 = declare_default(&mut ws2, 1).await;
        let mut ws3 = open_signed_service(h.addr, tok3, "service:example-3", &svc3_kp).await;
        let rev3 = declare_default(&mut ws3, 1).await;

        let launch_call = |addr: SocketAddr,
                           tok: &'static str,
                           id_str: &'static str,
                           kp: &Arc<Ed25519KeyPair>,
                           svc_iam: &'static str,
                           rev: String| {
            let seed = kp.clone();
            tokio::spawn(async move {
                let b = invoke_body("t-12345", svc_iam, "status", &rev, json!({"name": "x"}));
                post_invoke_signed(addr, "t-12345", tok, id_str, &seed, KEY_1, &b).await
            })
        };

        // (a) Isolate per_caller=2: caller1 (TOK_2) -> svc1 (TOK_1) x2; 3rd fails ONLY per_caller=2
        //     while svc1 (2<3), TOK_2 (2<4), TOK_1 (2<4), global (2<6) all have room.
        let c1 = launch_call(h.addr, TOK_2, "claude:caller-1", &caller1_kp, "iam-k2p9x", rev1.clone());
        let r1 = ws1.recv_json().await;
        let c2 = launch_call(h.addr, TOK_2, "claude:caller-1", &caller1_kp, "iam-k2p9x", rev1.clone());
        let r2 = ws1.recv_json().await;
        let (st, _, _, resp) = launch_call(h.addr, TOK_2, "claude:caller-1", &caller1_kp, "iam-k2p9x", rev1.clone())
            .await
            .unwrap();
        assert_eq!(st, 429);
        assert_eq!(resp["error"], "busy");

        // (b) Isolate per_service=3: caller2 (TOK_2) -> svc1 fills svc1=3; next call from
        //     caller2 (1<2) -> svc1 fails ONLY per_service=3 (TOK_2=3<4, TOK_1=3<4, global=3<6).
        let c3 = launch_call(h.addr, TOK_2, "claude:caller-2", &caller2_kp, "iam-k2p9x", rev1.clone());
        let r3 = ws1.recv_json().await;
        let (st, _, _, resp) = launch_call(h.addr, TOK_2, "claude:caller-2", &caller2_kp, "iam-k2p9x", rev1.clone())
            .await
            .unwrap();
        assert_eq!(st, 429);
        assert_eq!(resp["error"], "busy");

        // (c) Isolate CALLER-SIDE per_token=4: caller2 (TOK_2) -> svc2 (TOK_3) brings TOK_2 to 4.
        //     Now caller4 (0<2) on TOK_2 -> svc2 (1<3, TOK_3=1<4, global=4<6) has room on EVERY
        //     other tier and fails ONLY because caller-side TOK_2 == 4.
        let c4 = launch_call(h.addr, TOK_2, "claude:caller-2", &caller2_kp, "iam-svc02", rev2.clone());
        let r4 = ws2.recv_json().await;
        assert_eq!(h.app.services.pending_token_count_for_test(TOK_2_ID), 4);
        assert_eq!(h.app.services.pending_token_count_for_test(tok3_id), 1);
        let (st, _, _, resp) = launch_call(h.addr, TOK_2, "claude:caller-4", &caller4_kp, "iam-svc02", rev2.clone())
            .await
            .unwrap();
        assert_eq!(st, 429);
        assert_eq!(resp["error"], "busy");

        // (d) Same-token deduplication + isolate SERVICE-SIDE per_token=4:
        //     Complete c1 and c2 so global=2 (keeping c3 on svc1, c4 on svc2/TOK_3=1).
        for r in [r1, r2] {
            ws1.send_text(&json!({"jsonrpc":"2.0","id":r["id"],"result":{"state":"done","command":"status","text":"ok"}}).to_string())
                .await;
        }
        assert_eq!(c1.await.unwrap().0, 200);
        assert_eq!(c2.await.unwrap().0, 200);

        // caller3 (TOK_3) -> svc2 (TOK_3) x2 must charge TOK_3 by +1 each (not +2).
        let c5 = launch_call(h.addr, tok3, "claude:caller-3", &caller3_kp, "iam-svc02", rev2.clone());
        let r5 = ws2.recv_json().await;
        assert_eq!(
            h.app.services.pending_token_count_for_test(tok3_id),
            2,
            "same-token call (TOK_3 -> TOK_3) must increment TOK_3 once, not twice"
        );
        let c6 = launch_call(h.addr, tok3, "claude:caller-3", &caller3_kp, "iam-svc02", rev2.clone());
        let r6 = ws2.recv_json().await;
        assert_eq!(h.app.services.pending_token_count_for_test(tok3_id), 3);

        // caller4 (TOK_4) -> svc3 (TOK_3) brings TOK_3 to 4 (global=5<6, svc3=1<3, caller4=1<2).
        let c7 = launch_call(h.addr, tok4, "claude:caller-4", &caller4_kp, "iam-svc03", rev3.clone());
        let r7 = ws3.recv_json().await;
        assert_eq!(h.app.services.pending_counts_for_test().0, 5);
        assert_eq!(h.app.services.pending_token_count_for_test(tok3_id), 4);
        assert_eq!(h.app.services.pending_token_count_for_test(tok4_id), 1);

        // caller5 (0<2) on TOK_4 (1<4) -> svc3 (1<3) has room on caller, service, caller-token,
        // and global (5<6); it fails ONLY because SERVICE-SIDE TOK_3 == 4.
        let (st, _, _, resp) = launch_call(h.addr, tok4, "claude:caller-5", &caller5_kp, "iam-svc03", rev3.clone())
            .await
            .unwrap();
        assert_eq!(st, 429);
        assert_eq!(resp["error"], "busy");

        // (e) Isolate global=6: complete c4 (global 5->4, TOK_3 4->3, TOK_2 2->1, svc2 3->2),
        //     then add c8 (caller1/TOK_2 -> svc1) and c9 (caller5/TOK_4 -> svc1) => global=6.
        //     Now caller2 (1<2), svc3 (1<3), TOK_2 (2<4), and TOK_3 (3<4) all have room!
        ws2.send_text(&json!({"jsonrpc":"2.0","id":r4["id"],"result":{"state":"done","command":"status","text":"ok"}}).to_string())
            .await;
        assert_eq!(c4.await.unwrap().0, 200);
        let c8 = launch_call(h.addr, TOK_2, "claude:caller-1", &caller1_kp, "iam-k2p9x", rev1.clone());
        let r8 = ws1.recv_json().await;
        let c9 = launch_call(h.addr, tok4, "claude:caller-5", &caller5_kp, "iam-k2p9x", rev1.clone());
        let r9 = ws1.recv_json().await;
        assert_eq!(h.app.services.pending_counts_for_test().0, 6);
        assert_eq!(h.app.services.pending_token_count_for_test(TOK_2_ID), 2);
        assert_eq!(h.app.services.pending_token_count_for_test(tok3_id), 3);
        let (st, _, _, resp) = launch_call(h.addr, TOK_2, "claude:caller-2", &caller2_kp, "iam-svc03", rev3.clone())
            .await
            .unwrap();
        assert_eq!(st, 429);
        assert_eq!(resp["error"], "busy");

        // (f) Client cancellation mid-wait (aborting TCP connection) immediately reclaims counts.
        {
            let body = invoke_body("t-12345", "iam-svc02", "status", &rev2, json!({"name": "abort"}));
            // Finish c5 first so global drops 6 -> 5.
            ws2.send_text(&json!({"jsonrpc":"2.0","id":r5["id"],"result":{"state":"done","command":"status","text":"ok"}}).to_string()).await;
            assert_eq!(c5.await.unwrap().0, 200);

            let path = "/v1/tings/t-12345/commands";
            let hdrs = signed_headers_with_key(h.addr, "POST", path, tok3, "claude:caller-3", &caller3_kp, Some(KEY_2), &body);
            let mut stream = TcpStream::connect(h.addr).await.unwrap();
            let mut wire = format!("POST {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n", h.addr);
            for (k, v) in hdrs {
                wire.push_str(&format!("{k}: {v}\r\n"));
            }
            wire.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len()));
            stream.write_all(wire.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
            let _rpc_aborted = ws2.recv_json().await;
            assert_eq!(h.app.services.pending_counts_for_test().0, 6);
            // Abruptly close client TCP socket -> handler future drops -> PendingGuard reclaims.
            drop(stream);
            wait_for(Duration::from_secs(2), || {
                h.app.services.pending_counts_for_test().0 == 5
            })
            .await;
        }

        // Complete remaining 5 calls (c3, c8, c9 on ws1; c6 on ws2; c7 on ws3) and verify full reclamation.
        for r in [r3, r8, r9] {
            ws1.send_text(&json!({"jsonrpc":"2.0","id":r["id"],"result":{"state":"done","command":"status","text":"ok"}}).to_string())
                .await;
        }
        ws2.send_text(&json!({"jsonrpc":"2.0","id":r6["id"],"result":{"state":"done","command":"status","text":"ok"}}).to_string())
            .await;
        ws3.send_text(&json!({"jsonrpc":"2.0","id":r7["id"],"result":{"state":"done","command":"status","text":"ok"}}).to_string())
            .await;
        for c in [c3, c6, c7, c8, c9] {
            assert_eq!(c.await.unwrap().0, 200);
        }
        wait_for(Duration::from_secs(2), || {
            h.app.services.pending_counts_for_test() == (0, 0, 0, 0)
                && h.app.services.active_pending_len("iam-k2p9x") == 0
                && h.app.services.active_pending_len("iam-svc02") == 0
                && h.app.services.active_pending_len("iam-svc03") == 0
        })
        .await;
        drop((ws1, ws2, ws3));
    }

    // 2. Writer stall + send_timeout closes generation, gives stalled call 504, concurrent call 429 busy.
    {
        let (h, svc_kp, caller_kp) = start_with(TestConfig {
            service: ServiceConfig {
                send_timeout: Duration::from_millis(200),
                call_timeout: Duration::from_secs(5),
                pending_limits: PendingLimits {
                    per_caller: 128,
                    per_service: 128,
                    per_token: 256,
                    global: 512,
                },
                ..ServiceConfig::default()
            },
            live: live::LiveLimits::default(),
        })
        .await;
        let caller_kp = Arc::new(caller_kp);
        let mut ws = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
        let rev = declare_default(&mut ws, 1).await;

        // Hold the writer slot directly to simulate an in-flight stalled send, verifying
        // that a concurrent invoke immediately returns 429 busy with zero queue.
        let writer = h.app.services.writer_for_test("iam-k2p9x").unwrap();
        let held_slot = writer.try_reserve().unwrap();
        let body = invoke_body("t-12345", "iam-k2p9x", "status", &rev, json!({"name": "busy"}));
        let (st, _, _, resp) = post_invoke_signed(
            h.addr,
            "t-12345",
            TOK_2,
            "claude:caller-1",
            &caller_kp,
            KEY_1,
            &body,
        )
        .await;
        assert_eq!(st, 429);
        assert_eq!(resp["error"], "busy");
        drop(held_slot);

        // Now saturate the loopback TCP send buffer without reading from `ws` so `ws.send`
        // actually stalls past `send_timeout` (200 ms) and closes the generation.
        let pad = "x".repeat(120 * 1024);
        let big_body = invoke_body(
            "t-12345",
            "iam-k2p9x",
            "spawn",
            &rev,
            json!({"name": "nova", "brief": pad}),
        );
        let mut handles = Vec::new();
        let mut saw_504 = false;
        for _ in 0..120 {
            if h.app.services.active_count() == 0 {
                break;
            }
            let addr = h.addr;
            let seed = caller_kp.clone();
            let b = big_body.clone();
            handles.push(tokio::spawn(async move {
                post_invoke_signed(addr, "t-12345", TOK_2, "claude:caller-1", &seed, KEY_1, &b).await
            }));
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        // Generation must close due to send_timeout (200 ms), well before call_timeout (5 s)!
        wait_for(Duration::from_secs(3), || {
            h.app.services.active_count() == 0
        })
        .await;
        for hnd in handles {
            let (st, _, _, resp) = hnd.await.unwrap();
            if st == 504 {
                assert_payload_free_504(st, &resp);
                saw_504 = true;
            } else {
                assert!(
                    matches!(st, 404 | 429),
                    "expected 504/429/404 during writer stall, got {st}: {resp}"
                );
            }
        }
        assert!(saw_504, "expected at least one handed-off call to receive 504 on writer stall");
        wait_for(Duration::from_secs(2), || {
            h.app.services.pending_counts_for_test() == (0, 0, 0, 0)
        })
        .await;
        drop(ws);
    }

    // 3. Ordinary status/feed traffic still progresses with >32 pending calls (dispatch has 32 permits!).
    {
        let (h, svc_kp, caller_kp) = start_with(TestConfig {
            service: ServiceConfig {
                pending_limits: PendingLimits {
                    per_caller: 48,
                    per_service: 64,
                    per_token: 256,
                    global: 1024,
                },
                ..ServiceConfig::default()
            },
            live: live::LiveLimits::default(),
        })
        .await;
        let caller_kp = Arc::new(caller_kp);
        let mut ws = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
        let rev = declare_default(&mut ws, 1).await;

        let mut tasks = Vec::new();
        let mut rpc_ids = Vec::new();
        for i in 0..40usize {
            let addr = h.addr;
            let seed = caller_kp.clone();
            let b = invoke_body(
                "t-12345",
                "iam-k2p9x",
                "status",
                &rev,
                json!({"name": format!("a-{i}")}),
            );
            tasks.push(tokio::spawn(async move {
                post_invoke_signed(addr, "t-12345", TOK_2, "claude:caller-1", &seed, KEY_1, &b).await
            }));
            let rpc = ws.recv_json().await;
            rpc_ids.push(rpc["id"].as_u64().unwrap());
        }

        assert_eq!(h.app.services.pending_counts_for_test().0, 40);
        // Zero dispatch permits are held by the 40 waiting calls!
        assert_eq!(h.app.dispatch.available_permits(), 32);

        // Ordinary GET /v1/status and GET /v1/feed complete immediately while 40 calls wait!
        let (st_status, _, _, _) = http_raw(
            h.addr,
            "GET",
            "/v1/status",
            &signed_headers(h.addr, "GET", "/v1/status", TOK_2, "claude:caller-1", &caller_kp, b""),
            b"",
        )
        .await;
        assert_eq!(st_status, 200);

        let (st_feed, _, _, _) = http_raw(
            h.addr,
            "GET",
            "/v1/feed",
            &signed_headers(h.addr, "GET", "/v1/feed", TOK_2, "claude:caller-1", &caller_kp, b""),
            b"",
        )
        .await;
        assert_eq!(st_feed, 200);

        // Resolve all 40 calls and confirm full cleanup.
        for id in rpc_ids {
            ws.send_text(
                &json!({"jsonrpc":"2.0","id":id,"result":{"state":"done","command":"status","text":"ok"}}).to_string(),
            )
            .await;
        }
        for t in tasks {
            assert_eq!(t.await.unwrap().0, 200);
        }
        wait_for(Duration::from_secs(2), || {
            h.app.services.pending_counts_for_test() == (0, 0, 0, 0)
                && h.app.services.active_pending_len("iam-k2p9x") == 0
        })
        .await;
        drop(ws);
    }
}
