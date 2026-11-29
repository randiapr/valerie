// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! A [`MemoryBackend`] kept in memory that ranks by how many query words a record contains.
//! It has no embeddings, no stemming and no persistence: it exists so callers can test their
//! use of [`MemoryStore`] without the embedding model. Like memvid, records become searchable
//! only after [`MemoryStore::commit`].

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::{
    MemoryBackend, MemoryError, MemoryRecord, MemoryStore, Recall, RecallHit, RecallQuery, Result,
    validate_namespace,
};

#[derive(Default)]
pub struct KeywordBackend {
    namespaces: Mutex<HashMap<String, Arc<KeywordStore>>>,
}

impl KeywordBackend {
    pub fn new() -> Self {
        Self::default()
    }
}

#[derive(Default)]
struct Records {
    committed: Vec<MemoryRecord>,
    pending: Vec<MemoryRecord>,
    ids: HashSet<String>,
    ever_committed: bool,
}

#[derive(Default)]
struct KeywordStore {
    records: Mutex<Records>,
}

impl KeywordStore {
    fn lock(&self) -> std::sync::MutexGuard<'_, Records> {
        self.records.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn words(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .map(str::to_lowercase)
        .collect()
}

#[async_trait]
impl MemoryBackend for KeywordBackend {
    fn describe(&self) -> String {
        "keyword (in memory, word overlap)".to_owned()
    }

    async fn open(&self, namespace: &str) -> Result<Option<Arc<dyn MemoryStore>>> {
        validate_namespace(namespace)?;
        let map = self.namespaces.lock().unwrap_or_else(|e| e.into_inner());
        Ok(map
            .get(namespace)
            .filter(|s| s.lock().ever_committed)
            .map(|s| s.clone() as Arc<dyn MemoryStore>))
    }

    async fn create(&self, namespace: &str) -> Result<Arc<dyn MemoryStore>> {
        validate_namespace(namespace)?;
        let store = Arc::new(KeywordStore::default());
        self.namespaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(namespace.to_owned(), store.clone());
        Ok(store)
    }
}

#[async_trait]
impl MemoryStore for KeywordStore {
    async fn put(&self, records: Vec<MemoryRecord>) -> Result<()> {
        let mut r = self.lock();
        let mut batch = HashSet::new();
        for rec in &records {
            if r.ids.contains(&rec.id) || !batch.insert(rec.id.clone()) {
                return Err(MemoryError::DuplicateId(rec.id.clone()));
            }
        }
        r.ids.extend(batch);
        r.pending.extend(records);
        Ok(())
    }

    async fn commit(&self) -> Result<()> {
        let mut r = self.lock();
        let pending = std::mem::take(&mut r.pending);
        r.committed.extend(pending);
        r.ever_committed = true;
        Ok(())
    }

    async fn recall(&self, query: RecallQuery) -> Result<Recall> {
        let wanted = words(&query.text);
        let r = self.lock();
        let mut scored: Vec<(usize, &MemoryRecord)> = r
            .committed
            .iter()
            .map(|rec| (words(&rec.text).intersection(&wanted).count(), rec))
            .filter(|(score, _)| *score > 0)
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.timestamp.cmp(&a.1.timestamp)));
        Ok(Recall {
            hits: scored
                .into_iter()
                .take(query.k.max(1))
                .map(|(score, rec)| RecallHit {
                    id: rec.id.clone(),
                    text: rec.text.clone(),
                    score: Some(score as f32),
                    timestamp: rec.timestamp,
                })
                .collect(),
            fallback: None,
        })
    }

    async fn count(&self) -> Result<usize> {
        Ok(self.lock().committed.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RecallMode;

    fn rec(id: &str, text: &str, ts: i64) -> MemoryRecord {
        MemoryRecord {
            id: id.into(),
            text: text.into(),
            timestamp: Some(ts),
        }
    }

    fn ask(text: &str) -> RecallQuery {
        RecallQuery {
            text: text.into(),
            k: 5,
            mode: RecallMode::Hybrid,
        }
    }

    #[tokio::test]
    async fn ranks_by_overlap_after_commit_and_keeps_namespaces() {
        let b = KeywordBackend::new();
        assert!(b.open("p").await.unwrap().is_none());
        let s = b.open_or_create("p").await.unwrap();
        s.put(vec![
            rec("a", "the staging database listens on port 6543", 1),
            rec("b", "lunch is at noon", 2),
        ])
        .await
        .unwrap();
        assert!(
            s.recall(ask("staging port")).await.unwrap().hits.is_empty(),
            "uncommitted"
        );
        assert!(matches!(
            s.put(vec![rec("a", "again", 3)]).await,
            Err(MemoryError::DuplicateId(_))
        ));
        s.commit().await.unwrap();
        let hits = s
            .recall(ask("Which port is staging on?"))
            .await
            .unwrap()
            .hits;
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].id.as_str(), hits[0].timestamp), ("a", Some(1)));

        let again = b.open_or_create("p").await.unwrap();
        assert_eq!(again.count().await.unwrap(), 2, "kept, not recreated");
        assert!(b.open("other").await.unwrap().is_none());
    }
}
