//! Retention: the database must not grow without bound, and pruning must not
//! destroy the evidence the system exists to preserve.
//!
//! The measurement that motivated this: a five-host testbed wrote roughly ten
//! kilobytes a second, about 170 MB per host per day. Nothing deleted any of
//! it. At a few hundred nodes that fills a disk in weeks, and a monitoring
//! system that fills its own disk fails at the moment it is most needed.
//!
//! Deleting is the easy half. These tests are mostly about what must survive.

use std::time::Duration;

use sentinel::config::{Config, RetentionConfig, RetentionPeriod};
use sentinel::diagnosis::{Confidence, Diagnosis};
use sentinel::entity::{DiscoverySource, EntityId, EntityKey, EntityType, ManagedEntity};
use sentinel::incident::{Incident, Severity};
use sentinel::observation::{Observation, ProbeStatus};
use sentinel::persistence::{PruneBatching, PruneMode, SqliteStore};
use sentinel::state::{Health, StateComponent, StateTransition};
use sentinel::time::{now, Timestamp};

const PROBE: &str = sentinel::probes::network::PROBE_ID;

fn host(name: &str) -> EntityId {
    EntityKey::new("lab", EntityType::Host, name).entity_id()
}

/// A store with two known hosts.
async fn store() -> SqliteStore {
    let store = SqliteStore::open_in_memory().await.expect("store");
    store.ensure_environment("lab").await.expect("environment");

    for name in ["n1", "n2"] {
        let entity =
            ManagedEntity::new("lab", EntityType::Host, name).with_discovery_source(DiscoverySource::StaticConfig);
        store.save_entity(&entity).await.expect("entity");
    }
    store
}

fn days_ago(days: i64) -> Timestamp {
    now() - chrono::Duration::days(days)
}

/// An observation about `name`, recorded `days` ago.
fn observation(name: &str, days: i64) -> Observation {
    let at = days_ago(days);
    Observation::new(PROBE.into(), host(name), ProbeStatus::Ok).with_times(at, at)
}

/// A retention config that keeps nothing but the mandated floor.
fn keeping(observations: &str) -> RetentionConfig {
    RetentionConfig {
        observations: parse(observations),
        keep_per_entity: 0, // clamped up to the floor by the store
        ..RetentionConfig::default()
    }
}

fn parse(text: &str) -> RetentionPeriod {
    #[derive(serde::Deserialize)]
    struct Wrapper {
        period: RetentionPeriod,
    }
    toml::from_str::<Wrapper>(&format!("period = {text:?}"))
        .expect("period")
        .period
}

async fn observation_count(store: &SqliteStore, name: &str) -> i64 {
    store.observation_count(host(name)).await.expect("count")
}

#[tokio::test]
async fn observations_past_the_window_are_deleted() {
    let store = store().await;
    let old: Vec<Observation> = (0..200).map(|i| observation("n1", 30 + i)).collect();
    store.ingest_observations(&old).await.expect("ingest");
    assert_eq!(observation_count(&store, "n1").await, 200);

    let outcome = store.prune(&keeping("14d")).await.expect("prune");

    assert!(outcome.observations > 0, "nothing was pruned");
    assert!(
        observation_count(&store, "n1").await < 200,
        "the database did not shrink"
    );
}

#[tokio::test]
async fn every_entity_keeps_its_most_recent_observations_however_old() {
    // A host that has been down for a month is the longest outage the system
    // has. Pruning must not be the thing that makes it disappear.
    let store = store().await;
    let ancient: Vec<Observation> = (0..40).map(|i| observation("n1", 365 + i)).collect();
    store.ingest_observations(&ancient).await.expect("ingest");

    store.prune(&keeping("1d")).await.expect("prune");

    let left = observation_count(&store, "n1").await;
    assert_eq!(
        left, 32,
        "the per-entity floor must survive any age; {left} observations left"
    );
}

