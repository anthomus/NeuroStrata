use super::*;
use crate::task::typed_reads::task_ancestors_retrying;

// ---- Task 4 helpers: typed lookup, follow-up status, ancestors, vector ----

/// Wraps a real store; can fail every `get`, and can answer one qualified
/// id from a bare legacy row (reporting that row's physical id).
struct ProbeStore {
    inner: Arc<dyn VectorStore>,
    fail_get: bool,
    alias: Option<(String, String)>,
}

impl crate::traits::AsAny for ProbeStore {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[async_trait::async_trait]
impl VectorStore for ProbeStore {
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
        payload: MemoryPayload,
    ) -> anyhow::Result<crate::traits::UpsertReport> {
        self.inner.upsert(namespace, id, vector, payload).await
    }
    async fn search(
        &self,
        namespace: &str,
        vector: Vec<f32>,
        limit: usize,
        include_tasks: bool,
        include_archived: bool,
    ) -> anyhow::Result<Vec<SearchResult>> {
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
    async fn relink_edges(&self, namespace: &str, source_key: &str) -> anyhow::Result<usize> {
        self.inner.relink_edges(namespace, source_key).await
    }
    async fn list(
        &self,
        namespace: &str,
        user_id: Option<&str>,
        memory_type: Option<&str>,
    ) -> anyhow::Result<Vec<SearchResult>> {
        self.inner.list(namespace, user_id, memory_type).await
    }
    async fn get(
        &self,
        namespace: &str,
        id: &str,
    ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
        if self.fail_get {
            anyhow::bail!("injected read failure");
        }
        self.inner.get(namespace, id).await
    }
    async fn get_resolved(
        &self,
        namespace: &str,
        id: &str,
    ) -> anyhow::Result<Option<(String, Vec<f32>, MemoryPayload)>> {
        if let Some((qualified, physical)) = &self.alias {
            if id == qualified {
                return Ok(self
                    .inner
                    .get(namespace, physical)
                    .await?
                    .map(|(v, p)| (physical.clone(), v, p)));
            }
        }
        if self.fail_get {
            anyhow::bail!("injected read failure");
        }
        Ok(self
            .inner
            .get(namespace, id)
            .await?
            .map(|(v, p)| (id.to_string(), v, p)))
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
    async fn list_marked_registry_rows(
        &self,
        namespace: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<SearchResult>> {
        self.inner.list_marked_registry_rows(namespace, limit).await
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

async fn put_plain_row(
    store: &Arc<dyn VectorStore>,
    ns: &str,
    id: &str,
    memory_type: &str,
    metadata: Value,
) {
    store
        .upsert(
            ns,
            id,
            vec![1.0, 0.0, 0.0, 0.0],
            MemoryPayload {
                content: format!("row {id}"),
                user_id: "owner".to_string(),
                memory_type: memory_type.to_string(),
                agent_name: None,
                location: String::new(),
                location_lines: String::new(),
                metadata,
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn resolve_task_row_found() {
    let store = store_with_namespace("MyProj").await;
    let id = create_task(&store, "MyProj", "the work", 2).await;
    match resolve_task_row(&store, "MyProj", &id).await.unwrap() {
        TaskLookup::Found { spelling, payload } => {
            assert_eq!(spelling, id);
            assert_eq!(payload.memory_type, "task");
        }
        other => panic!("expected Found, got {other:?}"),
    }
}

#[tokio::test]
async fn resolve_task_row_missing() {
    let store = store_with_namespace("MyProj").await;
    assert!(matches!(
        resolve_task_row(&store, "MyProj", "MyProj-nope").await,
        Ok(TaskLookup::Missing)
    ));
}

#[tokio::test]
async fn resolve_task_row_wrong_type() {
    let store = store_with_namespace("MyProj").await;
    put_plain_row(&store, "MyProj", "a-fact", "fact", json!({})).await;
    match resolve_task_row(&store, "MyProj", "a-fact").await.unwrap() {
        TaskLookup::WrongType {
            spelling,
            memory_type,
        } => assert_eq!(
            (spelling.as_str(), memory_type.as_str()),
            ("a-fact", "fact")
        ),
        other => panic!("expected WrongType, got {other:?}"),
    }
}

#[tokio::test]
async fn resolve_task_row_store_error() {
    let inner = store_with_namespace("MyProj").await;
    let store: Arc<dyn VectorStore> = Arc::new(ProbeStore {
        inner,
        fail_get: true,
        alias: None,
    });
    let err = resolve_task_row(&store, "MyProj", "MyProj-x")
        .await
        .unwrap_err();
    assert!(err.contains("injected read failure"), "{err}");
    let framed = load_task_for_read(&store, "MyProj", "MyProj-x")
        .await
        .unwrap_err();
    assert!(
        framed.starts_with("Failed to read task 'MyProj-x': "),
        "{framed}"
    );
}

#[tokio::test]
async fn follow_up_status_parent_not_task() {
    let store = store_with_namespace("MyProj").await;
    put_plain_row(&store, "MyProj", "a-fact", "fact", json!({})).await;
    assert_eq!(
        follow_up_status(&store, "MyProj", "child", "a-fact")
            .await
            .unwrap(),
        FollowUp::ParentNotTask { names_child: false }
    );
    assert!(!follow_up_committed(&store, "MyProj", "child", "a-fact").await);
    assert_eq!(
        follow_up_status(&store, "MyProj", "child", "MyProj-gone")
            .await
            .unwrap(),
        FollowUp::NotCommitted
    );
}

#[tokio::test]
async fn follow_up_status_non_task_parent_naming_the_child() {
    let store = store_with_namespace("MyProj").await;
    put_plain_row(
        &store,
        "MyProj",
        "a-fact",
        "fact",
        json!({ "task": { "committed_follow_ups": ["child"] } }),
    )
    .await;
    assert_eq!(
        follow_up_status(&store, "MyProj", "child", "a-fact")
            .await
            .unwrap(),
        FollowUp::ParentNotTask { names_child: true }
    );
    assert!(follow_up_committed(&store, "MyProj", "child", "a-fact").await);
}

#[tokio::test]
async fn follow_up_status_task_parent_committed_and_not() {
    let store = store_with_namespace("MyProj").await;
    put_plain_row(
        &store,
        "MyProj",
        "a-task",
        "task",
        json!({ "task": { "committed_follow_ups": ["child"] } }),
    )
    .await;
    assert_eq!(
        follow_up_status(&store, "MyProj", "child", "a-task")
            .await
            .unwrap(),
        FollowUp::Committed
    );
    assert_eq!(
        follow_up_status(&store, "MyProj", "other", "a-task")
            .await
            .unwrap(),
        FollowUp::NotCommitted
    );
    assert!(follow_up_committed(&store, "MyProj", "child", "a-task").await);
    assert!(!follow_up_committed(&store, "MyProj", "other", "a-task").await);
}

#[tokio::test]
async fn follow_up_status_read_error() {
    let inner = store_with_namespace("MyProj").await;
    let store: Arc<dyn VectorStore> = Arc::new(ProbeStore {
        inner,
        fail_get: true,
        alias: None,
    });
    assert!(follow_up_status(&store, "MyProj", "child", "parent")
        .await
        .is_err());
    assert!(!follow_up_committed(&store, "MyProj", "child", "parent").await);
}

#[tokio::test]
async fn task_ancestors_physical_id_behind_qualified_alias() {
    let inner = store_with_namespace("MyProj").await;
    put_plain_row(&inner, "MyProj", "legacy-bare", "task", json!({})).await;
    put_plain_row(
        &inner,
        "MyProj",
        "kid",
        "task",
        json!({ "contained_by": "MyProj::legacy-bare" }),
    )
    .await;
    let store: Arc<dyn VectorStore> = Arc::new(ProbeStore {
        inner,
        fail_get: false,
        alias: Some(("MyProj::legacy-bare".to_string(), "legacy-bare".to_string())),
    });
    let sets = task_ancestors_retrying(&store, "MyProj", "kid", None)
        .await
        .unwrap();
    assert!(sets.spellings.contains("kid"));
    assert!(sets.spellings.contains("MyProj::legacy-bare"));
    assert!(sets.physical.contains("kid"));
    assert!(sets.physical.contains("legacy-bare"));
    assert!(
        task_is_within(&store, "MyProj", "kid", "MyProj::legacy-bare")
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn task_ancestors_errors_past_max_parent_chain() {
    let store = store_with_namespace("MyProj").await;
    let mut prev = create_task(&store, "MyProj", "root", 2).await;
    for i in 0..(MAX_PARENT_CHAIN + 1) {
        prev = create_child(&store, &format!("chain-{i}"), &prev).await;
    }
    let err = task_ancestors_retrying(&store, "MyProj", &prev, None)
        .await
        .unwrap_err();
    assert!(err.contains("MAX_PARENT_CHAIN"), "{err}");
}

#[tokio::test]
async fn store_new_task_with_vector_returns_written_vector() {
    let store = store_with_namespace("MyProj").await;
    let emb = emb();
    let write = TaskWrite {
        store: &store,
        emb: &emb,
        namespace: "MyProj",
        content: "vector probe",
        user_id: "owner",
        agent_name: None,
        task_meta: Map::new(),
        top_level: Map::new(),
        surface: "test",
    };
    let (id, payload, vector) = store_new_task_with_vector(write).await.unwrap();
    let (stored_vec, stored) = store.get("MyProj", &id).await.unwrap().unwrap();
    assert_eq!(vector, stored_vec);
    assert_eq!(payload.content, stored.content);
    assert_eq!(vector.len(), 4);
}
