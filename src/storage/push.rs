//! Push subscriptions and the alert state that keeps notifications
//! edge-triggered across restarts. The VAPID key pair is a file beside these
//! tables (see `push::vapid`), not a row: every subscription is bound to it,
//! so it backs up with `data_dir` and never rotates silently.

use rusqlite::{Connection, params};

use super::StorageError;
use crate::push::rules::RuleState;

/// What a browser hands over at registration.
#[derive(Clone, Debug)]
pub struct SubscriptionKeys {
    pub p256dh: String,
    pub auth: String,
    pub label: String,
    pub events: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Subscription {
    pub id: String,
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub label: String,
    /// The event ids this browser wants. Per-browser on purpose: the phone
    /// may take only the critical ones.
    pub events: Vec<String>,
    pub enabled: bool,
    pub created_at: i64,
    /// Last time a push service accepted a message — not "delivered".
    pub last_accepted_at: Option<i64>,
    pub last_error: Option<String>,
    pub consecutive_failures: u32,
    pub key_alias: String,
}

/// One balance series: what the rules call a meter.
#[derive(Clone, Copy, Debug)]
pub struct MeterKey<'a> {
    pub provider: &'a str,
    pub resource: &'a str,
    pub metric: &'a str,
    pub unit: Option<&'a str>,
    pub window: Option<&'a str>,
}

pub struct PushStore {
    conn: Connection,
}

