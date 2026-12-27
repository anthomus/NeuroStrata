use super::*;

// ---- reply fields -------------------------------------------------------

#[test]
fn reply_has_exactly_one_field() {
    let mut reply = json!({"id": "x"});
    insert_into_reply(
        &mut reply,
        SimilarTasks::Listed {
            rows: vec![],
            dropped: 0,
            incomplete: false,
        },
    );
    assert_eq!(reply["similar_tasks"], json!([]));
    assert!(reply.get("similar_tasks_note").is_none());
    assert!(reply.get("similar_tasks_error").is_none());

    insert_into_reply(&mut reply, SimilarTasks::Failed("boom".to_string()));
    assert!(reply.get("similar_tasks").is_none());
    assert_eq!(reply["similar_tasks_error"], json!("boom"));

    insert_into_reply(
        &mut reply,
        SimilarTasks::Listed {
            rows: vec![json!({"id": "y"})],
            dropped: 2,
            incomplete: true,
        },
    );
    assert!(reply.get("similar_tasks_error").is_none());
    assert_eq!(reply["similar_tasks_note"], json!(NOTE));
    assert_eq!(reply["similar_tasks_dropped"], json!(2));
    assert_eq!(reply["similar_tasks_incomplete"], json!(true));
}

#[test]
fn stop_distance_matches_the_norm_edge() {
    let d = f64::from(stop_distance());
    assert!((d * d - (1.0 + 1.001f64.powi(2) - 1.5 * 1.001)).abs() < 1e-6);
    // A unit row at exactly the cutoff lies inside it.
    assert!(0.5f64.sqrt() < d);
}

// ---- task_create wiring -------------------------------------------------

const REPLY_KEYS: [&str; 5] = [
    "similar_tasks",
    "similar_tasks_note",
    "similar_tasks_dropped",
    "similar_tasks_incomplete",
    "similar_tasks_error",
];

/// `neurostrata_task_create` through the MCP dispatch, as agents call it.
async fn mcp_create_text(
    store: &Arc<dyn VectorStore>,
    emb: &Arc<dyn Embedder>,
    title: &str,
    include_context: bool,
) -> String {
    let request: crate::server::JsonRpcRequest = serde_json::from_value(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "neurostrata_task_create",
            "arguments": {
                "namespace": NS,
                "title": title,
                "include_context": include_context,
            },
        },
    }))
    .expect("request");
    let response = crate::server::process_mcp_request(
        request,
        emb.clone(),
        store.clone(),
        Arc::new(crate::ingest_jobs::IngestJobs::new()),
        None,
        Arc::new(crate::events::ThalamicBus::new(64)),
    )
    .await;
    response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no reply text: {response}"))
        .to_string()
}

async fn mcp_create(
    store: &Arc<dyn VectorStore>,
    emb: &Arc<dyn Embedder>,
    title: &str,
    include_context: bool,
) -> Value {
    let text = mcp_create_text(store, emb, title, include_context).await;
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON: {text} -- {e}"))
}

fn wiring_embedder() -> Arc<dyn Embedder> {
    TableEmbedder::new(
        &[
            ("Fix the login timeout", at(1.0)),
            ("Fix login timeout bug", at(0.95)),
            ("Write the release notes", vec![0.0, 1.0, 0.0, 0.0]),
        ],
        1.0,
    )
}

async fn seeded() -> Arc<dyn VectorStore> {
    let store = nomic_identity_store().await;
    seed_namespace(&store).await;
    store
}

/// A store with no recorded embedding identity: what an existing install
/// with the stand-in embedder looks like. (A temp store reports the
/// built-in identity, so the identity is forced.)
async fn no_identity_store() -> Arc<dyn VectorStore> {
    let hook = HookStore::wrap(seeded().await);
    hook.set(|h| h.identity = Some(None));
    as_dyn(&hook)
}

fn reply_keys(reply: &Value) -> Vec<String> {
    let mut keys: Vec<String> = reply.as_object().expect("object").keys().cloned().collect();
    keys.sort();
    keys
}

fn assert_one_of_list_or_error(reply: &Value) {
    let list = reply.get("similar_tasks").is_some();
    let error = reply.get("similar_tasks_error").is_some();
    assert!(list ^ error, "exactly one of list or error: {reply}");
}

/// Not unit length and not the built-in model's identity.
struct NonUnitEmbedder;

#[async_trait::async_trait]
impl Embedder for NonUnitEmbedder {
    async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        let mut v = vec![0.0f32; 4];
        for (i, b) in text.bytes().enumerate() {
            v[i % 4] += f32::from(b);
        }
        Ok(v)
    }
    fn dimensions(&self) -> usize {
        4
    }
}

struct RecordingEmbedder {
    inner: Arc<dyn Embedder>,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl Embedder for RecordingEmbedder {
    async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        self.calls.fetch_add(1, AtomicOrdering::SeqCst);
        self.inner.embed(text).await
    }
    fn dimensions(&self) -> usize {
        4
    }
}

struct DownEmbedder;

#[async_trait::async_trait]
impl Embedder for DownEmbedder {
    async fn embed(&self, _text: &str) -> anyhow::Result<Vec<f32>> {
        anyhow::bail!("the embedder is down")
    }
    fn dimensions(&self) -> usize {
        4
    }
}

