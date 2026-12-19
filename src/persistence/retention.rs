//! Deleting records that have outlived their usefulness.
//!
//! Three rules constrain what may be deleted, and they are enforced in SQL
//! rather than trusted to the caller:
//!
//! 1. **An open incident is never pruned**, at any age. An incident open for a
//!    year is a year-old unfixed fault.
//! 2. **Evidence outlives what cites it.** An observation referenced by a
//!    surviving incident or diagnosis is kept even when it is older than the
//!    observation window, because a diagnosis whose evidence has been deleted
//!    is an assertion nobody can check (SPEC.md §116).
//! 3. **Every entity keeps its most recent observations**, however old they
//!    are. Without this, a host down longer than the retention window would
//!    lose every trace of ever having been seen, and the system would forget
//!    its longest outage precisely because it was long.
//!
//! Observations and state transitions are deleted in bounded batches, each
//! its own short transaction, with a pause between batches. An earlier version
//! deleted each class in one statement inside one transaction, on the theory
//! that agents spool through a long write lock. They do, but the controller's
//! own diagnosis and discovery passes do not: on a 40 GB database the hourly
//! pass held the lock for about 86 seconds, every other writer gave up after
//! its 10 second busy timeout with `database is locked`, and incidents stopped
//! being updated at all. A batch now holds the lock for a bounded number of
//! rows, and the pause lets whoever was waiting in between.
//!
//! Each entity's keep floor (the time of its N-th newest record) is found by
//! walking that entity's `(entity, time DESC)` index, not by a window function
//! over the whole table, and each batch selects its rows through the same
//! index. The three rules above are checked again by every batch, so a batch
//! boundary never weakens them: a floor computed before newer rows arrived is
//! only more conservative, and evidence cited after the pass started is seen
//! by the next batch.
//!
//! Incidents and diagnoses are few and are still deleted together in one
//! short transaction, before the batches start, so that the evidence they
//! release is pruned in the same pass.
//!
//! `sentinel prune` exists so that a first pass over a large backlog can be
//! done deliberately, ideally with the controller stopped, instead of arriving
//! by surprise.

use std::time::Duration;

use sqlx::sqlite::{SqliteArguments, SqliteRow};
use sqlx::{Row, Sqlite, SqliteConnection, SqlitePool};

use crate::config::{RetentionConfig, RetentionPeriod};
use crate::time::{now, to_rfc3339, Timestamp};

use super::{SqliteStore, StoreError};

/// Whether a pass deletes, or only reports what it would delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneMode {
    /// Delete, in bounded batches that each commit on their own.
    Delete,
    /// Count what would be deleted, then roll it back.
    ///
    /// The counts come from running the real statements and undoing them, not
    /// from a second set of `SELECT COUNT` queries that could drift out of
    /// agreement with what deletion actually does. The batches are the same
    /// statements a real pass runs, but they all run inside **one**
    /// transaction so that they can be rolled back, which means a dry run
    /// holds the write lock for its whole duration. It is an explicit, manual
    /// operation; on a large backlog, run it with the controller stopped.
    DryRun,
}

/// The floor below which `keep_per_entity` is not allowed to fall.
///
/// Diagnosis reads a fixed window of recent observations per entity; a floor
/// under that would let pruning blind the thing pruning exists to protect.
pub const MIN_KEEP_PER_ENTITY: u32 = 32;

/// Rows deleted per batch, and so per write transaction, by default.
///
/// Small enough that one batch holds the write lock for well under a second
/// even on a slow disk with every observation index to update, which keeps
/// other writers far inside their 10 second busy timeout. Large enough that
/// the per-batch overhead (one index seek and one commit) is negligible.
pub const PRUNE_BATCH_ROWS: u32 = 2_000;

/// How long a deleting pass pauses after each batch, by default.
///
/// SQLite's busy handler polls with growing sleeps that top out at 100 ms, so
/// a gap at least that long lets a writer that was waiting take its turn
/// instead of losing the race to the next batch. Yielding to the runtime alone
/// is not enough: the waiter is asleep inside SQLite, not on the runtime.
pub const PRUNE_BATCH_PAUSE: Duration = Duration::from_millis(100);

