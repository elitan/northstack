//! A `.query` procedure's SQL is interrupted when its request is dropped, and
//! nothing else ever is.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use northstack::testing::{Client, TestDb, db};
use northstack::{App, Ctx, Rpc, RpcResult};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use sqlx::migrate::Migrator;
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

static NONE: Migrator = Migrator::DEFAULT;

/// Never finishes on its own: a test that depends on the interrupt fails
/// without it, however fast the machine is.
const ENDLESS: &str =
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 1000000000000)
    SELECT count(*) FROM c";
/// Runs for a while (many progress checks), then returns 1000000.
const SLOW: &str =
    "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 1000000)
    SELECT count(*) FROM c";
/// A write that inserts one row, slower than `call_and_drop` waits.
const SLOW_INSERT: &str = "INSERT INTO t (n)
    WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 5000000)
    SELECT count(*) FROM c";
const ENDLESS_INSERT: &str = "INSERT INTO t (n)
    WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 1000000000000)
    SELECT x FROM c WHERE x % 1000 = 0";
/// Far longer than anything here takes, far shorter than ENDLESS.
const LIMIT: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct State {
    pool: SqlitePool,
    /// Procedures call `started.notify_one()` right before their slow SQL.
    started: Arc<Notify>,
}

fn state(pool: &SqlitePool) -> State {
    State {
        pool: pool.clone(),
        started: Arc::default(),
    }
}

async fn endless(ctx: Ctx<State>, _: ()) -> RpcResult<i64> {
    ctx.state.started.notify_one();
    Ok(sqlx::query_scalar(ENDLESS)
        .fetch_one(&ctx.state.pool)
        .await?)
}

async fn fast(ctx: Ctx<State>, _: ()) -> RpcResult<i64> {
    Ok(sqlx::query_scalar("SELECT 1")
        .fetch_one(&ctx.state.pool)
        .await?)
}

/// Runs a slow write, then never returns.
async fn slow_insert(ctx: Ctx<State>, _: ()) -> RpcResult<()> {
    ctx.state.started.notify_one();
    sqlx::query(SLOW_INSERT).execute(&ctx.state.pool).await?;
    std::future::pending().await
}

/// A database with an empty table `t`.
async fn table() -> TestDb {
    let db = db(&NONE).await;
    sqlx::query("CREATE TABLE t (n INTEGER NOT NULL)")
        .execute(&*db)
        .await
        .unwrap();
    db
}

/// A pool on the same database with one connection, so everything shares it.
async fn one_connection(db: &TestDb) -> SqlitePool {
    let path = db.connect_options().get_filename().display().to_string();
    northstack::db::connect(&path, 1).await.unwrap()
}

async fn rows(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM t")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Every connection runs a long statement without being interrupted, and can
/// start and commit a write transaction.
async fn assert_all_connections_work(pool: &SqlitePool) {
    let mut held = Vec::new();
    for _ in 0..pool.options().get_max_connections() {
        let mut conn = timeout(LIMIT, pool.acquire()).await.unwrap().unwrap();
        let n: i64 = sqlx::query_scalar(SLOW)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(n, 1_000_000);
        held.push(conn);
    }
    for mut conn in held {
        let mut tx = sqlx::Connection::begin_with(&mut *conn, "BEGIN IMMEDIATE")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE tmp (x)")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("DROP TABLE tmp")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
}

/// Start the procedure in-process and drop it while its SQL is running.
async fn call_and_drop(rpc: &Rpc<State>, pool: &SqlitePool, name: &str) {
    let state = state(pool);
    let started = state.started.clone();
    tokio::select! {
        result = rpc.call_json(state, name, Value::Null) => {
            panic!("{name} finished before it was dropped: {result:?}")
        }
        () = async {
            started.notified().await;
            sleep(Duration::from_millis(200)).await;
        } => {}
    }
}

async fn serve(rpc: Rpc<State>, pool: &SqlitePool) -> std::net::SocketAddr {
    let router = App::new()
        .rpc(rpc)
        .router(state(pool), pool.clone(), Duration::from_secs(600));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await });
    addr
}