#[tokio::test]
async fn create_reply_names_similar_open_task() {
    for include_context in [true, false] {
        let store = seeded().await;
        let emb = wiring_embedder();
        let first = mcp_create(&store, &emb, "Fix the login timeout", include_context).await;
        let second = mcp_create(&store, &emb, "Fix login timeout bug", include_context).await;
        assert_eq!(
            second["similar_tasks"][0]["id"], first["id"],
            "SIMILAR_OPEN_TASKS_WITNESS include_context={include_context}: {second}"
        );
        assert_eq!(second["similar_tasks"][0]["similarity"], json!(0.95));
        assert_eq!(second["similar_tasks_note"], json!(NOTE));
        assert!(second.get("similar_tasks_error").is_none(), "{second}");
    }
}

#[tokio::test]
async fn create_reply_empty_for_unrelated() {
    for include_context in [true, false] {
        let store = seeded().await;
        let emb = wiring_embedder();
        mcp_create(&store, &emb, "Fix the login timeout", include_context).await;
        let second = mcp_create(&store, &emb, "Write the release notes", include_context).await;
        assert_eq!(second["similar_tasks"], json!([]), "{second}");
        assert!(second.get("similar_tasks_note").is_none(), "{second}");
        assert!(second.get("similar_tasks_error").is_none(), "{second}");
    }
}

#[tokio::test]
async fn existing_stub_embedder_creates_unchanged() {
    for include_context in [true, false] {
        let store = no_identity_store().await;
        let emb: Arc<dyn Embedder> = Arc::new(NonUnitEmbedder);
        let reply = mcp_create(&store, &emb, "Same work", include_context).await;
        assert_eq!(reply["similar_tasks_error"], json!(OTHER_MODEL), "{reply}");
        assert!(reply.get("similar_tasks").is_none(), "{reply}");
        let mut expected: Vec<&str> = vec![
            "id",
            "namespace",
            "task",
            "redactions",
            "similar_tasks_error",
        ];
        if include_context {
            expected.extend(["auto_retrieved_context", "subagent_prompt_injection"]);
        }
        expected.sort_unstable();
        assert_eq!(reply_keys(&reply), expected, "{reply}");
        let id = reply["id"].as_str().expect("id");
        assert!(store.get(NS, id).await.unwrap().is_some(), "task stored");
    }
}

#[tokio::test]
async fn first_create_gets_empty_list() {
    for include_context in [true, false] {
        let store = seeded().await;
        let reply = mcp_create(
            &store,
            &wiring_embedder(),
            "Fix the login timeout",
            include_context,
        )
        .await;
        assert_eq!(reply["similar_tasks"], json!([]), "{reply}");
        assert!(reply.get("similar_tasks_error").is_none(), "{reply}");
    }
}

#[tokio::test]
async fn exactly_one_of_list_or_error() {
    for include_context in [true, false] {
        let store = seeded().await;
        let emb = wiring_embedder();
        for title in ["Fix the login timeout", "Fix login timeout bug"] {
            assert_one_of_list_or_error(&mcp_create(&store, &emb, title, include_context).await);
        }
        let stub = no_identity_store().await;
        let reply = mcp_create(
            &stub,
            &(Arc::new(NonUnitEmbedder) as Arc<dyn Embedder>),
            "x",
            include_context,
        )
        .await;
        assert_one_of_list_or_error(&reply);
        let hook = HookStore::wrap(seeded().await);
        hook.set(|h| h.lookup_error = Some(TASK_LOOKUP_UNSUPPORTED.to_string()));
        let reply = mcp_create(
            &as_dyn(&hook),
            &emb,
            "Fix the login timeout",
            include_context,
        )
        .await;
        assert_one_of_list_or_error(&reply);
    }
}

#[tokio::test]
async fn unsupported_store_gives_error_task_created() {
    for include_context in [true, false] {
        let hook = HookStore::wrap(seeded().await);
        hook.set(|h| h.lookup_error = Some(TASK_LOOKUP_UNSUPPORTED.to_string()));
        let store = as_dyn(&hook);
        let reply = mcp_create(
            &store,
            &wiring_embedder(),
            "Fix the login timeout",
            include_context,
        )
        .await;
        assert_eq!(
            reply["similar_tasks_error"],
            json!(LOOKUP_UNSUPPORTED),
            "{reply}"
        );
        assert!(reply.get("similar_tasks").is_none(), "{reply}");
        let id = reply["id"].as_str().expect("id");
        assert!(store.get(NS, id).await.unwrap().is_some(), "task stored");
    }
}

#[tokio::test]
async fn stalled_lookup_still_answers_with_error() {
    for include_context in [true, false] {
        let inner = seeded().await;
        let emb = wiring_embedder();
        let first = mcp_create(&inner, &emb, "Fix the login timeout", include_context).await;
        let first_id = first["id"].as_str().expect("id").to_string();
        let hook = HookStore::wrap(inner);
        hook.set(|h| h.stall_fresh = HashSet::from([first_id]));
        let store = as_dyn(&hook);
        let started = std::time::Instant::now();
        let reply = mcp_create(&store, &emb, "Fix login timeout bug", include_context).await;
        assert_eq!(reply["similar_tasks_error"], json!(TIMED_OUT), "{reply}");
        assert!(started.elapsed() < Duration::from_millis(2900) + Duration::from_secs(2));
        let id = reply["id"].as_str().expect("id");
        assert!(store.get(NS, id).await.unwrap().is_some(), "task stored");
    }
}