impl PushStore {
    pub fn new(conn: Connection) -> Result<Self, StorageError> {
        let store = PushStore { conn };
        store
            .conn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS push_subscriptions (
                     id TEXT PRIMARY KEY,
                     endpoint TEXT UNIQUE NOT NULL,
                     p256dh TEXT NOT NULL,
                     auth TEXT NOT NULL,
                     label TEXT NOT NULL DEFAULT '',
                     events TEXT NOT NULL DEFAULT '[]',
                     enabled INTEGER NOT NULL DEFAULT 1,
                     created_at INTEGER NOT NULL,
                     last_accepted_at INTEGER,
                     last_error TEXT,
                     consecutive_failures INTEGER NOT NULL DEFAULT 0,
                     key_alias TEXT NOT NULL DEFAULT ''
                 );
                 CREATE TABLE IF NOT EXISTS alert_state (
                     rule TEXT NOT NULL,
                     provider TEXT NOT NULL,
                     resource TEXT NOT NULL,
                     metric TEXT NOT NULL,
                     unit TEXT NOT NULL,
                     window TEXT NOT NULL,
                     active INTEGER NOT NULL DEFAULT 0,
                     value REAL,
                     at INTEGER NOT NULL DEFAULT 0,
                     bucket INTEGER NOT NULL DEFAULT 0,
                     updated_at INTEGER NOT NULL DEFAULT 0,
                     PRIMARY KEY (rule, provider, resource, metric, unit, window)
                 );",
            )
            .map_err(|e| StorageError(format!("create: {e}")))?;
        Ok(store)
    }

    /// Register a browser, or refresh one that came back with the same
    /// endpoint: one endpoint is one browser, never two rows.
    pub fn upsert_subscription(
        &self,
        endpoint: &str,
        keys: &SubscriptionKeys,
        key_alias: &str,
        now: i64,
    ) -> Result<String, StorageError> {
        let id = self.find_id(endpoint)?.unwrap_or_else(random_id);
        self.conn
            .execute(
                "INSERT INTO push_subscriptions
                     (id, endpoint, p256dh, auth, label, events, enabled, created_at, key_alias)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8)
                 ON CONFLICT(endpoint) DO UPDATE SET
                     p256dh = excluded.p256dh,
                     auth = excluded.auth,
                     label = excluded.label,
                     events = excluded.events,
                     key_alias = excluded.key_alias",
                params![
                    id,
                    endpoint,
                    keys.p256dh,
                    keys.auth,
                    keys.label,
                    serde_json::to_string(&keys.events).unwrap_or_else(|_| "[]".into()),
                    now,
                    key_alias
                ],
            )
            .map_err(|e| StorageError(format!("upsert: {e}")))?;
        Ok(id)
    }

    fn find_id(&self, endpoint: &str) -> Result<Option<String>, StorageError> {
        self.conn
            .query_row(
                "SELECT id FROM push_subscriptions WHERE endpoint = ?1",
                params![endpoint],
                |row| row.get(0),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(StorageError(format!("find: {e}"))),
            })
    }

    pub fn list(&self) -> Result<Vec<Subscription>, StorageError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, endpoint, p256dh, auth, label, events, enabled, created_at,
                        last_accepted_at, last_error, consecutive_failures, key_alias
                 FROM push_subscriptions ORDER BY created_at",
            )
            .map_err(|e| StorageError(format!("prepare: {e}")))?;
        let rows = stmt
            .query_map([], row_to_subscription)
            .map_err(|e| StorageError(format!("list: {e}")))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| StorageError(format!("read: {e}")))
    }

    pub fn get(&self, id: &str) -> Result<Option<Subscription>, StorageError> {
        self.conn
            .query_row(
                "SELECT id, endpoint, p256dh, auth, label, events, enabled, created_at,
                        last_accepted_at, last_error, consecutive_failures, key_alias
                 FROM push_subscriptions WHERE id = ?1",
                params![id],
                row_to_subscription,
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(StorageError(format!("get: {e}"))),
            })
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<bool, StorageError> {
        let changed = self
            .conn
            .execute(
                "UPDATE push_subscriptions SET enabled = ?2 WHERE id = ?1",
                params![id, enabled as i64],
            )
            .map_err(|e| StorageError(format!("enable: {e}")))?;
        Ok(changed > 0)
    }

    pub fn set_events(&self, id: &str, events: &[String]) -> Result<bool, StorageError> {
        let changed = self
            .conn
            .execute(
                "UPDATE push_subscriptions SET events = ?2 WHERE id = ?1",
                params![
                    id,
                    serde_json::to_string(events).unwrap_or_else(|_| "[]".into())
                ],
            )
            .map_err(|e| StorageError(format!("events: {e}")))?;
        Ok(changed > 0)
    }

    pub fn delete(&self, id: &str) -> Result<bool, StorageError> {
        let changed = self
            .conn
            .execute("DELETE FROM push_subscriptions WHERE id = ?1", params![id])
            .map_err(|e| StorageError(format!("delete: {e}")))?;
        Ok(changed > 0)
    }

    /// The push service took the message: not delivery, not display.
    pub fn mark_accepted(&self, id: &str, now: i64) -> Result<(), StorageError> {
        self.conn
            .execute(
                "UPDATE push_subscriptions
                 SET last_accepted_at = ?2, last_error = NULL, consecutive_failures = 0
                 WHERE id = ?1",
                params![id, now],
            )
            .map_err(|e| StorageError(format!("accepted: {e}")))?;
        Ok(())
    }

    pub fn mark_error(&self, id: &str, error: &str) -> Result<(), StorageError> {
        self.conn
            .execute(
                "UPDATE push_subscriptions
                 SET last_error = ?2, consecutive_failures = consecutive_failures + 1
                 WHERE id = ?1",
                params![id, error.chars().take(200).collect::<String>()],
            )
            .map_err(|e| StorageError(format!("error: {e}")))?;
        Ok(())
    }

    /// The rule states of one meter (provider, resource, metric, unit,
    /// window), keyed by rule id.
    pub fn alert_states(
        &self,
        meter: &MeterKey<'_>,
    ) -> Result<std::collections::HashMap<String, RuleState>, StorageError> {
        let MeterKey {
            provider,
            resource,
            metric,
            unit,
            window,
        } = *meter;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT rule, active, value, at, bucket FROM alert_state
                 WHERE provider = ?1 AND resource = ?2 AND metric = ?3 AND unit = ?4
                   AND window = ?5",
            )
            .map_err(|e| StorageError(format!("prepare: {e}")))?;
        let rows = stmt
            .query_map(
                params![
                    provider,
                    resource,
                    metric,
                    unit.unwrap_or(""),
                    window.unwrap_or("")
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        RuleState {
                            active: row.get::<_, i64>(1)? != 0,
                            value: row.get(2)?,
                            at: row.get(3)?,
                            bucket: row.get(4)?,
                        },
                    ))
                },
            )
            .map_err(|e| StorageError(format!("states: {e}")))?;
        rows.collect::<Result<std::collections::HashMap<String, RuleState>, _>>()
            .map_err(|e| StorageError(format!("read: {e}")))
    }

    pub fn save_alert_state(
        &self,
        meter: &MeterKey<'_>,
        rule: &str,
        state: &RuleState,
        now: i64,
    ) -> Result<(), StorageError> {
        let MeterKey {
            provider,
            resource,
            metric,
            unit,
            window,
        } = *meter;
        self.conn
            .execute(
                "INSERT INTO alert_state
                     (rule, provider, resource, metric, unit, window, active, value, at, bucket, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(rule, provider, resource, metric, unit, window) DO UPDATE SET
                     active = excluded.active,
                     value = excluded.value,
                     at = excluded.at,
                     bucket = excluded.bucket,
                     updated_at = excluded.updated_at",
                params![
                    rule,
                    provider,
                    resource,
                    metric,
                    unit.unwrap_or(""),
                    window.unwrap_or(""),
                    state.active as i64,
                    state.value,
                    state.at,
                    state.bucket,
                    now
                ],
            )
            .map_err(|e| StorageError(format!("save state: {e}")))?;
        Ok(())
    }
}