#[tokio::test]
async fn the_floor_is_per_entity_not_global() {
    // Otherwise a busy host's observations would satisfy the floor on behalf
    // of a quiet one, and the quiet one would be erased.
    let store = store().await;
    let mut all: Vec<Observation> = (0..100).map(|i| observation("n1", 400 + i)).collect();
    all.extend((0..100).map(|i| observation("n2", 400 + i)));
    store.ingest_observations(&all).await.expect("ingest");

    store.prune(&keeping("1d")).await.expect("prune");

    assert_eq!(observation_count(&store, "n1").await, 32);
    assert_eq!(observation_count(&store, "n2").await, 32);
}

#[tokio::test]
async fn an_observation_cited_as_evidence_outlives_the_window() {
    // A diagnosis whose evidence has been deleted is an assertion nobody can
    // check. SPEC.md §116 requires every diagnosis to be traceable to the
    // observations behind it, and that has to keep being true tomorrow.
    let store = store().await;
    let cited = observation("n1", 500);
    let cited_id = cited.id;
    let filler: Vec<Observation> = (0..100).map(|i| observation("n1", 400 + i)).collect();
    store
        .ingest_observations(&[vec![cited], filler].concat())
        .await
        .expect("ingest");

    let mut incident = Incident::open("fingerprint", Severity::Critical);
    incident.started_at = days_ago(1);
    incident.evidence.push(cited_id);
    store.save_incident("lab", &incident).await.expect("incident");

    store.prune(&keeping("1d")).await.expect("prune");

    let survivors = store.recent_observations(host("n1"), 1000).await.expect("observations");
    assert!(
        survivors.iter().any(|o| o.id == cited_id),
        "evidence for a live incident was deleted"
    );
}

#[tokio::test]
async fn an_open_incident_is_never_pruned_at_any_age() {
    // An incident open for a year is a year-old unfixed fault, which is
    // exactly the thing worth keeping.
    let store = store().await;
    let mut open = Incident::open("still-broken", Severity::Critical);
    open.started_at = days_ago(400);
    store.save_incident("lab", &open).await.expect("incident");

    let config = RetentionConfig {
        resolved_incidents: parse("1d"),
        ..RetentionConfig::default()
    };
    store.prune(&config).await.expect("prune");

    let left = store.load_incidents("lab", 100).await.expect("incidents");
    assert_eq!(left.len(), 1, "an open incident was pruned");
}

#[tokio::test]
async fn a_resolved_incident_is_pruned_once_it_is_old_enough() {
    let store = store().await;
    let mut resolved = Incident::open("long-fixed", Severity::Warning);
    resolved.started_at = days_ago(400);
    resolved.resolve();
    resolved.ended_at = Some(days_ago(399));
    store.save_incident("lab", &resolved).await.expect("incident");

    let config = RetentionConfig {
        resolved_incidents: parse("180d"),
        ..RetentionConfig::default()
    };
    let outcome = store.prune(&config).await.expect("prune");

    assert_eq!(outcome.incidents, 1);
    assert!(store.load_incidents("lab", 100).await.expect("incidents").is_empty());
}

#[tokio::test]
async fn a_never_period_deletes_nothing_of_that_class() {
    let store = store().await;
    let old: Vec<Observation> = (0..100).map(|i| observation("n1", 400 + i)).collect();
    store.ingest_observations(&old).await.expect("ingest");

    let config = RetentionConfig {
        observations: RetentionPeriod::Forever,
        ..RetentionConfig::default()
    };
    let outcome = store.prune(&config).await.expect("prune");

    assert_eq!(outcome.observations, 0);
    assert_eq!(observation_count(&store, "n1").await, 100);
}

#[tokio::test]
async fn pruning_can_be_switched_off_entirely() {
    let store = store().await;
    let old: Vec<Observation> = (0..100).map(|i| observation("n1", 400 + i)).collect();
    store.ingest_observations(&old).await.expect("ingest");

    let config = RetentionConfig {
        enabled: false,
        observations: parse("1s"),
        ..RetentionConfig::default()
    };

    assert!(store.prune(&config).await.expect("prune").is_empty());
    assert_eq!(observation_count(&store, "n1").await, 100);
}

