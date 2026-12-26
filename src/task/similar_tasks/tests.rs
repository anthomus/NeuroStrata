use super::*;
use crate::store::ladybug::StoreBusy;
use crate::store::LadybugStore;
use crate::traits::{Embedder, SearchResult};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Mutex;

const NS: &str = "SimNs";
const ME: &str = "reader";
const NEW: &str = "simns-new0";
const Q: [f32; 4] = [1.0, 0.0, 0.0, 0.0];

// ---- fixtures -------------------------------------------------------

/// A temp LadybugStore that records the built-in Nomic identity.
async fn nomic_identity_store() -> Arc<dyn VectorStore> {
    let dir = std::env::temp_dir().join(format!("ns-similar-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("global").await.expect("create the schema");
    store
        .mark_builtin_embedding_identity_for_test(NS)
        .await
        .expect("mark the built-in identity");
    Arc::new(store)
}

/// A vector of length `n` at cosine `c` to `Q`.
fn scaled(c: f64, n: f64) -> Vec<f32> {
    vec![
        (n * c) as f32,
        (n * (1.0 - c * c).max(0.0).sqrt()) as f32,
        0.0,
        0.0,
    ]
}

fn at(c: f64) -> Vec<f32> {
    scaled(c, 1.0)
}

fn far() -> Vec<f32> {
    vec![0.0, 0.0, 1.0, 0.0]
}

fn merge(base: &mut Value, extra: Value) {
    if let (Some(b), Value::Object(e)) = (base.as_object_mut(), extra) {
        for (k, v) in e {
            if v.is_null() {
                b.remove(&k);
            } else {
                b.insert(k, v);
            }
        }
    }
}

/// A task payload: an open task unless `task` overrides it (a null value
/// removes a key); `top` adds top-level metadata.
fn task_payload(title: &str, task: Value, top: Value) -> MemoryPayload {
    let mut t = json!({
        "status": "open",
        "priority": 2,
        "history": [],
        "created_at": "2026-12-01T10:00:00Z",
        "updated_at": "2026-12-01T10:00:00Z",
    });
    merge(&mut t, task);
    let mut metadata = json!({ "task": t });
    merge(&mut metadata, top);
    MemoryPayload {
        content: title.to_string(),
        user_id: "owner".to_string(),
        memory_type: "task".to_string(),
        agent_name: None,
        location: String::new(),
        location_lines: String::new(),
        metadata,
    }
}

fn title_of(id: &str) -> String {
    format!("title of {id}")
}

async fn put(
    store: &Arc<dyn VectorStore>,
    id: &str,
    title: &str,
    vector: Vec<f32>,
    task: Value,
    top: Value,
) {
    store
        .upsert(NS, id, vector, task_payload(title, task, top))
        .await
        .expect("seed the row");
}

async fn put_near(store: &Arc<dyn VectorStore>, id: &str, c: f64) {
    put(store, id, &title_of(id), at(c), json!({}), json!({})).await;
}

async fn put_with(store: &Arc<dyn VectorStore>, id: &str, c: f64, task: Value, top: Value) {
    put(store, id, &title_of(id), at(c), task, top).await;
}

/// The new task's own row: its vector is the query itself.
async fn put_new(store: &Arc<dyn VectorStore>, top: Value) {
    put(store, NEW, "the new task", Q.to_vec(), json!({}), top).await;
}

async fn fresh() -> Arc<dyn VectorStore> {
    let store = nomic_identity_store().await;
    put_new(&store, json!({})).await;
    store
}

async fn run(store: &Arc<dyn VectorStore>) -> SimilarTasks {
    find_similar_tasks(store, NS, NEW, &Q, ME).await
}

fn rows(found: &SimilarTasks) -> &Vec<Value> {
    match found {
        SimilarTasks::Listed { rows, .. } => rows,
        SimilarTasks::Failed(r) => panic!("detection failed: {r}"),
    }
}

fn names(found: &SimilarTasks) -> Vec<String> {
    rows(found)
        .iter()
        .map(|r| r["id"].as_str().expect("id").to_string())
        .collect()
}

fn dropped_and_incomplete(found: &SimilarTasks) -> (usize, bool) {
    match found {
        SimilarTasks::Listed {
            dropped,
            incomplete,
            ..
        } => (*dropped, *incomplete),
        SimilarTasks::Failed(r) => panic!("detection failed: {r}"),
    }
}

fn reason(found: &SimilarTasks) -> String {
    match found {
        SimilarTasks::Failed(r) => r.clone(),
        other => panic!("expected a failure, got {other:?}"),
    }
}

fn mutation_upsert(id: &str, vector: Vec<f32>, payload: MemoryPayload) -> Mutation {
    let id = id.to_string();
    Box::new(move |s: Arc<dyn VectorStore>| {
        Box::pin(async move {
            s.upsert(NS, &id, vector, payload).await.expect("mutate");
        })
    })
}

fn mutation_delete(id: &str) -> Mutation {
    let id = id.to_string();
    Box::new(move |s: Arc<dyn VectorStore>| {
        Box::pin(async move {
            s.delete(NS, &id).await.expect("delete");
        })
    })
}

/// Maps a title to a fixed vector (normalized, then scaled); any other
/// text gets a fixed unrelated direction.
struct TableEmbedder {
    table: HashMap<String, Vec<f32>>,
    scale: f32,
}

impl TableEmbedder {
    fn new(entries: &[(&str, Vec<f32>)], scale: f32) -> Arc<dyn Embedder> {
        Arc::new(Self {
            table: entries
                .iter()
                .map(|(t, v)| (t.to_string(), v.clone()))
                .collect(),
            scale,
        })
    }
}

#[async_trait::async_trait]
impl Embedder for TableEmbedder {
    async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        let raw = self
            .table
            .get(text)
            .cloned()
            .unwrap_or_else(|| vec![0.0, 0.0, 0.0, 1.0]);
        let norm = raw.iter().map(|x| x * x).sum::<f32>().sqrt();
        Ok(raw.iter().map(|x| x / norm * self.scale).collect())
    }
    fn dimensions(&self) -> usize {
        4
    }
}

/// `task_create` refuses a namespace with no rows: seed one rule.
async fn seed_namespace(store: &Arc<dyn VectorStore>) {
    let mut rule = task_payload("always use podman", json!({}), json!({}));
    rule.memory_type = "rule".to_string();
    rule.metadata = json!({});
    store
        .upsert(NS, "simns-rule", vec![0.0, 0.0, 0.0, 1.0], rule)
        .await
        .expect("seed the rule");
}

async fn create(store: &Arc<dyn VectorStore>, emb: &Arc<dyn Embedder>, title: &str) -> String {
    let reply = crate::task::handle_task_create(
        json!({ "namespace": NS, "title": title }),
        emb.clone(),
        store.clone(),
    )
    .await;
    let parsed: Value =
        serde_json::from_str(&reply).unwrap_or_else(|e| panic!("create failed: {reply} -- {e}"));
    parsed["id"].as_str().expect("id").to_string()
}

// ---- an instrumented store ------------------------------------------

type Mutation =
    Box<dyn FnOnce(Arc<dyn VectorStore>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

#[derive(Default)]
struct Hooks {
    /// Answer `task_check_reads` with the real store's batch (otherwise
    /// the wrapper has none and the check reads one by one), changed by
    /// the three `batch_*` sets below.
    batch: bool,
    /// Ids whose batched point read fails; as in the store, the batch
    /// ends at that entry.
    batch_get_fail: HashSet<String>,
    /// Ids whose batched point read meets a busy legacy-alias reload
    /// before dispatch; the batch ends at that entry.
    batch_alias_busy: HashSet<String>,
    /// Ids whose batched fresh read fails.
    batch_fresh_fail: HashSet<String>,
    identity: Option<Option<String>>,
    strip_norms: bool,
    lookup_error: Option<String>,
    /// Rows merged into every page, as if the store held them.
    injected: Vec<RawDistanceCandidate>,
    /// Run once when detection reads the embedding identity, its first
    /// read: after the create's write, before the ancestor walk.
    at_identity_read: Vec<Mutation>,
    after_first_page: Vec<Mutation>,
    after_fresh_read: HashMap<String, Vec<Mutation>>,
    fail_reads: HashSet<String>,
    fail_fresh: HashSet<String>,
    /// The error every fresh read answers with, as a store would.
    fresh_error: Option<String>,
    stall_resolved: HashSet<String>,
    stall_fresh: HashSet<String>,
    /// A qualified id answered by a bare row: (asked, physical).
    alias: Option<(String, String)>,
    /// Vectors the fresh read reports instead of the stored one.
    fresh_vector: HashMap<String, Vec<f32>>,
    /// Rows only the point reads see (`get`, `get_resolved`, the fresh
    /// read), for ids the store would canonicalize on write.
    virtual_rows: HashMap<String, (Vec<f32>, MemoryPayload)>,
    /// Busy turns to return before a read succeeds, keyed "kind:id" (or
    /// "lookup"): (busy answers left, whether they say dispatched).
    busy: HashMap<String, (u32, bool)>,
    /// Every busy answer given, per key, to count tries.
    busy_given: HashMap<String, u32>,
}

/// Wraps a real store: counts lookups and point reads, and can inject
/// rows, failures, stalls and changes between the lookup and the checks.
struct HookStore {
    inner: Arc<dyn VectorStore>,
    hooks: Mutex<Hooks>,
    lookups: AtomicUsize,
    page_rows: AtomicUsize,
    pages_seen: AtomicUsize,
    batches: AtomicUsize,
    reads: Mutex<Vec<(&'static str, String)>>,
}

impl HookStore {
    fn wrap(inner: Arc<dyn VectorStore>) -> Arc<HookStore> {
        Arc::new(HookStore {
            inner,
            hooks: Mutex::new(Hooks::default()),
            lookups: AtomicUsize::new(0),
            page_rows: AtomicUsize::new(0),
            pages_seen: AtomicUsize::new(0),
            batches: AtomicUsize::new(0),
            reads: Mutex::new(Vec::new()),
        })
    }

    fn set(&self, f: impl FnOnce(&mut Hooks)) {
        f(&mut self.hooks.lock().unwrap());
    }

    fn reset_counts(&self) {
        self.lookups.store(0, AtomicOrdering::SeqCst);
        self.page_rows.store(0, AtomicOrdering::SeqCst);
        self.pages_seen.store(0, AtomicOrdering::SeqCst);
        self.batches.store(0, AtomicOrdering::SeqCst);
        self.reads.lock().unwrap().clear();
    }

    fn reads(&self) -> Vec<(&'static str, String)> {
        self.reads.lock().unwrap().clone()
    }

    /// The busy answer a key is set to give, if any is left. A busy
    /// attempt is not a logical read, so it is not recorded in `reads`.
    fn busy_for(&self, key: &str) -> anyhow::Result<()> {
        let mut h = self.hooks.lock().unwrap();
        let dispatched = match h.busy.get_mut(key) {
            Some((left, dispatched)) if *left > 0 => {
                *left -= 1;
                *dispatched
            }
            _ => return Ok(()),
        };
        *h.busy_given.entry(key.to_string()).or_default() += 1;
        Err(StoreBusy::for_tests("reading the database", dispatched))
    }

    fn busy_count(&self, key: &str) -> u32 {
        self.hooks
            .lock()
            .unwrap()
            .busy_given
            .get(key)
            .copied()
            .unwrap_or(0)
    }

    fn note_read(&self, kind: &'static str, id: &str) -> anyhow::Result<()> {
        self.busy_for(&format!("{kind}:{id}"))?;
        self.reads.lock().unwrap().push((kind, id.to_string()));
        if self.hooks.lock().unwrap().fail_reads.contains(id) {
            anyhow::bail!("injected read failure for {id}");
        }
        Ok(())
    }

    /// A point read as the store answers it: a virtual row, else the exact
    /// id, else the injected alias's bare row (exact first, as the store
    /// resolves a legacy alias).
    async fn resolve(
        &self,
        namespace: &str,
        id: &str,
    ) -> anyhow::Result<Option<(String, Vec<f32>, MemoryPayload)>> {
        let (virtual_row, alias) = {
            let h = self.hooks.lock().unwrap();
            (h.virtual_rows.get(id).cloned(), h.alias.clone())
        };
        if let Some((vector, payload)) = virtual_row {
            return Ok(Some((id.to_string(), vector, payload)));
        }
        if let Some(row) = self.inner.get_resolved(namespace, id).await? {
            return Ok(Some(row));
        }
        match alias {
            Some((asked, physical)) if asked == id => Ok(self
                .inner
                .get(namespace, &physical)
                .await?
                .map(|(v, p)| (physical, v, p))),
            _ => Ok(None),
        }
    }

    async fn apply(&self, mutations: Vec<Mutation>) {
        for m in mutations {
            m(self.inner.clone()).await;
        }
    }
}

impl crate::traits::AsAny for HookStore {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[async_trait::async_trait]
impl VectorStore for HookStore {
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
        self.note_read("get", id)?;
        Ok(self
            .resolve(namespace, id)
            .await?
            .map(|(_, vector, payload)| (vector, payload)))
    }
    async fn get_resolved(
        &self,
        namespace: &str,
        id: &str,
    ) -> anyhow::Result<Option<(String, Vec<f32>, MemoryPayload)>> {
        self.note_read("get_resolved", id)?;
        let stall = self.hooks.lock().unwrap().stall_resolved.contains(id);
        if stall {
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        self.resolve(namespace, id).await
    }
    async fn nearest_page_by_raw_distance(
        &self,
        namespace: &str,
        vector: Vec<f32>,
        query: crate::traits::RawDistanceQuery,
    ) -> anyhow::Result<crate::traits::RawDistancePage> {
        self.busy_for("lookup")?;
        self.lookups.fetch_add(1, AtomicOrdering::SeqCst);
        let (error, injected, strip) = {
            let h = self.hooks.lock().unwrap();
            (h.lookup_error.clone(), h.injected.clone(), h.strip_norms)
        };
        if let Some(e) = error {
            anyhow::bail!(e);
        }
        let limit = query.limit;
        let mut page = self
            .inner
            .nearest_page_by_raw_distance(namespace, vector, query)
            .await?;
        if !injected.is_empty() {
            page.rows.extend(injected);
            page.rows.sort_by(|a, b| {
                a.raw_distance
                    .partial_cmp(&b.raw_distance)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.id.cmp(&b.id))
            });
            if page.rows.len() > limit {
                page.rows.truncate(limit);
                page.exhausted = false;
            }
        }
        if strip {
            for row in &mut page.rows {
                row.stored_norm = None;
            }
        }
        self.page_rows
            .fetch_add(page.rows.len(), AtomicOrdering::SeqCst);
        if self.pages_seen.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
            let mutations = std::mem::take(&mut self.hooks.lock().unwrap().after_first_page);
            self.apply(mutations).await;
        }
        Ok(page)
    }
    async fn task_row_still_eligible(
        &self,
        namespace: &str,
        id: &str,
    ) -> anyhow::Result<Option<(Vec<f32>, MemoryPayload)>> {
        self.note_read("fresh", id)?;
        let (fail, stall) = {
            let h = self.hooks.lock().unwrap();
            (h.fail_fresh.contains(id), h.stall_fresh.contains(id))
        };
        if fail {
            anyhow::bail!("injected fresh-read failure for {id}");
        }
        if let Some(e) = self.hooks.lock().unwrap().fresh_error.clone() {
            anyhow::bail!(e);
        }
        if stall {
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        let virtual_row = self.hooks.lock().unwrap().virtual_rows.get(id).cloned();
        let mut row = match virtual_row {
            Some(row) => Ok(Some(row)),
            None => self.inner.task_row_still_eligible(namespace, id).await,
        };
        let forced = self.hooks.lock().unwrap().fresh_vector.get(id).cloned();
        if let (Some(vector), Ok(Some((stored, _)))) = (forced, row.as_mut()) {
            *stored = vector;
        }
        let mutations = self
            .hooks
            .lock()
            .unwrap()
            .after_fresh_read
            .remove(id)
            .unwrap_or_default();
        self.apply(mutations).await;
        row
    }
    async fn task_check_reads(
        &self,
        namespace: &str,
        requests: &[TaskCheckRequest],
    ) -> anyhow::Result<Option<Vec<TaskCheckRead>>> {
        let (on, get_fail, alias_busy, fresh_fail) = {
            let h = self.hooks.lock().unwrap();
            (
                h.batch,
                h.batch_get_fail.clone(),
                h.batch_alias_busy.clone(),
                h.batch_fresh_fail.clone(),
            )
        };
        if !on {
            return Ok(None);
        }
        self.busy_for("batch")?;
        self.batches.fetch_add(1, AtomicOrdering::SeqCst);
        let Some(reads) = self.inner.task_check_reads(namespace, requests).await? else {
            return Ok(None);
        };
        let mut out = Vec::new();
        for (request, mut read) in requests.iter().zip(reads) {
            let id = request.id.clone();
            self.reads.lock().unwrap().push(("batch", id.clone()));
            if get_fail.contains(&id) {
                out.push(TaskCheckRead {
                    answered: Err(anyhow::anyhow!("injected batched read failure for {id}")),
                    fresh: None,
                });
                break;
            }
            if alias_busy.contains(&id) {
                let busy = StoreBusy::for_tests("reading the database", false)
                    .context("legacy alias lookup failed during read");
                out.push(TaskCheckRead {
                    answered: Err(busy),
                    fresh: None,
                });
                break;
            }
            if fresh_fail.contains(&id) {
                read.fresh = Some(Err(anyhow::anyhow!(
                    "injected batched fresh failure for {id}"
                )));
            }
            out.push(read);
        }
        Ok(Some(out))
    }
    async fn embedding_identity(&self) -> anyhow::Result<Option<String>> {
        self.busy_for("identity")?;
        let mutations = std::mem::take(&mut self.hooks.lock().unwrap().at_identity_read);
        self.apply(mutations).await;
        let forced = self.hooks.lock().unwrap().identity.clone();
        match forced {
            Some(identity) => Ok(identity),
            None => self.inner.embedding_identity().await,
        }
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

fn injected_row(id: &str, distance: f32, payload: MemoryPayload) -> RawDistanceCandidate {
    RawDistanceCandidate {
        id: id.to_string(),
        raw_distance: distance,
        payload,
        stored_norm: Some(1.0),
    }
}

fn as_dyn(h: &Arc<HookStore>) -> Arc<dyn VectorStore> {
    h.clone()
}

mod ranking;
mod reply_size_and_failures;
mod wiring_and_live;