/// How a deleting pass divides its work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneBatching {
    /// Rows deleted per batch. Zero is treated as one.
    pub rows: u32,
    /// Pause after each batch that deleted something.
    pub pause: Duration,
}

impl Default for PruneBatching {
    fn default() -> Self {
        Self {
            rows: PRUNE_BATCH_ROWS,
            pause: PRUNE_BATCH_PAUSE,
        }
    }
}

/// What one pruning pass removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneOutcome {
    /// Observations deleted.
    pub observations: u64,
    /// State transitions deleted.
    pub transitions: u64,
    /// Resolved incidents deleted.
    pub incidents: u64,
    /// Diagnoses deleted.
    pub diagnoses: u64,
}

impl PruneOutcome {
    /// Total rows deleted across every class.
    pub fn total(&self) -> u64 {
        self.observations + self.transitions + self.incidents + self.diagnoses
    }

    /// Whether the pass deleted anything.
    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }
}

impl std::fmt::Display for PruneOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} observations, {} transitions, {} incidents, {} diagnoses",
            self.observations, self.transitions, self.incidents, self.diagnoses
        )
    }
}

impl SqliteStore {
    /// Delete everything older than `config` allows.
    ///
    /// The order matters. Incidents go first so that the evidence they were
    /// holding is released in the same pass, rather than surviving until the
    /// next one an hour later.
    pub async fn prune(&self, config: &RetentionConfig) -> Result<PruneOutcome, StoreError> {
        self.prune_at(config, now(), PruneMode::Delete).await
    }

    /// [`SqliteStore::prune`] with an explicit clock and mode, batched the
    /// default way.
    pub async fn prune_at(
        &self,
        config: &RetentionConfig,
        now: Timestamp,
        mode: PruneMode,
    ) -> Result<PruneOutcome, StoreError> {
        self.prune_at_with(config, now, mode, PruneBatching::default()).await
    }

    /// [`SqliteStore::prune_at`] with explicit batching.
    ///
    /// Incidents and diagnoses are deleted in one transaction. In
    /// [`PruneMode::Delete`] observations and transitions then follow in
    /// batches that commit one by one; in [`PruneMode::DryRun`] the same
    /// batches run inside that one transaction, which is then rolled back.
    pub async fn prune_at_with(
        &self,
        config: &RetentionConfig,
        now: Timestamp,
        mode: PruneMode,
        batching: PruneBatching,
    ) -> Result<PruneOutcome, StoreError> {
        let mut outcome = PruneOutcome::default();
        if !config.enabled {
            return Ok(outcome);
        }
        let rows = batching.rows.max(1);

        let mut tx = self.pool().begin().await?;
        outcome.incidents = prune_incidents(&mut tx, config.resolved_incidents, now).await?;
        outcome.diagnoses = prune_diagnoses(&mut tx, config.diagnoses, now).await?;

        match mode {
            PruneMode::Delete => {
                tx.commit().await?;
                let mut conn = Batches::Pool {
                    pool: self.pool(),
                    pause: batching.pause,
                };
                outcome.observations =
                    prune_observations(&mut conn, config.observations, config.keep_per_entity, now, rows).await?;
                outcome.transitions =
                    prune_transitions(&mut conn, config.transitions, config.keep_per_entity, now, rows).await?;
            }
            PruneMode::DryRun => {
                let mut conn = Batches::Transaction(&mut tx);
                outcome.observations =
                    prune_observations(&mut conn, config.observations, config.keep_per_entity, now, rows).await?;
                outcome.transitions =
                    prune_transitions(&mut conn, config.transitions, config.keep_per_entity, now, rows).await?;
                tx.rollback().await?;
            }
        }

        Ok(outcome)
    }

    /// Return freed pages to the filesystem.
    ///
    /// Pruning alone stops the file growing, because SQLite reuses freed
    /// pages, but it does not shrink it. Only an operator lowering a retention
    /// period wants the space back immediately, and this rewrites the whole
    /// database to get it, so it is never run automatically.
    pub async fn vacuum(&self) -> Result<(), StoreError> {
        sqlx::query("VACUUM").execute(self.pool()).await?;
        Ok(())
    }