#[tokio::test]
async fn a_dry_run_reports_exactly_what_a_real_run_would_delete() {
    // The counts have to come from the real statements, rolled back. A second
    // set of COUNT queries would be free to drift out of agreement with the
    // deletes, and the drift would only show up as a surprise in production.
    let store = store().await;
    let old: Vec<Observation> = (0..100).map(|i| observation("n1", 400 + i)).collect();
    store.ingest_observations(&old).await.expect("ingest");

    let config = keeping("1d");
    let dry = store
        .prune_at(&config, now(), PruneMode::DryRun)
        .await
        .expect("dry run");
    assert_eq!(observation_count(&store, "n1").await, 100, "a dry run deleted rows");

    let real = store.prune(&config).await.expect("prune");
    assert_eq!(dry, real, "the dry run disagreed with the real one");
}

#[tokio::test]
async fn state_transitions_are_pruned_but_keep_a_floor_too() {
    // Without a floor, an entity that stopped changing would lose the record
    // of the last thing that happened to it.
    let store = store().await;
    for i in 0..100 {
        let mut transition = StateTransition::new(
            host("n1"),
            Some(StateComponent::Host),
            Health::Healthy,
            Health::Unavailable,
        );
        transition.at = days_ago(400 + i);
        store.save_state_transition(&transition).await.expect("transition");
    }

    let config = RetentionConfig {
        transitions: parse("1d"),
        keep_per_entity: 0,
        ..RetentionConfig::default()
    };
    store.prune(&config).await.expect("prune");

    let left = store.recent_transitions(host("n1"), 1000).await.expect("transitions");
    assert_eq!(left.len(), 32);
}

#[tokio::test]
async fn a_diagnosis_belonging_to_a_live_incident_is_kept() {
    let store = store().await;
    let mut incident = Incident::open("live", Severity::Critical);
    incident.started_at = days_ago(400);

    let mut diagnosis = Diagnosis::new(
        sentinel::diagnosis::kind::SLURM_ONLY_DEGRADATION,
        "rule",
        Confidence::High,
    );
    diagnosis.created_at = days_ago(400);
    incident.add_diagnosis(diagnosis);
    store.save_incident("lab", &incident).await.expect("incident");

    let config = RetentionConfig {
        diagnoses: parse("1d"),
        ..RetentionConfig::default()
    };
    let outcome = store.prune(&config).await.expect("prune");

    assert_eq!(outcome.diagnoses, 0, "a diagnosis was cut loose from its incident");
}

#[tokio::test]
async fn the_defaults_bound_the_database() {
    // The regression this file exists for: shipping a configuration under
    // which nothing is ever deleted.
    let config = Config::default();
    assert!(config.retention.enabled);
    assert!(!config.retention.observations.is_forever());
    assert!(config.retention.interval <= Duration::from_secs(24 * 3600));
}

// ---------------------------------------------------------------------------
// Batched pruning.
//
// Pruning used to be one statement per class inside one transaction. On a
// 40 GB production database that held the write lock for about 86 seconds an
// hour, the controller's own diagnosis and discovery passes failed with
// `database is locked`, and incidents stopped being updated. The batched
// version must delete exactly what the old statements deleted, and must let
// other writers in while it works.
// ---------------------------------------------------------------------------

/// The single-statement observation prune that batching replaced, kept here
/// verbatim as the reference the batched version is checked against.
const REFERENCE_OBSERVATIONS: &str = "WITH keep AS (
         SELECT target_entity_id AS eid, MIN(finished_at) AS keep_from
         FROM (
             SELECT target_entity_id, finished_at,
                    ROW_NUMBER() OVER (
                        PARTITION BY target_entity_id
                        ORDER BY finished_at DESC, id DESC
                    ) AS rn
             FROM observations
         )
         WHERE rn <= ?2
         GROUP BY target_entity_id
     )
     DELETE FROM observations
     WHERE finished_at < ?1
       AND finished_at < COALESCE(
             (SELECT keep_from FROM keep WHERE eid = target_entity_id), ?1)
       AND id NOT IN (SELECT observation_id FROM diagnosis_evidence)
       AND id NOT IN (SELECT observation_id FROM incident_evidence)";

