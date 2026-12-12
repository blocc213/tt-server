use std::future::poll_fn;
use std::task::Poll;

use serde_json::{Value, json};
use triviumdb::{Database, TriviumError};
use tt_contracts::database::{
    BatchLinkItem, BatchTextItem, DatabaseOperation as Op, DatabaseRequest, DatabaseResponse,
};
use tt_domain::errors::DomainError;
use tt_ports::database::DatabaseBackend;

use super::{TriviumDatabaseBackend, operations::execute};

async fn request(backend: &TriviumDatabaseBackend, value: Value) -> Result<Value, DomainError> {
    let request = serde_json::from_value(value).unwrap();
    backend
        .execute(request)
        .await
        .map(|result| serde_json::to_value(result).unwrap())
}

async fn open(backend: &TriviumDatabaseBackend, options: Value) -> Result<Value, DomainError> {
    request(
        backend,
        json!({"type": "open", "namespace": "memory", "options": options}),
    )
    .await
}

async fn operation(backend: &TriviumDatabaseBackend, value: Value) -> Result<Value, DomainError> {
    request(
        backend,
        json!({"type": "execute", "namespace": "memory", "operation": value}),
    )
    .await
}

async fn close(backend: &TriviumDatabaseBackend) -> Result<Value, DomainError> {
    request(backend, json!({"type": "close", "namespace": "memory"})).await
}

#[tokio::test]
async fn failed_batches_do_not_commit_and_open_options_cannot_silently_change() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let backend = TriviumDatabaseBackend::new(temp.path().into());
    open(
        &backend,
        json!({"dim": 2, "syncMode": "full", "autoBuildQuiver": false}),
    )
    .await
    .unwrap();
    let reused = open(&backend, json!({})).await.unwrap();
    assert_eq!(reused["options"]["syncMode"], "full");
    assert!(matches!(
        open(&backend, json!({"dim": 3})).await,
        Err(DomainError::Conflict(_))
    ));
    assert!(matches!(
        open(&backend, json!({"syncMode": "off"})).await,
        Err(DomainError::Conflict(_))
    ));
    assert!(matches!(
        operation(
            &backend,
            json!({
                "type": "batchInsert", "vectors": [[1, 0], [1]], "payloads": [{}, {}],
            })
        )
        .await,
        Err(DomainError::InvalidData(_))
    ));
    assert_eq!(
        operation(&backend, json!({"type": "stats"})).await.unwrap()["nodeCount"],
        0
    );
    let ids = operation(&backend, json!({
        "type": "batchInsert", "vectors": [[1, 0], [0, 1]], "payloads": [{"name": "a"}, {"name": "b"}],
    })).await.unwrap();
    assert_eq!(ids.as_array().unwrap().len(), 2);
    close(&backend).await.unwrap();
    assert!(matches!(
        operation(&backend, json!({"type": "stats"})).await,
        Err(DomainError::NotFound(_))
    ));
    assert!(matches!(
        open(&backend, json!({"dim": 3})).await,
        Err(DomainError::Conflict(_))
    ));
    assert_eq!(open(&backend, json!({})).await.unwrap()["dim"], 2);
    assert_eq!(
        operation(&backend, json!({"type": "stats"})).await.unwrap()["nodeCount"],
        2
    );
    close(&backend).await.unwrap();
}

