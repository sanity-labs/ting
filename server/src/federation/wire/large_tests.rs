use super::*;
use crate::{
    router,
    service::in_process::{Actor, catalog, node},
    sessions,
};
use axum::{Router, body::Body, http::Method, response::IntoResponse, routing::post};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Ordinary request -> signed 413 -> newly admitted one-row scan. Corrupt
/// just the first stream after the genuine origin has signed its manifest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incomplete_large_scan_cannot_advance_and_retry_carries_all_8192_reasons() {
    const TING: &str = "t-other";
    const TOKEN: &str = "tok-aaaaaaaaaaaaaaaa.wire-test";
    let (o, h) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let origin = node(o.path(), TOKEN);
    let home = node(h.path(), TOKEN);
    catalog(&origin, TING);
    catalog(&home, TING);
    origin.workers.initialize(TING, None).unwrap();
    let pin = public(&origin.db().unwrap()).unwrap();
    let peer = public(&home.db().unwrap()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    home.db()
        .unwrap()
        .execute(
            "INSERT INTO linked_tings VALUES(?,'lnk',?,?,NULL)",
            params![TING, pin, endpoint],
        )
        .unwrap();
    home.links.reserve(TING.into());
    origin
        .db()
        .unwrap()
        .execute(
            "INSERT INTO peer_links VALUES('lnk',?,?,0,NULL)",
            params![TING, peer],
        )
        .unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = attempts.clone();
    let server = origin.clone();
    let route = Router::new().route(
        "/v1/peer",
        post(move |req| {
            let app = server.clone();
            let counter = counter.clone();
            async move {
                let mut response = receive(AxumState(app), req).await.into_response();
                if response.headers().contains_key(large::HEADER)
                    && counter.fetch_add(1, Ordering::Relaxed) == 0
                {
                    *response.body_mut() = Body::from("incomplete");
                    response.headers_mut().remove("content-length");
                }
                response
            }
        }),
    );
    let task = tokio::spawn(async move {
        axum::serve(listener, route).await.unwrap();
    });
    tokio::task::spawn_blocking(move || {
        let guest = Actor::new("visitor", TOKEN, 9);
        let who = guest.enroll(&home);
        let join = guest.request(&home, Method::PUT, "tings/t-other/join", json!({}), &[]);
        sessions::change(&home,&join,&["tings",TING,"join"]).unwrap();
        let mut body = "\u{1}".repeat(4096);
        body.push_str(&"x".repeat((8<<20)-body.len()-5)); // 8 MiB including TLDR
        origin.workers.run(TING, |db| {
            db.execute_batch("INSERT INTO events(seq,id,type,actor_id,created_ms) VALUES(1,'evt-000000000001','subscription.started','system',0);
                INSERT INTO events(seq,id,type,actor_id,created_ms,resource_id,tldr,thread_id) VALUES
                  (2,'msg-000000000002','message','system',unixepoch()*1000,'res-12345678','large','msg-000000000002'),
                  (3,'msg-000000000003','message','system',unixepoch()*1000,NULL,'later','msg-000000000003');
                INSERT INTO event_targets VALUES(2,'res-12345678','/docs/a');")?;
            db.execute("INSERT INTO event_recipients(event_seq,actor_id) VALUES(3,?)",[&who])?;
            db.execute("INSERT INTO event_bodies(event_seq,body,body_id) VALUES(2,?,'b1')",[&body])?;
            db.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<8192)
                INSERT INTO subscriptions(id,actor,target,glob,because,start_seq,filters)
                SELECT printf('sub-%012d',i),?,'res-12345678',0,printf('historical %d',i),1,printf('category.%d,message',i) FROM n",[&who])?;
            Ok(())
        }).unwrap();
        let mut req = guest.request(&home, Method::GET, "feed", json!({}), &[]);
        req.query.insert("ting".into(), TING.into());
        assert_eq!(router::manual_poll(&home,&req,&who).unwrap_err().0,502);
        home.routers.run(&who,|db| {
            assert_eq!(router::source::checkpoint(db,TING)?,0);
            assert!(!db.prepare("SELECT 1 FROM feed")?.exists([])?);
            Ok(())
        }).unwrap();
        // The exceptional transfer may consume the foreground start budget;
        // the following request must continue, not starve or skip the tail.
        for _ in 0..2 { router::manual_poll(&home,&req,&who).unwrap(); }
        home.routers.run(&who, |db| {
            assert_eq!(router::source::checkpoint(db,TING)?,3);
            let (saved,count,ids): (String,i64,i64) = db.query_row("SELECT body,json_array_length(reasons),json_array_length(subscription_ids) FROM feed WHERE ordinal=1 AND source_seq=2",[],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
            assert!(saved == body, "saved body changed");
            assert_eq!((count,ids),(8192,8192));
            let matches: i64 = db.query_row("SELECT count(DISTINCT value->>'id') FROM feed,json_each(reasons) WHERE ordinal=1 AND value->>'because'='historical '||cast(substr(value->>'id',5) AS INTEGER)",[],|r|r.get(0))?;
            assert_eq!(matches,8192);
            assert!(db.prepare("SELECT 1 FROM feed WHERE ordinal=2 AND source_seq=3")?.exists([])?);
            Ok(())
        }).unwrap();
        assert_eq!(attempts.load(Ordering::Relaxed),2);
    }).await.unwrap();
    task.abort();
}
