//! Text search and `rows` (plan §5.7) on a small log model: every path
//! (fast, general, cached and kept up to date) gives the same answer, and
//! that answer is the one written out here.

use std::sync::Arc;

use tidepool_config::ConfigSet;
use tidepool_engine::{
    Condition, Engine, Needle, Query, RowsQuery, Selection, rows, rows_general, run, run_general,
};
use tidepool_expr::Scalar;
use tidepool_model::ir::{FieldRef, Model};
use tidepool_model::{Catalog, compile};
use tidepool_store::batch::{Shape, json_array};
use tidepool_store::{Op, Snapshot, Store};

const LOGS: &str = "name: logs
mode: upsert
primary_key: [id]
columns:
  id: { type: int64, encoding: dict }
  level: { type: string }
  service: { type: string, nullable: true }
  message: { type: string, encoding: plain, nullable: true }
";

const SERVICES: &str = "name: services
mode: upsert
primary_key: [key]
columns:
  key: { type: string }
  team: { type: string }
";

const MODEL: &str = r#"version: "0.2.0"
name: logs
datasets:
  - name: logs
    source: logs
  - name: services
    source: services
relationships:
  - name: logs_service
    from: logs
    to: services
    from_columns: [service]
    to_columns: [key]
metrics:
  - name: lines
    expression: { dialects: [{ dialect: OSSIE_SQL_2026, expression: "COUNT(*)" }] }
    custom_extensions:
      - vendor_name: TIDEPOOL
        data: '{"table": "logs"}'
"#;