#[tokio::test]
async fn one_embedding_call_per_create() {
    for include_context in [true, false] {
        let store = seeded().await;
        let recording = Arc::new(RecordingEmbedder {
            inner: wiring_embedder(),
            calls: AtomicUsize::new(0),
        });
        let emb: Arc<dyn Embedder> = recording.clone();
        mcp_create(&store, &emb, "Fix the login timeout", include_context).await;
        assert_eq!(
            recording.calls.load(AtomicOrdering::SeqCst),
            1,
            "include_context={include_context}"
        );
    }
}

#[tokio::test]
async fn embedding_failure_still_fails_create() {
    for include_context in [true, false] {
        let store = seeded().await;
        let emb: Arc<dyn Embedder> = Arc::new(DownEmbedder);
        let text = mcp_create_text(&store, &emb, "Fix the login timeout", include_context).await;
        assert!(text.contains("Failed to embed"), "{text}");
        for key in REPLY_KEYS {
            assert!(!text.contains(key), "{text}");
        }
        let tasks = store.list(NS, None, Some("task")).await.unwrap();
        assert!(tasks.is_empty(), "no task row after a failed create");
    }
}

#[tokio::test]
async fn stored_prompt_copy_has_no_similar_tasks() {
    let store = seeded().await;
    let emb = wiring_embedder();
    mcp_create(&store, &emb, "Fix the login timeout", true).await;
    let second = mcp_create(&store, &emb, "Fix login timeout bug", true).await;
    assert!(second.get("similar_tasks").is_some(), "{second}");
    let id = second["id"].as_str().expect("id");
    let (_, payload) = store.get(NS, id).await.unwrap().expect("stored row");
    let stored = serde_json::to_string(&payload).unwrap();
    assert!(stored.contains("subagent_prompt_injection"), "{stored}");
    assert!(!stored.contains("similar_tasks"), "{stored}");
}

#[tokio::test]
async fn existing_reply_fields_unchanged() {
    for include_context in [true, false] {
        let store = seeded().await;
        let emb = wiring_embedder();
        let mut reply = mcp_create(&store, &emb, "Fix the login timeout", include_context).await;
        let obj = reply.as_object_mut().expect("object");
        for key in REPLY_KEYS {
            obj.remove(key);
        }
        let mut expected = vec!["id", "namespace", "task", "redactions"];
        if include_context {
            expected.extend(["auto_retrieved_context", "subagent_prompt_injection"]);
        }
        expected.sort_unstable();
        assert_eq!(reply_keys(&reply), expected, "{reply}");
        assert_eq!(reply["namespace"], json!(NS));
        assert_eq!(reply["task"]["id"], reply["id"]);
        assert_eq!(reply["task"]["title"], json!("Fix the login timeout"));
        assert_eq!(reply["task"]["status"], json!("open"));
        assert_eq!(reply["redactions"], crate::task::redactions_json(&[]));
    }
}

/// Rewrites `id`'s row as the prompt-copy write does: same vector, the
/// block added to the task object.
fn prompt_copy_write(id: &str) -> Mutation {
    let id = id.to_string();
    Box::new(move |s: Arc<dyn VectorStore>| {
        Box::pin(async move {
            let (vector, mut payload) = s.get(NS, &id).await.unwrap().expect("row");
            payload.metadata["task"]["subagent_prompt_injection"] = json!("block");
            s.upsert(NS, &id, vector, payload).await.expect("write");
        })
    })
}

#[tokio::test]
async fn concurrent_identical_creates_see_each_other() {
    // The earlier create's prompt-copy write lands between the later
    // one's scoring and its check; both orders.
    for (earlier, later) in [
        ("Fix the login timeout", "Fix login timeout bug"),
        ("Fix login timeout bug", "Fix the login timeout"),
    ] {
        let inner = seeded().await;
        let emb = wiring_embedder();
        let first = mcp_create(&inner, &emb, earlier, true).await;
        let first_id = first["id"].as_str().expect("id").to_string();
        let hook = HookStore::wrap(inner);
        hook.set(|h| h.after_first_page = vec![prompt_copy_write(&first_id)]);
        let second = mcp_create(&as_dyn(&hook), &emb, later, true).await;
        assert_eq!(
            second["similar_tasks"][0]["id"],
            json!(first_id),
            "{second}"
        );
    }

    // Two creates in flight at once: whichever stored second names the other.
    for include_context in [true, false] {
        let store = seeded().await;
        let emb = wiring_embedder();
        let (a, b) = tokio::join!(
            mcp_create(&store, &emb, "Fix the login timeout", include_context),
            mcp_create(&store, &emb, "Fix the login timeout", include_context),
        );
        let names = |r: &Value| -> Vec<String> {
            r["similar_tasks"]
                .as_array()
                .unwrap_or_else(|| panic!("{r}"))
                .iter()
                .map(|t| t["id"].as_str().expect("id").to_string())
                .collect()
        };
        let (id_a, id_b) = (a["id"].as_str().unwrap(), b["id"].as_str().unwrap());
        assert_ne!(id_a, id_b);
        assert!(!names(&a).contains(&id_a.to_string()), "{a}");
        assert!(!names(&b).contains(&id_b.to_string()), "{b}");
        assert!(
            names(&a).contains(&id_b.to_string()) || names(&b).contains(&id_a.to_string()),
            "neither saw the other: {a} {b}"
        );
    }
}