/// The single-statement transition prune that batching replaced.
const REFERENCE_TRANSITIONS: &str = "WITH keep AS (
         SELECT entity_id AS eid, MIN(occurred_at) AS keep_from
         FROM (
             SELECT entity_id, occurred_at,
                    ROW_NUMBER() OVER (
                        PARTITION BY entity_id
                        ORDER BY occurred_at DESC, id DESC
                    ) AS rn
             FROM state_transitions
         )
         WHERE rn <= ?2
         GROUP BY entity_id
     )
     DELETE FROM state_transitions
     WHERE occurred_at < ?1
       AND occurred_at < COALESCE(
             (SELECT keep_from FROM keep WHERE eid = entity_id), ?1)";

fn cutoff_text(period: RetentionPeriod, at: Timestamp) -> String {
    sentinel::time::to_rfc3339(period.cutoff(at).expect("a finite period"))
}

async fn ids(store: &SqliteStore, table: &str) -> Vec<String> {
    sqlx::query_scalar::<_, String>(&format!("SELECT id FROM {table} ORDER BY id"))
        .fetch_all(store.pool())
        .await
        .expect("ids")
}

/// Run the old single-transaction prune, read what it would leave behind, and
/// roll it back. Returns (observations deleted, transitions deleted, surviving
/// observation ids, surviving transition ids).
async fn reference_prune(
    store: &SqliteStore,
    config: &RetentionConfig,
    at: Timestamp,
) -> (u64, u64, Vec<String>, Vec<String>) {
    let keep = i64::from(config.keep_per_entity.max(sentinel::persistence::MIN_KEEP_PER_ENTITY));
    let mut tx = store.pool().begin().await.expect("begin");
    sqlx::query(
        "DELETE FROM incidents
             WHERE status IN ('resolved', 'reset') AND ended_at IS NOT NULL AND ended_at < ?",
    )
    .bind(cutoff_text(config.resolved_incidents, at))
    .execute(&mut *tx)
    .await
    .expect("incidents");
    sqlx::query(
        "DELETE FROM diagnoses
             WHERE created_at < ?
               AND (incident_id IS NULL OR incident_id NOT IN (SELECT id FROM incidents))",
    )
    .bind(cutoff_text(config.diagnoses, at))
    .execute(&mut *tx)
    .await
    .expect("diagnoses");
    let observations = sqlx::query(REFERENCE_OBSERVATIONS)
        .bind(cutoff_text(config.observations, at))
        .bind(keep)
        .execute(&mut *tx)
        .await
        .expect("observations")
        .rows_affected();
    let transitions = sqlx::query(REFERENCE_TRANSITIONS)
        .bind(cutoff_text(config.transitions, at))
        .bind(keep)
        .execute(&mut *tx)
        .await
        .expect("transitions")
        .rows_affected();
    let kept_observations = sqlx::query_scalar::<_, String>("SELECT id FROM observations ORDER BY id")
        .fetch_all(&mut *tx)
        .await
        .expect("observation ids");
    let kept_transitions = sqlx::query_scalar::<_, String>("SELECT id FROM state_transitions ORDER BY id")
        .fetch_all(&mut *tx)
        .await
        .expect("transition ids");
    tx.rollback().await.expect("rollback");
    (observations, transitions, kept_observations, kept_transitions)
}