#[tokio::test]
async fn batch_index_and_link_matches_individual_writes() {
    let temp = tempfile::tempdir().unwrap();
    let batch = TriviumDatabaseBackend::new(temp.path().join("batch"));
    let single = TriviumDatabaseBackend::new(temp.path().join("single"));
    for db in [&batch, &single] {
        open(db, json!({"dim": 2})).await.unwrap();
        for (id, vector) in [(10, [1, 0]), (20, [0, 1])] {
            operation(db, json!({"type": "upsert", "id": id, "vector": vector}))
                .await
                .unwrap();
        }
    }
    let result = operation(
        &batch,
        json!({
            "type": "batchIndexAndLink",
            "texts": [{"id": 10, "text": "secretbell opens the gate"}],
            "keywords": [{"id": 20, "keyword": "nightfall"}],
            "links": [
                {"src": 10, "dst": 20},
                {"src": 20, "dst": 10, "label": "opens", "weight": 0.5}
            ]
        }),
    )
    .await
    .unwrap();
    assert_eq!(result, Value::Null);
    for op in [
        json!({"type": "indexText", "id": 10, "text": "secretbell opens the gate"}),
        json!({"type": "indexKeyword", "id": 20, "keyword": "nightfall"}),
        json!({"type": "link", "src": 10, "dst": 20, "label": "related", "weight": 1}),
        json!({"type": "link", "src": 20, "dst": 10, "label": "opens", "weight": 0.5}),
    ] {
        operation(&single, op).await.unwrap();
    }
    for db in [&batch, &single] {
        operation(db, json!({"type": "buildTextIndex"}))
            .await
            .unwrap();
    }
    for (id, query, target) in [(10, "secretbell", 20), (20, "nightfall", 10)] {
        let search = json!({
            "type": "searchAdvanced", "queryText": query, "config": {"expandDepth": 0}
        });
        let actual = operation(&batch, search.clone()).await.unwrap();
        let expected = operation(&single, search).await.unwrap();
        assert_eq!(actual["hits"][0]["id"], id);
        assert_eq!(actual["hits"], expected["hits"]);
        let get = json!({"type": "get", "id": id});
        let node = operation(&batch, get.clone()).await.unwrap();
        assert_eq!(node["edges"][0]["targetId"], target);
        assert_eq!(node, operation(&single, get).await.unwrap());
    }
}

#[test]
fn batch_limit_counts_all_three_arrays_before_writing() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("memory.tdb");
    let mut db = Database::open(path.to_str().unwrap(), 2).unwrap();
    let src = db.insert(&[1.0, 0.0], Value::Null).unwrap();
    let dst = db.insert(&[0.0, 1.0], Value::Null).unwrap();
    let batch = |count| {
        serde_json::from_value(json!({
            "type": "batchIndexAndLink",
            "texts": vec![json!({"id": src, "text": ""}); count],
            "keywords": [{"id": src, "keyword": "nightfall"}],
            "links": [{"src": src, "dst": dst}]
        }))
        .unwrap()
    };
    assert!(matches!(
        execute(&mut db, "memory", batch(4095)),
        Err(TriviumError::InvalidInput(_))
    ));
    assert!(db.get(src).unwrap().edges.is_empty());
    execute(&mut db, "memory", batch(4094)).unwrap();
    let edge = db.get_edge(src, dst, "related").unwrap();
    assert_eq!(edge.weight, 1.0);
}

#[test]
fn invalid_index_items_reject_the_whole_batch_before_writing() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("memory.tdb");
    let mut db = Database::open(path.to_str().unwrap(), 2).unwrap();
    let src = db.insert(&[1.0, 0.0], Value::Null).unwrap();
    let dst = db.insert(&[0.0, 1.0], Value::Null).unwrap();
    let missing = dst + 1;
    let batch = |text_id, keyword_id, keyword: &str| {
        serde_json::from_value(json!({
            "type": "batchIndexAndLink",
            "texts": [{"id": src, "text": "secretbell"}, {"id": text_id, "text": "gate"}],
            "keywords": [{"id": dst, "keyword": "nightfall"}, {"id": keyword_id, "keyword": keyword}],
            "links": [{"src": src, "dst": dst}]
        }))
        .unwrap()
    };
    for op in [batch(missing, dst, "dawn"), batch(src, missing, "dawn")] {
        assert!(matches!(
            execute(&mut db, "memory", op),
            Err(TriviumError::NodeNotFound(id)) if id == missing
        ));
    }
    for keyword in ["", "   "] {
        assert!(matches!(
            execute(&mut db, "memory", batch(src, dst, keyword)),
            Err(TriviumError::InvalidInput(_))
        ));
    }
    assert!(db.get(src).unwrap().edges.is_empty());
    execute(&mut db, "memory", Op::BuildTextIndex).unwrap();
    for query in ["secretbell", "nightfall", "unrelated   query"] {
        let search = json!({"type": "search", "queryText": query});
        assert!(matches!(
            execute(&mut db, "memory", serde_json::from_value(search).unwrap()).unwrap(),
            DatabaseResponse::Hits(hits) if hits.is_empty()
        ));
    }
}

