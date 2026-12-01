use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use surrealdb::Surreal;
use surrealdb::engine::any;
use surrealdb::opt::Resource;
use surrealdb_live_message::error::Error;
use surrealdb_live_message::logger;
use surrealdb_live_message::message::{MESSAGE_TABLE, Message};
use surrealdb_live_message::subsystems::agents::{AGENT_TABLE, Agent, Coalition, Delivery};
use surrealdb_live_message::subsystems::sdb::{self, SurrealDBWrapper};
use surrealdb_types::{RecordId, SurrealValue};
use tokio::runtime::RuntimeFlavor;
use tokio::time::{Duration, timeout};
use tokio_util::{sync::CancellationToken, sync::DropGuard, task::TaskTracker};

const AGENT_BOB: &str = "bob";
const AGENT_ALICE: &str = "alice";

/// Test payload — user-defined type, not a library concern.
#[derive(Debug, Clone, Serialize, Deserialize, SurrealValue, PartialEq)]
struct ChatMessage {
    content: String,
}

async fn init_db(db: &Surreal<any::Any>) {
    let _ = db.delete(Resource::from(MESSAGE_TABLE)).await;
    let _ = db.delete(Resource::from(AGENT_TABLE)).await;
    let _ = db.create(Resource::from(MESSAGE_TABLE)).await;
    let _ = db.create(Resource::from(AGENT_TABLE)).await;
}

/// Library-first integration test.
///
/// Exercises the exact shape from `rust-practical:async-lifecycle`:
/// - root `CancellationToken` owned by the test harness
/// - `sdb_task` spawned with a `child_token()`
/// - `Coalition<T>` manages its own internal TaskTracker; the test calls
///   `coalition.shutdown().await` when assertions are done
/// - no `tokio-graceful-shutdown`, no `Toplevel`, no `SIGINT` self-kill,
///   no `tokio::join!` over parallel futures
///
/// The test runs on a multi-thread runtime with 2 workers. Its first
/// assertions are that `Handle::current().runtime_flavor()` is `MultiThread`
/// and that `Handle::current().metrics().num_workers()` is 2.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_agent_messaging() {
    let flavor = tokio::runtime::Handle::current().runtime_flavor();
    assert_eq!(
        flavor,
        RuntimeFlavor::MultiThread,
        "test_agent_messaging must run on a multi-thread runtime; runtime_flavor() is {flavor:?}"
    );
    let workers = tokio::runtime::Handle::current().metrics().num_workers();
    assert_eq!(
        workers, 2,
        "test_agent_messaging must run on 2 workers; num_workers() is {workers}"
    );
    logger::setup();

    // Harness-level cancellation — one root token drives everything.
    let harness_token = CancellationToken::new();
    let harness_tracker = TaskTracker::new();

    // Panic-safe cleanup: if any assertion below panics, Drop runs on
    // _drop_guard which cancels the harness token, which cascades to the
    // sdb_task via child_token() → container shutdown → docker auto_remove.
    // Without this guard, a panic skips the explicit shutdown at the end of
    // the test and leaves the container running for the next invocation.
    let _drop_guard: DropGuard = harness_token.clone().drop_guard();

    // 1) Spawn sdb lifecycle.
    let sdb_token = harness_token.child_token();
    harness_tracker.spawn(async move {
        if let Err(e) = sdb::sdb_task(sdb_token).await {
            tracing::error!("sdb_task failed in test: {}", e);
        }
    });

    // 2) Wait for the DB to come up (bounded — fail fast rather than hang).
    timeout(
        Duration::from_secs(30),
        SurrealDBWrapper::wait_until_ready(),
    )
    .await
    .expect("timeout waiting for sdb")
    .expect("sdb ready signal failed");

    let db = sdb::SurrealDBWrapper::connection().await;
    init_db(db).await;

    // 3) Build the coalition. It owns its own lifecycle internally.
    let coalition =
        Coalition::<ChatMessage>::new(vec![AGENT_ALICE.to_string(), AGENT_BOB.to_string()])
            .await
            .expect("coalition creation");

    // 4) Resolve handles and exchange typed messages.
    let alice = coalition
        .agent(AGENT_ALICE)
        .await
        .expect("alice in coalition");
    let bob = coalition.agent(AGENT_BOB).await.expect("bob in coalition");

    // Grab a receiver on the delivery bus BEFORE sending so no delivery is
    // missed.
    let inbox = coalition.inbox();

    alice
        .send(
            AGENT_BOB,
            ChatMessage {
                content: "Hello from Alice!".to_string(),
            },
        )
        .await
        .expect("alice → bob send");

    bob.send(
        AGENT_ALICE,
        ChatMessage {
            content: "Hello from Bob!".to_string(),
        },
    )
    .await
    .expect("bob → alice send");

    // Drain exactly 2 deliveries off the shared MPMC bus, keyed by recipient.
    // Each recv is bounded by a timeout so a missed delivery fails fast rather
    // than hanging the test.
    let mut deliveries: std::collections::HashMap<String, Delivery<ChatMessage>> =
        std::collections::HashMap::new();
    for _ in 0..2 {
        let d = timeout(Duration::from_secs(5), inbox.recv())
            .await
            .expect("inbox delivery timed out")
            .expect("inbox bus closed unexpectedly");
        deliveries.insert(d.recipient.clone(), d);
    }
    let to_bob = deliveries.get(AGENT_BOB).expect("delivery to bob");
    assert_eq!(
        to_bob.message.payload,
        ChatMessage {
            content: "Hello from Alice!".to_string()
        }
    );
    assert_eq!(
        to_bob.message.r#in,
        Some(RecordId::new(AGENT_TABLE, AGENT_ALICE))
    );
    let to_alice = deliveries.get(AGENT_ALICE).expect("delivery to alice");
    assert_eq!(
        to_alice.message.payload,
        ChatMessage {
            content: "Hello from Bob!".to_string()
        }
    );
    assert_eq!(
        to_alice.message.r#in,
        Some(RecordId::new(AGENT_TABLE, AGENT_BOB))
    );

    // 5) Assert on the graph edges.
    // RELATE direction: `alice -> message -> bob` creates an edge where
    // `in = alice` and `out = bob`. So `in = agent:alice` filters for
    // *outgoing* messages from alice (i.e., alice's sends, containing her
    // payload). Likewise for bob.
    scenario_bare_select_edge_pointers(db).await;
    let mut response = db
        .query("SELECT * FROM message WHERE in = agent:alice")
        .await
        .unwrap();
    let alice_outgoing: Vec<Message<ChatMessage>> = response.take(0).unwrap();
    assert_eq!(alice_outgoing.len(), 1);
    assert_eq!(
        alice_outgoing[0].payload,
        ChatMessage {
            content: "Hello from Alice!".to_string(),
        }
    );
    assert_eq!(
        alice_outgoing[0].r#in,
        Some(RecordId::new(AGENT_TABLE, AGENT_ALICE))
    );
    assert_eq!(
        alice_outgoing[0].out,
        Some(RecordId::new(AGENT_TABLE, AGENT_BOB))
    );

    let mut response = db
        .query("SELECT * FROM message WHERE in = agent:bob")
        .await
        .unwrap();
    let bob_outgoing: Vec<Message<ChatMessage>> = response.take(0).unwrap();
    assert_eq!(bob_outgoing.len(), 1);
    assert_eq!(
        bob_outgoing[0].payload,
        ChatMessage {
            content: "Hello from Bob!".to_string(),
        }
    );
    assert_eq!(
        bob_outgoing[0].r#in,
        Some(RecordId::new(AGENT_TABLE, AGENT_BOB))
    );
    assert_eq!(
        bob_outgoing[0].out,
        Some(RecordId::new(AGENT_TABLE, AGENT_ALICE))
    );

    // ------------------------------------------------------------------
    // Additional scenarios.
    //
    // Run sequentially against the SAME container: `sdb.rs` holds a single
    // process-global `CONNECTION` OnceCell and `sdb_server.rs` pins a fixed
    // container name + port, so parallel `#[tokio::test]` fns would collide.
    // Consolidating keeps one container and a deterministic order (matches the
    // `rust-v2:testing` "quality over quantity" guidance).
    // ------------------------------------------------------------------
    scenario_lost_cursor_replays_backlog(db).await;
    scenario_unknown_agent(db, &alice).await;
    scenario_schema_enforcement(db).await;
    scenario_statement_failure_fails_send(db).await;
    scenario_handshake_race().await;
    scenario_fanout().await;
    scenario_backpressure().await;
    scenario_startup_backlog().await;
    scenario_full_bus_shutdown_and_replay().await;
    scenario_stop_mid_changeset(db).await;
    scenario_drop_cancels(db).await;
    scenario_malformed_cursor(db).await;
    scenario_wake_during_pass().await;
    scenario_build_failure_teardown(db).await;
    scenario_cancelled_parent_makes_no_db_call(db).await;
    scenario_stalled_startup_returns_ready_timeout(db).await;
    scenario_stalled_agent_record_returns_create_timeout(db).await;
    scenario_cancel_during_stalled_agent_create(db).await;
    scenario_dropped_new_cancels_loops(db).await;
    scenario_cancel_after_ready_before_start(db).await;
    scenario_failed_new_keeps_backlog(db).await;
    scenario_failed_new_keeps_fresh_cursor(db).await;
    scenario_invalid_agent_name().await;
    scenario_bus_close().await;
    scenario_durable_restart().await;
    scenario_cancel_during_first_page(db).await;
    scenario_new_agent_skips_a_long_feed(db).await;
    scenario_new_agents_share_one_walk(db).await;
    scenario_stalled_save_bounds_shutdown(db).await;
    scenario_cursor_save_moves_only_forward(db).await;
    scenario_other_changefeed_table(db).await;

    // 6) Shutdown — coalition first (agent drain), then the sdb task.
    let lives_before = message_lives(db).await;
    assert!(
        !lives_before.is_empty(),
        "precondition: the live coalition must hold live queries on `message` \
         before shutdown; found {} ({lives_before:?})",
        lives_before.len()
    );
    coalition.shutdown().await;
    assert_no_live_queries(db).await;
    harness_token.cancel();
    harness_tracker.close();
    harness_tracker.wait().await;
}

