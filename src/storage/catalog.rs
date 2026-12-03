// Model catalog storage. One snapshot per provider connection; a successful
// full snapshot replaces the previous one in a single transaction. A failed
// or partial refresh never deletes models. Upstream IDs are stored verbatim.

use rusqlite::Connection;

use crate::model::{CatalogError, ModelCatalog, ModelId, ProviderId, ProviderModel};

use super::StorageError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewModel {
    /// Upstream model ID, verbatim: case, slashes, ":free" suffix.
    pub upstream_id: String,
    /// Context window in tokens. None = unknown, never zero-by-default.
    pub context_tokens: Option<u64>,
    /// Input modalities as the provider itself reported them. None = silent.
    pub input_modalities: Option<Vec<String>>,
    pub observed_at_unix: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredModel {
    pub provider_id: String,
    pub upstream_id: String,
    pub context_tokens: Option<u64>,
    pub input_modalities: Option<Vec<String>>,
    pub observed_at_unix: i64,
}

pub struct ModelStore {
    conn: Connection,
}

impl ModelStore {
    /// Takes ownership of the catalog database connection and ensures the schema.
    pub fn new(conn: Connection) -> Result<Self, StorageError> {
        conn.execute(
            "CREATE TABLE IF NOT EXISTS provider_models (
                 provider_id      TEXT NOT NULL,
                 upstream_id      TEXT NOT NULL,
                 context_tokens   INTEGER,
                 input_modalities TEXT,
                 observed_at_unix INTEGER NOT NULL,
                 PRIMARY KEY (provider_id, upstream_id)
             ) WITHOUT ROWID",
            [],
        )
        .map_err(|e| StorageError(format!("create provider_models: {e}")))?;
        // Pre-modality databases gain the column here. Only "the column is
        // already there" (fresh schema) is an expected failure: a locked or
        // otherwise broken migration must surface now, not as "no such
        // column" on every later read.
        match conn.execute(
            "ALTER TABLE provider_models ADD COLUMN input_modalities TEXT",
            [],
        ) {
            Ok(_) => {}
            Err(e) if e.to_string().contains("duplicate column name") => {}
            Err(e) => return Err(StorageError(format!("migrate provider_models: {e}"))),
        }
        Ok(Self { conn })
    }

    /// Replace the model snapshot of one provider. Atomic: either the whole
    /// new snapshot is stored or the old one stays.
    pub fn replace_snapshot(
        &mut self,
        provider_id: &str,
        models: Vec<NewModel>,
    ) -> Result<(), StorageError> {
        let tx = self
            .conn
            .transaction()
            .map_err(|e| StorageError(format!("begin transaction: {e}")))?;
        tx.execute(
            "DELETE FROM provider_models WHERE provider_id = ?1",
            [provider_id],
        )
        .map_err(|e| StorageError(format!("delete old snapshot: {e}")))?;
        for m in &models {
            let modalities = m
                .input_modalities
                .as_ref()
                .map(|mods| serde_json::to_string(mods).unwrap_or_default());
            tx.execute(
                "INSERT INTO provider_models
                     (provider_id, upstream_id, context_tokens, input_modalities, observed_at_unix)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    provider_id,
                    m.upstream_id,
                    m.context_tokens,
                    modalities,
                    m.observed_at_unix
                ],
            )
            .map_err(|e| StorageError(format!("insert model '{}': {e}", m.upstream_id)))?;
        }
        tx.commit()
            .map_err(|e| StorageError(format!("commit snapshot: {e}")))
    }

    pub fn find(
        &self,
        provider_id: &str,
        upstream_id: &str,
    ) -> Result<Option<StoredModel>, StorageError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT provider_id, upstream_id, context_tokens, input_modalities, observed_at_unix
                 FROM provider_models
                 WHERE provider_id = ?1 AND upstream_id = ?2",
            )
            .map_err(|e| StorageError(format!("prepare find: {e}")))?;
        match stmt.query_row(rusqlite::params![provider_id, upstream_id], stored_model_of) {
            Ok(m) => Ok(Some(m)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(StorageError(format!("find: {e}"))),
        }
    }

    /// Live check for /health: this connection answers a trivial query.
    pub fn ping(&self) -> bool {
        self.conn
            .query_row("SELECT 1", [], |r| r.get::<_, i64>(0))
            .is_ok()
    }

    /// All models of one provider, ordered by upstream_id for stable listing.
    pub fn list(&self, provider_id: &str) -> Result<Vec<StoredModel>, StorageError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT provider_id, upstream_id, context_tokens, input_modalities, observed_at_unix
                 FROM provider_models
                 WHERE provider_id = ?1
                 ORDER BY upstream_id",
            )
            .map_err(|e| StorageError(format!("prepare list: {e}")))?;
        let rows = stmt
            .query_map([provider_id], stored_model_of)
            .map_err(|e| StorageError(format!("list: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| StorageError(format!("read row: {e}")))?);
        }
        Ok(out)
    }

    /// All models of all providers, ordered by provider then upstream id.
    /// The knowledge API scans this to find every catalog entry sharing one
    /// knowledge key (the same model behind different providers/aliases).
    pub fn list_all(&self) -> Result<Vec<StoredModel>, StorageError> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT provider_id, upstream_id, context_tokens, input_modalities, observed_at_unix
                 FROM provider_models
                 ORDER BY provider_id, upstream_id",
            )
            .map_err(|e| StorageError(format!("prepare list_all: {e}")))?;
        let rows = stmt
            .query_map([], stored_model_of)
            .map_err(|e| StorageError(format!("list_all: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| StorageError(format!("read row: {e}")))?);
        }
        Ok(out)
    }

    /// Delete the snapshots of providers that are not in `keep` and have not
    /// been refreshed since `older_than_unix`: a provider removed from the
    /// config freezes its `observed_at_unix`, so its rows would otherwise list
    /// models nobody serves and feed them to the knowledge researcher.
    /// Returns one (provider, rows deleted) pair per pruned provider.
    ///
    /// A configured provider is never pruned however long it has been
    /// unreachable — its last snapshot stays in force. An empty `keep` list
    /// prunes nothing: an empty registry is a startup anomaly, not a licence
    /// to delete the catalog.
    pub fn prune_absent_providers(
        &self,
        keep: &[String],
        older_than_unix: i64,
    ) -> Result<Vec<(String, usize)>, StorageError> {
        if keep.is_empty() {
            return Ok(Vec::new());
        }
        // Scoped so the SELECT statement is dropped before the DELETEs run.
        let stale: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT DISTINCT provider_id FROM provider_models
                     WHERE observed_at_unix < ?1",
                )
                .map_err(|e| StorageError(format!("prepare stale providers: {e}")))?;
            let rows = stmt
                .query_map([older_than_unix], |r| r.get::<_, String>(0))
                .map_err(|e| StorageError(format!("list stale providers: {e}")))?;
            let mut out = Vec::new();
            for row in rows {
                let id = row.map_err(|e| StorageError(format!("read stale provider: {e}")))?;
                if !keep.contains(&id) {
                    out.push(id);
                }
            }
            out
        };
        let mut pruned = Vec::new();
        for provider_id in stale {
            let deleted = self
                .conn
                .execute(
                    "DELETE FROM provider_models WHERE provider_id = ?1",
                    [&provider_id],
                )
                .map_err(|e| StorageError(format!("prune provider '{provider_id}': {e}")))?;
            pruned.push((provider_id, deleted));
        }
        Ok(pruned)
    }
}

