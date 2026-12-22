//! The store against the retail example's model: writes, upserts, deletes,
//! sealing, and what each snapshot sees.

use std::path::Path;
use std::sync::Arc;

use tidepool_config::ConfigSet;
use tidepool_model::ir::{Model, TableId};
use tidepool_model::{Catalog, compile};
use tidepool_store::batch::{Shape, json_array};
use tidepool_store::store::{DictId, MAX_CHUNKS};
use tidepool_store::value::Value;
use tidepool_store::{Op, Snapshot, Store};

fn model() -> Arc<Model> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/retail");
    let (set, diagnostics) = match ConfigSet::load_dir(&dir) {
        Ok(loaded) => loaded,
        Err(err) => panic!("reading the example: {err}"),
    };
    assert!(diagnostics.is_empty());
    match compile(&set, &Catalog::default()) {
        (Some(compiled), _) => Arc::new(compiled.model),
        (None, d) => panic!("the example should compile: {d:?}"),
    }
}

fn table(model: &Model, name: &str) -> TableId {
    match model.table_named(name) {
        Some(table) => table.id,
        None => panic!("no table {name}"),
    }
}

/// Decode `json` for `name` and apply it.
fn write(store: &mut Store, name: &str, op: Op, json: &str) -> tidepool_store::Applied {
    let model = Arc::clone(store.model());
    let Some(table) = model.table_named(name) else {
        panic!("no table {name}");
    };
    let shape = if op == Op::Delete {
        Shape::Keys
    } else {
        Shape::Rows
    };
    let batch = match json_array(table, shape, json.as_bytes()) {
        Ok(batch) => batch,
        Err(rejected) => panic!("{rejected:?}"),
    };
    store.apply(table.id, op, &batch)
}

fn publish(store: &mut Store) -> Snapshot {
    match store.publish() {
        Some(snapshot) => snapshot,
        None => panic!("expected a new epoch"),
    }
}

/// The newest rows of a table, as JSON values, for easy comparison.
fn rows(snapshot: &Snapshot, name: &str, limit: usize) -> Vec<Vec<serde_json::Value>> {
    snapshot
        .newest_rows(table(&snapshot.model, name), limit)
        .into_iter()
        .map(|row| row.iter().map(Value::to_json).collect())
        .collect()
}