    /// Size of the database file in bytes, as SQLite accounts for it.
    pub async fn database_bytes(&self) -> Result<u64, StoreError> {
        let row = sqlx::query("SELECT page_count * page_size AS bytes FROM pragma_page_count(), pragma_page_size()")
            .fetch_one(self.pool())
            .await?;
        Ok(row.try_get::<i64, _>("bytes")?.max(0) as u64)
    }
}

type Statement<'q> = sqlx::query::Query<'q, Sqlite, SqliteArguments<'q>>;

/// Where the batched statements of one pass run.
enum Batches<'a> {
    /// Each statement is its own transaction, on whichever connection the pool
    /// hands out, so the lock and the connection are both released between
    /// batches.
    Pool { pool: &'a SqlitePool, pause: Duration },
    /// Every statement inside one caller-owned transaction (dry runs).
    Transaction(&'a mut SqliteConnection),
}

impl Batches<'_> {
    async fn execute(&mut self, statement: Statement<'_>) -> Result<u64, StoreError> {
        let result = match self {
            Batches::Pool { pool, .. } => statement.execute(*pool).await?,
            Batches::Transaction(conn) => statement.execute(&mut **conn).await?,
        };
        Ok(result.rows_affected())
    }

    /// The first column of the first row, if there is a row and it is not null.
    async fn text(&mut self, statement: Statement<'_>) -> Result<Option<String>, StoreError> {
        let row: Option<SqliteRow> = match self {
            Batches::Pool { pool, .. } => statement.fetch_optional(*pool).await?,
            Batches::Transaction(conn) => statement.fetch_optional(&mut **conn).await?,
        };
        Ok(match row {
            Some(row) => row.try_get::<Option<String>, _>(0)?,
            None => None,
        })
    }

    /// Let other writers in after a batch that took the write lock.
    async fn after_batch(&mut self) {
        if let Batches::Pool { pause, .. } = self {
            tokio::task::yield_now().await;
            if !pause.is_zero() {
                tokio::time::sleep(*pause).await;
            }
        }
    }
}

/// Delete resolved or reset incidents that ended before the cutoff.
async fn prune_incidents(
    conn: &mut SqliteConnection,
    period: RetentionPeriod,
    now: Timestamp,
) -> Result<u64, StoreError> {
    let Some(cutoff) = period.cutoff(now) else {
        return Ok(0);
    };
    // A closed status and a non-null `ended_at` are both required:
    // an incident with no end has not ended, whatever its status column
    // says, and deleting it would lose an ongoing fault.
    let result = sqlx::query(
        "DELETE FROM incidents
             WHERE status IN ('resolved', 'reset') AND ended_at IS NOT NULL AND ended_at < ?",
    )
    .bind(to_rfc3339(cutoff))
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}

/// Delete diagnoses that belong to no surviving incident.
async fn prune_diagnoses(
    conn: &mut SqliteConnection,
    period: RetentionPeriod,
    now: Timestamp,
) -> Result<u64, StoreError> {
    let Some(cutoff) = period.cutoff(now) else {
        return Ok(0);
    };
    // A diagnosis attached to a live incident is part of that incident's
    // record and is kept as long as it is, regardless of this period.
    let result = sqlx::query(
        "DELETE FROM diagnoses
             WHERE created_at < ?
               AND (incident_id IS NULL OR incident_id NOT IN (SELECT id FROM incidents))",
    )
    .bind(to_rfc3339(cutoff))
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected())
}

/// The statements that prune one entity-keyed class in batches.
///
/// Observations and transitions differ only in their table, columns and the
/// extra evidence check, so one loop drives both.
struct Class {
    /// The next entity id after `?`, or NULL when there are none left.
    next_entity: &'static str,
    /// The time of entity `?1`'s `?2`-th newest row (0-based), if it has one.
    floor: &'static str,
    /// Delete at most `?4` rows of entity `?1` older than both `?2` (the
    /// cutoff) and `?3` (the entity's floor) that nothing still needs.
    batch: &'static str,
}