#[test]
fn invalid_links_fail_like_single_links_before_indexing_or_linking() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("memory.tdb");
    let mut db = Database::open(path.to_str().unwrap(), 2).unwrap();
    let src = db.insert(&[1.0, 0.0], Value::Null).unwrap();
    let dst = db.insert(&[0.0, 1.0], Value::Null).unwrap();
    for (target, weight) in [(dst, f32::NAN), (dst, f32::INFINITY), (dst + 1, 1.0)] {
        let single = Op::Link {
            src,
            dst: target,
            label: "related".into(),
            weight,
        };
        let batch = Op::BatchIndexAndLink {
            texts: vec![BatchTextItem {
                id: src,
                text: "secretbell".into(),
            }],
            keywords: vec![],
            links: vec![
                BatchLinkItem {
                    src,
                    dst,
                    label: None,
                    weight: None,
                },
                BatchLinkItem {
                    src,
                    dst: target,
                    label: None,
                    weight: Some(weight),
                },
            ],
        };
        let expected = execute(&mut db, "memory", single).unwrap_err();
        let actual = execute(&mut db, "memory", batch).unwrap_err();
        assert_eq!(actual.to_string(), expected.to_string());
    }
    assert!(db.get(src).unwrap().edges.is_empty());
    execute(&mut db, "memory", Op::BuildTextIndex).unwrap();
    let search = json!({"type": "search", "queryText": "secretbell"});
    assert!(matches!(
        execute(&mut db, "memory", serde_json::from_value(search).unwrap()).unwrap(),
        DatabaseResponse::Hits(hits) if hits.is_empty()
    ));
    for link in [
        json!({"src": src, "dst": dst, "weight": null}),
        json!({"src": src, "dst": dst, "label": null}),
    ] {
        assert!(
            serde_json::from_value::<Op>(json!({"type": "batchIndexAndLink", "links": [link]}))
                .is_err()
        );
    }
}

#[tokio::test]
async fn persisted_node_ids_round_trip_through_graph_search_and_tql() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let backend = TriviumDatabaseBackend::new(temp.path().into());
    open(&backend, json!({"dim": 2, "autoBuildQuiver": false}))
        .await
        .unwrap();
    let source_id = operation(
        &backend,
        json!({"type": "insert", "vector": [0, 1], "payload": {"name": "source"}}),
    )
    .await
    .unwrap();
    let target_id = 42;
    operation(
        &backend,
        json!({"type": "upsert", "id": target_id, "vector": [1, 0], "payload": {"name": "target"}}),
    )
    .await
    .unwrap();
    operation(
        &backend,
        json!({"type": "link", "src": source_id, "dst": target_id, "label": "related", "weight": 1}),
    )
    .await
    .unwrap();
    close(&backend).await.unwrap();
    open(&backend, json!({})).await.unwrap();
    let node = operation(&backend, json!({"type": "get", "id": source_id}))
        .await
        .unwrap();
    assert_eq!(node["edges"][0]["targetId"], target_id);
    let hits = operation(
        &backend,
        json!({"type": "search", "vector": [1, 0], "config": {"expandDepth": 0}}),
    )
    .await
    .unwrap();
    assert_eq!(hits[0]["id"], target_id);
    let result = operation(
        &backend,
        json!({
            "type": "query", "query": "MATCH (n) WHERE n.id == $id RETURN n, n.id AS id",
            "params": {"id": hits[0]["id"]},
        }),
    )
    .await
    .unwrap();
    assert_eq!(result["rows"][0]["n"]["value"]["id"], target_id);
    assert_eq!(
        result["rows"][0]["id"],
        json!({"type": "integer", "value": target_id})
    );
    let by_id = operation(
        &backend,
        json!({
            "type": "query", "query": "MATCH (n) WHERE n.id == $id RETURN COLLECT(n.id) AS ids",
            "params": {"id": hits[0]["id"]},
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        by_id["rows"],
        json!([{"ids": {"type": "list", "value": [target_id]}}])
    );
    close(&backend).await.unwrap();
}

#[tokio::test]
async fn reopening_without_text_queries_preserves_explicit_index_content() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let backend = TriviumDatabaseBackend::new(temp.path().into());
    open(&backend, json!({"dim": 2, "loadTextIndex": false}))
        .await
        .unwrap();
    let id = operation(
        &backend,
        json!({"type": "insert", "vector": [1, 0], "payload": {"kind": "memory"}}),
    )
    .await
    .unwrap();
    operation(
        &backend,
        json!({"type": "indexText", "id": id, "text": "secretbell opens the gate"}),
    )
    .await
    .unwrap();
    operation(&backend, json!({"type": "buildTextIndex"}))
        .await
        .unwrap();
    close(&backend).await.unwrap();
    open(&backend, json!({"loadTextIndex": false}))
        .await
        .unwrap();
    // Closing without a text query must not overwrite an unloaded index.
    close(&backend).await.unwrap();
    open(&backend, json!({})).await.unwrap();
    let hits = operation(
        &backend,
        json!({"type": "search", "queryText": "secretbell", "config": {"expandDepth": 0}}),
    )
    .await
    .unwrap();
    assert_eq!(hits[0]["id"], id);
    close(&backend).await.unwrap();
}