fn model() -> Arc<Model> {
    let (set, diagnostics) = ConfigSet::from_files(vec![
        ("tables/logs.yaml".to_string(), LOGS.to_string()),
        ("tables/services.yaml".to_string(), SERVICES.to_string()),
        ("model.ossie.yaml".to_string(), MODEL.to_string()),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    match compile(&set, &Catalog::default()) {
        (Some(compiled), _) => Arc::new(compiled.model),
        (None, d) => panic!("the log model should compile: {d:?}"),
    }
}

fn write(store: &mut Store, table: &str, op: Op, json: &str) {
    let model = Arc::clone(store.model());
    let Some(spec) = model.table_named(table) else {
        panic!("no table {table}");
    };
    let shape = if op == Op::Delete {
        Shape::Keys
    } else {
        Shape::Rows
    };
    let batch = match json_array(spec, shape, json.as_bytes()) {
        Ok(batch) => batch,
        Err(rejected) => panic!("{rejected:?}"),
    };
    store.apply(spec.id, op, &batch);
}

fn publish(store: &mut Store) -> Snapshot {
    match store.publish() {
        Some(snapshot) => snapshot,
        None => panic!("expected a new epoch"),
    }
}

fn field(model: &Model, table: &str, name: &str) -> FieldRef {
    match model.table_named(table) {
        Some(t) => FieldRef {
            table: t.id,
            field: name.to_string(),
        },
        None => panic!("no table {table}"),
    }
}

fn contains(text: &str) -> Condition {
    Condition::Contains(Arc::new(Needle::new(text)))
}

/// Lines `from..to`: every seventh times out, every fifth is an error.
fn lines(from: i64, to: i64) -> String {
    let rows: Vec<String> = (from..to)
        .map(|i| {
            let level = if i % 5 == 0 { "ERROR" } else { "LOG" };
            let service = ["api", "db", "worker"][usize::try_from(i % 3).unwrap_or(0)];
            let message = match i {
                _ if i % 11 == 0 => "null".to_string(),
                _ if i % 7 == 0 => format!("\"canceling statement {i} due to Lock Timeout\""),
                _ => format!("\"statement {i} took {} ms\"", i * 3),
            };
            format!(
                r#"{{"id": {i}, "level": "{level}", "service": "{service}", "message": {message}}}"#
            )
        })
        .collect();
    format!("[{}]", rows.join(", "))
}

fn ids(result: &tidepool_engine::ResultSet) -> Vec<i64> {
    result
        .rows
        .iter()
        .map(|row| match row.first() {
            Some(Scalar::Int(id)) => *id,
            other => panic!("expected an id first, got {other:?}"),
        })
        .collect()
}

/// The rows every way they're computed, which must agree.
fn agreed(snapshot: &Snapshot, engine: &Engine, query: &RowsQuery) -> Vec<i64> {
    let fast = match rows(snapshot, query) {
        Ok(r) => r,
        Err(e) => panic!("rows: {e}"),
    };
    let general = match rows_general(snapshot, query) {
        Ok(r) => r,
        Err(e) => panic!("rows the general way: {e}"),
    };
    let cached = match engine.rows(snapshot, query) {
        Ok(r) => r,
        Err(e) => panic!("rows cached: {e}"),
    };
    assert_eq!(fast, general, "fast and general rows differ");
    assert_eq!(fast, *cached, "fast and cached rows differ");
    ids(&fast)
}

/// What `rows` must answer: the newest `limit` ids passing `keep`.
fn expected(live: &[i64], limit: usize, keep: impl Fn(i64) -> bool) -> Vec<i64> {
    live.iter()
        .rev()
        .copied()
        .filter(|i| keep(*i))
        .take(limit)
        .collect()
}

fn timeout(i: i64) -> bool {
    i % 7 == 0 && i % 11 != 0
}

#[test]
fn rows_are_the_newest_that_pass_and_stay_so_as_data_arrives() {
    let model = model();
    let mut store = Store::with_seal_rows(Arc::clone(&model), 40);
    write(
        &mut store,
        "services",
        Op::Write,
        r#"[{"key": "api", "team": "web"}, {"key": "db", "team": "data"}, {"key": "worker", "team": "web"}]"#,
    );
    let engine = Engine::default();
    let id = field(&model, "logs", "id");
    let message = field(&model, "logs", "message");
    let level = field(&model, "logs", "level");
    let team = field(&model, "services", "team");
    let query = |selection: Selection, limit| RowsQuery {
        fields: vec![id.clone(), message.clone(), team.clone()],
        selection,
        limit,
    };
    let search = |text: &str| Selection([(message.clone(), contains(text))].into_iter().collect());

    let mut live: Vec<i64> = Vec::new();
    for (round, (from, to)) in [(0, 30), (30, 95), (95, 96), (96, 260)]
        .into_iter()
        .enumerate()
    {
        write(&mut store, "logs", Op::Write, &lines(from, to));
        live.extend(from..to);
        // the second round deletes some timed-out lines already shown
        if round == 2 {
            write(
                &mut store,
                "logs",
                Op::Delete,
                r#"[{"id": 91}, {"id": 84}, {"id": 7}]"#,
            );
            live.retain(|i| ![91, 84, 7].contains(i));
        }
        let snapshot = publish(&mut store);

        // a phrase in other case, in a plain column
        assert_eq!(
            agreed(&snapshot, &engine, &query(search("lock timeout"), 4)),
            expected(&live, 4, timeout),
            "round {round}"
        );
        // more than there are: every one
        assert_eq!(
            agreed(&snapshot, &engine, &query(search("LOCK"), 1000)),
            expected(&live, 1000, timeout),
            "round {round}"
        );
        // no selection: the newest rows
        assert_eq!(
            agreed(&snapshot, &engine, &query(Selection::default(), 3)),
            expected(&live, 3, |_| true),
            "round {round}"
        );
        // with a dictionary condition, and a search of a related field
        let mut both = search("timeout");
        both.0.insert(level.clone(), contains("err"));
        both.0.insert(team.clone(), contains("WE"));
        assert_eq!(
            agreed(&snapshot, &engine, &query(both, 2)),
            expected(&live, 2, |i| timeout(i) && i % 5 == 0 && i % 3 != 1),
            "round {round}"
        );
        // nothing matches
        assert_eq!(
            agreed(&snapshot, &engine, &query(search("deadlock"), 5)),
            Vec::<i64>::new()
        );
    }
}

#[test]
fn a_search_is_a_selection_for_every_metric() {
    let model = model();
    let mut store = Store::with_seal_rows(Arc::clone(&model), 25);
    write(&mut store, "logs", Op::Write, &lines(0, 120));
    let first = publish(&mut store);
    write(&mut store, "logs", Op::Write, &lines(120, 300));
    let second = publish(&mut store);
    let Some(lines_metric) = model.metrics.iter().find(|m| m.name == "lines") else {
        panic!("the model has `lines`");
    };
    let message = field(&model, "logs", "message");
    let engine = Engine::default();
    // typing: each needle narrows the one before
    for (snapshot, upto) in [(&first, 120), (&second, 300)] {
        for text in ["t", "ti", "tim", "TIMEOUT", "timeouts", "", "1 "] {
            let query = Query {
                metrics: vec![lines_metric.id],
                selection: Selection([(message.clone(), contains(text))].into_iter().collect()),
                ..Query::default()
            };
            let expected = (0..upto)
                .filter(|i| i % 11 != 0)
                .filter(|i| {
                    let line = if i % 7 == 0 {
                        format!("canceling statement {i} due to Lock Timeout")
                    } else {
                        format!("statement {i} took {} ms", i * 3)
                    };
                    line.to_ascii_lowercase()
                        .contains(&text.to_ascii_lowercase())
                })
                .count();
            let want = vec![vec![Scalar::Int(i64::try_from(expected).unwrap_or(0))]];
            for (path, answer) in [
                ("fast", run(snapshot, &query)),
                ("general", run_general(snapshot, &query)),
                (
                    "cached",
                    engine.run(snapshot, &query).map(Arc::unwrap_or_clone),
                ),
            ] {
                match answer {
                    Ok(answer) => assert_eq!(answer.rows, want, "{path}, `{text}`"),
                    Err(e) => panic!("{path}: {e}"),
                }
            }
        }
    }
}

#[test]
fn a_fields_values_are_kept_while_the_tables_they_come_from_are_unchanged() {
    let model = model();
    let mut store = Store::new(Arc::clone(&model));
    write(
        &mut store,
        "services",
        Op::Write,
        r#"[{"key": "api", "team": "core"}, {"key": "web", "team": "front"}]"#,
    );
    write(&mut store, "logs", Op::Write, &lines(0, 40));
    let engine = Engine::default();
    let values = |snapshot: &Snapshot, at: &FieldRef, selection: &Selection| {
        let kept = match engine.values(snapshot, at, selection) {
            Ok(kept) => kept,
            Err(error) => panic!("{error:?}"),
        };
        match tidepool_engine::values(snapshot, at, selection) {
            Ok(fresh) => assert_eq!(*kept, fresh),
            Err(error) => panic!("{error:?}"),
        }
        kept
    };
    let level = field(&model, "logs", "level");
    let team = field(&model, "services", "team");
    let none = Selection::default();
    let core = Selection(
        [(
            team.clone(),
            Condition::In(vec![Scalar::String("core".into())]),
        )]
        .into(),
    );
    let before = publish(&mut store);
    let [levels, core_levels, teams] = [(&level, &none), (&level, &core), (&team, &none)]
        .map(|(at, selection)| values(&before, at, selection));
    // a selection on a table this one can't reach changes nothing here, so
    // it's the same question
    let errors = Selection(
        [(
            level.clone(),
            Condition::In(vec![Scalar::String("error".into())]),
        )]
        .into(),
    );
    assert!(Arc::ptr_eq(&teams, &values(&before, &team, &errors)));

    // a service moves team: the lines per level are the same ones, those of
    // the core team aren't
    write(
        &mut store,
        "services",
        Op::Write,
        r#"[{"key": "web", "team": "core"}]"#,
    );
    let after = publish(&mut store);
    assert!(Arc::ptr_eq(&levels, &values(&after, &level, &none)));
    assert!(!Arc::ptr_eq(&core_levels, &values(&after, &level, &core)));
    assert!(!Arc::ptr_eq(&teams, &values(&after, &team, &none)));
}

#[test]
fn join_columns_past_their_budget_go_within_an_epoch_too() {
    let model = model();
    let mut store = Store::new(Arc::clone(&model));
    write(
        &mut store,
        "services",
        Op::Write,
        r#"[{"key": "api", "team": "core"}, {"key": "web", "team": "front"}]"#,
    );
    write(&mut store, "logs", Op::Write, &lines(0, 40));
    let snapshot = publish(&mut store);
    let lines_by = |table: &str, name: &str| Query {
        dimensions: vec![tidepool_engine::Dim::of(field(&model, table, name))],
        metrics: model.metrics.iter().map(|m| m.id).collect(),
        ..Query::default()
    };
    for (budget, kept) in [(1 << 20, true), (0, false)] {
        let engine = Engine::new(budget);
        assert!(engine.run(&snapshot, &lines_by("services", "team")).is_ok());
        assert!(engine.join_bytes() > 0, "read through the relationship");
        // nobody publishes: the next question is what finds it too much
        assert!(engine.run(&snapshot, &lines_by("logs", "level")).is_ok());
        assert_eq!(engine.join_bytes() > 0, kept);
    }
}

#[test]
fn answers_that_cant_be_brought_up_to_date_are_let_go() {
    // the same questions, then two epochs that changed their own table or the
    // one they read through a relationship, with one of them asked again in
    // between: the others' map is then older than any kept
    let held = |table: &str, changes: [&str; 2]| {
        let model = model();
        let mut store = Store::new(Arc::clone(&model));
        write(
            &mut store,
            "services",
            Op::Write,
            r#"[{"key": "api", "team": "core"}, {"key": "web", "team": "front"}]"#,
        );
        write(&mut store, "logs", Op::Write, &lines(0, 40));
        let snapshot = publish(&mut store);
        let engine = Engine::default();
        let by = |table: &str, name: &str, from: i64| Query {
            dimensions: vec![tidepool_engine::Dim::of(field(&model, table, name))],
            metrics: model.metrics.iter().map(|m| m.id).collect(),
            selection: Selection(
                [(
                    field(&model, "logs", "id"),
                    Condition::Range {
                        from: Some(Scalar::Int(from)),
                        to: None,
                    },
                )]
                .into(),
            ),
            ..Query::default()
        };
        for from in 0..30 {
            assert!(engine.run(&snapshot, &by("services", "team", from)).is_ok());
        }
        drop(snapshot);
        for (change, again) in changes
            .into_iter()
            .zip([("services", "team"), ("logs", "level")])
        {
            write(&mut store, table, Op::Write, change);
            let snapshot = publish(&mut store);
            assert!(engine.run(&snapshot, &by(again.0, again.1, 0)).is_ok());
        }
        engine.cache_bytes()
    };
    let kept = held("logs", [&lines(40, 41), &lines(41, 42)]);
    let changes = ["core", "front"].map(|t| format!(r#"[{{"key": "web", "team": "{t}"}}]"#));
    let let_go = held("services", [&changes[0], &changes[1]]);
    assert!(let_go * 4 < kept, "{let_go} of {kept} bytes left");
}

#[test]
fn rows_that_went_with_their_segment_leave_a_kept_answer() {
    let model = model();
    let mut store = Store::with_seal_rows(Arc::clone(&model), 20);
    for from in [0, 20, 40] {
        write(&mut store, "logs", Op::Write, &lines(from, from + 20));
        let _ = publish(&mut store);
    }
    let Some(metric) = model.metrics.iter().find(|m| m.name == "lines") else {
        panic!("the model has `lines`");
    };
    let query = Query {
        metrics: vec![metric.id],
        ..Query::default()
    };
    let keys = |from: i64, to: i64| {
        let keys: Vec<String> = (from..to).map(|i| format!(r#"{{"id":{i}}}"#)).collect();
        format!("[{}]", keys.join(","))
    };
    write(&mut store, "logs", Op::Delete, &keys(0, 5));
    let before = publish(&mut store);
    // one engine sees every epoch, the other none of those in between
    let (every, some) = (Engine::default(), Engine::default());
    let count = |engine: &Engine, snapshot: &Snapshot| match engine.run(snapshot, &query) {
        Ok(answer) => answer.rows.clone(),
        Err(e) => panic!("{e}"),
    };
    assert_eq!(count(&every, &before), vec![vec![Scalar::Int(55)]]);
    assert_eq!(count(&some, &before), vec![vec![Scalar::Int(55)]]);
    write(&mut store, "logs", Op::Delete, &keys(5, 20));
    let emptied = publish(&mut store);
    assert_eq!(count(&every, &emptied), vec![vec![Scalar::Int(40)]]);
    write(&mut store, "logs", Op::Write, &lines(60, 61));
    let dropped = publish(&mut store);
    let first = dropped
        .tables
        .values()
        .filter_map(|t| t.segments.first())
        .map(|s| s.data.start)
        .max();
    assert_eq!(first, Some(20), "the empty segment is gone");
    assert_eq!(count(&every, &dropped), vec![vec![Scalar::Int(41)]]);
    assert_eq!(count(&some, &dropped), vec![vec![Scalar::Int(41)]]);
}
