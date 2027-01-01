use super::*;
use crate::store::ladybug::tests::common::{
    found_ids, probe_search, retired_test_payload, search_row, searchable_store,
    store_with_a_linked_row,
};
use serde_json::json;

#[tokio::test]
async fn test_f1_exact_name_recall_five_identifier_classes() {
    let dir = std::env::temp_dir().join(format!("ns-f1-exact-{}", uuid::Uuid::new_v4()));
    let store = LadybugStore::for_testing(&dir, 4).expect("open temp database");
    store.init("probe").await.expect("init");
    let zero = vec![0.1, 0.2, 0.3, 0.4];

    // 1. Symbol
    let mut p_sym =
        retired_test_payload("fact", "agent", json!({"symbol": "verify_bundle_sha256"}));
    p_sym.content = "Bundle verification helper verify_bundle_sha256".to_string();
    store
        .upsert("probe", "m-sym", zero.clone(), p_sym)
        .await
        .unwrap();

    // 2. File path
    let mut p_file = retired_test_payload("fact", "agent", json!({}));
    p_file.location = "src/judgment/laya_onnx.rs".to_string();
    p_file.content = "Local ONNX duplicate judgment provider".to_string();
    store
        .upsert("probe", "m-file", zero.clone(), p_file)
        .await
        .unwrap();

    // 3. Env var
    let mut p_env = retired_test_payload(
        "rule",
        "agent",
        json!({"env": "NEUROSTRATA_HYBRID_SEARCH", "source": "AGENTS.md"}),
    );
    p_env.content =
        "Set NEUROSTRATA_HYBRID_SEARCH in environment to enable hybrid scoring".to_string();
    store
        .upsert("probe", "m-env", zero.clone(), p_env)
        .await
        .unwrap();

    // 4. Error string
    let mut p_err = retired_test_payload(
        "fact",
        "agent",
        json!({"error_code": "ERR_SHACL_CLOSED_WORLD"}),
    );
    p_err.content = "Validation error ERR_SHACL_CLOSED_WORLD when target missing".to_string();
    store
        .upsert("probe", "m-err", zero.clone(), p_err)
        .await
        .unwrap();

    // 5. Quoted phrase
    let mut p_phrase = retired_test_payload("rule", "agent", json!({"source": "AGENTS.md"}));
    p_phrase.content =
        "Always enforce zero compile-time feature flags across workspace".to_string();
    store
        .upsert("probe", "m-phrase", zero.clone(), p_phrase)
        .await
        .unwrap();

    for (query, expected_id) in [
        ("verify_bundle_sha256", "m-sym"),
        ("  SRC/JUDGMENT/LAYA_ONNX.RS  ", "m-file"),
        ("NEUROSTRATA_HYBRID_SEARCH", "m-env"),
        ("ERR_SHACL_CLOSED_WORLD", "m-err"),
        (
            "Always enforce zero compile-time feature flags across workspace",
            "m-phrase",
        ),
    ] {
        let outcome = store
            .search_with_domain(crate::traits::DomainSearchRequest {
                principal: "admin",
                namespace: "probe",
                vector: vec![0.9, 0.0, 0.0, 0.0],
                limit: 5,
                include_tasks: false,
                include_archived: false,
                domains: &[],
                query_text: Some(query),
                exact: true,
            })
            .await
            .unwrap();
        let hit = outcome
            .results
            .iter()
            .find(|r| r.id == expected_id)
            .expect("exact match found");
        assert_eq!(
            hit.score, 0.0,
            "exact match should have score 0.0 for {}",
            query
        );
        assert!(crate::traits::is_direct_match(&hit.evidence));

        let lex = store
            .search_lexical(crate::traits::LexicalSearchRequest {
                namespace: "probe",
                query: query.trim(),
                limit: 5,
                include_tasks: false,
                include_archived: false,
                domains: &[],
                principal: "admin",
                fuzzy_max_distance: 1,
            })
            .await
            .unwrap();
        assert!(
            lex.results.iter().any(|r| r.id == expected_id),
            "lexical hit for {}",
            query
        );
    }

    // Negative probe: non-existent identifier should not get an exact-name 0.0 score
    let neg = store
        .search_with_domain(crate::traits::DomainSearchRequest {
            principal: "admin",
            namespace: "probe",
            vector: vec![0.9, 0.0, 0.0, 0.0],
            limit: 5,
            include_tasks: false,
            include_archived: false,
            domains: &[],
            query_text: Some("NON_EXISTENT_SYMBOL_XYZ_999"),
            exact: true,
        })
        .await
        .unwrap();
    assert!(neg.results.iter().all(|r| r.score > 0.0));
    let _ = std::fs::remove_dir_all(&dir);
}

/// More names than one read by key takes: none is lost between reads.
#[tokio::test]
async fn rows_are_read_by_key_past_one_batch() {
    let (_dir, store) = searchable_store().await;
    let count = KEY_READ_BATCH + 1;
    store
        .write_with_deadline("seeding", move |conn| {
            conn.query(&format!(
                "UNWIND range(1, {count}) AS i CREATE (:Memory {{id: concat('row-', CAST(i AS STRING)), namespace: 'probe', memory_type: 'fact', content: 'same name', metadata: '{{}}'}})"
            ))?;
            Ok(())
        })
        .await
        .unwrap();
    let (candidates, linked, hits) = store
        .with_conn(|conn| {
            let candidates = exact_name_candidates(
                conn,
                "m.namespace = 'probe' AND m.memory_type = 'fact'",
                &["Same Name".to_string()],
            )?;
            let mut rows = EdgeRows::new(conn);
            // Asking again for rows already there reads nothing.
            for _ in 0..2 {
                rows.load_linked(candidates.iter().map(|(id, _)| id.as_str()))?;
                rows.load_hits(candidates.iter().map(|(id, _)| id.as_str()))?;
            }
            Ok((
                candidates.len(),
                (rows.linked.len(), rows.linked_reads),
                (rows.hits.len(), rows.hit_reads),
            ))
        })
        .await
        .unwrap();
    assert_eq!(candidates, count);
    assert_eq!((linked, hits), ((count, 2), (count, 2)));
}