/// A store exercising every rule and edge at once, with a fixed clock so that
/// rows meant to share a timestamp really do.
async fn rich_fixture(base: Timestamp) -> SqliteStore {
    let store = SqliteStore::open_in_memory().await.expect("store");
    store.ensure_environment("lab").await.expect("environment");
    for name in ["n1", "n2", "n3", "n4"] {
        let entity =
            ManagedEntity::new("lab", EntityType::Host, name).with_discovery_source(DiscoverySource::StaticConfig);
        store.save_entity(&entity).await.expect("entity");
    }
    let at = |days: i64, hours: i64| base - chrono::Duration::days(days) - chrono::Duration::hours(hours);
    let obs = |name: &str, when: Timestamp| {
        Observation::new(PROBE.into(), host(name), ProbeStatus::Ok).with_times(when, when)
    };

    let mut all = Vec::new();
    // n1: recent rows inside the window, then old rows in ties of five.
    all.extend((0..40).map(|i| obs("n1", at(0, i))));
    all.extend((0..150).map(|i| obs("n1", at(30 + i / 5, 0))));
    // n2: exactly the floor, all old. Nothing may go.
    all.extend((0..32).map(|i| obs("n2", at(300 + i, 0))));
    // n3: fewer than the floor.
    all.extend((0..10).map(|i| obs("n3", at(300 + i, 0))));
    // n4: all old, in ties of three, so the 33rd newest ties with the 32nd.
    all.extend((0..60).map(|i| obs("n4", at(400 + i / 3, 0))));
    store.ingest_observations(&all).await.expect("ingest");

    let n1_old: Vec<_> = all
        .iter()
        .filter(|o| o.target_entity == host("n1"))
        .skip(100)
        .map(|o| o.id)
        .collect();
    let n4_old: Vec<_> = all
        .iter()
        .filter(|o| o.target_entity == host("n4"))
        .skip(50)
        .map(|o| o.id)
        .collect();

    // An open incident cites evidence directly.
    let mut open = Incident::open("open", Severity::Critical);
    open.started_at = at(400, 0);
    open.evidence.extend([n1_old[0], n4_old[0]]);
    // ... and through an old diagnosis that stays with it.
    let mut kept = Diagnosis::new(
        sentinel::diagnosis::kind::SLURM_ONLY_DEGRADATION,
        "rule",
        Confidence::High,
    );
    kept.created_at = at(400, 0);
    kept.evidence.push(n1_old[1]);
    open.add_diagnosis(kept);
    store.save_incident("lab", &open).await.expect("open incident");

    // A long-resolved incident is pruned first, releasing what it cited.
    let mut resolved = Incident::open("resolved", Severity::Warning);
    resolved.started_at = at(400, 0);
    resolved.evidence.push(n1_old[2]);
    let mut released = Diagnosis::new(
        sentinel::diagnosis::kind::SLURM_ONLY_DEGRADATION,
        "rule",
        Confidence::High,
    );
    released.created_at = at(400, 0);
    released.evidence.push(n4_old[1]);
    resolved.add_diagnosis(released);
    resolved.resolve();
    resolved.ended_at = Some(at(399, 0));
    store.save_incident("lab", &resolved).await.expect("resolved incident");

    for (name, count, group) in [("n1", 100, 3), ("n2", 20, 1)] {
        for i in 0..count {
            let mut transition = StateTransition::new(
                host(name),
                Some(StateComponent::Host),
                Health::Healthy,
                Health::Unavailable,
            );
            transition.at = at(400 + i / group, 0);
            store.save_state_transition(&transition).await.expect("transition");
        }
    }
    store
}

