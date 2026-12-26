//! Stops the SQL of `.query` procedures that nobody waits for any more.
//!
//! When the client goes away or the request times out, axum drops the
//! procedure's future. SQLite doesn't notice: the statement runs to its end on
//! the connection's thread and the pool can't reuse the connection until then,
//! so a few abandoned slow searches (one per connection) block every request.
//!
//! Every pooled connection has an *owner*: the running `.query` call that
//! acquired it, or nobody. A SQLite progress handler interrupts the statement
//! once that call has been dropped. What is never interrupted:
//!
//! - The connection's next user. The owner is cleared when the connection goes
//!   back to the pool, after its last statement (and rollback) has ended, and
//!   a call can only cancel connections it still owns.
//! - Mutations, jobs, middleware, and tasks spawned by a query: only a
//!   connection acquired inside [`query`]'s own task gets an owner.
//! - Write transactions ([`crate::db::begin`]).
//!
//! An interrupted statement is undone as a whole by SQLite. If it was a write
//! in a transaction, SQLite ends the transaction too, which sqlx doesn't
//! expect; such a connection is closed instead of reused.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use sqlx::sqlite::SqlitePoolOptions;
use sqlx::{Connection, SqliteConnection};

/// How many SQLite instructions run between two checks (well under 1 ms).
const CHECK_EVERY: i32 = 10_000;

/// The id of the call that owns a connection, or one of the two below.
type Owner = Arc<AtomicU64>;
const NOBODY: u64 = 0;
const CANCELLED: u64 = u64::MAX;

/// The owner of each connection in a pool, by the address of its SQLite handle
/// (the only identity sqlx gives a connection).
type Owners = Arc<Mutex<HashMap<usize, Owner>>>;

tokio::task_local! {
    /// The `.query` call this task is running, if its SQL may be interrupted.
    static CALL: Option<Arc<Call>>;
}

struct Call {
    id: u64,
    /// Every connection this call has acquired; it may no longer own them.
    acquired: Mutex<Vec<Owner>>,
}

/// Run a query procedure. Dropping the future interrupts the SQL it is running.
pub(crate) async fn query<F: Future>(procedure: F) -> F::Output {
    static NEXT_ID: AtomicU64 = AtomicU64::new(NOBODY + 1);
    let call = Arc::new(Call {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        acquired: Mutex::default(),
    });
    let on_drop = CancelOnDrop(call.clone());
    let output = CALL.scope(Some(call), procedure).await;
    lock(&on_drop.0.acquired).clear(); // finished: nothing to cancel
    output
}

/// Run something whose SQL is never interrupted, also inside [`query`].
pub(crate) async fn never<F: Future>(work: F) -> F::Output {
    CALL.scope(None, work).await
}

struct CancelOnDrop(Arc<Call>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        for owner in lock(&self.0.acquired).drain(..) {
            // Fails if the connection was released since, whoever has it now.
            let _ =
                owner.compare_exchange(self.0.id, CANCELLED, Ordering::Relaxed, Ordering::Relaxed);
        }
    }
}

/// Make the pool's connections interruptible.
pub(crate) fn install(options: SqlitePoolOptions) -> SqlitePoolOptions {
    let connected = Owners::default();
    let acquired = connected.clone();
    let released = connected.clone();
    options
        .after_connect(move |conn, _| Box::pin(on_connect(conn, connected.clone())))
        .before_acquire(move |conn, _| Box::pin(on_acquire(conn, acquired.clone())))
        .after_release(move |conn, _| Box::pin(on_release(conn, released.clone())))
        // sqlx also checks a connection when it's released, and an idle SQLite
        // connection can't break. Saves a round trip to the connection's thread.
        .test_before_acquire(false)
}

async fn on_connect(conn: &mut SqliteConnection, owners: Owners) -> sqlx::Result<()> {
    let mut handle = conn.lock_handle().await?;
    let registration = Registration {
        address: handle.as_raw_handle().as_ptr() as usize,
        owner: Owner::default(),
        owners,
    };
    lock(&registration.owners).insert(registration.address, registration.owner.clone());
    own(&registration.owner);
    handle.set_progress_handler(CHECK_EVERY, move || registration.may_continue());
    Ok(())
}

async fn on_acquire(conn: &mut SqliteConnection, owners: Owners) -> sqlx::Result<bool> {
    if CALL.try_with(Option::is_some).unwrap_or(false)
        && let Some(owner) = owner_of(conn, &owners).await?
    {
        own(&owner);
    }
    Ok(true)
}

/// Returns whether the pool keeps the connection.
async fn on_release(conn: &mut SqliteConnection, owners: Owners) -> sqlx::Result<bool> {
    // Waits for the connection's thread to finish what it was doing,
    // including the rollback of a dropped transaction.
    if let Some(owner) = owner_of(conn, &owners).await? {
        owner.store(NOBODY, Ordering::Relaxed);
    }
    // Still in a transaction: sqlx's rollback failed because SQLite had
    // already rolled back when it interrupted a write.
    Ok(!conn.is_in_transaction())
}

async fn owner_of(conn: &mut SqliteConnection, owners: &Owners) -> sqlx::Result<Option<Owner>> {
    let address = conn.lock_handle().await?.as_raw_handle().as_ptr() as usize;
    Ok(lock(owners).get(&address).cloned())
}

/// Make the current call, if any, the owner of a connection it is acquiring.
fn own(owner: &Owner) {
    let _ = CALL.try_with(|call| {
        if let Some(call) = call {
            owner.store(call.id, Ordering::Relaxed);
            let mut acquired = lock(&call.acquired);
            if !acquired.iter().any(|o| Arc::ptr_eq(o, owner)) {
                acquired.push(owner.clone());
            }
        }
    });
}

/// Lives in the progress handler, so it goes away with the connection, or when
/// the app sets its own progress handler (whose queries then run to the end).
struct Registration {
    address: usize,
    owner: Owner,
    owners: Owners,
}

impl Registration {
    fn may_continue(&self) -> bool {
        self.owner.load(Ordering::Relaxed) != CANCELLED
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        lock(&self.owners).remove(&self.address);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