#[tokio::test]
async fn tql_binds_values_once_and_uses_native_statement_classification() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let backend = TriviumDatabaseBackend::new(temp.path().into());
    open(&backend, json!({"dim": 2})).await.unwrap();
    let text = "quote ' slash \\ newline\n carriage\r nul\0 $id2 中文";
    let payload =
        json!({"text": text, "items": [true, null, "λ"], "id": 1, "id2": 2, "literal": "$id"});
    let created = operation(
        &backend,
        json!({
            "type": "query", "query": "create ($payload)", "params": {"payload": payload},
        }),
    )
    .await
    .unwrap();
    assert_eq!(created["type"], "mutation");
    let id = created["createdIds"][0].clone();
    assert_eq!(
        operation(&backend, json!({"type": "get", "id": id}))
            .await
            .unwrap()["payload"],
        payload
    );
    let found = operation(&backend, json!({"type": "query", "query": "FIND {id: $id, id2: $id2, literal: '$id'} RETURN * -- $ignored", "params": {"id": 1, "id2": 2}})).await.unwrap();
    assert_eq!(found["rows"].as_array().unwrap().len(), 1);
    let found = operation(&backend, json!({"type": "query", "query": "MATCH (n) WHERE n.text == $text RETURN n", "params": {"text": text}})).await.unwrap();
    assert_eq!(found["rows"][0]["n"]["value"]["payload"], payload);
    operation(
        &backend,
        json!({"type": "updatePayload", "id": id, "payload": {"text": "DELETE", "age": 2}}),
    )
    .await
    .unwrap();
    let found = operation(
        &backend,
        json!({"type": "query", "query": "MATCH (n) WHERE n.text == 'DELETE' RETURN n"}),
    )
    .await
    .unwrap();
    assert_eq!(found["type"], "query");
    let found = operation(&backend, json!({"type": "query", "query": "FIND {age: {$gte: $gte}} RETURN *", "params": {"gte": 1}})).await.unwrap();
    assert_eq!(found["rows"].as_array().unwrap().len(), 1);
    operation(
        &backend,
        json!({"type": "updateVector", "id": id, "vector": [1, 0]}),
    )
    .await
    .unwrap();
    let found = operation(&backend, json!({"type": "query", "query": "SEARCH VECTOR $vec TOP 1 RETURN *", "params": {"vec": [1, 0]}})).await.unwrap();
    assert_eq!(found["rows"].as_array().unwrap().len(), 1);
    assert!(matches!(
        operation(
            &backend,
            json!({"type": "query", "query": "CREATE ($missing)"})
        )
        .await,
        Err(DomainError::InvalidData(_))
    ));
    close(&backend).await.unwrap();
}