#[tokio::test]
async fn batched_pruning_deletes_exactly_what_the_single_statement_did() {
    for keep_per_entity in [0, 45] {
        for rows in [1, 3, 7, 10_000] {
            let base = now();
            let store = rich_fixture(base).await;
            let config = RetentionConfig {
                observations: parse("14d"),
                transitions: parse("1d"),
                resolved_incidents: parse("180d"),
                diagnoses: parse("1d"),
                keep_per_entity,
                ..RetentionConfig::default()
            };

            let (observations, transitions, kept_observations, kept_transitions) =
                reference_prune(&store, &config, base).await;
            assert!(observations > 0 && transitions > 0, "the fixture prunes nothing");

            let batching = PruneBatching {
                rows,
                pause: Duration::ZERO,
            };
            let dry = store
                .prune_at_with(&config, base, PruneMode::DryRun, batching)
                .await
                .expect("dry run");
            let outcome = store
                .prune_at_with(&config, base, PruneMode::Delete, batching)
                .await
                .expect("prune");

            let case = format!("keep_per_entity={keep_per_entity} rows={rows}");
            assert_eq!(dry, outcome, "{case}: dry run disagreed");
            assert_eq!(outcome.observations, observations, "{case}");
            assert_eq!(outcome.transitions, transitions, "{case}");
            assert_eq!(outcome.incidents, 1, "{case}");
            assert_eq!(outcome.diagnoses, 1, "{case}");
            assert_eq!(ids(&store, "observations").await, kept_observations, "{case}");
            assert_eq!(ids(&store, "state_transitions").await, kept_transitions, "{case}");
        }
    }
}

#[tokio::test]
async fn pruning_lets_other_writers_in_between_batches() {
    // One entity with a hundred thousand expired rows, pruned while another
    // connection keeps writing with a short busy timeout. With BATCH raised
    // past ROWS (one unbounded delete, as before) the first concurrent write
    // fails with `database is locked`; with bounded batches every write lands.
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    const ROWS: i64 = 100_000;
    const BATCH: u32 = 2_000;
    const BUSY_TIMEOUT_MS: u64 = 500;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("sentinel.db");
    let store = SqliteStore::open(&path).await.expect("store");
    store.ensure_environment("lab").await.expect("environment");
    let entity = ManagedEntity::new("lab", EntityType::Host, "n1").with_discovery_source(DiscoverySource::StaticConfig);
    store.save_entity(&entity).await.expect("entity");
    // Generated in SQL: inserting a hundred thousand rows one by one would
    // dominate the test's run time. Every row is a month old or more.
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1),
              t(i, ts) AS (SELECT i, strftime('%Y-%m-%dT%H:%M:%f', 'now', '-30 days', '-' || i || ' seconds') || '000Z' FROM n)
         INSERT INTO observations (id, probe_id, target_entity_id, started_at, finished_at, duration_ms, status,
                                   payload, ingested_at)
         SELECT 'obs-' || i, 'probe', ?2,
                ts, ts, 1, 'ok', '{\"filler\":\"' || hex(randomblob(64)) || '\"}', ts
         FROM t",
    )
    .bind(ROWS)
    .bind(entity.id.to_string())
    .execute(store.pool())
    .await
    .expect("synthetic observations");

    // Another writer, on its own connection, with a busy timeout far shorter
    // than the whole pass takes.
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS));
    let writer = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("writer");

    let pruning = {
        let store = store.clone();
        tokio::spawn(async move {
            let batching = PruneBatching {
                rows: BATCH,
                pause: sentinel::persistence::PRUNE_BATCH_PAUSE,
            };
            store
                .prune_at_with(&keeping("14d"), now(), PruneMode::Delete, batching)
                .await
        })
    };

    let mut writes_during_prune = 0;
    let mut i = 0;
    while !pruning.is_finished() {
        let started = std::time::Instant::now();
        sqlx::query("INSERT INTO environments (name, display_name, created_at) VALUES (?1, ?1, '')")
            .bind(format!("probe-env-{i}"))
            .execute(&writer)
            .await
            .unwrap_or_else(|e| panic!("write {i} failed while pruning after {:?}: {e}", started.elapsed()));
        i += 1;
        if !pruning.is_finished() {
            writes_during_prune += 1;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let outcome = pruning.await.expect("join").expect("prune");
    assert_eq!(outcome.observations, ROWS as u64 - 32, "{outcome}");
    assert!(
        writes_during_prune >= 3,
        "only {writes_during_prune} writes completed while pruning; the pass held the lock throughout"
    );
}