fn row_to_subscription(row: &rusqlite::Row<'_>) -> rusqlite::Result<Subscription> {
    let events_json: String = row.get(5)?;
    Ok(Subscription {
        id: row.get(0)?,
        endpoint: row.get(1)?,
        p256dh: row.get(2)?,
        auth: row.get(3)?,
        label: row.get(4)?,
        events: serde_json::from_str(&events_json).unwrap_or_default(),
        enabled: row.get::<_, i64>(6)? != 0,
        created_at: row.get(7)?,
        last_accepted_at: row.get(8)?,
        last_error: row.get(9)?,
        consecutive_failures: row.get::<_, i64>(10)? as u32,
        key_alias: row.get(11)?,
    })
}

fn random_id() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0u8; 8];
    SystemRandom::new().fill(&mut bytes).ok();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> PushStore {
        PushStore::new(Connection::open_in_memory().unwrap()).unwrap()
    }

    #[test]
    fn the_same_endpoint_upserts_instead_of_duplicating() {
        let store = store();
        let id = store
            .upsert_subscription(
                "https://fcm.googleapis.com/x",
                &SubscriptionKeys {
                    p256dh: "key".into(),
                    auth: "auth".into(),
                    label: "phone".into(),
                    events: vec!["balance.low".into()],
                },
                "main",
                1,
            )
            .unwrap();
        let again = store
            .upsert_subscription(
                "https://fcm.googleapis.com/x",
                &SubscriptionKeys {
                    p256dh: "key2".into(),
                    auth: "auth2".into(),
                    label: "phone".into(),
                    events: vec!["balance.exhausted".into()],
                },
                "main",
                2,
            )
            .unwrap();
        assert_eq!(id, again);
        let all = store.list().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].p256dh, "key2", "the keys are the fresh ones");
        assert_eq!(all[0].events, vec!["balance.exhausted".to_string()]);
    }

    #[test]
    fn acceptance_and_errors_are_recorded_honestly() {
        let store = store();
        let id = store
            .upsert_subscription(
                "https://e/x",
                &SubscriptionKeys {
                    p256dh: "k".into(),
                    auth: "a".into(),
                    label: "l".into(),
                    events: vec![],
                },
                "",
                1,
            )
            .unwrap();
        store.mark_accepted(&id, 100).unwrap();
        store.mark_error(&id, "push service answered 500").unwrap();
        let sub = store.get(&id).unwrap().unwrap();
        assert_eq!(sub.last_accepted_at, Some(100));
        assert_eq!(sub.consecutive_failures, 1);
        assert!(sub.last_error.unwrap().contains("500"));
    }

    #[test]
    fn alert_states_round_trip_per_meter_and_rule() {
        let store = store();
        let state = RuleState {
            active: true,
            value: Some(12.5),
            at: 77,
            bucket: 3,
        };
        let meter = MeterKey {
            provider: "kimi",
            resource: "plan",
            metric: "ratio",
            unit: None,
            window: Some("5h"),
        };
        store
            .save_alert_state(&meter, "balance.low", &state, 88)
            .unwrap();
        let states = store.alert_states(&meter).unwrap();
        let got = states.get("balance.low").unwrap();
        assert!(got.active);
        assert_eq!(got.value, Some(12.5));
        assert_eq!(got.bucket, 3);
        // A different meter does not see it.
        assert!(
            store
                .alert_states(&MeterKey {
                    window: Some("weekly"),
                    ..meter
                })
                .unwrap()
                .is_empty()
        );
    }
}