/// Observations. Every statement names `idx_observations_target_time`: it is
/// the one index ordered by (entity, time), and naming it keeps the planner
/// from walking one of the wider indexes that also lead with the entity.
const OBSERVATIONS: Class = Class {
    next_entity: "SELECT MIN(target_entity_id) FROM observations INDEXED BY idx_observations_target_time
                  WHERE target_entity_id > ?",
    floor: "SELECT finished_at FROM observations INDEXED BY idx_observations_target_time
            WHERE target_entity_id = ?1 ORDER BY finished_at DESC LIMIT 1 OFFSET ?2",
    batch: "DELETE FROM observations WHERE rowid IN (
                SELECT o.rowid FROM observations o INDEXED BY idx_observations_target_time
                WHERE o.target_entity_id = ?1
                  AND o.finished_at < ?2
                  AND o.finished_at < ?3
                  AND NOT EXISTS (SELECT 1 FROM diagnosis_evidence d WHERE d.observation_id = o.id)
                  AND NOT EXISTS (SELECT 1 FROM incident_evidence i WHERE i.observation_id = o.id)
                LIMIT ?4)",
};

/// State transitions, through `idx_state_transitions_entity_time`.
const TRANSITIONS: Class = Class {
    next_entity: "SELECT MIN(entity_id) FROM state_transitions INDEXED BY idx_state_transitions_entity_time
                  WHERE entity_id > ?",
    floor: "SELECT occurred_at FROM state_transitions INDEXED BY idx_state_transitions_entity_time
            WHERE entity_id = ?1 ORDER BY occurred_at DESC LIMIT 1 OFFSET ?2",
    batch: "DELETE FROM state_transitions WHERE rowid IN (
                SELECT t.rowid FROM state_transitions t INDEXED BY idx_state_transitions_entity_time
                WHERE t.entity_id = ?1
                  AND t.occurred_at < ?2
                  AND t.occurred_at < ?3
                LIMIT ?4)",
};

/// Delete observations older than the cutoff, keeping cited and recent ones.
async fn prune_observations(
    conn: &mut Batches<'_>,
    period: RetentionPeriod,
    keep_per_entity: u32,
    now: Timestamp,
    rows: u32,
) -> Result<u64, StoreError> {
    prune_class(conn, &OBSERVATIONS, period, keep_per_entity, now, rows).await
}

/// Delete state transitions older than the cutoff, keeping recent ones.
async fn prune_transitions(
    conn: &mut Batches<'_>,
    period: RetentionPeriod,
    keep_per_entity: u32,
    now: Timestamp,
    rows: u32,
) -> Result<u64, StoreError> {
    prune_class(conn, &TRANSITIONS, period, keep_per_entity, now, rows).await
}

/// Walk the class's entities one at a time and delete each one's expired
/// rows in batches of at most `rows`.
///
/// An entity with no `keep`-th newest row has fewer rows than the floor and
/// loses none. Otherwise a row is deleted only if it is strictly older than
/// both the cutoff and the time of that `keep`-th newest row, so rows that
/// tie with the floor are kept, exactly as the single-statement version did.
async fn prune_class(
    conn: &mut Batches<'_>,
    class: &Class,
    period: RetentionPeriod,
    keep_per_entity: u32,
    now: Timestamp,
    rows: u32,
) -> Result<u64, StoreError> {
    let Some(cutoff) = period.cutoff(now) else {
        return Ok(0);
    };
    let cutoff = to_rfc3339(cutoff);
    let keep = keep_per_entity.max(MIN_KEEP_PER_ENTITY);

    let mut deleted = 0;
    let mut after = String::new();
    while let Some(entity) = conn.text(sqlx::query(class.next_entity).bind(&after)).await? {
        let floor = conn
            .text(sqlx::query(class.floor).bind(&entity).bind(i64::from(keep) - 1))
            .await?;
        if let Some(floor) = floor {
            loop {
                let removed = conn
                    .execute(
                        sqlx::query(class.batch)
                            .bind(&entity)
                            .bind(&cutoff)
                            .bind(&floor)
                            .bind(i64::from(rows)),
                    )
                    .await?;
                deleted += removed;
                if removed > 0 {
                    conn.after_batch().await;
                }
                if removed < u64::from(rows) {
                    break;
                }
            }
        }
        after = entity;
    }
    Ok(deleted)
}
