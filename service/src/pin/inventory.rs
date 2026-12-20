//! The operator sees explicit roots, never indirect pins (their children).
use super::*;
use crate::config::is_safe_name;
use crate::fetch::{MANIFEST, Manifest};
use futures_util::{StreamExt, stream};
use serde::Serialize;

#[derive(Serialize)]
pub(crate) struct Entry {
    cid: String,
    package: Option<String>,
    version: Option<String>,
    architecture: Option<String>,
    bytes: Option<u64>,
    pinned_at: Option<i64>,
    files: Option<Vec<PinnedFile>>,
    kind: Option<String>,
}

impl Store {
    fn entries(&self) -> Result<Vec<Entry>, String> {
        let connection = self.connection.lock().unwrap();
        let mut statement = connection
            .prepare(
                "SELECT cid, package, tag, architecture, total_bytes, pinned_at, files
             FROM active_pins ORDER BY pinned_at DESC",
            )
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map([], |row| {
                let tag: String = row.get(2)?;
                let files: String = row.get(6)?;
                Ok(Entry {
                    cid: row.get(0)?,
                    package: row.get(1)?,
                    version: Some(tag.strip_prefix('v').unwrap_or(&tag).to_owned()),
                    architecture: row.get(3)?,
                    bytes: Some(row.get::<_, i64>(4)? as u64),
                    pinned_at: row.get(5)?,
                    files: Some(serde_json::from_str(&files).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            6,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?),
                    kind: None,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
    }
}

impl Kubo {
    async fn roots(&self) -> Result<BTreeMap<String, PinLsKey>, String> {
        let mut roots = BTreeMap::new();
        for kind in ["direct", "recursive"] {
            let pins: PinLs = self.rpc("pin/ls", &[("type", kind)]).await?;
            roots.extend(pins.keys);
        }
        Ok(roots)
    }

    async fn other_pin(&self, (cid, key): (String, PinLsKey)) -> Entry {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Stat {
            cumulative_size: u64,
        }

        let path = format!("/ipfs/{cid}");
        let manifest = format!("{path}/{MANIFEST}");
        // Unrelated files, incomplete DAGs and malformed manifests still get
        // a row. Never fetch missing blocks from peers to populate the UI.
        let options = |arg| [("arg", arg), ("offline", "true"), ("timeout", "3s")];
        let stat = self.rpc::<Stat>("files/stat", &options(&path)).await.ok();
        let info = self
            .rpc::<Manifest>("cat", &options(&manifest))
            .await
            .ok()
            .filter(|m| is_safe_name(&m.name) && is_safe_name(&m.version));
        Entry {
            cid,
            kind: Some(key.kind),
            bytes: stat.map(|s| s.cumulative_size),
            package: info.as_ref().map(|m| m.name.clone()),
            version: info.as_ref().map(|m| m.version.clone()),
            architecture: info.map(|m| m.architectures.join(", ")),
            files: None,
            pinned_at: None,
        }
    }
}

impl Pinner {
    pub(crate) async fn inventory(&self) -> Result<Vec<Entry>, String> {
        let mut roots = self.kubo.roots().await?;
        let mut entries = self.store.entries()?;
        for entry in &mut entries {
            entry.kind = roots.get(&entry.cid).map(|k| k.kind.clone());
        }
        for entry in &entries {
            roots.remove(&entry.cid);
        }
        let mut others = stream::iter(roots)
            .map(|root| self.kubo.other_pin(root))
            .buffered(6);
        while let Some(entry) = others.next().await {
            entries.push(entry);
        }
        Ok(entries)
    }

    pub(crate) async fn unpin(&self, cid: &str, missing: bool) -> Result<(), String> {
        let _guard = self.maintenance.write().await;
        // Only pass a current, exact Kubo root to pin/rm. A stale request to
        // clear a missing record must never remove a newly restored pin.
        if self.kubo.roots().await?.contains_key(cid) == missing {
            return Err("Pin state changed. Refresh and check this CID again.".into());
        }
        if !missing {
            #[derive(Deserialize)]
            struct Removed {
                #[serde(rename = "Pins")]
                pins: Vec<String>,
            }
            let result: Removed = self.kubo.rpc("pin/rm", &[("arg", cid)]).await?;
            if result.pins != [cid] {
                return Err("Kubo did not confirm removal.".into());
            }
        }
        self.store
            .connection
            .lock()
            .unwrap()
            .execute(
                "INSERT OR IGNORE INTO removed SELECT cid FROM active_pins WHERE cid = ?1",
                [cid],
            )
            .map_err(|e| format!("Check Kubo and refresh: could not update quota: {e}"))?;
        Ok(())
    }

    pub(crate) async fn collect_garbage(&self) -> Result<(), String> {
        let _guard = self.maintenance.write().await;
        // Silent mode reports errors via HTTP instead of streaming every block.
        let response = self
            .kubo
            .client
            .post(self.kubo.url("repo/gc"))
            .query(&[("silent", "true")])
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = response.status();
        let body = read_limited(response, MAX_RPC_RESPONSE_BYTES).await?;
        if !status.is_success() {
            return Err(kubo_message(&body));
        }
        Ok(())
    }
}
