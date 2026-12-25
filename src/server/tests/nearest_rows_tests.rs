use super::*;

const GOLDEN_ADD_MEMORY_REPLY: &str = "Successfully added memory for namespace: probe\nMemory ID: <NEW>\nThe live rules and facts below are the nearest to this one in meaning, closest first; being near does not make them copies. Read each one; if one already says the same, keep one row: supersede the stored one with the text you meant (neurostrata_supersede_memory) and archive <NEW> (neurostrata_archive_memory).\nsimilar_memories: [{\"content\":\"build every container image with podman only\",\"id\":\"00000000-0000-4000-8000-000000000001\",\"memory_type\":\"rule\"},{\"content\":\"build every container image with podman only today\",\"id\":\"00000000-0000-4000-8000-000000000002\",\"memory_type\":\"rule\"},{\"content\":\"never call another container engine in this repository\",\"id\":\"00000000-0000-4000-8000-000000000003\",\"memory_type\":\"rule\"}]";
const GOLDEN_SUPERSEDE_REPLY: &str = "Superseded 00000000-0000-4000-8000-000000000003 with <NEW> in namespace probe. The old memory keeps its text and is no longer returned by search; it is still readable by id. NO reason was recorded: the retired memory's history will not say why this was corrected. Pass reason: \"...\" on the next correction. The corrected memory carries NO metadata.source (none passed, none inherited); if it is a rule, task_validate reports rule_without_source until you re-supersede with source: \"...\".\nThe live memories below are the nearest to this claim in meaning, closest first; being near does not make them copies. Read each one; supersede or archive each one that states the same claim, so no stale copy stays live.\nsimilar_memories: [{\"content\":\"build every container image with podman only today\",\"id\":\"00000000-0000-4000-8000-000000000002\",\"memory_type\":\"rule\"},{\"content\":\"the daemon listens on loopback port 34343 for local clients only\",\"id\":\"00000000-0000-4000-8000-000000000004\",\"memory_type\":\"rule\"},{\"content\":\"build every container image with podman only\",\"id\":\"00000000-0000-4000-8000-000000000001\",\"memory_type\":\"rule\"}]";
const GOLDEN_SECOND_READ_FAILURE_REPLY: &str = "Successfully added memory for namespace: probe\nMemory ID: <NEW>\nThe lookup for the nearest stored rules and facts failed, so the list below may be incomplete: injected nearest reread failure.\nsimilar_memories: []";

/// A fixed id for the golden replies below, so the reply text is stable.
fn golden_id(n: u32) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