fn stored_model_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredModel> {
    Ok(StoredModel {
        provider_id: r.get(0)?,
        upstream_id: r.get(1)?,
        context_tokens: r.get::<_, Option<i64>>(2)?.map(|v| v as u64),
        input_modalities: r
            .get::<_, Option<String>>(3)?
            .and_then(|raw| serde_json::from_str(&raw).ok()),
        observed_at_unix: r.get(4)?,
    })
}

/// The SQLite adapter implements the domain read contract. Consumers see
/// domain objects, never the adapter's rows.
impl ModelCatalog for ModelStore {
    fn find(&self, id: &ModelId) -> Result<Option<ProviderModel>, CatalogError> {
        self.find(id.provider().as_str(), id.upstream())
            .map(|stored| {
                stored.map(|m| ProviderModel {
                    id: ModelId::new(ProviderId::new(m.provider_id), m.upstream_id),
                    context_tokens: m.context_tokens,
                    observed_at_unix: m.observed_at_unix,
                })
            })
            .map_err(|e: StorageError| CatalogError(e.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> ModelStore {
        ModelStore::new(Connection::open_in_memory().unwrap()).unwrap()
    }
    #[test]
    fn a_pre_modality_database_opens_and_reads() {
        // Stand up the old schema (no input_modalities column), then let
        // ModelStore::new migrate it and read a fresh snapshot back.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE provider_models (
                 provider_id      TEXT NOT NULL,
                 upstream_id      TEXT NOT NULL,
                 context_tokens   INTEGER,
                 observed_at_unix INTEGER NOT NULL,
                 PRIMARY KEY (provider_id, upstream_id)
             ) WITHOUT ROWID",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO provider_models VALUES ('p', 'old-model', 1000, 5)",
            [],
        )
        .unwrap();

        let mut s = ModelStore::new(conn).unwrap();
        assert_eq!(
            s.find("p", "old-model").unwrap().unwrap().input_modalities,
            None
        );
        s.replace_snapshot("p", vec![model("vision-model", Some(8000))])
            .unwrap();
        assert!(s.find("p", "old-model").unwrap().is_none());
    }

    fn model(id: &str, ctx: Option<u64>) -> NewModel {
        NewModel {
            upstream_id: id.into(),
            context_tokens: ctx,
            input_modalities: None,
            observed_at_unix: 1000,
        }
    }

    #[test]
    fn empty_provider_has_no_models() {
        let s = store();
        assert!(s.list("p").unwrap().is_empty());
        assert!(s.find("p", "m").unwrap().is_none());
    }

    #[test]
    fn snapshot_roundtrip() {
        let mut s = store();
        s.replace_snapshot(
            "p",
            vec![model("model-a", Some(128_000)), model("model-b", None)],
        )
        .unwrap();
        let found = s.find("p", "model-a").unwrap().unwrap();
        assert_eq!(found.provider_id, "p");
        assert_eq!(found.context_tokens, Some(128_000));
        assert_eq!(
            s.find("p", "model-b").unwrap().unwrap().context_tokens,
            None
        );
        assert_eq!(s.list("p").unwrap().len(), 2);
    }
    #[test]
    fn modalities_round_trip_through_json() {
        let mut s = store();
        s.replace_snapshot(
            "p",
            vec![NewModel {
                upstream_id: "vision-модель".into(),
                context_tokens: Some(8000),
                input_modalities: Some(vec!["text".into(), "image".into(), "видео".into()]),
                observed_at_unix: 1,
            }],
        )
        .unwrap();
        let found = s.find("p", "vision-модель").unwrap().unwrap();
        assert_eq!(
            found.input_modalities,
            Some(vec![
                "text".to_owned(),
                "image".to_owned(),
                "видео".to_owned()
            ])
        );
        // list_all reads the same column back.
        assert_eq!(
            s.list_all().unwrap()[0].input_modalities,
            Some(vec![
                "text".to_owned(),
                "image".to_owned(),
                "видео".to_owned()
            ])
        );
    }

    #[test]
    fn replace_removes_stale_models() {
        let mut s = store();
        s.replace_snapshot("p", vec![model("model-a", None), model("model-b", None)])
            .unwrap();
        s.replace_snapshot("p", vec![model("model-b", Some(64_000))])
            .unwrap();
        let list = s.list("p").unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].upstream_id, "model-b");
        assert_eq!(list[0].context_tokens, Some(64_000));
    }

    #[test]
    fn snapshots_are_per_provider() {
        let mut s = store();
        s.replace_snapshot("p1", vec![model("m", None)]).unwrap();
        s.replace_snapshot("p2", vec![model("m", None)]).unwrap();
        assert_eq!(s.list("p1").unwrap().len(), 1);
        assert_eq!(s.list("p2").unwrap().len(), 1);
        // The same upstream name under another provider is a different model.
        assert_ne!(
            s.find("p1", "m").unwrap().unwrap(),
            s.find("p2", "m").unwrap().unwrap()
        );
    }

    #[test]
    fn prune_removes_only_absent_providers_older_than_the_cutoff() {
        let mut s = store();
        let observed = |id: &str, at: i64| NewModel {
            upstream_id: id.into(),
            context_tokens: None,
            input_modalities: None,
            observed_at_unix: at,
        };
        // A provider dropped from the config long ago, one dropped recently,
        // and a configured provider whose engine has been down for ages.
        s.replace_snapshot("gone", vec![observed("m", 100)])
            .unwrap();
        s.replace_snapshot("recent", vec![observed("m", 2_000)])
            .unwrap();
        s.replace_snapshot("offline-but-configured", vec![observed("m", 100)])
            .unwrap();

        let keep = vec!["offline-but-configured".to_owned(), "recent".to_owned()];
        let pruned = s.prune_absent_providers(&keep, 1_000).unwrap();

        assert_eq!(pruned, vec![("gone".to_owned(), 1)]);
        assert!(s.find("gone", "m").unwrap().is_none());
        // A configured provider keeps its snapshot however stale it is, and a
        // removed provider inside the window is left for a later pass.
        assert!(s.find("offline-but-configured", "m").unwrap().is_some());
        assert!(s.find("recent", "m").unwrap().is_some());
    }

    #[test]
    fn prune_with_an_empty_keep_list_deletes_nothing() {
        let mut s = store();
        s.replace_snapshot("p", vec![model("m", None)]).unwrap();
        assert!(
            s.prune_absent_providers(&[], 9_999_999_999)
                .unwrap()
                .is_empty()
        );
        assert!(s.find("p", "m").unwrap().is_some());
    }

    #[test]
    fn verbatim_ids_with_special_characters() {
        let mut s = store();
        s.replace_snapshot(
            "p",
            vec![
                model("Vendor/Model-1:free", None),
                model("Model.Case", None),
            ],
        )
        .unwrap();
        // Case and punctuation survive exactly; "Model.case" is not "Model.Case".
        assert!(s.find("p", "Vendor/Model-1:free").unwrap().is_some());
        assert!(s.find("p", "Model.Case").unwrap().is_some());
        assert!(s.find("p", "Model.case").unwrap().is_none());
    }

    #[test]
    fn duplicate_model_in_one_batch_keeps_old_snapshot() {
        let mut s = store();
        s.replace_snapshot("p", vec![model("old", None)]).unwrap();
        // A malformed snapshot (the same ID twice) must not half-apply.
        let err = s
            .replace_snapshot("p", vec![model("new", None), model("new", None)])
            .unwrap_err();
        assert!(err.0.contains("insert model"));
        let list = s.list("p").unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].upstream_id, "old");
    }

    #[test]
    fn implements_the_domain_catalog_contract() {
        let mut s = ModelStore::new(Connection::open_in_memory().unwrap()).unwrap();
        s.replace_snapshot(
            "p",
            vec![NewModel {
                upstream_id: "Vendor/Model-1:free".into(),
                context_tokens: Some(8_000),
                input_modalities: None,
                observed_at_unix: 123,
            }],
        )
        .unwrap();
        let id = ModelId::new(ProviderId::new("p"), "Vendor/Model-1:free");
        let found = ModelCatalog::find(&s, &id).unwrap().unwrap();
        assert_eq!(found.id, id);
        assert_eq!(found.context_tokens, Some(8_000));
        assert_eq!(found.observed_at_unix, 123);

        let missing = ModelId::new(ProviderId::new("p"), "nope");
        assert!(ModelCatalog::find(&s, &missing).unwrap().is_none());
    }
}