/// The case this exists for: browsers that abort slow searches, over HTTP.
#[tokio::test]
async fn aborted_slow_queries_do_not_block_a_fast_one() {
    let db = db(&NONE).await;
    let pool = db.pool();
    let rpc = Rpc::new().query("t.endless", endless).query("t.fast", fast);
    let addr = serve(rpc.clone(), &pool).await;

    let mut browsers = Vec::new();
    for _ in 0..pool.options().get_max_connections() {
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tcp.write_all(
            b"POST /rpc/t.endless HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: 4\r\n\r\nnull",
        )
        .await
        .unwrap();
        browsers.push(tcp);
    }
    // Until every connection is running one.
    timeout(LIMIT, async {
        while pool.size() < pool.options().get_max_connections() || pool.num_idle() > 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    sleep(Duration::from_millis(50)).await;
    drop(browsers);

    let one = timeout(LIMIT, rpc.call_json(state(&pool), "t.fast", Value::Null))
        .await
        .expect("a fast query waits for abandoned ones");
    assert_eq!(one.unwrap(), json!(1));
    assert_all_connections_work(&pool).await;
}

#[tokio::test]
async fn timed_out_queries_free_their_connections() {
    let db = db(&NONE).await;
    let pool = db.pool();
    let app = App::new().rpc(Rpc::new().query("t.endless", endless));
    let router = app.router(state(&pool), pool.clone(), Duration::from_secs(1));
    let mut calls = tokio::task::JoinSet::new();
    for _ in 0..pool.options().get_max_connections() {
        let client = Client::new(router.clone());
        calls.spawn(async move { client.post_raw("/rpc/t.endless", b"null".to_vec()).await });
    }
    while let Some(result) = calls.join_next().await {
        assert_eq!(result.unwrap().0, StatusCode::REQUEST_TIMEOUT);
    }
    let router = app.router(state(&pool), pool.clone(), LIMIT);
    let (status, _) = Client::new(router).get("/readyz").await;
    assert_eq!(status, StatusCode::OK);
    assert_all_connections_work(&pool).await;
}

/// The connection is reused, not replaced, and its next users are left alone,
/// however they get it.
#[tokio::test]
async fn the_next_user_of_the_connection_is_not_interrupted() {
    let db = table().await;
    let pool = one_connection(&db).await;
    let rpc = Rpc::new().query("t.endless", endless);
    // Only this connection has it.
    sqlx::query("CREATE TEMP TABLE marker (x)")
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..5 {
        call_and_drop(&rpc, &pool, "t.endless").await;
        // `try_acquire` skips the pool's acquire hook.
        let mut conn = timeout(LIMIT, async {
            loop {
                match pool.try_acquire() {
                    Some(conn) => break conn,
                    None => sleep(Duration::from_millis(1)).await,
                }
            }
        })
        .await
        .unwrap();
        let n: i64 = sqlx::query_scalar(SLOW)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(n, 1_000_000);
    }
    sqlx::query("SELECT * FROM marker")
        .execute(&pool)
        .await
        .expect("the connection was replaced");
}

/// A query ran SQL on the only connection and gave it back. When the query is
/// then dropped, the connection's current user keeps running.
#[tokio::test]
async fn tasks_that_outlive_the_query_are_not_interrupted() {
    async fn spawns(ctx: Ctx<State>, _: ()) -> RpcResult<()> {
        let State { pool, started } = ctx.state;
        sqlx::query("SELECT 1").execute(&pool).await?;
        tokio::spawn(async move {
            started.notify_one();
            sqlx::query(SLOW_INSERT).execute(&pool).await
        });
        std::future::pending().await
    }
    // A write transaction handed to a task keeps going too.
    async fn spawns_tx(ctx: Ctx<State>, _: ()) -> RpcResult<()> {
        let State { pool, started } = ctx.state;
        let mut tx = northstack::db::begin(&pool).await?;
        tokio::spawn(async move {
            started.notify_one();
            sqlx::query(SLOW_INSERT).execute(&mut *tx).await?;
            tx.commit().await
        });
        std::future::pending().await
    }
    let db = table().await;
    let pool = one_connection(&db).await;
    let rpc = Rpc::new()
        .query("t.spawns", spawns)
        .query("t.spawnsTx", spawns_tx);
    call_and_drop(&rpc, &pool, "t.spawns").await;
    assert_eq!(rows(&pool).await, 1);
    call_and_drop(&rpc, &pool, "t.spawnsTx").await;
    assert_eq!(rows(&pool).await, 2);
}

/// The statement a mutation is running when its request is dropped completes,
/// as before, also when a query called the mutation in-process.
#[tokio::test]
async fn mutations_are_not_interrupted() {
    async fn nested(ctx: Ctx<State>, _: ()) -> RpcResult<()> {
        Rpc::new()
            .mutation("t.insert", slow_insert)
            .call_json(ctx.state, "t.insert", Value::Null)
            .await?;
        Ok(())
    }
    let db = table().await;
    let pool = db.pool();
    let rpc = Rpc::new()
        .mutation("t.insert", slow_insert)
        .query("t.nested", nested);
    for (i, name) in ["t.insert", "t.nested"].into_iter().enumerate() {
        call_and_drop(&rpc, &pool, name).await;
        eventually(|| async { rows(&pool).await == i as i64 + 1 }).await;
    }
}

async fn eventually<F: Future<Output = bool>>(mut check: impl FnMut() -> F) {
    timeout(LIMIT, async {
        while !check().await {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("condition never became true");
}

async fn write(ctx: Ctx<State>, _: ()) -> RpcResult<()> {
    ctx.state.started.notify_one();
    sqlx::query(ENDLESS_INSERT).execute(&ctx.state.pool).await?;
    Ok(())
}

/// SQLite ends the whole transaction when it interrupts a write in it.
async fn write_in_tx(ctx: Ctx<State>, _: ()) -> RpcResult<()> {
    let mut tx = ctx.state.pool.begin_with("BEGIN").await?;
    sqlx::query("INSERT INTO t (n) VALUES (1)")
        .execute(&mut *tx)
        .await?;
    ctx.state.started.notify_one();
    sqlx::query(ENDLESS_INSERT).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

async fn read_in_tx(ctx: Ctx<State>, _: ()) -> RpcResult<i64> {
    let mut tx = ctx.state.pool.begin_with("BEGIN").await?;
    sqlx::query("INSERT INTO t (n) VALUES (1)")
        .execute(&mut *tx)
        .await?;
    ctx.state.started.notify_one();
    let n = sqlx::query_scalar(ENDLESS).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(n)
}

/// A query that writes (it shouldn't) is all or nothing, and its connection
/// isn't left in a transaction.
#[tokio::test]
async fn an_interrupted_write_is_rolled_back() {
    let db = table().await;
    let pool = one_connection(&db).await;
    let rpc = Rpc::new()
        .query("t.write", write)
        .query("t.writeInTx", write_in_tx)
        .query("t.readInTx", read_in_tx);
    for name in ["t.write", "t.writeInTx", "t.readInTx"] {
        call_and_drop(&rpc, &pool, name).await;
        let left = timeout(LIMIT, rows(&pool))
            .await
            .unwrap_or_else(|_| panic!("{name} still runs"));
        assert_eq!(left, 0, "{name} left rows behind");
        assert_all_connections_work(&pool).await;
        // Nobody else is locked out either.
        let mut other = northstack::db::begin(&db).await.unwrap();
        sqlx::query("DELETE FROM t")
            .execute(&mut *other)
            .await
            .unwrap();
        other.commit().await.unwrap();
    }
}

/// SQLite has one progress handler per connection. An app's own stays.
#[tokio::test]
async fn an_apps_own_progress_handler_is_kept() {
    let db = table().await;
    let pool = one_connection(&db).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    pool.acquire()
        .await
        .unwrap()
        .lock_handle()
        .await
        .unwrap()
        .set_progress_handler(1000, move || {
            counter.fetch_add(1, Ordering::Relaxed);
            true
        });
    let rpc = Rpc::new().query("t.write", slow_insert);
    call_and_drop(&rpc, &pool, "t.write").await;
    assert_eq!(
        rows(&pool).await,
        1,
        "ran to the end, as without northstack's"
    );
    assert!(calls.load(Ordering::Relaxed) > 100);
}

/// Only the dropped call's SQL stops; one running next to it doesn't.
#[tokio::test]
async fn other_queries_keep_running() {
    async fn slow(ctx: Ctx<State>, _: ()) -> RpcResult<i64> {
        let mut conn = ctx.state.pool.acquire().await?;
        ctx.state.started.notify_one();
        let mut total = 0;
        for _ in 0..5 {
            total += sqlx::query_scalar::<_, i64>(SLOW)
                .fetch_one(&mut *conn)
                .await?;
        }
        Ok(total)
    }
    let db = db(&NONE).await;
    let pool = db.pool();
    let rpc = Rpc::new().query("t.endless", endless).query("t.slow", slow);
    let slow = tokio::spawn({
        let (rpc, state) = (rpc.clone(), state(&pool));
        async move { rpc.call_json(state, "t.slow", Value::Null).await }
    });
    call_and_drop(&rpc, &pool, "t.endless").await;
    assert_eq!(slow.await.unwrap().unwrap(), json!(5_000_000));
}

/// An abandoned query is normal: nothing is logged as an error.
#[tokio::test] // one thread, so `set_default` sees everything but SQLite's threads
async fn an_interrupt_is_not_logged_as_an_error() {
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
    struct Errors(Arc<AtomicUsize>);
    impl<S: tracing::Subscriber> Layer<S> for Errors {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            if *event.metadata().level() <= tracing::Level::WARN {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    let errors = Arc::new(AtomicUsize::new(0));
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(Errors(errors.clone())),
    );
    tracing::error!("counted");
    assert_eq!(errors.swap(0, Ordering::Relaxed), 1);

    let db = table().await;
    let pool = one_connection(&db).await;
    let rpc = Rpc::new()
        .query("t.endless", endless)
        .query("t.write", write_in_tx);
    for name in ["t.endless", "t.write"] {
        let client = Client::new(App::new().rpc(rpc.clone()).router(
            state(&pool),
            pool.clone(),
            Duration::from_millis(300),
        ));
        let (status, _) = client
            .post_raw(&format!("/rpc/{name}"), b"null".to_vec())
            .await;
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        timeout(LIMIT, rows(&pool)).await.unwrap();
    }
    assert_eq!(errors.load(Ordering::Relaxed), 0);
}