/// Replaces every uuid that is not one of the fixed golden ids with
/// `<NEW>`, so a reply that names a freshly minted row compares equal.
fn golden_normalize(reply: &str) -> String {
    let re =
        regex::Regex::new("[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap();
    re.replace_all(reply, |c: &regex::Captures| {
        if c[0].starts_with("00000000-0000-4000-8000-") {
            c[0].to_string()
        } else {
            "<NEW>".to_string()
        }
    })
    .into_owned()
}

async fn golden_store() -> Arc<dyn VectorStore> {
    let dir = std::env::temp_dir().join(format!("ns-golden-{}", uuid::Uuid::new_v4()));
    let store: Arc<dyn VectorStore> = Arc::new(
        crate::store::ladybug::LadybugStore::for_testing(&dir, 4).expect("open temp database"),
    );
    store.init("probe").await.unwrap();
    for (n, content) in [
        (1, "build every container image with podman only"),
        (2, "build every container image with podman only today"),
        (3, "never call another container engine in this repository"),
        (
            4,
            "the daemon listens on loopback port 34343 for local clients only",
        ),
    ] {
        store
            .upsert(
                "probe",
                &golden_id(n),
                StubEmbedder.embed(content).await.unwrap(),
                payload(content),
            )
            .await
            .expect("seed a golden rule");
    }
    store
}

/// Captured from the code before the shared loop: the whole reply.
#[tokio::test]
async fn add_memory_reply_unchanged_after_shared_loop() {
    let store = golden_store().await;
    let reply = handle_add_memory(
        serde_json::json!({ "content": "build every container image with podman", "namespace": "probe", "memory_type": "rule" }),
        Arc::new(StubEmbedder),
        store,
        None,
        quiet_bus(),
    )
    .await;
    assert_eq!(golden_normalize(&reply), GOLDEN_ADD_MEMORY_REPLY);
}

#[tokio::test]
async fn supersede_reply_unchanged_after_shared_loop() {
    let store = golden_store().await;
    let reply = handle_supersede_memory(
        serde_json::json!({ "id": golden_id(3), "namespace": "probe", "content": "never call a container engine other than podman here" }),
        Arc::new(StubEmbedder),
        store,
        quiet_bus(),
    )
    .await;
    assert_eq!(golden_normalize(&reply), GOLDEN_SUPERSEDE_REPLY);
}

/// The second read (a larger page) fails: the reply says so and lists what
/// the first read found.
#[tokio::test]
async fn rule_fact_lookup_second_read_failure_unchanged() {
    let (mut store, _id) = failing_store(Some(Vec::new()), false).await;
    store.fail_on_reread = true;
    let reply = handle_add_memory(
        serde_json::json!({ "content": "always use podman!", "namespace": "probe", "memory_type": "rule" }),
        Arc::new(StubEmbedder),
        Arc::new(store),
        None,
        quiet_bus(),
    )
    .await;
    assert_eq!(golden_normalize(&reply), GOLDEN_SECOND_READ_FAILURE_REPLY);
}

/// A store that answers every raw-distance page from a script and records
/// the limit of each read; nothing else works.
struct ScriptedPages {
    limits: std::sync::Mutex<Vec<usize>>,
    script: Box<dyn Fn(usize) -> crate::traits::RawDistancePage + Send + Sync>,
}
impl ScriptedPages {
    fn new(
        script: impl Fn(usize) -> crate::traits::RawDistancePage + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            limits: std::sync::Mutex::new(Vec::new()),
            script: Box::new(script),
        })
    }
    fn limits(&self) -> Vec<usize> {
        self.limits.lock().unwrap().clone()
    }
}
impl crate::traits::AsAny for ScriptedPages {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
#[async_trait::async_trait]
impl VectorStore for ScriptedPages {
    async fn init(&self, _: &str) -> anyhow::Result<()> {
        anyhow::bail!("scripted")
    }
    async fn active_generation_snapshot(&self, _: &str) -> anyhow::Result<Vec<(String, u64, u64)>> {
        anyhow::bail!("scripted")
    }
    async fn upsert(
        &self,
        _: &str,
        _: &str,
        _: Vec<f32>,
        _: MemoryPayload,
    ) -> anyhow::Result<crate::traits::UpsertReport> {
        anyhow::bail!("scripted")
    }
    async fn search(
        &self,
        _: &str,
        _: Vec<f32>,
        _: usize,
        _: bool,
        _: bool,
    ) -> anyhow::Result<Vec<SearchResult>> {
        anyhow::bail!("scripted")
    }
    async fn delete(&self, _: &str, _: &str) -> anyhow::Result<()> {
        anyhow::bail!("scripted")
    }
    async fn clear_ingested(&self, _: &str) -> anyhow::Result<()> {
        anyhow::bail!("scripted")
    }
    async fn relink_edges(&self, _: &str, _: &str) -> anyhow::Result<usize> {
        anyhow::bail!("scripted")
    }
    async fn list(
        &self,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> anyhow::Result<Vec<SearchResult>> {
        anyhow::bail!("scripted")
    }
    async fn get(&self, _: &str, _: &str) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
        anyhow::bail!("scripted")
    }
    async fn relocate(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> anyhow::Result<crate::traits::RelocateOutcome> {
        anyhow::bail!("scripted")
    }
    async fn list_namespaces(&self) -> anyhow::Result<Vec<String>> {
        anyhow::bail!("scripted")
    }
    async fn export_graph(
        &self,
        _: bool,
        _: bool,
        _: &std::collections::HashMap<String, std::path::PathBuf>,
        _: Option<&crate::source_context::ScopedAnchorOverride>,
    ) -> anyhow::Result<Value> {
        anyhow::bail!("scripted")
    }
    async fn increment_access_count(&self, _: &str, _: &str) -> anyhow::Result<()> {
        anyhow::bail!("scripted")
    }
    async fn export_database(&self, _: &str) -> anyhow::Result<()> {
        anyhow::bail!("scripted")
    }
    async fn checkpoint(&self) -> anyhow::Result<()> {
        anyhow::bail!("scripted")
    }
    async fn nearest_page_by_raw_distance(
        &self,
        _: &str,
        _: Vec<f32>,
        q: crate::traits::RawDistanceQuery,
    ) -> anyhow::Result<crate::traits::RawDistancePage> {
        self.limits.lock().unwrap().push(q.limit);
        Ok((self.script)(q.limit))
    }
}

fn scripted_row(
    id: &str,
    raw_distance: f32,
    memory_type: &str,
) -> crate::traits::RawDistanceCandidate {
    let mut p = payload(id);
    p.memory_type = memory_type.to_string();
    crate::traits::RawDistanceCandidate {
        id: id.to_string(),
        raw_distance,
        payload: p,
        stored_norm: None,
    }
}

fn only_rules(c: &crate::traits::RawDistanceCandidate) -> bool {
    c.payload.memory_type == "rule"
}

/// A page whose farthest row lies past the stopping distance proves no
/// nearer row was left out: one read is enough, though fewer than `target`
/// rows qualify.
#[tokio::test]
async fn nearest_rows_stops_past_stop_distance() {
    let scripted = ScriptedPages::new(|_| crate::traits::RawDistancePage {
        rows: vec![
            scripted_row("near", 0.1, "rule"),
            scripted_row("far", 0.9, "rule"),
        ],
        exhausted: false,
    });
    let store: Arc<dyn VectorStore> = scripted.clone();
    let found = nearest_rows(
        &store,
        "probe",
        vec![vec![1.0, 0.0, 0.0, 0.0]],
        NearestRowsQuery {
            scope: crate::traits::DedupCandidateScope::Task,
            target: 10,
            eligible: only_rules,
            stop_distance: Some(0.5),
            exclude: &[],
            abort_on: None,
            retry: None,
        },
    )
    .await;
    assert_eq!(scripted.limits(), vec![NEAREST_CLAIMS_POOL]);
    assert!(found.proven_complete);
    assert_eq!(found.rows.len(), 2);
    assert_eq!(found.last_page.len(), 2);
    assert!(found.lookup_error.is_none());
}

/// A page of rows none of which qualify, all inside the stopping distance,
/// proves nothing: the next read is five times larger.
#[tokio::test]
async fn nearest_rows_grows_when_page_all_ineligible() {
    let scripted = ScriptedPages::new(|limit| crate::traits::RawDistancePage {
        rows: if limit == NEAREST_CLAIMS_POOL {
            vec![
                scripted_row("task-a", 0.1, "fact"),
                scripted_row("task-b", 0.2, "fact"),
            ]
        } else {
            vec![
                scripted_row("task-a", 0.1, "fact"),
                scripted_row("task-b", 0.2, "fact"),
                scripted_row("late", 0.3, "rule"),
                scripted_row("beyond", 0.9, "rule"),
            ]
        },
        exhausted: false,
    });
    let store: Arc<dyn VectorStore> = scripted.clone();
    let found = nearest_rows(
        &store,
        "probe",
        vec![vec![1.0, 0.0, 0.0, 0.0]],
        NearestRowsQuery {
            scope: crate::traits::DedupCandidateScope::Task,
            target: 10,
            eligible: only_rules,
            stop_distance: Some(0.5),
            exclude: &[],
            abort_on: None,
            retry: None,
        },
    )
    .await;
    assert_eq!(scripted.limits(), vec![NEAREST_CLAIMS_POOL, 100]);
    assert!(found.proven_complete);
    let ids: Vec<&str> = found.rows.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, vec!["late", "beyond"]);
    assert_eq!(found.last_page.len(), 4, "the unfiltered final page");
}

/// Without a stopping distance a store that says it is exhausted changes
/// nothing: the pool grows to its cap exactly as the rule and fact
/// lookups always did.
#[tokio::test]
async fn nearest_rows_ignores_exhaustion_without_stop_distance() {
    let scripted = ScriptedPages::new(|_| crate::traits::RawDistancePage {
        rows: vec![scripted_row("only", 0.1, "rule")],
        exhausted: true,
    });
    let store: Arc<dyn VectorStore> = scripted.clone();
    let found = nearest_rows(
        &store,
        "probe",
        vec![vec![1.0, 0.0, 0.0, 0.0]],
        NearestRowsQuery {
            scope: crate::traits::DedupCandidateScope::Domain,
            target: NEAREST_CLAIMS_LISTED,
            eligible: only_rules,
            stop_distance: None,
            exclude: &[],
            abort_on: None,
            retry: None,
        },
    )
    .await;
    assert_eq!(scripted.limits(), vec![20, 100, 500]);
    assert!(!found.proven_complete);
    assert_eq!(found.rows.len(), 1);
}

/// A store that overrides only `nearest_by_raw_distance` keeps its
/// candidates through the shared loop for the rule and fact scopes, and
/// still refuses the task scope.
#[tokio::test]
async fn nearest_rows_reads_a_store_that_overrides_only_the_plain_lookup() {
    let mock = crate::guard::testkit::MockStore::new();
    mock.upsert("probe", "kept", vec![1.0, 0.0, 0.0, 0.0], payload("kept"))
        .await
        .unwrap();
    let store: Arc<dyn VectorStore> = Arc::new(mock);
    let query = |scope| NearestRowsQuery {
        scope,
        target: NEAREST_CLAIMS_LISTED,
        eligible: only_rules,
        stop_distance: None,
        exclude: &[],
        abort_on: None,
        retry: None,
    };
    let found = nearest_rows(
        &store,
        "probe",
        vec![vec![1.0, 0.0, 0.0, 0.0]],
        query(crate::traits::DedupCandidateScope::Domain),
    )
    .await;
    let ids: Vec<&str> = found.rows.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, vec!["kept"]);
    assert!(found.lookup_error.is_none());
    let refused = nearest_rows(
        &store,
        "probe",
        vec![vec![1.0, 0.0, 0.0, 0.0]],
        query(crate::traits::DedupCandidateScope::Task),
    )
    .await;
    assert!(refused.rows.is_empty());
    assert!(
        refused
            .lookup_error
            .as_deref()
            .is_some_and(|e| e.contains("not supported")),
        "{:?}",
        refused.lookup_error
    );
}