/// Part of the exact names must not pass for all: the search goes on
/// with none of them.
#[tokio::test]
async fn a_search_goes_on_when_its_exact_name_step_fails() {
    let (_dir, store) = store_with_a_linked_row().await;
    let row = search_row("rule", EXACT_NAME_READ_FAILS, json!({}));
    store
        .upsert("probe", "named", vec![0.0, 0.0, 1.0, 0.0], row)
        .await
        .unwrap();
    let failed = store
        .with_conn(|conn| {
            let names = |condition: &str, name: &str| {
                exact_name_candidates(conn, condition, &[name.to_string()])
            };
            let in_probe = "m.namespace = 'probe'";
            assert_eq!(names(in_probe, "seed")?.len(), 1);
            Ok((
                names("m.no_such_column = 1", "seed").is_err(),
                names(in_probe, EXACT_NAME_READ_FAILS).is_err(),
            ))
        })
        .await
        .unwrap();
    assert_eq!(failed, (true, true));
    for (name, exact_hits) in [("seed", vec!["seed"]), (EXACT_NAME_READ_FAILS, vec![])] {
        let mut request = probe_search(5);
        request.query_text = Some(name.to_string());
        let found = search_inner(&store, request).await.unwrap();
        assert!(found_ids(&found.results).contains(&"seed"), "{name}");
        let by_name: Vec<&str> = found
            .results
            .iter()
            .filter(|r| {
                r.evidence
                    .iter()
                    .flatten()
                    .any(|e| e.derivation.iter().any(|d| d == "exact-name"))
            })
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(by_name, exact_hits, "{name}");
    }
}

/// What the pre-pass compared before it read less: every string.
#[tokio::test]
async fn exact_name_candidates_hold_every_row_that_carries_the_name() {
    let (_dir, store) = searchable_store().await;
    let rows = [
        ("in-location", "src/Main.rs", "text", json!({})),
        ("in-content", "", "SRC/main.rs", json!({})),
        ("in-metadata", "", "text", json!({"symbol": "Src/Main.rs"})),
        (
            "longer",
            "src/main.rs.bak",
            "see src/main.rs",
            json!({"symbol": "x src/main.rs"}),
        ),
        ("quoted", "", "text", json!({"title": "say \"Hi\" \\ bye"})),
        ("tabbed", "", "text", json!({"title": "a\tb"})),
        ("kelvin-content", "", "\u{212A}elvin", json!({})),
        ("kelvin-unit", "", "text", json!({"unit": "\u{212A}elvin"})),
        ("escaped", "", "text", json!({})),
        ("escaped-slash", "", "text", json!({})),
        ("nested", "", "text", json!({"refs": {"a": "src/main.rs"}})),
        ("sigma", "", "text", json!({"title": "a\n\u{3a3}"})),
        ("windows-path", "", "text", json!({"root": "C:\\users"})),
        ("dotted", "", "\u{130}x", json!({})),
    ];
    for (id, location, content, metadata) in rows.clone() {
        let mut row = search_row("fact", content, metadata);
        row.location = location.to_string();
        store
            .upsert("probe", id, vec![1.0, 0.0, 0.0, 0.0], row)
            .await
            .unwrap();
    }
    // Text another writer stored: our own spells every letter as it is.
    store
            .write_with_deadline("seeding", |conn| {
                conn.query("MATCH (m:Memory {id: 'escaped'}) SET m.metadata = '{\"unit\":\"\\\\u0075sers\"}'")?;
                conn.query("MATCH (m:Memory {id: 'escaped-slash'}) SET m.metadata = '{\"symbol\":\"lib\\\\/x.rs\"}'")?;
                Ok(())
            })
            .await
            .unwrap();
    // A blank name matches a blank location, not a content left out as
    // too long.
    let mut no_location: Vec<&str> = rows
        .iter()
        .filter(|(_, location, ..)| location.is_empty())
        .map(|(id, ..)| *id)
        .collect();
    no_location.sort();
    assert!(no_location.len() < rows.len());
    for (name, want) in [
        (
            "src/main.rs",
            vec!["in-content", "in-location", "in-metadata"],
        ),
        ("say \"hi\" \\ bye", vec!["quoted"]),
        ("A\tB", vec!["tabbed"]),
        ("kelvin", vec!["kelvin-content", "kelvin-unit"]),
        ("a\n\u{3a3}", vec!["sigma"]),
        ("users", vec!["escaped"]),
        ("lib/x.rs", vec!["escaped-slash"]),
        ("C:\\Users", vec!["windows-path"]),
        // A key is not a match, only its value.
        ("symbol", vec![]),
        ("title", vec![]),
        ("", no_location),
        ("\u{130}X", vec!["dotted"]),
        ("absent", vec![]),
    ] {
        let names = [name.to_string()];
        let mut found: Vec<String> = store
            .with_conn(move |conn| {
                exact_name_candidates(
                    conn,
                    "m.namespace = 'probe' AND m.memory_type = 'fact'",
                    &names,
                )
            })
            .await
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .filter(|id| rows.iter().any(|(row, ..)| row == id))
            .collect();
        found.sort();
        assert_eq!(found, want, "{name}");
    }
}