/// Ids of the live queries the server holds on `message`.
async fn message_lives(db: &Surreal<any::Any>) -> Vec<String> {
    let info: surrealdb_types::Value = db
        .query(format!("INFO FOR TABLE {MESSAGE_TABLE}"))
        .await
        .unwrap()
        .take(0)
        .unwrap();
    let surrealdb_types::Value::Object(info) = info else {
        panic!("INFO FOR TABLE returned a non-object: {info:?}");
    };
    match info.get("lives") {
        Some(surrealdb_types::Value::Object(lives)) => lives.keys().cloned().collect(),
        other => panic!("INFO FOR TABLE has no `lives` object: {other:?}"),
    }
}

/// **Shutdown ends every LIVE query.** Once every coalition in this test has
/// shut down, the server lists no live query on `message`
/// (`INFO FOR TABLE message` → `lives`).
async fn assert_no_live_queries(db: &Surreal<any::Any>) {
    let lives = message_lives(db).await;
    assert!(
        lives.is_empty(),
        "live queries still registered after shutdown: {lives:?}"
    );
}

/// **A bare `SELECT *` on a `message` edge carries its pointers.** Over the
/// WebSocket connection, the one `message` row from `agent:alice` read with a
/// bare `SELECT *` has the keys `in` and `out`, holding `agent:alice` and
/// `agent:bob`, and decodes as a [`Message`], whose `r#in` field has no
/// `#[surreal(rename)]` attribute, with `r#in` `agent:alice` and `out`
/// `agent:bob`.
async fn scenario_bare_select_edge_pointers(db: &Surreal<any::Any>) {
    let query = "SELECT * FROM message WHERE in = agent:alice";
    let alice = surrealdb_types::Value::RecordId(RecordId::new(AGENT_TABLE, AGENT_ALICE));
    let bob = surrealdb_types::Value::RecordId(RecordId::new(AGENT_TABLE, AGENT_BOB));

    let rows: Vec<surrealdb_types::Value> = db
        .query(query)
        .await
        .and_then(|mut r| r.take(0))
        .expect("bare select as values");
    let [surrealdb_types::Value::Object(row)] = rows.as_slice() else {
        panic!("expected one object row from alice, got {rows:?}");
    };
    assert_eq!(
        (row.get("in"), row.get("out")),
        (Some(&alice), Some(&bob)),
        "a bare SELECT * row must carry in and out; row keys {:?}",
        row.keys().collect::<Vec<_>>()
    );

    let decoded: Vec<Message<ChatMessage>> = db
        .query(query)
        .await
        .and_then(|mut r| r.take(0))
        .expect("bare select as messages");
    let pointers: Vec<_> = decoded
        .iter()
        .map(|m| (m.r#in.clone(), m.out.clone()))
        .collect();
    assert_eq!(
        pointers,
        vec![(
            Some(RecordId::new(AGENT_TABLE, AGENT_ALICE)),
            Some(RecordId::new(AGENT_TABLE, AGENT_BOB))
        )],
        "Message::r#in and out decoded from a bare SELECT *"
    );
}

/// The versionstamps of `table`'s changesets from `since` on, read in
/// `SHOW CHANGES` pages of 1 000 until a page is empty.
async fn table_stamps(db: &Surreal<any::Any>, table: &str, since: i64) -> Vec<i64> {
    let mut stamps = Vec::new();
    let mut since = since;
    loop {
        let page: surrealdb_types::Value = db
            .query(format!(
                "SHOW CHANGES FOR TABLE {table} SINCE {since} LIMIT 1000"
            ))
            .await
            .and_then(|mut r| r.take(0))
            .unwrap_or_else(|e| panic!("read a {table} feed page: {e}"));
        let surrealdb_types::Value::Array(changesets) = page else {
            panic!("SHOW CHANGES reply is not an array: {page:?}");
        };
        if changesets.is_empty() {
            return stamps;
        }
        for changeset in changesets.iter() {
            let stamp = match changeset {
                surrealdb_types::Value::Object(o) => match o.get("versionstamp") {
                    Some(surrealdb_types::Value::Number(n)) => n.to_int(),
                    _ => None,
                },
                _ => None,
            };
            stamps.push(stamp.expect("integer versionstamp"));
        }
        since = stamps.iter().max().expect("a non-empty page") + 1;
    }
}

/// The count of `stamps` strictly between `low` and `high`.
fn between(stamps: &[i64], low: i64, high: i64) -> usize {
    stamps.iter().filter(|s| **s > low && **s < high).count()
}

/// **Another changefeed table does not end a read early.** `cf_other`, a
/// second table with a changefeed, gets 1 100 changesets between each two
/// `message` changesets below. Round 1: `mc_new`, with no `agent` or `cursor`
/// row, has two backlog messages; after `Coalition::new` for `mc_new`,
/// `mc_src` and `mc_dst`, `cursor:mc_new` is 1 above the highest `message`
/// versionstamp and no delivery arrives within 2 s. Round 2: with that
/// coalition stopped, messages to `mc_dst`, `mc_new` and `mc_dst` are sent; a
/// new coalition for the same names delivers each to its recipient, each once.
async fn scenario_other_changefeed_table(db: &Surreal<any::Any>) {
    const NOISE: usize = 1_100;
    const OTHER: &str = "cf_other";
    db.query(format!(
        "DELETE agent:mc_new; DELETE cursor:mc_new; DELETE agent:mc_src; DELETE cursor:mc_src; \
         DELETE agent:mc_dst; DELETE cursor:mc_dst; \
         DEFINE TABLE OVERWRITE {OTHER} SCHEMALESS CHANGEFEED 1h;"
    ))
    .await
    .and_then(|r| r.check())
    .expect("reset the mc agents and define cf_other");
    let noise = || async {
        db.query(format!("CREATE {OTHER};").repeat(NOISE))
            .await
            .and_then(|r| r.check())
            .expect("cf_other changesets");
    };
    let relate = |to: &'static str, content: &'static str| async move {
        db.query(format!(
            "RELATE agent:mc_src->message->agent:{to} \
             CONTENT {{ created: time::now(), payload: {{ content: '{content}' }} }}"
        ))
        .await
        .and_then(|r| r.check())
        .unwrap_or_else(|e| panic!("send {content} to {to}: {e}"));
    };
    let names = || {
        vec![
            "mc_new".to_string(),
            "mc_src".to_string(),
            "mc_dst".to_string(),
        ]
    };

    let (start, _) = feed_end(db).await;
    relate("mc_new", "mc_backlog_1").await;
    noise().await;
    relate("mc_new", "mc_backlog_2").await;
    let round_1 = table_stamps(db, MESSAGE_TABLE, start + 1).await;
    let others = table_stamps(db, OTHER, start + 1).await;
    let [m1, m2] = round_1[..] else {
        panic!("precondition: two message changesets in round 1, got {round_1:?}");
    };
    assert!(
        between(&others, m1, m2) > 1_000,
        "precondition: more than 1 000 cf_other changesets between {m1} and {m2}; got {}",
        between(&others, m1, m2)
    );

    let c1 = Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-1 coalition");
    let cursor = cursor_position(db, "mc_new").await;
    let backlog = timeout(Duration::from_secs(2), c1.inbox().recv()).await;
    c1.shutdown().await;

    relate("mc_dst", "mc_3").await;
    noise().await;
    relate("mc_new", "mc_4").await;
    noise().await;
    relate("mc_dst", "mc_5").await;
    let round_2 = table_stamps(db, MESSAGE_TABLE, m2 + 1).await;
    let others = table_stamps(db, OTHER, m2 + 1).await;
    let [m3, m4, m5] = round_2[..] else {
        panic!("precondition: three message changesets in round 2, got {round_2:?}");
    };
    let gaps = [between(&others, m3, m4), between(&others, m4, m5)];
    assert!(
        gaps.iter().all(|g| *g > 1_000),
        "precondition: more than 1 000 cf_other changesets in each gap; got {gaps:?}"
    );

    let c2 = Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-2 coalition");
    let inbox = c2.inbox();
    let mut got: Vec<(String, String)> = Vec::new();
    while let Ok(Ok(d)) = timeout(Duration::from_secs(3), inbox.recv()).await {
        got.push((d.recipient, d.message.payload.content));
    }
    c2.shutdown().await;
    db.query(format!("REMOVE TABLE IF EXISTS {OTHER}"))
        .await
        .and_then(|r| r.check())
        .expect("remove cf_other");

    assert_eq!(
        cursor,
        Some((m2 + 1, 0)),
        "cursor:mc_new must be 1 above the highest message versionstamp {m2}"
    );
    assert!(
        backlog.is_err(),
        "a new agent must get nothing from the backlog; got {backlog:?}"
    );
    got.sort();
    let pair = |r: &str, c: &str| (r.to_string(), c.to_string());
    assert_eq!(
        got,
        vec![
            pair("mc_dst", "mc_3"),
            pair("mc_dst", "mc_5"),
            pair("mc_new", "mc_4")
        ],
        "round-2 deliveries"
    );
}

/// **Send to unknown agent is rejected.** `Agent::send` to a name with no
/// `agent` record returns [`Error::UnknownRecipient`] and creates no edge,
/// rather than a `RELATE` with a dangling `out`.
async fn scenario_unknown_agent(db: &Surreal<any::Any>, alice: &Agent) {
    match alice
        .send(
            "ghost",
            ChatMessage {
                content: "into the void".to_string(),
            },
        )
        .await
    {
        Ok(()) => panic!("send to an unknown agent must be rejected"),
        Err(e) => assert!(
            matches!(e, Error::UnknownRecipient { .. }),
            "expected UnknownRecipient, got {e:?}"
        ),
    }

    // No edge was created.
    let mut resp = db
        .query("SELECT * FROM message WHERE in = agent:alice AND out = agent:ghost")
        .await
        .unwrap();
    let edges: Vec<Message<ChatMessage>> = resp.take(0).unwrap();
    assert!(
        edges.is_empty(),
        "no edge should be created for a rejected send"
    );
}

/// **Schema enforcement.** `message TYPE RELATION IN agent OUT agent` must
/// reject a non-`agent` endpoint, and `created TYPE datetime` must reject a
/// non-datetime value.
async fn scenario_schema_enforcement(db: &Surreal<any::Any>) {
    // `in` endpoint is from table `thing`, not `agent` → rejected.
    let res = db
        .query("RELATE thing:x->message->agent:alice CONTENT { created: time::now(), payload: {} }")
        .await;
    let rejected = match res {
        Ok(r) => r.check().is_err(),
        Err(_) => true,
    };
    assert!(
        rejected,
        "RELATE with a non-agent `in` endpoint must be rejected"
    );

    // `created` is not a datetime → rejected.
    let res = db
        .query(
            "RELATE agent:alice->message->agent:bob \
             CONTENT { created: 'not-a-datetime', payload: {} }",
        )
        .await;
    let rejected = match res {
        Ok(r) => r.check().is_err(),
        Err(_) => true,
    };
    assert!(rejected, "non-datetime `created` must be rejected");
}

/// Number of `message` edges from `agent:sf_src` whose payload is `content`.
async fn sf_edges(db: &Surreal<any::Any>, content: &str) -> usize {
    let edges: Vec<Message<ChatMessage>> = db
        .query("SELECT * FROM message WHERE in = agent:sf_src AND payload.content = $content")
        .bind(("content", content.to_string()))
        .await
        .unwrap()
        .take(0)
        .unwrap();
    edges.len()
}

/// **A `RELATE` statement that fails fails the send.** A `DEFINE EVENT` on
/// `message` throws for one marked payload. `Agent::send` of that payload
/// returns [`Error::Send`] with the thrown text in its source chain and creates
/// no edge. A send of another payload under the same event creates its edge.
async fn scenario_statement_failure_fails_send(db: &Surreal<any::Any>) {
    const MARKED: &str = "sf_marked";
    const UNMARKED: &str = "sf_unmarked";
    const THROWN: &str = "sf_statement_failed";

    let src = Agent::new("sf_src").await.expect("create sf_src");
    Agent::new("sf_dst").await.expect("create sf_dst");

    db.query(format!(
        "DEFINE EVENT OVERWRITE reject_marked ON {MESSAGE_TABLE} \
         WHEN $after.payload.content = '{MARKED}' THEN {{ THROW '{THROWN}' }}"
    ))
    .await
    .and_then(|r| r.check())
    .expect("define the rejecting event");

    let chat = |content: &str| ChatMessage {
        content: content.to_string(),
    };
    let marked = src.send("sf_dst", chat(MARKED)).await;
    let unmarked = src.send("sf_dst", chat(UNMARKED)).await;

    db.query(format!(
        "REMOVE EVENT IF EXISTS reject_marked ON {MESSAGE_TABLE}"
    ))
    .await
    .and_then(|r| r.check())
    .expect("remove the rejecting event");

    let err = match marked {
        Ok(()) => panic!(
            "a send whose RELATE statement fails must return Error::Send; it returned Ok(()) \
             and {} edges exist",
            sf_edges(db, MARKED).await
        ),
        Err(e) => e,
    };
    let Error::Send { to, .. } = &err else {
        panic!("expected Error::Send, got {err:?}");
    };
    assert_eq!(to, "sf_dst");
    let chain: Vec<String> = std::iter::successors(std::error::Error::source(&err), |e| e.source())
        .map(ToString::to_string)
        .collect();
    assert!(
        chain.iter().any(|m| m.contains(THROWN)),
        "the source chain must hold the statement's error `{THROWN}`; it is {chain:?}"
    );

    assert_eq!(sf_edges(db, MARKED).await, 0, "edges for the rejected send");
    unmarked.expect("a send the event does not reject");
    assert_eq!(
        sf_edges(db, UNMARKED).await,
        1,
        "edges for the accepted send"
    );
}

/// **Delivery races the handshake.** Send *immediately* after `Coalition::new`
/// returns — no sleep. The readiness handshake must guarantee the recipient's
/// subscription is already live, so the first message is never lost.
async fn scenario_handshake_race() {
    let coalition = Coalition::<ChatMessage>::new(vec!["carol".to_string(), "dave".to_string()])
        .await
        .expect("coalition creation");
    let inbox = coalition.inbox();
    let carol = coalition.agent("carol").await.expect("carol in coalition");

    carol
        .send(
            "dave",
            ChatMessage {
                content: "race".to_string(),
            },
        )
        .await
        .expect("carol → dave send");

    let d = timeout(Duration::from_secs(5), inbox.recv())
        .await
        .expect("delivery timed out — handshake failed to prevent a lost first message")
        .expect("inbox bus closed unexpectedly");
    assert_eq!(d.recipient, "dave");
    assert_eq!(
        d.message.payload,
        ChatMessage {
            content: "race".to_string()
        }
    );

    coalition.shutdown().await;
}

/// **N-agent fan-out.** One sender to many recipients; assert every recipient's
/// delivery lands on the shared MPMC bus exactly once.
async fn scenario_fanout() {
    const WORKERS: [&str; 4] = ["w1", "w2", "w3", "w4"];
    let mut names = vec!["hub".to_string()];
    names.extend(WORKERS.iter().map(|w| w.to_string()));

    let coalition = Coalition::<ChatMessage>::new(names)
        .await
        .expect("coalition creation");
    let inbox = coalition.inbox();
    let hub = coalition.agent("hub").await.expect("hub in coalition");

    for w in WORKERS {
        hub.send(
            w,
            ChatMessage {
                content: format!("hi {w}"),
            },
        )
        .await
        .unwrap_or_else(|e| panic!("hub → {w} send: {e}"));
    }

    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for _ in 0..WORKERS.len() {
        let d = timeout(Duration::from_secs(5), inbox.recv())
            .await
            .expect("fan-out delivery timed out")
            .expect("inbox bus closed unexpectedly");
        *seen.entry(d.recipient).or_default() += 1;
    }
    for w in WORKERS {
        assert_eq!(
            seen.get(w),
            Some(&1),
            "worker {w} should receive exactly once"
        );
    }

    coalition.shutdown().await;
}

/// **Bus backpressure.** Flood a single sink with more messages than the bus
/// capacity (256) while a deliberately-slow consumer drains concurrently. The
/// bounded bus must apply backpressure on the listen loop rather than dropping —
/// every message survives. The consumer runs concurrently with the flood.
async fn scenario_backpressure() {
    const N: usize = 300; // > INBOX_CAPACITY (256)

    let coalition = Coalition::<ChatMessage>::new(vec!["src".to_string(), "sink".to_string()])
        .await
        .expect("coalition creation");
    let inbox = coalition.inbox();

    let drainer = tokio::spawn(async move {
        let mut count = 0usize;
        while count < N {
            match timeout(Duration::from_secs(15), inbox.recv()).await {
                Ok(Ok(d)) => {
                    assert_eq!(d.recipient, "sink");
                    count += 1;
                    // Slow consumer — lets the producer outrun us so the bounded
                    // bus actually fills and backpressure engages on the loop.
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                _ => break, // bus closed early or drain stalled
            }
        }
        count
    });

    let src = coalition.agent("src").await.expect("src in coalition");
    for i in 0..N {
        src.send(
            "sink",
            ChatMessage {
                content: format!("m{i}"),
            },
        )
        .await
        .unwrap_or_else(|e| panic!("flood send {i}: {e}"));
    }

    let count = drainer.await.expect("drainer task");
    assert_eq!(
        count, N,
        "every flooded message must survive backpressure (no drops)"
    );

    coalition.shutdown().await;
}

/// Receive from `inbox`, adding one to `seen[payload]` per delivery, until
/// `seen` holds `want` distinct payloads, a `recv` waits longer than
/// `per_recv`, or the bus closes.
async fn recv_distinct(
    inbox: &async_channel::Receiver<Delivery<ChatMessage>>,
    want: usize,
    per_recv: Duration,
    seen: &mut HashMap<String, usize>,
) {
    while seen.len() < want {
        match timeout(per_recv, inbox.recv()).await {
            Ok(Ok(d)) => *seen.entry(d.message.payload.content).or_default() += 1,
            _ => break,
        }
    }
}

/// **Startup with a backlog above bus capacity.** An agent restarted with
/// more unread durable messages than the bus holds (300 > 256) still lets
/// `Coalition::new` return, and the whole backlog is then delivered exactly
/// once to a consumer that starts after `Coalition::new` returns.
async fn scenario_startup_backlog() {
    const N: usize = 300;
    let names = || vec!["bl_src".to_string(), "bl_sink".to_string()];

    let c1 = Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-1 coalition");
    let src = c1.agent("bl_src").await.expect("bl_src in coalition");
    c1.shutdown().await;
    for i in 0..N {
        src.send(
            "bl_sink",
            ChatMessage {
                content: format!("bl{i}"),
            },
        )
        .await
        .unwrap_or_else(|e| panic!("backlog send {i}: {e}"));
    }

    let c2 = timeout(
        Duration::from_secs(30),
        Coalition::<ChatMessage>::new(names()),
    )
    .await
    .expect("Coalition::new hung with a 300-message backlog")
    .unwrap_or_else(|e| panic!("Coalition::new with a 300-message backlog failed: {e:?}"));

    let inbox = c2.inbox();
    let mut seen = HashMap::new();
    recv_distinct(&inbox, N, Duration::from_secs(15), &mut seen).await;
    let missing: Vec<usize> = (0..N)
        .filter(|i| !seen.contains_key(&format!("bl{i}")))
        .collect();
    assert!(
        missing.is_empty(),
        "backlog messages never delivered after startup: {missing:?}"
    );
    let dups: Vec<_> = seen.iter().filter(|(_, n)| **n > 1).collect();
    assert!(
        dups.is_empty(),
        "backlog messages delivered twice: {dups:?}"
    );

    c2.shutdown().await;
}

/// **Shutdown with a full bus, then replay.** A sink restarted with a
/// 300-message backlog and no consumer fills the bus (256) in one catch-up
/// pass and waits on the next send. `shutdown()` still returns. The
/// deliveries already on the bus stay readable from the old inbox; a new
/// coalition for the same agents delivers the rest. Each `Agent::send` here is
/// its own changeset, so across the two inboxes every message arrives exactly
/// once.
async fn scenario_full_bus_shutdown_and_replay() {
    const N: usize = 300;
    let names = || vec!["fb_src".to_string(), "fb_sink".to_string()];

    let c0 = Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-0 coalition");
    let src = c0.agent("fb_src").await.expect("fb_src in coalition");
    c0.shutdown().await;
    for i in 0..N {
        src.send(
            "fb_sink",
            ChatMessage {
                content: format!("fb{i}"),
            },
        )
        .await
        .unwrap_or_else(|e| panic!("backlog send {i}: {e}"));
    }

    let c1 = Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-1 coalition");
    let inbox1 = c1.inbox();
    timeout(Duration::from_secs(15), async {
        while !inbox1.is_full() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("bus never filled; it holds {}", inbox1.len()));

    timeout(Duration::from_secs(15), c1.shutdown())
        .await
        .expect("shutdown hung with a full bus and no consumer");

    let mut seen = HashMap::new();
    recv_distinct(&inbox1, N, Duration::from_secs(1), &mut seen).await;
    let from_old_bus = seen.len();

    let c2 = Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-2 coalition (restart)");
    let inbox2 = c2.inbox();
    recv_distinct(&inbox2, N, Duration::from_secs(15), &mut seen).await;
    let missing: Vec<usize> = (0..N)
        .filter(|i| !seen.contains_key(&format!("fb{i}")))
        .collect();
    assert!(
        missing.is_empty(),
        "messages lost across shutdown + restart ({from_old_bus} read from the old bus): {missing:?}"
    );
    let dups: Vec<_> = seen.iter().filter(|(_, n)| **n > 1).collect();
    assert!(
        dups.is_empty(),
        "messages delivered twice across shutdown + restart ({from_old_bus} read from the old bus): {} duplicates {dups:?}",
        dups.len()
    );

    c2.shutdown().await;
}

/// **Stop inside a multi-message changeset.** A sink restarted with 255 single
/// messages and then one transaction that RELATEs three messages to it, with
/// no consumer, puts the 255 and the transaction's first message on the bus
/// (256, full) and waits on the second. After `shutdown()`, the old inbox
/// holds those 256; a new coalition delivers the transaction's other two.
/// Across the two inboxes every message arrives exactly once.
async fn scenario_stop_mid_changeset(db: &Surreal<any::Any>) {
    const SINGLES: usize = 255;
    const TX: [&str; 3] = ["mc_tx_a", "mc_tx_b", "mc_tx_c"];
    let names = || vec!["mc_src".to_string(), "mc_sink".to_string()];

    let c0 = Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-0 coalition");
    let src = c0.agent("mc_src").await.expect("mc_src in coalition");
    c0.shutdown().await;
    for i in 0..SINGLES {
        src.send(
            "mc_sink",
            ChatMessage {
                content: format!("mc{i}"),
            },
        )
        .await
        .unwrap_or_else(|e| panic!("single send {i}: {e}"));
    }
    let relate = |content: &str| {
        format!(
            "RELATE agent:mc_src->message->agent:mc_sink \
             CONTENT {{ created: time::now(), payload: {{ content: '{content}' }} }};"
        )
    };
    let tx = format!(
        "BEGIN TRANSACTION; {} {} {} COMMIT TRANSACTION;",
        relate(TX[0]),
        relate(TX[1]),
        relate(TX[2])
    );
    db.query(tx)
        .await
        .and_then(|r| r.check())
        .expect("three-message transaction");

    let c1 = Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-1 coalition");
    let inbox1 = c1.inbox();
    timeout(Duration::from_secs(15), async {
        while !inbox1.is_full() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("bus never filled; it holds {}", inbox1.len()));
    timeout(Duration::from_secs(15), c1.shutdown())
        .await
        .expect("shutdown hung with a full bus and no consumer");

    let mut seen = HashMap::new();
    recv_distinct(
        &inbox1,
        SINGLES + TX.len(),
        Duration::from_secs(1),
        &mut seen,
    )
    .await;
    assert!(
        seen.contains_key(TX[0]) && !seen.contains_key(TX[1]),
        "precondition: the old bus must end inside the transaction (hold {} but not {}); \
         it holds {} deliveries",
        TX[0],
        TX[1],
        seen.len()
    );

    let c2 = Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-2 coalition (restart)");
    let inbox2 = c2.inbox();
    recv_distinct(
        &inbox2,
        SINGLES + TX.len(),
        Duration::from_secs(5),
        &mut seen,
    )
    .await;
    let expected: Vec<String> = (0..SINGLES)
        .map(|i| format!("mc{i}"))
        .chain(TX.iter().map(|s| s.to_string()))
        .collect();
    let missing: Vec<&String> = expected.iter().filter(|m| !seen.contains_key(*m)).collect();
    let dups: Vec<_> = seen.iter().filter(|(_, n)| **n > 1).collect();
    assert!(
        missing.is_empty() && dups.is_empty(),
        "stop inside a changeset: missing {missing:?}, duplicated {dups:?}"
    );

    c2.shutdown().await;
}

/// `(versionstamp, change_index)` of the persisted `cursor:<agent>` row, or
/// `None` when the row is missing or has no integer versionstamp.
async fn cursor_position(db: &Surreal<any::Any>, agent: &str) -> Option<(i64, i64)> {
    let row: Option<surrealdb_types::Value> = db
        .select(("cursor", agent))
        .await
        .unwrap_or_else(|e| panic!("read cursor:{agent}: {e}"));
    let Some(surrealdb_types::Value::Object(o)) = row else {
        return None;
    };
    let int = |key: &str| match o.get(key) {
        Some(surrealdb_types::Value::Number(n)) => n.to_int(),
        _ => None,
    };
    Some((int("versionstamp")?, int("change_index").unwrap_or(0)))
}

/// A SurrealQL block that loops on the server, then yields `NONE`. The loop
/// ends when a check finds that `secs` seconds have passed since the block
/// started, or after its last iteration: 100 000 outer iterations, each one
/// check and then up to 1000 inner iterations of one check each, so at most
/// 100 100 000 checks. Each check reads its own `time::now()`.
fn busy_wait(secs: u64) -> String {
    format!(
        "{{ LET $end = time::now() + {secs}s; \
         FOR $i IN 0..100000 {{ \
             IF time::now() > $end {{ BREAK }}; \
             FOR $j IN 0..1000 {{ IF time::now() > $end {{ BREAK }} }}; \
         }}; \
         NONE }}"
    )
}

/// Make every server-side read of `<table>:<agent>` wait `secs` seconds,
/// through a computed field `stall` on `table` that runs [`busy_wait`].
async fn stall_reads(db: &Surreal<any::Any>, table: &str, agent: &str, secs: u64) {
    db.query(format!(
        "DEFINE FIELD OVERWRITE stall ON {table} COMPUTED \
         IF id = {table}:{agent} {}",
        busy_wait(secs)
    ))
    .await
    .and_then(|r| r.check())
    .unwrap_or_else(|e| panic!("define the {table} stall field: {e}"));
}

/// [`stall_reads`] on the `cursor` table.
async fn stall_cursor_reads(db: &Surreal<any::Any>, agent: &str, secs: u64) {
    stall_reads(db, "cursor", agent, secs).await;
}

/// Remove the field [`stall_reads`] defines on `table`.
async fn remove_stall(db: &Surreal<any::Any>, table: &str) {
    db.query(format!("REMOVE FIELD IF EXISTS stall ON {table}"))
        .await
        .and_then(|r| r.check())
        .unwrap_or_else(|e| panic!("remove the {table} stall field: {e}"));
}

/// Remove the field [`stall_cursor_reads`] defines.
async fn remove_cursor_stall(db: &Surreal<any::Any>) {
    remove_stall(db, "cursor").await;
}

/// Sleep until `secs` seconds plus 500 ms have passed since `since`, so that a
/// stalled read started at `since` has ended on the server.
async fn wait_out_stall(since: tokio::time::Instant, secs: u64) {
    tokio::time::sleep_until(since + Duration::from_secs(secs) + Duration::from_millis(500)).await;
}

/// Poll the server's live-query count on `message` every 20 ms until it
/// equals `want` or `within` elapses; return the last count read.
async fn wait_for_lives(db: &Surreal<any::Any>, want: usize, within: Duration) -> usize {
    let deadline = tokio::time::Instant::now() + within;
    let mut now = message_lives(db).await.len();
    while now != want && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        now = message_lives(db).await.len();
    }
    now
}

/// Poll the server's live-query count on `message` every 100 ms until it has
/// read the same value on every poll for at least 1 s, and return it; after
/// 10 s without that, return every count read.
async fn stable_lives(db: &Surreal<any::Any>) -> Result<usize, Vec<usize>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut seen = vec![message_lives(db).await.len()];
    let mut since = tokio::time::Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let now = message_lives(db).await.len();
        if Some(&now) != seen.last() {
            since = tokio::time::Instant::now();
        }
        seen.push(now);
        if since.elapsed() >= Duration::from_secs(1) {
            return Ok(now);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(seen);
        }
    }
}

/// Seconds a stalled read waits on the server in the scenarios bounded by a
/// 1 s ready timeout and a 3 s outer timeout.
const STALL_SECS: u64 = 4;

/// **An already-cancelled parent makes no database call.** With no `agent`
/// row for `cp_fresh`, `Coalition::new_with_parent` under a cancelled parent
/// returns `Cancelled` with no agent within 5 s, and `agent:cp_fresh` still
/// does not exist.
async fn scenario_cancelled_parent_makes_no_db_call(db: &Surreal<any::Any>) {
    const NAME: &str = "cp_fresh";
    db.query("DELETE agent:cp_fresh; DELETE cursor:cp_fresh;")
        .await
        .and_then(|r| r.check())
        .expect("reset cp_fresh");
    let parent = CancellationToken::new();
    parent.cancel();
    let result = timeout(
        Duration::from_secs(5),
        Coalition::<ChatMessage>::new_with_parent(vec![NAME.to_string()], &parent),
    )
    .await
    .expect("Coalition::new_with_parent hung under a cancelled parent");
    let row: Option<surrealdb_types::Value> = db
        .select((AGENT_TABLE, NAME))
        .await
        .expect("read agent:cp_fresh");
    if let Ok(c) = &result {
        c.shutdown().await;
    }
    assert!(
        row.is_none(),
        "a cancelled parent must stop Coalition::new before any database call; \
         agent:{NAME} was created: {row:?}"
    );
    match result {
        Err(Error::Cancelled { agent }) => assert_eq!(agent, None),
        Err(e) => panic!("expected Cancelled with no agent, got {e:?}"),
        Ok(_) => panic!("Coalition::new_with_parent must not start under a cancelled parent"),
    }
}

/// **A stalled startup call does not stop the return.** `st_stall`'s cursor
/// read waits [`STALL_SECS`] on the server. `Coalition::new_with_ready_timeout`
/// for `st_ok` and `st_stall` with a 1 s ready timeout returns
/// `ReadyTimeout` for `st_stall` within 3 s.
async fn scenario_stalled_startup_returns_ready_timeout(db: &Surreal<any::Any>) {
    let names = || vec!["st_ok".to_string(), "st_stall".to_string()];
    Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-0 coalition")
        .shutdown()
        .await;
    stall_cursor_reads(db, "st_stall", STALL_SECS).await;
    let probe = timeout(
        Duration::from_secs(1),
        db.select::<Option<surrealdb_types::Value>>(("cursor", "st_stall")),
    )
    .await;
    assert!(
        probe.is_err(),
        "precondition: a read of cursor:st_stall must stall; it returned {probe:?}"
    );

    let began = tokio::time::Instant::now();
    let result = timeout(
        Duration::from_secs(3),
        Coalition::<ChatMessage>::new_with_ready_timeout(names(), Duration::from_secs(1)),
    )
    .await;
    let elapsed = began.elapsed();
    remove_cursor_stall(db).await;
    wait_out_stall(began, STALL_SECS).await;
    let result = result.unwrap_or_else(|_| {
        panic!("Coalition::new did not return within 3 s with a stalled cursor read ({elapsed:?})")
    });
    match result {
        Err(Error::ReadyTimeout { agent, .. }) => assert_eq!(agent, "st_stall"),
        Err(e) => panic!("expected ReadyTimeout for st_stall, got {e:?}"),
        Ok(c) => {
            c.shutdown().await;
            panic!("Coalition::new must not start with a stalled cursor read");
        }
    }
}

/// **A dropped `Coalition::new` future ends its loops.** `dn_stall`'s cursor
/// read waits [`STALL_SECS`] on the server, so `Coalition::new` for `dn_ok`
/// and `dn_stall` cannot complete. Once `dn_ok`'s live query is registered
/// and 500 ms more have passed, the future is dropped; the server's
/// live-query count returns to its earlier value within 10 s.
async fn scenario_dropped_new_cancels_loops(db: &Surreal<any::Any>) {
    let names = || vec!["dn_ok".to_string(), "dn_stall".to_string()];
    Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-0 coalition")
        .shutdown()
        .await;
    stall_cursor_reads(db, "dn_stall", STALL_SECS).await;
    let before = message_lives(db).await.len();

    let began = tokio::time::Instant::now();
    let mut building = Box::pin(Coalition::<ChatMessage>::new_with_ready_timeout(
        names(),
        Duration::from_secs(30),
    ));
    let during = tokio::select! {
        result = &mut building => {
            remove_cursor_stall(db).await;
            panic!("Coalition::new returned while dn_stall stalled: {:?}", result.err());
        }
        during = wait_for_lives(db, before + 1, Duration::from_secs(10)) => during,
    };
    assert_eq!(
        during,
        before + 1,
        "precondition: dn_ok must register one live query ({before} before, {during} during)"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(building);

    let after = wait_for_lives(db, before, Duration::from_secs(10)).await;
    remove_cursor_stall(db).await;
    wait_out_stall(began, STALL_SECS).await;
    assert_eq!(
        after, before,
        "dropping the Coalition::new future must end its listen loops: {after} live queries \
         remain, {before} expected"
    );
}

/// **A stalled database call of `Agent::new` is bounded by the ready
/// timeout.** Reads of `agent:as_stall` wait [`STALL_SECS`] on the server.
/// `Coalition::new_with_ready_timeout` for `as_ok` and `as_stall` with a 1 s
/// ready timeout returns `AgentCreateTimeout` for `as_stall` within 3 s.
async fn scenario_stalled_agent_record_returns_create_timeout(db: &Surreal<any::Any>) {
    let names = || vec!["as_ok".to_string(), "as_stall".to_string()];
    Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-0 coalition")
        .shutdown()
        .await;
    stall_reads(db, AGENT_TABLE, "as_stall", STALL_SECS).await;

    let began = tokio::time::Instant::now();
    let result = timeout(
        Duration::from_secs(3),
        Coalition::<ChatMessage>::new_with_ready_timeout(names(), Duration::from_secs(1)),
    )
    .await;
    let elapsed = began.elapsed();
    remove_stall(db, AGENT_TABLE).await;
    wait_out_stall(began, STALL_SECS).await;
    let result = result.unwrap_or_else(|_| {
        panic!("Coalition::new did not return within 3 s with a stalled agent read ({elapsed:?})")
    });
    match result {
        Err(Error::AgentCreateTimeout { agent, timeout }) => {
            assert_eq!(
                (agent.as_str(), timeout),
                ("as_stall", Duration::from_secs(1))
            );
        }
        Err(e) => panic!("expected AgentCreateTimeout for as_stall, got {e:?}"),
        Ok(c) => {
            c.shutdown().await;
            panic!("Coalition::new must not start with a stalled agent read");
        }
    }
}

/// **A cancel during a stalled `Agent::new` names that agent.** `cs_ok` and
/// `cs_stall` exist, and reads of `agent:cs_stall` wait 10 s on the server; a
/// 1 s read of it must time out, and that read's stall is waited out. Once
/// the server's live-query count on `message` is stable, the
/// `Coalition::new_with_parent` future for `cs_ok` then `cs_stall` is polled
/// until that count rises by exactly one: the gate on `cs_ok`'s subscribe,
/// after which the build is in `cs_stall`'s `Agent::new`. The parent is then
/// cancelled. Within 7 s of the cancel (`cs_ok`'s loop teardown of up to
/// 6 s, plus a 1 s margin), well under the 10 s stall, the build returns
/// `Cancelled` for `cs_stall`, the second name. Afterwards the live-query
/// count returns to its value before the build within 10 s.
async fn scenario_cancel_during_stalled_agent_create(db: &Surreal<any::Any>) {
    const NAME: &str = "cs_stall";
    const STALL: u64 = 10;
    const BOUND: Duration = Duration::from_secs(7);
    let names = || vec!["cs_ok".to_string(), NAME.to_string()];
    Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-0 coalition")
        .shutdown()
        .await;
    stall_reads(db, AGENT_TABLE, NAME, STALL).await;
    let probe_start = tokio::time::Instant::now();
    let probe = timeout(
        Duration::from_secs(1),
        db.select::<Option<surrealdb_types::Value>>((AGENT_TABLE, NAME)),
    )
    .await;
    if probe.is_ok() {
        remove_stall(db, AGENT_TABLE).await;
        panic!("precondition: a read of agent:{NAME} must stall; it returned {probe:?}");
    }
    wait_out_stall(probe_start, STALL).await;

    let before = match stable_lives(db).await {
        Ok(n) => n,
        Err(seen) => {
            remove_stall(db, AGENT_TABLE).await;
            panic!(
                "precondition: the live-query count on message must be stable for 1 s within \
                 10 s; counts seen {seen:?}"
            );
        }
    };
    let parent = CancellationToken::new();
    let mut building = Box::pin(Coalition::<ChatMessage>::new_with_parent(names(), &parent));
    let subscribed = tokio::select! {
        result = &mut building => {
            remove_stall(db, AGENT_TABLE).await;
            panic!(
                "Coalition::new_with_parent returned before cs_ok's live query was seen: {:?}",
                result.err()
            );
        }
        subscribed = wait_for_lives(db, before + 1, Duration::from_secs(10)) => subscribed,
    };
    let gate_at = tokio::time::Instant::now();
    parent.cancel();
    let cancelled_at = tokio::time::Instant::now();
    if subscribed != before + 1 {
        remove_stall(db, AGENT_TABLE).await;
        panic!(
            "precondition: cs_ok's loop must register one live query before the cancel \
             ({before} before, {subscribed} at the cancel)"
        );
    }
    let result = timeout(Duration::from_secs(STALL + 3), building).await;
    let since_cancel = cancelled_at.elapsed();
    remove_stall(db, AGENT_TABLE).await;
    wait_out_stall(gate_at, STALL).await;
    let result = result.unwrap_or_else(|_| {
        panic!(
            "Coalition::new_with_parent did not return within {} s of the cancel during a \
             stalled agent read ({since_cancel:?} since the cancel)",
            STALL + 3
        )
    });
    assert!(
        since_cancel < BOUND,
        "the cancel must interrupt the stalled agent read: the build returned \
         {since_cancel:?} after the cancel, expected less than {BOUND:?} (stall {STALL} s)"
    );
    match result {
        Err(Error::Cancelled { agent }) => assert_eq!(
            agent.as_deref(),
            Some(NAME),
            "Cancelled must name {NAME}, cancelled during its stalled Agent::new; got agent \
             {agent:?}"
        ),
        Err(e) => panic!("expected Cancelled for {NAME}, got {e:?}"),
        Ok(c) => {
            c.shutdown().await;
            panic!("Coalition::new_with_parent returned Ok after its parent was cancelled");
        }
    }
    let after = wait_for_lives(db, before, Duration::from_secs(10)).await;
    assert_eq!(
        after, before,
        "the cancelled build must leave no live query on message: {after} remain, {before} \
         before the build"
    );
}

/// **A cancel after every ready signal and before the start signal returns
/// `Cancelled`.** `ca_b`'s cursor read waits 3 s on the server. The
/// `Coalition::new_with_parent` future for `ca_b` then `ca_a` is polled until
/// `ca_a`'s live query is registered (so both loops are spawned), then left
/// unpolled until `ca_b`'s live query is registered and 500 ms more have
/// passed, so both loops have sent their ready signal. The parent is then
/// cancelled, and the future returns `Cancelled` with no agent within 10 s.
async fn scenario_cancel_after_ready_before_start(db: &Surreal<any::Any>) {
    const STALL: u64 = 3;
    let names = || vec!["ca_b".to_string(), "ca_a".to_string()];
    Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-0 coalition")
        .shutdown()
        .await;
    stall_cursor_reads(db, "ca_b", STALL).await;
    let before = message_lives(db).await.len();
    let parent = CancellationToken::new();

    let mut building = Box::pin(Coalition::<ChatMessage>::new_with_parent(names(), &parent));
    let first = tokio::select! {
        result = &mut building => {
            remove_cursor_stall(db).await;
            panic!("Coalition::new returned while ca_b stalled: {:?}", result.err());
        }
        first = wait_for_lives(db, before + 1, Duration::from_secs(10)) => first,
    };
    let both = wait_for_lives(db, before + 2, Duration::from_secs(10)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    remove_cursor_stall(db).await;
    assert_eq!(
        (first, both),
        (before + 1, before + 2),
        "precondition: ca_a then ca_b must register a live query ({before} before)"
    );

    parent.cancel();
    let result = timeout(Duration::from_secs(10), building)
        .await
        .expect("Coalition::new hung after its parent was cancelled");
    match result {
        Err(Error::Cancelled { agent }) => assert_eq!(agent, None),
        Err(e) => panic!("expected Cancelled with no agent, got {e:?}"),
        Ok(c) => {
            c.shutdown().await;
            panic!("Coalition::new returned Ok after its parent was cancelled before start");
        }
    }
}

/// **A failed `Coalition::new` keeps a fresh agent's cursor.** With no
/// `agent` or `cursor` row for `fk_src` and `fk_x`, `Coalition::new` for
/// `fk_src`, `fk_x` and the invalid name `bad name` fails with
/// `InvalidAgentName`. Afterwards `cursor:fk_x` exists; `Agent::new("fk_x")`
/// leaves it unchanged; a message `fk_src` sends to `fk_x` is then delivered
/// by a new coalition for `fk_src` and `fk_x` within 5 s.
async fn scenario_failed_new_keeps_fresh_cursor(db: &Surreal<any::Any>) {
    db.query("DELETE agent:fk_src; DELETE cursor:fk_src; DELETE agent:fk_x; DELETE cursor:fk_x;")
        .await
        .and_then(|r| r.check())
        .expect("reset fk_src and fk_x");
    let result = Coalition::<ChatMessage>::new(vec![
        "fk_src".to_string(),
        "fk_x".to_string(),
        "bad name".to_string(),
    ])
    .await;
    match &result {
        Err(Error::InvalidAgentName { name }) => assert_eq!(name, "bad name"),
        Err(e) => panic!("expected InvalidAgentName, got {e:?}"),
        Ok(_) => panic!("a malformed agent name should be rejected"),
    }
    let created = cursor_position(db, "fk_x").await;
    assert!(
        created.is_some(),
        "cursor:fk_x must exist after Coalition::new created agent:fk_x and failed; \
         agent row {:?}, cursor {created:?}",
        db.select::<Option<surrealdb_types::Value>>((AGENT_TABLE, "fk_x"))
            .await
            .ok()
            .flatten()
    );

    let src = Agent::new("fk_src").await.expect("fk_src agent");
    src.send(
        "fk_x",
        ChatMessage {
            content: "fk_m".to_string(),
        },
    )
    .await
    .expect("fk_src → fk_x send");
    Agent::new("fk_x").await.expect("reuse fk_x");
    let reused = cursor_position(db, "fk_x").await;
    assert_eq!(
        reused, created,
        "Agent::new on an existing agent moved cursor:fk_x from {created:?} to {reused:?}"
    );

    let c = Coalition::<ChatMessage>::new(vec!["fk_src".to_string(), "fk_x".to_string()])
        .await
        .expect("restart coalition");
    let inbox = c.inbox();
    let mut seen = HashMap::new();
    recv_distinct(&inbox, 1, Duration::from_secs(5), &mut seen).await;
    c.shutdown().await;
    assert!(
        seen.contains_key("fk_m"),
        "the message sent to fk_x before its next start was not delivered; got {seen:?}"
    );
}

/// **An existing agent that lost its cursor gets its backlog.** `lc_x` is
/// created by a coalition that then shuts down; `cursor:lc_x` is deleted and
/// `lc_src` sends 20 messages to `lc_x`. A new coalition for `lc_src` and
/// `lc_x` delivers each of the 20 at least once, each `recv` bounded by 5 s.
/// Precondition: the changefeed retains fewer than 1 000 changesets, the
/// most one `SHOW CHANGES` returns.
async fn scenario_lost_cursor_replays_backlog(db: &Surreal<any::Any>) {
    const N: usize = 20;
    let retained: surrealdb_types::Value = db
        .query(format!(
            "SHOW CHANGES FOR TABLE {MESSAGE_TABLE} SINCE 0 LIMIT 1000"
        ))
        .await
        .expect("count retained changesets")
        .take(0)
        .expect("retained changesets");
    let retained = match &retained {
        surrealdb_types::Value::Array(a) => a.len(),
        _ => 0,
    };
    assert!(
        retained < 1000,
        "precondition: fewer than 1000 retained changesets; found {retained}"
    );
    let names = || vec!["lc_src".to_string(), "lc_x".to_string()];
    let c0 = Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-0 coalition");
    let src = c0.agent("lc_src").await.expect("lc_src in coalition");
    c0.shutdown().await;
    db.query("DELETE cursor:lc_x")
        .await
        .and_then(|r| r.check())
        .expect("delete cursor:lc_x");
    for i in 0..N {
        src.send(
            "lc_x",
            ChatMessage {
                content: format!("lc{i}"),
            },
        )
        .await
        .unwrap_or_else(|e| panic!("backlog send {i}: {e}"));
    }

    let c1 = Coalition::<ChatMessage>::new(names())
        .await
        .expect("restart coalition");
    let inbox = c1.inbox();
    let mut seen = HashMap::new();
    recv_distinct(&inbox, N, Duration::from_secs(5), &mut seen).await;
    c1.shutdown().await;
    let missing: Vec<usize> = (0..N)
        .filter(|i| !seen.contains_key(&format!("lc{i}")))
        .collect();
    assert!(
        missing.is_empty(),
        "an existing agent without a cursor must receive its backlog: {} of {N} arrived, \
         missing {missing:?}",
        N - missing.len()
    );
}

/// **A cancel during the first page query returns `Cancelled` for that
/// agent.** `pq_sink`'s cursor predates 1 000 changesets of traffic between
/// two other agents, each with a 20 000-character payload, so its first page
/// query returns 1 000 changesets; a
/// probe of that page must take at least 25 ms.
/// `Coalition::new_with_parent` for `pq_sink` is polled while the server's
/// live-query count is read back to back; once `pq_sink`'s live query is
/// registered, the parent is cancelled, and the future returns `Cancelled`
/// for `pq_sink` within 10 s.
async fn scenario_cancel_during_first_page(db: &Surreal<any::Any>) {
    const TRAFFIC: usize = 1_000;
    Coalition::<ChatMessage>::new(vec![
        "pq_sink".to_string(),
        "pq_a".to_string(),
        "pq_b".to_string(),
    ])
    .await
    .expect("round-0 coalition")
    .shutdown()
    .await;
    let relate = "RELATE agent:pq_a->message->agent:pq_b \
                  CONTENT { created: time::now(), payload: { content: string::repeat('pq', 10000) } };";
    db.query(relate.repeat(TRAFFIC))
        .await
        .and_then(|r| r.check())
        .expect("other agents' traffic");
    let (since, _) = cursor_position(db, "pq_sink")
        .await
        .expect("pq_sink cursor");
    let began = tokio::time::Instant::now();
    let page: surrealdb_types::Value = db
        .query(format!(
            "SHOW CHANGES FOR TABLE {MESSAGE_TABLE} SINCE {since} LIMIT 1000"
        ))
        .await
        .expect("probe page")
        .take(0)
        .expect("probe page result");
    let page_time = began.elapsed();
    let page_len = match &page {
        surrealdb_types::Value::Array(a) => a.len(),
        _ => 0,
    };
    drop(page);
    assert!(
        page_len == TRAFFIC && page_time >= Duration::from_millis(25),
        "precondition: pq_sink's first page must hold {TRAFFIC} changesets and take at least \
         25 ms; it held {page_len} and took {page_time:?}"
    );
    let before = message_lives(db).await.len();
    let parent = CancellationToken::new();

    let mut building = Box::pin(Coalition::<ChatMessage>::new_with_parent(
        vec!["pq_sink".to_string()],
        &parent,
    ));
    let during = tokio::select! {
        result = &mut building => {
            let err = result.err();
            panic!("Coalition::new returned before pq_sink's live query was seen: {err:?}");
        }
        during = async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let mut now = message_lives(db).await.len();
            while now != before + 1 && tokio::time::Instant::now() < deadline {
                now = message_lives(db).await.len();
            }
            now
        } => during,
    };
    parent.cancel();
    assert_eq!(
        during,
        before + 1,
        "precondition: pq_sink must register one live query ({before} before, {during} during)"
    );
    let result = timeout(Duration::from_secs(10), building)
        .await
        .expect("Coalition::new hung after its parent was cancelled");
    match result {
        Err(Error::Cancelled { agent }) => assert_eq!(
            agent.as_deref(),
            Some("pq_sink"),
            "Cancelled must name pq_sink, cancelled during its first page; got agent {agent:?}"
        ),
        Err(e) => panic!("expected Cancelled for pq_sink, got {e:?}"),
        Ok(c) => {
            c.shutdown().await;
            panic!("Coalition::new returned Ok after its parent was cancelled");
        }
    }
}

/// Highest versionstamp in the `message` changefeed and the length of its
/// first page, read in pages from `SINCE 0` until a page holds no changeset.
async fn feed_end(db: &Surreal<any::Any>) -> (i64, usize) {
    let (mut highest, mut first_page, mut since) = (0, None, 0);
    loop {
        let page: surrealdb_types::Value = db
            .query(format!(
                "SHOW CHANGES FOR TABLE {MESSAGE_TABLE} SINCE {since} LIMIT 1000"
            ))
            .await
            .expect("read a feed page")
            .take(0)
            .expect("feed page result");
        let surrealdb_types::Value::Array(changesets) = page else {
            panic!("SHOW CHANGES reply is not an array: {page:?}");
        };
        first_page.get_or_insert(changesets.len());
        if changesets.is_empty() {
            return (highest, first_page.unwrap_or(0));
        }
        for changeset in changesets.iter() {
            let versionstamp = match changeset {
                surrealdb_types::Value::Object(o) => match o.get("versionstamp") {
                    Some(surrealdb_types::Value::Number(n)) => n.to_int(),
                    _ => None,
                },
                _ => None,
            };
            highest = highest.max(versionstamp.expect("integer versionstamp"));
        }
        since = highest + 1;
    }
}

/// **A new agent starts after a feed longer than one page.** The changefeed
/// holds more than 1 000 changesets, the last 1 100 of them messages addressed
/// to `ls_new`, which has no `agent` or `cursor` row. After `Coalition::new`
/// for `ls_new` and `ls_src`, `cursor:ls_new` is 1 above the feed's last
/// versionstamp, no delivery arrives within 2 s, and a message sent afterwards
/// is the one delivery.
async fn scenario_new_agent_skips_a_long_feed(db: &Surreal<any::Any>) {
    const BACKLOG: usize = 1_100;
    db.query("DELETE agent:ls_new; DELETE cursor:ls_new;")
        .await
        .and_then(|r| r.check())
        .expect("reset ls_new");
    let relate = "RELATE agent:ls_src->message->agent:ls_new \
                  CONTENT { created: time::now(), payload: { content: 'ls_backlog' } };";
    db.query(relate.repeat(BACKLOG))
        .await
        .and_then(|r| r.check())
        .expect("backlog for ls_new");
    let (last, first_page) = feed_end(db).await;
    assert_eq!(
        first_page, 1_000,
        "precondition: the feed must be longer than one page; its first page holds {first_page}"
    );

    let c = Coalition::<ChatMessage>::new(vec!["ls_new".to_string(), "ls_src".to_string()])
        .await
        .expect("coalition with a new agent");
    let inbox = c.inbox();
    let cursor = cursor_position(db, "ls_new").await;
    let backlog_delivery = timeout(Duration::from_secs(2), inbox.recv()).await;
    let src = c.agent("ls_src").await.expect("ls_src in coalition");
    src.send(
        "ls_new",
        ChatMessage {
            content: "ls_after".to_string(),
        },
    )
    .await
    .expect("ls_src → ls_new send");
    let after = timeout(Duration::from_secs(5), inbox.recv()).await;
    c.shutdown().await;

    assert_eq!(
        cursor,
        Some((last + 1, 0)),
        "cursor:ls_new must be 1 above the feed's last versionstamp {last}"
    );
    assert!(
        backlog_delivery.is_err(),
        "a new agent must get nothing from the backlog; got {backlog_delivery:?}"
    );
    let after = after
        .expect("the message sent after startup was not delivered within 5 s")
        .expect("inbox bus closed unexpectedly");
    assert_eq!(after.message.payload.content, "ls_after");
}

/// **One `Coalition::new` walks the changefeed once.** `wo_a` and `wo_b` have
/// no `agent` or `cursor` row. Writing `agent:wo_a` waits 2 s on the server,
/// after the walk that `wo_a` runs, and a message to `wo_b` is created during
/// that wait. `wo_b` starts from `wo_a`'s walk, so the message is delivered
/// within 5 s.
async fn scenario_new_agents_share_one_walk(db: &Surreal<any::Any>) {
    db.query("DELETE agent:wo_a; DELETE cursor:wo_a; DELETE agent:wo_b; DELETE cursor:wo_b;")
        .await
        .and_then(|r| r.check())
        .expect("reset wo_a and wo_b");
    db.query(format!(
        "DEFINE FIELD OVERWRITE stall ON {AGENT_TABLE} VALUE IF name = 'wo_a' {}",
        busy_wait(2)
    ))
    .await
    .and_then(|r| r.check())
    .expect("define the agent write stall field");

    let relate = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        db.query(format!(
            "RELATE agent:{AGENT_ALICE}->message->agent:wo_b \
             CONTENT {{ created: time::now(), payload: {{ content: 'wo_during' }} }}"
        ))
        .await
        .and_then(|r| r.check())
    };
    let names = vec!["wo_a".to_string(), "wo_b".to_string()];
    let (built, related) = tokio::join!(Coalition::<ChatMessage>::new(names), relate);
    remove_stall(db, AGENT_TABLE).await;
    related.expect("message to wo_b during the walk's coalition");
    let c = built.expect("coalition with two new agents");

    let delivered = timeout(Duration::from_secs(5), c.inbox().recv()).await;
    c.shutdown().await;
    let delivered = delivered
        .expect("wo_b must start from wo_a's walk; no delivery within 5 s")
        .expect("inbox bus closed unexpectedly");
    assert_eq!(
        (
            delivered.recipient.as_str(),
            delivered.message.payload.content.as_str()
        ),
        ("wo_b", "wo_during")
    );
}

/// **A stalled cursor save does not hold `shutdown()`.** Writing `cursor:sv_sink`
/// waits at least 5 s on the server. After a delivery to `sv_sink`, whose save is then in
/// flight, `Coalition::shutdown` takes at least 1 s, so the save stalled, and
/// returns within 3.5 s: the 2 s save limit and a margin.
async fn scenario_stalled_save_bounds_shutdown(db: &Surreal<any::Any>) {
    const STALL: u64 = 5;
    let c = Coalition::<ChatMessage>::new(vec!["sv_src".to_string(), "sv_sink".to_string()])
        .await
        .expect("coalition creation");
    db.query(format!(
        "DEFINE FIELD OVERWRITE stall ON cursor VALUE IF id = cursor:sv_sink {}",
        busy_wait(STALL)
    ))
    .await
    .and_then(|r| r.check())
    .expect("define the cursor write stall field");

    let src = c.agent("sv_src").await.expect("sv_src in coalition");
    src.send(
        "sv_sink",
        ChatMessage {
            content: "sv".to_string(),
        },
    )
    .await
    .expect("sv_src → sv_sink send");
    let delivered = timeout(Duration::from_secs(5), c.inbox().recv()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let began = tokio::time::Instant::now();
    c.shutdown().await;
    let elapsed = began.elapsed();
    remove_stall(db, "cursor").await;
    wait_out_stall(began, STALL).await;

    let delivered = delivered
        .expect("precondition: no delivery within 5 s")
        .expect("inbox bus closed unexpectedly");
    assert_eq!(delivered.recipient, "sv_sink");
    assert!(
        elapsed >= Duration::from_secs(1),
        "precondition: the cursor save must stall; shutdown took {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(3500),
        "shutdown with a stalled cursor save took {elapsed:?}"
    );
}

/// **A cursor save moves the row only forward.** With `cursor:fw_sink` set above
/// the feed, a delivery to `fw_sink` and its shutdown leave the row unchanged.
async fn scenario_cursor_save_moves_only_forward(db: &Surreal<any::Any>) {
    const AHEAD: i64 = i64::MAX - 1;
    let c = Coalition::<ChatMessage>::new(vec!["fw_src".to_string(), "fw_sink".to_string()])
        .await
        .expect("coalition creation");
    db.query(format!(
        "UPDATE cursor:fw_sink SET versionstamp = {AHEAD}, change_index = 3"
    ))
    .await
    .and_then(|r| r.check())
    .expect("move cursor:fw_sink ahead of the feed");

    let src = c.agent("fw_src").await.expect("fw_src in coalition");
    src.send(
        "fw_sink",
        ChatMessage {
            content: "fw".to_string(),
        },
    )
    .await
    .expect("fw_src → fw_sink send");
    let delivered = timeout(Duration::from_secs(5), c.inbox().recv()).await;
    c.shutdown().await;

    let delivered = delivered
        .expect("precondition: no delivery within 5 s")
        .expect("inbox bus closed unexpectedly");
    assert_eq!(delivered.recipient, "fw_sink");
    let row = cursor_position(db, "fw_sink").await;
    assert_eq!(row, Some((AHEAD, 3)), "cursor:fw_sink after a lower save");
}

/// **A failed `Coalition::new` moves no cursor past an undelivered message.**
/// `fc_a` has a 50-message backlog and `fc_b` has a negative cursor whose
/// read waits 2 s on the server. `Coalition::new` for `fc_src`, `fc_a` and
/// `fc_b` fails with `CursorLoad` for `fc_b`; when it returns, the server's
/// live-query count equals its earlier value and `cursor:fc_a` is unchanged; a
/// new coalition for `fc_src` and `fc_a` then delivers all 50 messages, each
/// once.
async fn scenario_failed_new_keeps_backlog(db: &Surreal<any::Any>) {
    const N: usize = 50;
    let pair = || vec!["fc_src".to_string(), "fc_a".to_string()];
    let c0 = Coalition::<ChatMessage>::new(pair())
        .await
        .expect("round-0 coalition");
    let src = c0.agent("fc_src").await.expect("fc_src in coalition");
    c0.shutdown().await;
    for i in 0..N {
        src.send(
            "fc_a",
            ChatMessage {
                content: format!("fc{i}"),
            },
        )
        .await
        .unwrap_or_else(|e| panic!("backlog send {i}: {e}"));
    }
    let before = cursor_position(db, "fc_a").await;
    db.query("UPSERT cursor:fc_b CONTENT { versionstamp: -1, change_index: 0 }")
        .await
        .and_then(|r| r.check())
        .expect("write a negative cursor for fc_b");
    stall_cursor_reads(db, "fc_b", 2).await;

    let mut names = pair();
    names.push("fc_b".to_string());
    let lives_before = message_lives(db).await.len();
    let result = timeout(
        Duration::from_secs(30),
        Coalition::<ChatMessage>::new(names),
    )
    .await
    .expect("Coalition::new hung with a failing agent");
    let lives_at_return = message_lives(db).await.len();
    let after = cursor_position(db, "fc_a").await;
    remove_cursor_stall(db).await;
    db.query("DELETE cursor:fc_b")
        .await
        .and_then(|r| r.check())
        .expect("remove fc_b's negative cursor");
    match result {
        Err(Error::CursorLoad { agent, .. }) => assert_eq!(agent, "fc_b"),
        Err(e) => panic!("expected CursorLoad for fc_b, got {e:?}"),
        Ok(c) => {
            c.shutdown().await;
            panic!("Coalition::new must fail when fc_b's cursor is malformed");
        }
    }
    assert_eq!(
        lives_at_return, lives_before,
        "live queries when the failed Coalition::new returned: {lives_at_return}, \
         {lives_before} expected"
    );
    assert_eq!(
        after, before,
        "a failed Coalition::new moved cursor:fc_a from {before:?} to {after:?}"
    );

    let c2 = Coalition::<ChatMessage>::new(pair())
        .await
        .expect("round-2 coalition");
    let inbox = c2.inbox();
    let mut seen = HashMap::new();
    recv_distinct(&inbox, N, Duration::from_secs(5), &mut seen).await;
    c2.shutdown().await;
    let missing: Vec<usize> = (0..N)
        .filter(|i| !seen.contains_key(&format!("fc{i}")))
        .collect();
    let dups: Vec<_> = seen.iter().filter(|(_, n)| **n > 1).collect();
    assert!(
        missing.is_empty() && dups.is_empty(),
        "after a failed Coalition::new: missing {missing:?}, duplicated {dups:?}"
    );
}

/// **Dropping a coalition ends its listen loops.** A two-agent coalition
/// adds two LIVE queries on `message`; after it is dropped without
/// `shutdown()`, its listen loops KILL them, so the server's live-query count
/// returns to its earlier value within 10 s.
async fn scenario_drop_cancels(db: &Surreal<any::Any>) {
    let before = message_lives(db).await.len();
    let c = Coalition::<ChatMessage>::new(vec!["dr_a".to_string(), "dr_b".to_string()])
        .await
        .expect("coalition creation");
    let during = message_lives(db).await.len();
    assert_eq!(
        during,
        before + 2,
        "precondition: the coalition must add two live queries ({before} before, {during} during)"
    );

    drop(c);
    let mut after = message_lives(db).await.len();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while after != before && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
        after = message_lives(db).await.len();
    }
    assert_eq!(
        after, before,
        "dropping a coalition must end its listen loops: {after} live queries remain, {before} expected"
    );
}

/// **A wake read during a pass is served.** A sink restarted with a
/// 300-message backlog and no consumer fills the bus (256) and its pass waits
/// on the next send. One more message M is sent while that send waits, so M's
/// wake is read during the pass. After the inbox is drained, M arrives within
/// 10 s with no further sends.
async fn scenario_wake_during_pass() {
    const BACKLOG: usize = 300;
    let names = || vec!["wd_src".to_string(), "wd_sink".to_string()];

    let c0 = Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-0 coalition");
    let src = c0.agent("wd_src").await.expect("wd_src in coalition");
    c0.shutdown().await;
    for i in 0..BACKLOG {
        src.send(
            "wd_sink",
            ChatMessage {
                content: format!("wd{i}"),
            },
        )
        .await
        .unwrap_or_else(|e| panic!("backlog send {i}: {e}"));
    }

    let c1 = Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-1 coalition");
    let inbox = c1.inbox();
    timeout(Duration::from_secs(15), async {
        while !inbox.is_full() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("bus never filled; it holds {}", inbox.len()));

    src.send(
        "wd_sink",
        ChatMessage {
            content: "wd_m".to_string(),
        },
    )
    .await
    .expect("send M");
    // M's wake reaches the listen loop while its send still waits.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let mut seen = HashMap::new();
    recv_distinct(&inbox, BACKLOG + 1, Duration::from_secs(10), &mut seen).await;
    let got_m = seen.contains_key("wd_m");
    c1.shutdown().await;
    assert!(
        got_m,
        "message M sent during a blocked pass was not delivered within 10 s \
         ({} distinct deliveries)",
        seen.len()
    );
}

/// **A failed `Coalition::new` has ended its subscribed loops when it
/// returns.** `bt_bad`'s cursor read waits 3 s on the server.
/// `Coalition::new_with_ready_timeout` for `bt_ok` and `bt_bad` with a 1 s
/// ready timeout is polled until `bt_ok`'s live query is registered, then
/// returns `ReadyTimeout` for `bt_bad` within 5 s. When it returns, the
/// server's live-query count equals its earlier value; the count stays there
/// for 5 s.
async fn scenario_build_failure_teardown(db: &Surreal<any::Any>) {
    let names = || vec!["bt_ok".to_string(), "bt_bad".to_string()];
    Coalition::<ChatMessage>::new(names())
        .await
        .expect("round-0 coalition")
        .shutdown()
        .await;
    stall_cursor_reads(db, "bt_bad", 3).await;
    let before = message_lives(db).await.len();

    let mut building = Box::pin(Coalition::<ChatMessage>::new_with_ready_timeout(
        names(),
        Duration::from_secs(1),
    ));
    let during = tokio::select! {
        result = &mut building => {
            remove_cursor_stall(db).await;
            panic!("Coalition::new returned before bt_ok's live query was seen: {:?}", result.err());
        }
        during = wait_for_lives(db, before + 1, Duration::from_secs(5)) => during,
    };
    let result = timeout(Duration::from_secs(5), building)
        .await
        .expect("Coalition::new hung with a stalled bt_bad");
    let lives_at_return = message_lives(db).await.len();
    remove_cursor_stall(db).await;
    assert_eq!(
        during,
        before + 1,
        "precondition: bt_ok must register one live query ({before} before, {during} during)"
    );
    assert_eq!(
        lives_at_return, before,
        "live queries when Coalition::new returned: {lives_at_return}, {before} expected"
    );
    match &result {
        Err(Error::ReadyTimeout { agent, .. }) => assert_eq!(agent, "bt_bad"),
        Err(e) => panic!("expected ReadyTimeout for bt_bad, got {e:?}"),
        Ok(_) => panic!("Coalition::new must not start with a stalled bt_bad"),
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let now = message_lives(db).await.len();
        assert_eq!(
            now, before,
            "bt_ok's listen loop outlived the failed Coalition::new: {now} live queries, \
             {before} expected"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// **A malformed cursor fails startup with its typed error.** An agent whose
/// persisted cursor has a negative versionstamp fails `Coalition::new` with
/// [`Error::CursorLoad`].
async fn scenario_malformed_cursor(db: &Surreal<any::Any>) {
    db.query("UPSERT cursor:pf_agent CONTENT { versionstamp: -1, change_index: 0 }")
        .await
        .and_then(|r| r.check())
        .expect("write a negative cursor");

    let result = timeout(
        Duration::from_secs(30),
        Coalition::<ChatMessage>::new(vec!["pf_agent".to_string()]),
    )
    .await;
    let started = match &result {
        Ok(Ok(c)) => {
            c.shutdown().await;
            true
        }
        _ => false,
    };
    let cleanup = db
        .query("DELETE cursor:pf_agent")
        .await
        .and_then(|r| r.check());

    let result = result.expect("Coalition::new hung on a malformed cursor");
    assert!(
        !started,
        "Coalition::new must fail when the agent's cursor is malformed"
    );
    match result {
        Err(Error::CursorLoad { agent, .. }) => assert_eq!(agent, "pf_agent"),
        Err(e) => panic!("expected CursorLoad for pf_agent, got {e:?}"),
        Ok(_) => unreachable!("checked by the `started` assertion"),
    }
    cleanup.expect("remove the negative cursor");
}

/// **Invalid agent name is rejected.** `Agent::new` (via `Coalition::new`)
/// validates names up front, so a name that isn't a safe record-id key (a space
/// here) fails with [`Error::InvalidAgentName`] before any DB work.
async fn scenario_invalid_agent_name() {
    match Coalition::<ChatMessage>::new(vec!["ghost rider".to_string()]).await {
        Ok(_) => panic!("a malformed agent name should be rejected"),
        Err(e) => assert!(
            matches!(e, Error::InvalidAgentName { .. }),
            "expected InvalidAgentName, got {e:?}"
        ),
    }
}

/// **Durable bus survives restart.** A message sent to an agent while it is
/// DOWN is replayed from the `CHANGEFEED` on restart (`SHOW CHANGES` catch-up
/// from the persisted cursor), not lost — the property plain at-most-once LIVE
/// lacks. Exercises: messages/agents persist across shutdown (no delete),
/// `Agent::new` restart-idempotency, cursor resume, and catch-up delivery.
async fn scenario_durable_restart() {
    // Round 1: bring frank + grace up so grace snapshots + persists its cursor.
    // Grab a sender handle — `send` only needs the global connection, which
    // outlives the coalition.
    let c1 = Coalition::<ChatMessage>::new(vec!["frank".to_string(), "grace".to_string()])
        .await
        .expect("round-1 coalition");
    let frank = c1.agent("frank").await.expect("frank in coalition");
    c1.shutdown().await; // grace's listen loop stops; messages + cursor persist

    // While grace is DOWN, frank sends it a message — a durable edge with no
    // live subscriber to receive it.
    frank
        .send(
            "grace",
            ChatMessage {
                content: "sent while down".to_string(),
            },
        )
        .await
        .expect("frank → grace send while down");

    // Round 2: restart. `Agent::new` reuses the persisted records; grace resumes
    // from its saved cursor and the catch-up replays the missed message.
    let c2 = Coalition::<ChatMessage>::new(vec!["frank".to_string(), "grace".to_string()])
        .await
        .expect("round-2 coalition (restart)");
    let inbox = c2.inbox();
    let d = timeout(Duration::from_secs(5), inbox.recv())
        .await
        .expect("durable replay timed out — message sent while down was lost")
        .expect("inbox bus closed unexpectedly");
    assert_eq!(d.recipient, "grace");
    assert_eq!(
        d.message.payload,
        ChatMessage {
            content: "sent while down".to_string()
        },
        "the message sent while grace was down must be replayed on restart"
    );
    assert!(
        d.message.id.is_some(),
        "a durably-replayed message should carry its edge id"
    );

    c2.shutdown().await;
}

/// **Bus close semantics.** After every agent shuts down, the last bus sender
/// drops and `inbox().recv()` returns `Err`.
async fn scenario_bus_close() {
    let coalition = Coalition::<ChatMessage>::new(vec!["erin".to_string()])
        .await
        .expect("coalition creation");
    let inbox = coalition.inbox();

    coalition.shutdown().await;

    let closed = timeout(Duration::from_secs(5), inbox.recv())
        .await
        .expect("recv did not resolve after shutdown");
    assert!(closed.is_err(), "inbox bus must be closed after shutdown");
}