#[tokio::test]
async fn failed_close_keeps_the_instance_available_for_retry() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let backend = TriviumDatabaseBackend::new(temp.path().into());
    open(&backend, json!({"dim": 2})).await.unwrap();
    let id = operation(&backend, json!({"type": "insert", "vector": [1, 0]}))
        .await
        .unwrap();
    // Refuse creation of the engine's checkpoint temp file without platform permissions.
    let blocker = temp.path().join("db-memory/database.tdb.tmp");
    std::fs::create_dir(&blocker).unwrap();
    assert!(close(&backend).await.is_err());
    assert_eq!(
        request(&backend, json!({"type": "listNamespaces"}))
            .await
            .unwrap(),
        json!(["memory"])
    );
    assert_eq!(
        operation(&backend, json!({"type": "get", "id": id}))
            .await
            .unwrap()["id"],
        id
    );
    std::fs::remove_dir(blocker).unwrap();
    close(&backend).await.unwrap();
    open(&backend, json!({"dim": 2})).await.unwrap();
    assert_eq!(
        operation(&backend, json!({"type": "stats"})).await.unwrap()["nodeCount"],
        1
    );
    close(&backend).await.unwrap();
}

#[tokio::test]
async fn queued_close_then_reopen_share_one_instance_owner() {
    let temp = tempfile::tempdir().expect("create temp dir");
    let backend = TriviumDatabaseBackend::new(temp.path().into());
    open(&backend, json!({"dim": 2})).await.unwrap();
    let id = operation(&backend, json!({"type": "insert", "vector": [1, 0]}))
        .await
        .unwrap();
    let slot = backend.slot("memory").unwrap();
    let guard = slot.lock().await;
    let mut closing = backend.execute(DatabaseRequest::Close {
        namespace: "memory".into(),
    });
    let mut reopening = backend.execute(
        serde_json::from_value(
            json!({"type": "open", "namespace": "memory", "options": {"dim": 2}}),
        )
        .unwrap(),
    );
    assert!(
        poll_fn(|cx| Poll::Ready(closing.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    assert!(
        poll_fn(|cx| Poll::Ready(reopening.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    drop(guard);
    let (closed, opened) = tokio::join!(closing, reopening);
    closed.unwrap();
    opened.unwrap();
    assert_eq!(
        operation(&backend, json!({"type": "get", "id": id}))
            .await
            .unwrap()["id"],
        id
    );
    close(&backend).await.unwrap();
}

#[tokio::test]
async fn transfer_maintenance_preserves_namespace_time_across_retries_and_writes() {
    use std::time::{Duration, SystemTime};
    let temp = tempfile::tempdir().expect("create temp dir");
    let backend = TriviumDatabaseBackend::new(temp.path().into());
    open(&backend, json!({"dim": 2, "autoBuildQuiver": false}))
        .await
        .unwrap();
    operation(
        &backend,
        json!({"type": "upsert", "id": 42, "vector": [1, 0], "payload": {"name": "before"}}),
    )
    .await
    .unwrap();
    let directory = temp.path().join("db-memory");
    let original = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
    // Only WAL exists before the first flush. Lock and temporary file times are irrelevant.
    let temporary = directory.join("database.tdb.unused.tmp");
    let lock = directory.join("database.tdb.lock");
    let wal = directory.join("database.tdb.wal");
    let namespace_time = || {
        std::fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path != &temporary && path != &lock)
            .map(|path| path.metadata().unwrap().modified().unwrap())
            .max()
            .unwrap()
    };
    std::fs::write(&temporary, b"temporary").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&wal)
        .unwrap()
        .set_modified(original)
        .unwrap();
    for request in [
        DatabaseRequest::FlushAll,
        DatabaseRequest::FlushAll,
        DatabaseRequest::CloseAll,
    ] {
        backend.execute(request).await.unwrap();
        assert!(directory.join("database.tdb").exists());
        assert_eq!(namespace_time(), original);
    }
    open(&backend, json!({})).await.unwrap();
    operation(
        &backend,
        json!({"type": "updatePayload", "id": 42, "payload": {"name": "after"}}),
    )
    .await
    .unwrap();
    let written = wal.metadata().unwrap().modified().unwrap();
    assert!(written > original);
    backend.execute(DatabaseRequest::CloseAll).await.unwrap();
    assert_eq!(namespace_time(), written);
}