#[tokio::test]
async fn deleted_new_row_still_answers() {
    for include_context in [true, false] {
        let inner = seeded().await;
        let emb = wiring_embedder();
        let first = mcp_create(&inner, &emb, "Fix the login timeout", include_context).await;
        let hook = HookStore::wrap(inner);
        // Gone before the ancestor walk starts, so the walk's first read of
        // the new id finds nothing.
        let delete_new: Mutation = Box::new(|s: Arc<dyn VectorStore>| {
            Box::pin(async move {
                for row in s.list(NS, None, Some("task")).await.unwrap() {
                    if row.payload.content == "Fix login timeout bug" {
                        s.delete(NS, &row.id).await.expect("delete");
                    }
                }
            })
        });
        hook.set(|h| h.at_identity_read = vec![delete_new]);
        let reply = mcp_create(
            &as_dyn(&hook),
            &emb,
            "Fix login timeout bug",
            include_context,
        )
        .await;
        assert!(reply["id"].is_string(), "{reply}");
        let new_id = reply["id"].as_str().unwrap().to_string();
        assert!(
            hook.reads().contains(&("get_resolved", new_id.clone())),
            "the walk read the new id: {:?}",
            hook.reads()
        );
        assert!(
            hook.inner.get(NS, &new_id).await.unwrap().is_none(),
            "the new row is gone"
        );
        assert!(reply.get("similar_tasks_error").is_none(), "{reply}");
        assert_eq!(
            reply["similar_tasks"][0]["id"], first["id"],
            "include_context={include_context}: {reply}"
        );
    }
}

/// The same case without the MCP layer: detection for an id that has no
/// row still names the matching task.
#[tokio::test]
async fn absent_new_row_still_lists() {
    let store = nomic_identity_store().await;
    put_near(&store, "simns-x", 0.9).await;
    assert_eq!(names(&run(&store).await), vec!["simns-x"]);
}

// ---- live measurement (ignored; needs the real model and measurement files) ----
//
// Run on the build box with the paths in the environment:
//   SIMILAR_TASKS_MANIFEST  the reference manifest (cosines per probe pair)
//   SIMILAR_TASKS_EXPORT    the frozen task export the manifest was made from
//   SIMILAR_TASKS_STORE     a COPY of a store directory holding `ladybug.db` (timing only)
// None of the files ships with the repository.

const LIVE_NS: &str = "NeuroStrata";
/// The groups of tasks the manifest's pairs link to each other (a pair's two
/// short ids are in one group), so no task id is written into the code.
fn live_groups(manifest: &Value) -> Vec<Vec<String>> {
    let mut groups: Vec<Vec<String>> = Vec::new();
    for pair in manifest["pairs"].as_array().expect("pairs") {
        let short = |key: &str| {
            pair[key]
                .as_str()
                .expect("pair id")
                .split_once('-')
                .expect("prefix")
                .1
                .to_string()
        };
        let (new, old) = (short("new"), short("old"));
        let at = |id: &String, g: &[Vec<String>]| g.iter().position(|m| m.contains(id));
        match (at(&new, &groups), at(&old, &groups)) {
            (Some(a), Some(b)) if a != b => {
                let moved = groups.remove(a.max(b));
                groups[a.min(b)].extend(moved);
            }
            (Some(_), Some(_)) => {}
            (Some(g), None) => groups[g].push(old),
            (None, Some(g)) => groups[g].push(new),
            (None, None) => groups.push(vec![new, old]),
        }
    }
    groups
}