fn customer(id: &str, region: &str) -> String {
    format!(r#"{{"customer_id": "{id}", "name": "N{id}", "region": "{region}"}}"#)
}

fn order(id: u32, customer: &str) -> String {
    format!(
        r#"{{"order_id": "o{id}", "customer_id": "{customer}", "product_id": "p1", "status": "paid", "ordered_at": "2026-10-07T12:00:00Z", "quantity": {id}, "amount": "{id}.50"}}"#
    )
}

#[test]
fn written_rows_become_visible_at_the_next_epoch() {
    let mut store = Store::new(model());
    let before = publish(&mut store);
    write(
        &mut store,
        "orders",
        Op::Write,
        &format!("[{}]", order(1, "c1")),
    );
    assert!(
        rows(&before, "orders", 10).is_empty(),
        "an old snapshot never changes"
    );

    let after = publish(&mut store);
    assert_eq!(after.epoch, before.epoch + 1);
    assert_eq!(
        rows(&after, "orders", 10),
        [[
            serde_json::json!("o1"),
            serde_json::json!("c1"),
            serde_json::json!("p1"),
            serde_json::json!("paid"),
            serde_json::json!("2026-10-07T12:00:00Z"),
            serde_json::json!(1),
            serde_json::json!("1.50"),
            serde_json::Value::Null
        ]]
    );
}

#[test]
fn publishing_without_changes_makes_no_epoch() {
    let mut store = Store::new(model());
    publish(&mut store);
    assert!(store.publish().is_none());
}

#[test]
fn an_upsert_replaces_the_row_with_the_same_key() {
    let mut store = Store::new(model());
    write(
        &mut store,
        "customers",
        Op::Write,
        &format!("[{}, {}]", customer("c1", "north"), customer("c2", "south")),
    );
    publish(&mut store);

    let applied = write(
        &mut store,
        "customers",
        Op::Write,
        &format!("[{}]", customer("c1", "east")),
    );
    assert_eq!((applied.written, applied.replaced), (1, 1));
    let snapshot = publish(&mut store);
    let customers = table(&snapshot.model, "customers");
    assert_eq!(snapshot.table(customers).map(|t| t.live_rows), Some(2));
    let regions: Vec<serde_json::Value> = rows(&snapshot, "customers", 10)
        .into_iter()
        .map(|r| r[2].clone())
        .collect();
    assert_eq!(
        regions,
        [serde_json::json!("east"), serde_json::json!("south")]
    );
}

#[test]
fn an_upsert_reports_which_columns_changed() {
    let model = model();
    let customers = model.table_named("customers").cloned();
    let Some(customers) = customers else {
        panic!("no customers")
    };
    let region = customers.column_named("region").map(|c| c.id);
    let mut store = Store::new(Arc::clone(&model));
    write(
        &mut store,
        "customers",
        Op::Write,
        &format!("[{}]", customer("c1", "north")),
    );
    publish(&mut store);

    // same values: nothing changed, not even the epoch
    write(
        &mut store,
        "customers",
        Op::Write,
        &format!("[{}]", customer("c1", "north")),
    );
    assert!(store.publish().is_none());

    write(
        &mut store,
        "customers",
        Op::Write,
        &format!("[{}]", customer("c1", "west")),
    );
    let moved = publish(&mut store);
    assert_eq!(
        moved.table(customers.id).map(|t| t.changed.clone()),
        Some(region.into_iter().collect())
    );
}

#[test]
fn an_upsert_of_what_is_stored_changes_nothing() {
    // a dimension read whole from its source and sent on a timer: the same
    // rows again and again, now and then one changed
    let mut store = Store::with_seal_rows(model(), 2);
    let all = |c2: &str| {
        format!(
            "[{}, {}, {}]",
            customer("c1", "north"),
            customer("c2", c2),
            customer("c3", "east")
        )
    };
    write(&mut store, "customers", Op::Write, &all("south"));
    let first = publish(&mut store);
    let customers = table(&first.model, "customers");
    let Some(before) = first.table(customers) else {
        panic!("no customers in the snapshot")
    };

    let applied = write(&mut store, "customers", Op::Write, &all("south"));
    assert_eq!((applied.written, applied.replaced), (0, 0));
    assert_eq!(store.visible_epoch(), first.epoch, "visible already");
    assert!(store.publish().is_none(), "nothing changed, so no epoch");
    // and the snapshot a later epoch publishes keeps the table as it was,
    // so whatever is cached about it still holds
    write(
        &mut store,
        "orders",
        Op::Write,
        &format!("[{}]", order(1, "c1")),
    );
    let later = publish(&mut store);
    match later.table(customers) {
        Some(after) => assert!(std::ptr::eq(before, after), "the same table"),
        None => panic!("no customers in the later snapshot"),
    }

    // one changed row is written; the others keep their rows
    let applied = write(&mut store, "customers", Op::Write, &all("west"));
    assert_eq!((applied.written, applied.replaced), (1, 1));
    let moved = publish(&mut store);
    assert_eq!(moved.table(customers).map(|t| t.live_rows), Some(3));
    let mut live: Vec<(serde_json::Value, serde_json::Value)> = rows(&moved, "customers", 10)
        .into_iter()
        .map(|r| (r[0].clone(), r[2].clone()))
        .collect();
    live.sort_by_key(|(id, _)| id.to_string());
    assert_eq!(
        live,
        [
            (serde_json::json!("c1"), serde_json::json!("north")),
            (serde_json::json!("c2"), serde_json::json!("west")),
            (serde_json::json!("c3"), serde_json::json!("east")),
        ]
    );

    // a NULL is a value like any other: written once, then skipped
    let null = r#"[{"customer_id": "c4", "name": "Nc4", "region": "north", "segment": null}]"#;
    assert_eq!(write(&mut store, "customers", Op::Write, null).written, 1);
    publish(&mut store);
    assert_eq!(write(&mut store, "customers", Op::Write, null).written, 0);
    assert!(store.publish().is_none());
}

#[test]
fn deletes_remove_rows_by_key_and_count_misses() {
    let mut store = Store::new(model());
    write(
        &mut store,
        "customers",
        Op::Write,
        &format!("[{}, {}]", customer("c1", "north"), customer("c2", "south")),
    );
    publish(&mut store);
    let applied = write(
        &mut store,
        "customers",
        Op::Delete,
        r#"[{"customer_id": "c1"}, {"customer_id": "nope"}]"#,
    );
    assert_eq!((applied.replaced, applied.missing), (1, 1));
    let snapshot = publish(&mut store);
    let ids: Vec<serde_json::Value> = rows(&snapshot, "customers", 10)
        .into_iter()
        .map(|r| r[0].clone())
        .collect();
    assert_eq!(ids, [serde_json::json!("c2")]);

    // a deleted key can be written again
    write(
        &mut store,
        "customers",
        Op::Write,
        &format!("[{}]", customer("c1", "east")),
    );
    let again = publish(&mut store);
    assert_eq!(rows(&again, "customers", 10).len(), 2);
}

#[test]
fn a_replace_keeps_what_it_lists_and_deletes_the_rest() {
    let mut store = Store::with_seal_rows(model(), 2);
    write(
        &mut store,
        "customers",
        Op::Write,
        &format!(
            "[{}, {}, {}]",
            customer("c1", "north"),
            customer("c2", "south"),
            customer("c3", "east")
        ),
    );
    publish(&mut store);
    // c3 is deleted already, c2 is sealed away: a replace finds them where
    // they are
    write(
        &mut store,
        "customers",
        Op::Delete,
        r#"[{"customer_id": "c3"}]"#,
    );
    write(
        &mut store,
        "customers",
        Op::Write,
        &format!("[{}]", customer("c4", "west")),
    );
    publish(&mut store);

    // c1 rewritten as it was, c2 moved, c4 left out, c5 new
    let applied = write(
        &mut store,
        "customers",
        Op::Replace,
        &format!(
            "[{}, {}, {}]",
            customer("c1", "north"),
            customer("c2", "islands"),
            customer("c5", "central")
        ),
    );
    // c1 is skipped, being as it was; c2 replaced and c4 deleted
    assert_eq!((applied.written, applied.replaced), (2, 2));
    let snapshot = publish(&mut store);
    let mut live: Vec<(serde_json::Value, serde_json::Value)> = rows(&snapshot, "customers", 10)
        .into_iter()
        .map(|r| (r[0].clone(), r[2].clone()))
        .collect();
    live.sort_by_key(|(id, _)| id.to_string());
    assert_eq!(
        live,
        [
            (serde_json::json!("c1"), serde_json::json!("north")),
            (serde_json::json!("c2"), serde_json::json!("islands")),
            (serde_json::json!("c5"), serde_json::json!("central")),
        ]
    );
    let customers = table(&snapshot.model, "customers");
    assert_eq!(snapshot.table(customers).map(|t| t.live_rows), Some(3));

    // the same contents again change nothing at all: no epoch
    let applied = write(
        &mut store,
        "customers",
        Op::Replace,
        &format!(
            "[{}, {}, {}]",
            customer("c1", "north"),
            customer("c2", "islands"),
            customer("c5", "central")
        ),
    );
    assert_eq!((applied.written, applied.replaced), (0, 0));
    assert!(
        store.publish().is_none(),
        "an unchanged replace is no epoch"
    );

    // and an empty one empties the table
    let applied = write(&mut store, "customers", Op::Replace, "[]");
    assert_eq!((applied.written, applied.replaced), (0, 3));
    let empty = publish(&mut store);
    assert_eq!(empty.table(customers).map(|t| t.live_rows), Some(0));
}

#[test]
fn sealing_keeps_every_row_and_value() {
    let mut store = Store::with_seal_rows(model(), 10);
    for batch in 0..3 {
        let orders: Vec<String> = (0..9).map(|i| order(batch * 9 + i, "c1")).collect();
        write(
            &mut store,
            "orders",
            Op::Write,
            &format!("[{}]", orders.join(",")),
        );
        publish(&mut store);
    }
    let snapshot = publish_after(&mut store);
    let orders = table(&snapshot.model, "orders");
    let Some(table) = snapshot.table(orders) else {
        panic!("no orders")
    };
    assert!(
        table.segments.iter().any(|s| s.data.sealed),
        "two chunks of 9 rows reach the 10-row threshold"
    );
    let quantities: Vec<serde_json::Value> = rows(&snapshot, "orders", 100)
        .into_iter()
        .map(|r| r[5].clone())
        .collect();
    let expected: Vec<serde_json::Value> = (0..27).rev().map(|q| serde_json::json!(q)).collect();
    assert_eq!(quantities, expected);
}

/// Publish whatever is pending, or reuse the current state.
fn publish_after(store: &mut Store) -> Snapshot {
    write(
        store,
        "products",
        Op::Write,
        r#"[{"product_id": "p1", "name": "Bike", "category": "bikes", "list_price": "100"}]"#,
    );
    publish(store)
}

#[test]
fn a_delete_in_a_sealed_segment_leaves_older_snapshots_alone() {
    let mut store = Store::with_seal_rows(model(), 2);
    write(
        &mut store,
        "customers",
        Op::Write,
        &format!(
            "[{}, {}, {}]",
            customer("c1", "n"),
            customer("c2", "s"),
            customer("c3", "e")
        ),
    );
    let before = publish(&mut store);
    let customers = table(&before.model, "customers");
    let version = |s: &Snapshot| s.table(customers).map(|t| t.segments[0].version);
    assert!(
        before
            .table(customers)
            .is_some_and(|t| t.segments[0].data.sealed)
    );

    write(
        &mut store,
        "customers",
        Op::Delete,
        r#"[{"customer_id": "c2"}]"#,
    );
    let after = publish(&mut store);
    assert_eq!(rows(&before, "customers", 10).len(), 3);
    assert_eq!(rows(&after, "customers", 10).len(), 2);
    assert_ne!(
        version(&before),
        version(&after),
        "a changed delete bitmap is a new version"
    );
}

#[test]
fn many_small_chunks_are_sealed_together() {
    let mut store = Store::new(model());
    for i in 0..=u32::try_from(MAX_CHUNKS).unwrap_or(64) {
        write(
            &mut store,
            "orders",
            Op::Write,
            &format!("[{}]", order(i, "c1")),
        );
        publish(&mut store);
    }
    let snapshot = publish_after(&mut store);
    let orders = table(&snapshot.model, "orders");
    let segments = snapshot.table(orders).map_or(0, |t| t.segments.len());
    assert!(segments <= 2, "{segments} segments");
    assert_eq!(rows(&snapshot, "orders", 1000).len(), MAX_CHUNKS + 1);
}

/// The segments of `name`, as (first row, rows, sealed).
fn shape(snapshot: &Snapshot, name: &str) -> Vec<(u64, u32, bool)> {
    snapshot
        .table(table(&snapshot.model, name))
        .map(|t| {
            t.segments
                .iter()
                .map(|s| (s.data.start, s.data.rows, s.data.sealed))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_table_written_a_row_at_a_time_ends_up_in_few_segments() {
    let mut store = Store::with_seal_rows(model(), 1000);
    let mut most = 0;
    for i in 0..500 {
        let row = customer(&format!("c{i}"), "Nordics");
        write(&mut store, "customers", Op::Write, &format!("[{row}]"));
        let snapshot = publish(&mut store);
        most = most.max(shape(&snapshot, "customers").len());
    }
    // one sealed segment per MAX_CHUNKS epochs would be over 70
    assert!(most <= MAX_CHUNKS + 8, "{most} segments");
    let snapshot = publish_after(&mut store);
    assert_eq!(rows(&snapshot, "customers", 1000).len(), 500);
    // merging kept row ids: the segments still meet end to end
    let mut next = 0;
    for (start, rows, _) in shape(&snapshot, "customers") {
        assert_eq!(start, next);
        next += u64::from(rows);
    }
}

#[test]
fn a_segment_with_no_rows_left_is_dropped_once_readers_saw_it_empty() {
    let mut store = Store::with_seal_rows(model(), 2);
    let both = |region: &str| format!("[{},{}]", customer("a", region), customer("b", region));
    write(&mut store, "customers", Op::Write, &both("Nordics"));
    let _ = publish(&mut store);
    write(&mut store, "customers", Op::Write, &both("DACH"));
    let seen = publish(&mut store);
    // both rows of the first are replaced: still there, for readers to
    // take the rows out of what they keep
    assert_eq!(shape(&seen, "customers"), [(0, 2, true), (2, 2, true)]);
    write(&mut store, "customers", Op::Write, &both("Benelux"));
    let next = publish(&mut store);
    assert_eq!(shape(&next, "customers"), [(2, 2, true), (4, 2, true)]);
    // rows are still found by key, and new ones still get new ids
    write(
        &mut store,
        "customers",
        Op::Delete,
        r#"[{"customer_id":"a"}]"#,
    );
    let last = publish(&mut store);
    assert_eq!(rows(&last, "customers", 10).len(), 1);
}

#[test]
fn the_last_segment_stays_even_with_no_rows_left() {
    let mut store = Store::with_seal_rows(model(), 2);
    for pair in [["a", "b"], ["c", "d"]] {
        let rows = pair.map(|id| customer(id, "Nordics")).join(",");
        write(&mut store, "customers", Op::Write, &format!("[{rows}]"));
        let _ = publish(&mut store);
    }
    let gone = |store: &mut Store, id: &str| {
        let key = format!(r#"[{{"customer_id":"{id}"}}]"#);
        write(store, "customers", Op::Delete, &key);
    };
    gone(&mut store, "c");
    gone(&mut store, "d");
    let _ = publish(&mut store);
    gone(&mut store, "a");
    // row ids go on from its end, also in a store restored from this
    assert_eq!(
        shape(&publish(&mut store), "customers"),
        [(0, 2, true), (2, 2, true)]
    );
}

#[test]
fn joined_columns_share_one_dictionary() {
    let mut store = Store::new(model());
    write(
        &mut store,
        "customers",
        Op::Write,
        &format!("[{}]", customer("c9", "north")),
    );
    write(
        &mut store,
        "orders",
        Op::Write,
        &format!("[{}]", order(1, "c9")),
    );
    let snapshot = publish(&mut store);
    let model = Arc::clone(&snapshot.model);
    let column = |table: &str, column: &str| {
        model
            .table_named(table)
            .and_then(|t| t.column_named(column))
            .and_then(|c| c.key_domain)
    };
    let domain = column("orders", "customer_id");
    assert!(domain.is_some());
    assert_eq!(domain, column("customers", "customer_id"));
    let Some(domain) = domain else { return };
    // one value, written through both tables, is one code
    assert_eq!(
        snapshot
            .dicts
            .get(&DictId::Domain(domain))
            .map(tidepool_store::dict::DictSnapshot::len),
        Some(1)
    );
}

fn order_at(id: u32, at: &str) -> String {
    format!(
        r#"{{"order_id":"o{id}","customer_id":"c1","product_id":"p1","status":"paid","ordered_at":"{at}","quantity":1,"amount":"1.00"}}"#
    )
}

#[test]
fn retention_drops_sealed_segments_older_than_the_window() {
    // orders keep 730 days of `ordered_at`
    let mut store = Store::with_seal_rows(model(), 4);
    let old: Vec<String> = (0..4)
        .map(|i| order_at(i, "2020-01-01T00:00:00Z"))
        .collect();
    write(
        &mut store,
        "orders",
        Op::Write,
        &format!("[{}]", old.join(",")),
    );
    let _ = publish(&mut store);
    let recent: Vec<String> = (4..8)
        .map(|i| order_at(i, "2026-09-01T00:00:00Z"))
        .collect();
    write(
        &mut store,
        "orders",
        Op::Write,
        &format!("[{}]", recent.join(",")),
    );
    let _ = publish(&mut store);

    let now = std::time::UNIX_EPOCH + std::time::Duration::from_hours(497_500); // 2026-10
    assert_eq!(store.expire(now), 4);
    let snapshot = publish(&mut store);
    let orders = table(&snapshot.model, "orders");
    assert_eq!(snapshot.table(orders).map(|t| t.live_rows), Some(4));
    // nothing more to do the second time
    assert_eq!(store.expire(now), 0);
}

#[test]
fn merging_never_spans_much_of_the_retention() {
    // orders keep 730 days: a segment may be merged across 45 of them
    let mut store = Store::with_seal_rows(model(), 1000);
    let written = |store: &mut Store, from: u32, at: &str| {
        let mut last = None;
        for i in from..from + 40 {
            write(
                store,
                "orders",
                Op::Write,
                &format!("[{}]", order_at(i, at)),
            );
            last = Some(publish(store));
        }
        last.unwrap_or_else(|| panic!("nothing written"))
    };
    let january = shape(&written(&mut store, 0, "2026-01-01T00:00:00Z"), "orders");
    let snapshot = written(&mut store, 100, "2026-06-01T00:00:00Z");
    let june = shape(&snapshot, "orders");
    let orders = snapshot
        .table(table(&snapshot.model, "orders"))
        .unwrap_or_else(|| panic!("no orders"));
    let column = orders
        .layouts
        .iter()
        .position(|l| l.name == "ordered_at")
        .unwrap_or_else(|| panic!("no ordered_at"));
    // January's sealed rows were merged with each other, and only once
    // (its last chunks seal together with June's first) with June's
    assert!(january.len() <= MAX_CHUNKS + 6, "{january:?}");
    assert!(june.len() <= MAX_CHUNKS + 12, "{june:?}");
    let mixed = orders
        .segments
        .iter()
        .filter(|s| s.data.sealed)
        .filter(|s| s.data.columns[column].range().is_some_and(|(a, b)| a < b))
        .map(|s| s.data.rows as usize)
        .sum::<usize>();
    assert!(
        mixed <= MAX_CHUNKS + 1,
        "{mixed} rows sealed across the gap"
    );
}

#[test]
fn the_writer_recovers_its_data_directory() {
    use tidepool_store::{WriterConfig, spawn};
    let dir = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(err) => panic!("{err}"),
    };
    let config = WriterConfig {
        data: Some(dir.path().to_path_buf()),
        ..WriterConfig::default()
    };
    let runtime = match tokio::runtime::Builder::new_current_thread().build() {
        Ok(runtime) => runtime,
        Err(err) => panic!("{err}"),
    };
    let model = model();
    let orders = table(&model, "orders");
    {
        let (writer, thread) = match spawn(
            tidepool_store::ModelVersion::initial(Arc::clone(&model)),
            config.clone(),
        ) {
            Ok(started) => started,
            Err(err) => panic!("{err}"),
        };
        let spec = model
            .table_named("orders")
            .unwrap_or_else(|| panic!("no orders"));
        let body = format!(
            "[{},{}]",
            order_at(1, "2026-09-01T00:00:00Z"),
            order_at(2, "2026-09-01T00:00:00Z")
        );
        let batch =
            json_array(spec, Shape::Rows, body.as_bytes()).unwrap_or_else(|r| panic!("{r:?}"));
        let receipt = writer
            .apply(orders, Op::Write, batch, None, None)
            .unwrap_or_else(|_| panic!("busy"));
        // acknowledged means logged
        let receipt = runtime
            .block_on(receipt)
            .unwrap_or_else(|_| panic!("stopped"));
        assert_eq!(receipt.applied.written, 2);
        drop(writer);
        let _ = thread.join();
    }
    let (writer, _thread) = match spawn(
        tidepool_store::ModelVersion::initial(Arc::clone(&model)),
        config,
    ) {
        Ok(started) => started,
        Err(err) => panic!("{err}"),
    };
    assert_eq!(
        writer.snapshot().table(orders).map(|t| t.live_rows),
        Some(2)
    );
}

#[test]
fn the_writer_refuses_a_batch_with_too_many_new_values() {
    use tidepool_store::{WriterConfig, spawn};
    let runtime = match tokio::runtime::Builder::new_current_thread().build() {
        Ok(runtime) => runtime,
        Err(err) => panic!("{err}"),
    };
    let model = model();
    let orders = table(&model, "orders");
    let spec = model
        .table_named("orders")
        .unwrap_or_else(|| panic!("no orders"));
    let (writer, _thread) = match spawn(
        tidepool_store::ModelVersion::initial(Arc::clone(&model)),
        WriterConfig::default(),
    ) {
        Ok(started) => started,
        Err(err) => panic!("{err}"),
    };
    let write = |rows: &str, max: Option<u64>| {
        let batch =
            json_array(spec, Shape::Rows, rows.as_bytes()).unwrap_or_else(|r| panic!("{r:?}"));
        let receipt = writer
            .apply(orders, Op::Write, batch, None, max)
            .unwrap_or_else(|_| panic!("busy"));
        runtime
            .block_on(receipt)
            .unwrap_or_else(|_| panic!("stopped"))
    };
    let at = "2026-09-01T00:00:00Z";
    // the first order adds its customer, product and status (the id, time
    // and numbers are plain, with no dictionary)
    let first = write(&format!("[{}]", order_at(1, at)), Some(10));
    assert_eq!((first.applied.written, first.new_values), (1, 3));
    // the same values again add nothing, so a limit of 0 lets them through
    let again = write(&format!("[{}]", order_at(2, at)), Some(0));
    assert_eq!(
        (again.applied.written, again.new_values, again.refused),
        (1, 0, None)
    );
    // two new customers over a limit of 1: refused whole
    let rows = format!(
        "[{},{}]",
        order_at(3, at).replace("\"c1\"", "\"c2\""),
        order_at(4, at).replace("\"c1\"", "\"c3\"")
    );
    let refused = write(&rows, Some(1));
    assert_eq!(refused.refused, Some(("customer_id".to_string(), 2)));
    assert_eq!(refused.applied.written, 0);
    // and without a limit they go in
    assert_eq!(write(&rows, None).applied.written, 2);
}

#[test]
fn retention_reads_dictionary_encoded_dates() {
    // dates are dictionary-encoded unless the file says otherwise
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/retail/tidepool.yaml");
    let project = std::fs::read_to_string(dir).unwrap_or_default();
    let days = "name: days\nmode: append\nevent_time: day\nretention: 30d\ncolumns:\n  day: { type: date, nullable: true }\n  n: { type: int32 }\n";
    let (set, _) = ConfigSet::from_files(vec![
        ("tidepool.yaml".to_string(), project),
        ("tables/days.yaml".to_string(), days.to_string()),
    ]);
    let model = match compile(&set, &Catalog::default()) {
        (Some(compiled), _) => Arc::new(compiled.model),
        (None, d) => panic!("the table should compile: {d:?}"),
    };
    let mut store = Store::with_seal_rows(model, 3);
    for rows in [
        // the newest day first, so codes aren't in the order of the days
        r#"[{"day":"2026-09-30","n":1},{"day":"2026-09-29","n":2},{"day":"2020-01-01","n":3}]"#,
        r#"[{"day":"2020-01-01","n":4},{"day":null,"n":5},{"day":"2020-01-02","n":6}]"#,
        r#"[{"day":null,"n":7},{"day":null,"n":8},{"day":null,"n":9}]"#,
    ] {
        write(&mut store, "days", Op::Write, rows);
        let _ = publish(&mut store);
    }
    let now = std::time::UNIX_EPOCH + std::time::Duration::from_hours(497_500); // 2026-10
    // only the second segment is past the window whole; one without any
    // time isn't known to be
    assert_eq!(store.expire(now), 3);
    assert_eq!(store.expire(now), 0);
    let left: Vec<_> = rows(&publish(&mut store), "days", 10)
        .into_iter()
        .map(|row| row[1].clone())
        .collect();
    assert_eq!(left, [9, 8, 7, 3, 2, 1]);
}

#[test]
fn epochs_are_published_while_the_queue_never_empties() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use tidepool_store::writer::QUEUE;
    use tidepool_store::{WriterConfig, spawn};
    let runtime = match tokio::runtime::Builder::new_current_thread().build() {
        Ok(runtime) => runtime,
        Err(err) => panic!("{err}"),
    };
    let model = model();
    let orders = table(&model, "orders");
    let spec = model
        .table_named("orders")
        .unwrap_or_else(|| panic!("no orders"));
    // an epoch is due after every burst, however fast the machine is
    let (writer, _thread) = match spawn(
        tidepool_store::ModelVersion::initial(Arc::clone(&model)),
        WriterConfig {
            epoch_interval: std::time::Duration::from_nanos(1),
            ..WriterConfig::default()
        },
    ) {
        Ok(started) => started,
        Err(err) => panic!("{err}"),
    };
    let body: Vec<String> = (0..50)
        .map(|i| order_at(i, "2026-09-01T00:00:00Z"))
        .collect();
    let batch = json_array(
        spec,
        Shape::Rows,
        format!("[{}]", body.join(",")).as_bytes(),
    )
    .unwrap_or_else(|r| panic!("{r:?}"));
    let queue = u64::try_from(QUEUE).unwrap_or(u64::MAX);
    let bursts = 20;
    let before = writer.snapshot().epoch;
    let accepted = AtomicU64::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while accepted.load(Ordering::Relaxed) < bursts * queue {
                    // busy: the queue is full, which is the point
                    if writer
                        .apply(orders, Op::Write, batch.clone(), None, None)
                        .is_ok()
                    {
                        accepted.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });
    let after = runtime
        .block_on(writer.publish())
        .unwrap_or_else(|_| panic!("stopped"));
    // a burst is at most a full queue, and an epoch goes between two of them
    let published = after - before;
    assert!(published >= bursts, "{published} epochs in {bursts} bursts");
}
