//! A store for session-report tests that fails its writes or its listing on demand.

use super::*;

/// A store that fails its writes or its listing on demand. With
/// `fail_write_id` set, only that one task's write fails — the partial
/// landing an `error` reply mid-report produces (P2-12).
pub(crate) struct FlakyStore {
    pub(crate) inner: Arc<dyn VectorStore>,
    pub(crate) fail_writes: AtomicBool,
    pub(crate) fail_list: AtomicBool,
    pub(crate) fail_write_id: std::sync::Mutex<Option<String>>,
    /// A listing taken earlier, returned instead of a fresh one.
    pub(crate) stale_list: std::sync::Mutex<Option<Vec<crate::traits::SearchResult>>>,
}

impl crate::traits::AsAny for FlakyStore {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[async_trait::async_trait]
impl VectorStore for FlakyStore {
    async fn init(&self, namespace: &str) -> anyhow::Result<()> {
        self.inner.init(namespace).await
    }

    async fn active_generation_snapshot(
        &self,
        namespace: &str,
    ) -> anyhow::Result<Vec<(String, u64, u64)>> {
        self.inner.active_generation_snapshot(namespace).await
    }

    async fn upsert(
        &self,
        namespace: &str,
        id: &str,
        vector: Vec<f32>,
        payload: crate::traits::MemoryPayload,
    ) -> anyhow::Result<crate::traits::UpsertReport> {
        let only_this = self
            .fail_write_id
            .lock()
            .map(|held| held.as_deref() == Some(id))
            .unwrap_or(false);
        if self.fail_writes.load(Ordering::SeqCst) || only_this {
            anyhow::bail!("injected write failure for {id}");
        }
        self.inner.upsert(namespace, id, vector, payload).await
    }

    async fn search(
        &self,
        namespace: &str,
        vector: Vec<f32>,
        limit: usize,
        include_tasks: bool,
        include_archived: bool,
    ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
        self.inner
            .search(namespace, vector, limit, include_tasks, include_archived)
            .await
    }

    async fn delete(&self, namespace: &str, id: &str) -> anyhow::Result<()> {
        self.inner.delete(namespace, id).await
    }

    async fn clear_ingested(&self, namespace: &str) -> anyhow::Result<()> {
        self.inner.clear_ingested(namespace).await
    }

    async fn reconcile_declared_edges(
        &self,
        namespace: &str,
        id: &str,
        rel_type: &str,
        keep: &[String],
    ) -> anyhow::Result<usize> {
        self.inner
            .reconcile_declared_edges(namespace, id, rel_type, keep)
            .await
    }

    async fn relink_edges(&self, namespace: &str, source_key: &str) -> anyhow::Result<usize> {
        self.inner.relink_edges(namespace, source_key).await
    }

    async fn begin_generation(&self, namespace: &str, source_key: &str) -> anyhow::Result<u64> {
        self.inner.begin_generation(namespace, source_key).await
    }

    async fn publish_generation(
        &self,
        namespace: &str,
        source_key: &str,
        generation: u64,
    ) -> anyhow::Result<()> {
        self.inner
            .publish_generation(namespace, source_key, generation)
            .await
    }

    async fn abort_generation(
        &self,
        namespace: &str,
        source_key: &str,
        generation: u64,
    ) -> anyhow::Result<()> {
        self.inner
            .abort_generation(namespace, source_key, generation)
            .await
    }

    async fn active_generation(&self, namespace: &str, source_key: &str) -> anyhow::Result<u64> {
        self.inner.active_generation(namespace, source_key).await
    }

    async fn generation_nodes(
        &self,
        namespace: &str,
        generation: u64,
    ) -> anyhow::Result<Vec<String>> {
        self.inner.generation_nodes(namespace, generation).await
    }

    async fn list(
        &self,
        namespace: &str,
        user_id: Option<&str>,
        memory_type: Option<&str>,
    ) -> anyhow::Result<Vec<crate::traits::SearchResult>> {
        if self.fail_list.load(Ordering::SeqCst) {
            anyhow::bail!("injected list failure");
        }
        if let Some(rows) = self.stale_list.lock().unwrap().clone() {
            return Ok(rows);
        }
        self.inner.list(namespace, user_id, memory_type).await
    }

    async fn generation_summary(
        &self,
        namespace: &str,
        generation: u64,
    ) -> anyhow::Result<Vec<crate::traits::GenerationRow>> {
        self.inner.generation_summary(namespace, generation).await
    }

    async fn get(
        &self,
        namespace: &str,
        id: &str,
    ) -> anyhow::Result<Option<(Vec<f32>, crate::traits::MemoryPayload)>> {
        self.inner.get(namespace, id).await
    }

    async fn relocate(
        &self,
        id: &str,
        from: &str,
        to: &str,
    ) -> anyhow::Result<crate::traits::RelocateOutcome> {
        self.inner.relocate(id, from, to).await
    }

    async fn list_namespaces(&self) -> anyhow::Result<Vec<String>> {
        self.inner.list_namespaces().await
    }

    async fn export_graph(
        &self,
        include_retired: bool,
        include_archived: bool,
        project_contexts: &std::collections::HashMap<String, std::path::PathBuf>,
        anchor_override: Option<&crate::source_context::ScopedAnchorOverride>,
    ) -> anyhow::Result<serde_json::Value> {
        self.inner
            .export_graph(
                include_retired,
                include_archived,
                project_contexts,
                anchor_override,
            )
            .await
    }

    async fn increment_access_count(&self, namespace: &str, id: &str) -> anyhow::Result<()> {
        self.inner.increment_access_count(namespace, id).await
    }

    async fn export_database(&self, dir: &str) -> anyhow::Result<()> {
        self.inner.export_database(dir).await
    }

    async fn checkpoint(&self) -> anyhow::Result<()> {
        self.inner.checkpoint().await
    }
}

impl FlakyStore {
    /// A store over `inner` that fails nothing until told to.
    pub(crate) fn over(inner: Arc<dyn VectorStore>) -> Self {
        Self {
            inner,
            fail_writes: AtomicBool::new(false),
            fail_list: AtomicBool::new(false),
            fail_write_id: std::sync::Mutex::new(None),
            stale_list: std::sync::Mutex::new(None),
        }
    }
}