/// The detection switch is process-wide, so the tests that flip it run one
/// at a time. Holding the guard keeps the lock; dropping it, also on a
/// panic, turns detection back on.
static DETECTION_SWITCH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct DetectionSwitch(#[allow(dead_code)] tokio::sync::MutexGuard<'static, ()>);

impl DetectionSwitch {
    async fn take() -> Self {
        Self(DETECTION_SWITCH.lock().await)
    }
}

impl Drop for DetectionSwitch {
    fn drop(&mut self) {
        DETECTION_OFF.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

fn live_env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name} to run this test"))
}

fn live_json(path: &str) -> Value {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"))
}

fn sha256_file(path: &std::path::Path) -> String {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
    hex::encode(Sha256::digest(&bytes))
}

/// The export and ONNX hashes must match what the manifest recorded.
fn check_live_inputs(manifest: &Value) {
    let want = manifest["export_sha256"].as_str().expect("export_sha256");
    let got = sha256_file(std::path::Path::new(&live_env("SIMILAR_TASKS_EXPORT")));
    assert_eq!(
        got, want,
        "the export is not the one the manifest was made from"
    );
    let mut seen = 0;
    for (path, sha) in manifest["onnx_files"].as_object().expect("onnx_files") {
        let p = std::path::Path::new(path);
        if p.is_file() {
            assert_eq!(sha256_file(p), sha.as_str().expect("sha"), "{path}");
            seen += 1;
        }
    }
    assert!(seen > 0, "no model file named in the manifest exists here");
    println!("inputs: export sha256 and {seen} model file(s) match the manifest");
}

fn real_embedder() -> Arc<dyn Embedder> {
    Arc::new(crate::embed::FastEmbedder::new().expect("the real embedding model"))
}

async fn live_store(dims: usize) -> Arc<dyn VectorStore> {
    let dir = std::env::temp_dir().join(format!("ns-similar-tasks-live-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, dims).expect("open temp database");
    store.init("global").await.expect("create the schema");
    store
        .mark_builtin_embedding_identity_for_test(LIVE_NS)
        .await
        .expect("mark the built-in identity");
    Arc::new(store)
}

fn live_row(short: &str, title: &str, created_at: &str) -> (String, MemoryPayload) {
    let mut p = task_payload(
        title,
        json!({ "created_at": created_at, "updated_at": created_at }),
        json!({}),
    );
    p.user_id = "unknown".to_string();
    (format!("neurostrata-{short}"), p)
}

/// `(short id, created_at, title)` for every exported task, oldest first.
fn live_tasks(export: &Value) -> Vec<(String, String, String)> {
    let mut rows: Vec<(String, String, String)> = export
        .as_array()
        .expect("export array")
        .iter()
        .map(|r| {
            (
                r["id"]
                    .as_str()
                    .expect("id")
                    .split_once('-')
                    .expect("prefix")
                    .1
                    .to_string(),
                r["created_at"].as_str().unwrap_or("").to_string(),
                r["title"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    rows.sort_by(|a, b| a.1.cmp(&b.1));
    rows
}

async fn live_call(
    store: &Arc<dyn VectorStore>,
    emb: &Arc<dyn Embedder>,
    tool: &str,
    arguments: Value,
) -> String {
    let request: crate::server::JsonRpcRequest = serde_json::from_value(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    }))
    .expect("request");
    let response = crate::server::process_mcp_request(
        request,
        emb.clone(),
        store.clone(),
        Arc::new(crate::ingest_jobs::IngestJobs::new()),
        None,
        Arc::new(crate::events::ThalamicBus::new(64)),
    )
    .await;
    response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no reply text: {response}"))
        .to_string()
}

/// Step 1: the shipped scoring reproduces the reference cosines.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the real model and SIMILAR_TASKS_MANIFEST / SIMILAR_TASKS_EXPORT"]
async fn live_parity_with_manifest() {
    let manifest = live_json(&live_env("SIMILAR_TASKS_MANIFEST"));
    check_live_inputs(&manifest);
    let export = live_json(&live_env("SIMILAR_TASKS_EXPORT"));
    let by_id: HashMap<String, (String, String)> = live_tasks(&export)
        .into_iter()
        .map(|(id, created, title)| (id, (created, title)))
        .collect();
    let emb = real_embedder();
    let mut worst = 0.0f32;
    let mut off = Vec::new();
    for pair in manifest["pairs"].as_array().expect("pairs") {
        let new_short = pair["new"].as_str().unwrap().split_once('-').unwrap().1;
        let old_short = pair["old"].as_str().unwrap().split_once('-').unwrap().1;
        let want = pair["cosine"].as_f64().unwrap() as f32;
        let (new_created, new_title) = &by_id[new_short];
        let (old_created, old_title) = &by_id[old_short];
        assert_eq!(new_title, pair["new_title"].as_str().unwrap());
        assert_eq!(old_title, pair["old_title"].as_str().unwrap());
        let store = live_store(emb.dimensions()).await;
        let (old_id, old_payload) = live_row(old_short, old_title, old_created);
        let old_vec = emb.embed(old_title).await.expect("embed");
        store
            .upsert(LIVE_NS, &old_id, old_vec, old_payload)
            .await
            .expect("seed old");
        let (new_id, new_payload) = live_row(new_short, new_title, new_created);
        let new_vec = emb.embed(new_title).await.expect("embed");
        store
            .upsert(LIVE_NS, &new_id, new_vec.clone(), new_payload)
            .await
            .expect("seed new");
        let seen: Arc<Mutex<Option<f32>>> = Arc::default();
        let sink = seen.clone();
        let watch = old_id.clone();
        set_raw_score_observer(Box::new(move |id, score| {
            if id == watch {
                *sink.lock().unwrap() = Some(score);
            }
        }));
        let found = find_similar_tasks(&store, LIVE_NS, &new_id, &new_vec, "unknown").await;
        clear_raw_score_observer();
        let got = (*seen.lock().unwrap()).unwrap_or(f32::NAN);
        let diff = (got - want).abs();
        println!(
            "PARITY {new_id} vs {old_id}: manifest {want:.6} shipped {got:.6} diff {diff:.2e} listed {:?}",
            match &found {
                SimilarTasks::Listed { rows, .. } => rows.len().to_string(),
                SimilarTasks::Failed(r) => format!("failed: {r}"),
            }
        );
        if !(diff < 0.01) {
            off.push(new_id.clone());
        }
        if diff.is_finite() {
            worst = worst.max(diff);
        }
    }
    println!("PARITY worst diff {worst:.2e}; pairs off by 0.01 or more: {off:?}");
    assert!(off.is_empty(), "parity failed for {off:?}");
}

/// Step 2 body: for each probe, a store of every earlier task, then
/// `task_create` with the probe's title.
async fn live_recall(titles: &HashMap<String, String>, label: &str) {
    let manifest = live_json(&live_env("SIMILAR_TASKS_MANIFEST"));
    check_live_inputs(&manifest);
    let export = live_json(&live_env("SIMILAR_TASKS_EXPORT"));
    let tasks = live_tasks(&export);
    let emb = real_embedder();
    let title_of_short = |short: &str, frozen: &str| -> String {
        titles
            .get(short)
            .cloned()
            .unwrap_or_else(|| frozen.to_string())
    };
    let all: Vec<String> = tasks.iter().map(|(s, _, t)| title_of_short(s, t)).collect();
    let mut cache: HashMap<String, Vec<f32>> = HashMap::new();
    let unique: Vec<String> = {
        let mut seen = HashSet::new();
        all.iter()
            .filter(|t| seen.insert((*t).clone()))
            .cloned()
            .collect()
    };
    for chunk in unique.chunks(32) {
        let vecs = emb.embed_batch(chunk).await.expect("embed titles");
        for (t, v) in chunk.iter().zip(vecs) {
            cache.insert(t.clone(), v);
        }
    }
    // Probes: every later member of a group; its earlier members are the targets.
    let pos: HashMap<&str, usize> = tasks
        .iter()
        .enumerate()
        .map(|(i, (s, _, _))| (s.as_str(), i))
        .collect();
    let mut probes: HashMap<usize, Vec<usize>> = HashMap::new();
    for g in live_groups(&manifest) {
        let mut m: Vec<usize> = g
            .iter()
            .filter_map(|s| pos.get(s.as_str()).copied())
            .collect();
        m.sort_unstable();
        for k in 1..m.len() {
            probes.insert(m[k], m[..k].to_vec());
        }
    }
    let store = live_store(emb.dimensions()).await;
    let (mut hits, mut total, mut noise) = (0usize, 0usize, 0usize);
    for (i, (short, created, frozen)) in tasks.iter().enumerate() {
        let title = &all[i];
        if let Some(targets) = probes.get(&i) {
            let before = std::time::Instant::now();
            let text = live_call(
                &store,
                &emb,
                "neurostrata_task_create",
                json!({ "namespace": LIVE_NS, "title": title, "include_context": false }),
            )
            .await;
            let took = before.elapsed();
            let reply: Value =
                serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON: {text} -- {e}"));
            assert!(
                reply.get("similar_tasks_error").is_none(),
                "probe neurostrata-{short}: {reply}"
            );
            let target_ids: HashSet<String> = targets
                .iter()
                .map(|t| format!("neurostrata-{}", tasks[*t].0))
                .collect();
            let shown: Vec<Value> = reply["similar_tasks"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let hit = shown
                .iter()
                .any(|r| target_ids.contains(r["id"].as_str().unwrap_or("")));
            let non_dup = shown
                .iter()
                .filter(|r| !target_ids.contains(r["id"].as_str().unwrap_or("")))
                .count();
            total += 1;
            hits += usize::from(hit);
            noise += non_dup;
            println!(
                "RECALL[{label}] probe neurostrata-{short} ({took:?}): {} earlier group member(s) {:?}; shown {} ({} non-dup){}",
                if hit { "CAUGHT" } else { "MISSED" },
                target_ids,
                shown.len(),
                non_dup,
                reply
                    .get("similar_tasks_error")
                    .map(|e| format!("; error {e}"))
                    .unwrap_or_default(),
            );
            for r in &shown {
                let id = r["id"].as_str().unwrap_or("");
                println!(
                    "    {} {} sim {} {}",
                    if target_ids.contains(id) {
                        "DUP    "
                    } else {
                        "non-dup"
                    },
                    id,
                    r["similarity"],
                    r["title"].as_str().unwrap_or("")
                );
            }
            // The created row goes away so it never counts as an earlier task.
            if let Some(id) = reply["id"].as_str() {
                store
                    .delete(LIVE_NS, id)
                    .await
                    .expect("delete the probe's new row");
            }
        }
        let (id, payload) = live_row(short, title, created);
        let _ = frozen;
        store
            .upsert(LIVE_NS, &id, cache[title].clone(), payload)
            .await
            .expect("seed");
    }
    println!(
        "RECALL[{label}] {hits}/{total} probes show an earlier group member; non-duplicates shown {noise} ({:.2}/probe)",
        noise as f64 / total.max(1) as f64
    );
    assert_eq!(total, 11, "expected 11 probes");
    // Measured 9 of 11 on 25 Dec 2026 with frozen and with current titles
    // (builds/measure/sb2b_live_results.md); the two misses sit below the
    // 0.75 cutoff. The floor is one below the measurement.
    assert!(hits >= 8, "recall fell to {hits}/{total}");
}

/// Step 2: recall with the export's frozen titles.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the real model and SIMILAR_TASKS_MANIFEST / SIMILAR_TASKS_EXPORT"]
async fn live_recall_frozen_titles() {
    live_recall(&HashMap::new(), "frozen").await;
}

/// Step 2, second run: titles as the store copy holds them now.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the real model, SIMILAR_TASKS_MANIFEST / SIMILAR_TASKS_EXPORT and SIMILAR_TASKS_STORE"]
async fn live_recall_current_titles() {
    let emb = real_embedder();
    let store = open_store_copy(&emb).await;
    let export = live_json(&live_env("SIMILAR_TASKS_EXPORT"));
    let mut current = HashMap::new();
    let (mut present, mut changed) = (0, 0);
    for (short, _, frozen) in live_tasks(&export) {
        if let Some((_, payload)) = store
            .get(LIVE_NS, &format!("neurostrata-{short}"))
            .await
            .expect("read the exported task from the store copy")
        {
            present += 1;
            if payload.content != frozen {
                changed += 1;
                current.insert(short, payload.content);
            }
        }
    }
    println!("CURRENT titles: {present} exported tasks found in the store copy; {changed} titles differ from the export");
    assert!(present > 0, "no exported task is in the store copy");
    drop(store);
    live_recall(&current, "current").await;
}

/// Copies the store directory named by `SIMILAR_TASKS_STORE` (never the original)
/// and opens the copy as the daemon would.
async fn open_store_copy(emb: &Arc<dyn Embedder>) -> Arc<dyn VectorStore> {
    let from = std::path::PathBuf::from(live_env("SIMILAR_TASKS_STORE"));
    let to = std::env::temp_dir().join(format!("ns-similar-tasks-copy-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&to).expect("copy dir");
    fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
        for entry in std::fs::read_dir(from).expect("read dir") {
            let entry = entry.expect("entry");
            let target = to.join(entry.file_name());
            if entry.file_type().expect("type").is_dir() {
                std::fs::create_dir_all(&target).expect("mkdir");
                copy_dir(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), &target).expect("copy file");
            }
        }
    }
    copy_dir(&from, &to);
    let store = LadybugStore::new(to.join("ladybug.db"), emb.dimensions()).expect("open the copy");
    store.set_serving_descriptor(Some(emb.embedding_descriptor()));
    Arc::new(store)
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    let n = sorted.len();
    let rank = ((p * n as f64).ceil() as usize).clamp(1, n);
    sorted[rank - 1]
}

fn summary(label: &str, mut v: Vec<Duration>) -> (Duration, Duration) {
    v.sort();
    let (med, p95) = (percentile(&v, 0.5), percentile(&v, 0.95));
    println!(
        "TIME {label}: n {} median {med:?} p95 {p95:?} max {:?}",
        v.len(),
        v.last().unwrap()
    );
    (med, p95)
}

/// Step 3: `task_create` with and without detection on a copy of a store,
/// and `task_list` running at the same time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the real model, SIMILAR_TASKS_MANIFEST and SIMILAR_TASKS_STORE (a copy of a store)"]
async fn live_timing_on_store_copy() {
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering as O};
    let _switch = DetectionSwitch::take().await;
    let manifest = live_json(&live_env("SIMILAR_TASKS_MANIFEST"));
    let emb = real_embedder();
    let store = open_store_copy(&emb).await;
    let open = store
        .list(LIVE_NS, None, Some("task"))
        .await
        .expect("list tasks")
        .len();
    println!("TIME store copy holds {open} task rows in {LIVE_NS}");
    let titles: Vec<String> = manifest["pairs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["new_title"].as_str().unwrap().to_string())
        .collect();

    let mode = Arc::new(AtomicU8::new(0)); // 0 detection off, 1 on
    let running = Arc::new(AtomicBool::new(true));
    let list_times: Arc<Mutex<[Vec<Duration>; 2]>> = Arc::default();
    let list_errors = Arc::new(AtomicUsize::new(0));
    let lister = {
        let (store, emb, mode, running, times, errors) = (
            store.clone(),
            emb.clone(),
            mode.clone(),
            running.clone(),
            list_times.clone(),
            list_errors.clone(),
        );
        tokio::spawn(crate::store::ladybug::in_background(
            "similar-tasks-live-lister",
            async move {
                while running.load(O::SeqCst) && std::env::var("SIMILAR_TASKS_NO_LIST").is_err() {
                    let m = usize::from(mode.load(O::SeqCst));
                    let t = std::time::Instant::now();
                    let text = live_call(
                        &store,
                        &emb,
                        "neurostrata_task_list",
                        json!({ "namespace": LIVE_NS, "status": "open" }),
                    )
                    .await;
                    let took = t.elapsed();
                    if text.starts_with("ERROR") || serde_json::from_str::<Value>(&text).is_err() {
                        errors.fetch_add(1, O::SeqCst);
                    } else {
                        times.lock().unwrap()[m].push(took);
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            },
        ))
    };

    let create = |i: usize| {
        let (store, emb) = (store.clone(), emb.clone());
        let title = format!("{} [timing {i}]", titles[i % titles.len()]);
        async move {
            let t = std::time::Instant::now();
            let text = live_call(
                &store,
                &emb,
                "neurostrata_task_create",
                json!({ "namespace": LIVE_NS, "title": title }),
            )
            .await;
            let took = t.elapsed();
            let parsed: Result<Value, _> = serde_json::from_str(&text);
            if let Ok(v) = &parsed {
                if let Some(id) = v["id"].as_str() {
                    store
                        .delete(LIVE_NS, id)
                        .await
                        .expect("delete the timing task");
                }
            }
            let listed = parsed.as_ref().is_ok_and(|v| v["similar_tasks"].is_array());
            if !listed {
                let why = match &parsed {
                    Ok(v) => v["similar_tasks_error"].to_string(),
                    Err(_) => text.chars().take(120).collect(),
                };
                println!("TIME call without a list after {took:?}: {why}");
            }
            (took, listed)
        }
    };

    // Warm-up, never counted.
    for i in 0..4 {
        mode.store((i % 2) as u8, O::SeqCst);
        DETECTION_OFF.store(i % 2 == 0, O::SeqCst);
        create(i).await;
    }
    LOOKUP_TIMES.lock().unwrap().clear();
    list_times.lock().unwrap().iter_mut().for_each(Vec::clear);
    list_errors.store(0, O::SeqCst);

    // ABBA blocks so drift lands on both modes equally.
    let mut samples: [Vec<Duration>; 2] = Default::default();
    let mut bad = [0usize; 2];
    let mut seq = 0usize;
    for m in [0u8, 1, 1, 0] {
        mode.store(m, O::SeqCst);
        DETECTION_OFF.store(m == 0, O::SeqCst);
        for _ in 0..15 {
            let (took, listed) = create(seq).await;
            seq += 1;
            if listed {
                samples[usize::from(m)].push(took);
            } else {
                bad[usize::from(m)] += 1;
            }
        }
    }
    DETECTION_OFF.store(false, O::SeqCst);
    running.store(false, O::SeqCst);
    lister.await.expect("lister");
    println!(
        "TIME calls without a list or with an error (not sampled): off {} on {}",
        bad[0], bad[1]
    );
    let (off_med, off_p95) = summary("task_create detection OFF", samples[0].clone());
    let (on_med, on_p95) = summary("task_create detection ON ", samples[1].clone());
    println!(
        "TIME added by detection: median {:?} p95 {:?}",
        on_med.saturating_sub(off_med),
        on_p95.saturating_sub(off_p95)
    );
    let lookups = LOOKUP_TIMES.lock().unwrap().clone();
    summary("lookup store turns (nearest_rows)", lookups);
    let lt = list_times.lock().unwrap().clone();
    println!(
        "TIME task_list errors during run: {}",
        list_errors.load(O::SeqCst)
    );
    if !lt[0].is_empty() && !lt[1].is_empty() {
        let (_, l_off) = summary("concurrent task_list, detection OFF", lt[0].clone());
        let (_, l_on) = summary("concurrent task_list, detection ON ", lt[1].clone());
        println!(
            "TIME task_list p95 slowdown: {:?}",
            l_on.saturating_sub(l_off)
        );
    }
    assert_eq!(bad, [0, 0], "every sampled call must return a list");
}

/// The added time split by phase, on a copy of a store: the identity
/// read, the ancestor walk, each lookup page size
/// on its own, and the phases of whole detections (identity, ancestors,
/// lookup, per-row checks, assembly). Each sample is a fresh task written
/// with detection off, then detected against and deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the real model, SIMILAR_TASKS_MANIFEST and SIMILAR_TASKS_STORE (a copy of a store)"]
async fn live_phase_split_on_store_copy() {
    use std::sync::atomic::Ordering as O;
    let _switch = DetectionSwitch::take().await;
    let manifest = live_json(&live_env("SIMILAR_TASKS_MANIFEST"));
    let emb = real_embedder();
    let store = open_store_copy(&emb).await;
    let titles: Vec<String> = manifest["pairs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["new_title"].as_str().unwrap().to_string())
        .collect();
    let samples: usize = std::env::var("SIMILAR_TASKS_SAMPLES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30);
    let warmup = 3;
    let mut timed: HashMap<String, Vec<Duration>> = HashMap::new();
    let mut note = |label: String, d: Duration| timed.entry(label).or_default().push(d);
    let mut page_rows: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut ends_at: HashMap<usize, usize> = HashMap::new();
    for i in 0..warmup + samples {
        let counted = i >= warmup;
        let title = format!("{} [phase {i}]", titles[i % titles.len()]);
        DETECTION_OFF.store(true, O::SeqCst);
        let text = live_call(
            &store,
            &emb,
            "neurostrata_task_create",
            json!({ "namespace": LIVE_NS, "title": title, "include_context": false }),
        )
        .await;
        DETECTION_OFF.store(false, O::SeqCst);
        let reply: Value = serde_json::from_str(&text).expect("create reply");
        let id = reply["id"].as_str().expect("new id").to_string();
        let (vector, _) = store
            .get(LIVE_NS, &id)
            .await
            .expect("read the new row")
            .expect("new row");
        let query = unit_query(&vector).expect("unit query");

        let t = std::time::Instant::now();
        let _ = store.embedding_identity().await;
        let identity = t.elapsed();
        let t = std::time::Instant::now();
        crate::task::typed_reads::task_ancestors_retrying(&store, LIVE_NS, &id, None)
            .await
            .expect("ancestor walk");
        let walk = t.elapsed();
        let mut pages = Vec::new();
        for limit in [20usize, 100, 500] {
            let t = std::time::Instant::now();
            let page = store
                .nearest_page_by_raw_distance(
                    LIVE_NS,
                    query.clone(),
                    crate::traits::RawDistanceQuery {
                        limit,
                        scope: DedupCandidateScope::Task,
                    },
                )
                .await
                .expect("page");
            let took = t.elapsed();
            let ends = page.exhausted || page.rows.iter().any(|c| c.raw_distance > stop_distance());
            pages.push((limit, took, page.rows.len(), ends));
        }

        PHASE_TIMES.lock().unwrap().clear();
        let t = std::time::Instant::now();
        let found = find_similar_tasks(&store, LIVE_NS, &id, &vector, "unknown").await;
        let total = t.elapsed();
        let phases = PHASE_TIMES.lock().unwrap().clone();
        store.delete(LIVE_NS, &id).await.expect("delete the sample");
        if !counted {
            continue;
        }
        if let SimilarTasks::Failed(r) = &found {
            println!("PHASE sample {i} failed: {r}");
        }
        note("identity read (alone)".into(), identity);
        note("ancestor walk (alone)".into(), walk);
        for (limit, took, rows, ends) in pages {
            note(format!("page {limit} (SQL {})", limit * 10), took);
            page_rows.entry(limit).or_default().push(rows);
            if ends {
                *ends_at.entry(limit).or_default() += 1;
            }
        }
        for (label, d) in phases {
            note(format!("detection phase: {label}"), d);
        }
        note("detection total".into(), total);
    }
    let mut labels: Vec<_> = timed.keys().cloned().collect();
    labels.sort();
    for label in labels {
        summary(&format!("PHASE {label}"), timed[&label].clone());
    }
    for limit in [20usize, 100, 500] {
        let rows = page_rows.get(&limit).cloned().unwrap_or_default();
        println!(
            "PHASE page {limit}: rows after filters {:?}; would end the lookup in {} of {}",
            rows,
            ends_at.get(&limit).copied().unwrap_or(0),
            samples
        );
    }
}
