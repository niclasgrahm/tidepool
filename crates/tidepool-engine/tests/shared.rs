//! One engine shared by many threads, as the server's sessions share it:
//! each question is computed once, and answers are what one thread gets.

use std::sync::{Arc, Barrier};

use tidepool_config::ConfigSet;
use tidepool_engine::{Condition, Dim, Engine, Query, Selection, run};
use tidepool_expr::Scalar;
use tidepool_model::ir::{FieldRef, Model};
use tidepool_model::{Catalog, compile};
use tidepool_store::batch::{Shape, json_array};
use tidepool_store::{Op, Snapshot, Store};

const ORDERS: &str = "name: orders
mode: append
columns:
  region: { type: string }
  product: { type: string }
  amount: { type: int64 }
";

const NOTES: &str = "name: notes
mode: append
columns:
  text: { type: string }
";

const MODEL: &str = r#"version: "0.2.0"
name: shop
datasets:
  - name: orders
    source: orders
  - name: notes
    source: notes
metrics:
  - name: revenue
    expression: { dialects: [{ dialect: OSSIE_SQL_2026, expression: "SUM(orders.amount)" }] }
  - name: median_amount
    expression: { dialects: [{ dialect: OSSIE_SQL_2026, expression: "MEDIAN(orders.amount)" }] }
  - name: amounts
    expression: { dialects: [{ dialect: OSSIE_SQL_2026, expression: "COUNT(DISTINCT orders.amount)" }] }
"#;

fn model() -> Arc<Model> {
    let (set, diagnostics) = ConfigSet::from_files(vec![
        ("tables/orders.yaml".to_string(), ORDERS.to_string()),
        ("tables/notes.yaml".to_string(), NOTES.to_string()),
        ("model.ossie.yaml".to_string(), MODEL.to_string()),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    match compile(&set, &Catalog::default()) {
        (Some(compiled), _) => Arc::new(compiled.model),
        (None, d) => panic!("the model should compile: {d:?}"),
    }
}

fn append(store: &mut Store, table: &str, json: &str) -> Snapshot {
    let model = Arc::clone(store.model());
    let Some(spec) = model.table_named(table) else {
        panic!("no table {table}");
    };
    match json_array(spec, Shape::Rows, json.as_bytes()) {
        Ok(batch) => store.apply(spec.id, Op::Write, &batch),
        Err(rejected) => panic!("{rejected:?}"),
    };
    match store.publish() {
        Some(snapshot) => snapshot,
        None => panic!("expected a new epoch"),
    }
}

fn orders(from: usize, to: usize) -> String {
    let rows: Vec<String> = (from..to)
        .map(|i| {
            format!(
                r#"{{"region": "r{}", "product": "p{}", "amount": {i}}}"#,
                i % 7,
                i % 40
            )
        })
        .collect();
    format!("[{}]", rows.join(","))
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

fn metric(model: &Model, name: &str) -> Vec<tidepool_model::ir::MetricId> {
    let found: Vec<_> = model
        .metrics
        .iter()
        .filter(|m| m.name == name)
        .map(|m| m.id)
        .collect();
    assert_eq!(found.len(), 1, "no metric {name}");
    found
}

fn by_product(model: &Model, region: Option<&str>) -> Query {
    Query {
        dimensions: vec![Dim::of(field(model, "orders", "product"))],
        metrics: metric(model, "revenue"),
        selection: Selection(
            region
                .map(|r| {
                    (
                        field(model, "orders", "region"),
                        Condition::In(vec![Scalar::String(r.into())]),
                    )
                })
                .into_iter()
                .collect(),
        ),
        ..Query::default()
    }
}

#[test]
fn a_question_many_ask_at_once_is_computed_once() {
    const THREADS: usize = 8;
    let model = model();
    let mut store = Store::new(Arc::clone(&model));
    let engine = Engine::default();
    let queries: Vec<Query> = [None, Some("r1"), Some("r2")]
        .into_iter()
        .map(|region| by_product(&model, region))
        .collect();
    let mut asked = 0;
    for round in 0..10 {
        let snapshot = append(
            &mut store,
            "orders",
            &orders(round * 500, round * 500 + 500),
        );
        for query in &queries {
            let start = Barrier::new(THREADS);
            let answers = std::thread::scope(|scope| {
                let asking: Vec<_> = (0..THREADS)
                    .map(|_| {
                        scope.spawn(|| {
                            start.wait();
                            engine.run(&snapshot, query)
                        })
                    })
                    .collect();
                asking
                    .into_iter()
                    .map(|a| match a.join() {
                        Ok(Ok(answer)) => answer,
                        other => panic!("expected an answer: {other:?}"),
                    })
                    .collect::<Vec<_>>()
            });
            asked += 1;
            let alone = match run(&snapshot, query) {
                Ok(answer) => answer,
                Err(error) => panic!("{error:?}"),
            };
            assert!(answers.iter().all(|a| **a == alone));
        }
    }
    let answers = engine.answers();
    assert_eq!(answers.computed, asked, "{answers:?}");
    assert_eq!(
        answers.cached + answers.shared,
        asked * (THREADS as u64 - 1),
        "{answers:?}"
    );
}

#[test]
fn an_error_is_everyones_and_holds_nobody_up() {
    let model = model();
    let mut store = Store::new(Arc::clone(&model));
    let snapshot = append(&mut store, "orders", &orders(0, 10));
    let engine = Engine::default();
    let query = Query {
        dimensions: vec![Dim::of(field(&model, "orders", "nothing"))],
        ..Query::default()
    };
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                for _ in 0..20 {
                    assert!(engine.run(&snapshot, &query).is_err());
                }
            });
        }
    });
}

#[test]
fn small_answers_are_all_kept_whatever_their_number() {
    // more selections on screen than a count of answers would keep
    let model = model();
    let mut store = Store::new(Arc::clone(&model));
    let engine = Engine::default();
    let queries: Vec<Query> = (0..400)
        .map(|n| Query {
            selection: Selection(
                [(
                    field(&model, "orders", "amount"),
                    Condition::Range {
                        from: Some(Scalar::Int(n)),
                        to: None,
                    },
                )]
                .into(),
            ),
            ..by_product(&model, None)
        })
        .collect();
    let snapshot = append(&mut store, "orders", &orders(0, 500));
    for _ in 0..2 {
        for query in &queries {
            assert!(engine.run(&snapshot, query).is_ok());
        }
    }
    let answers = engine.answers();
    assert_eq!((answers.computed, answers.cached), (400, 400));
    assert!(engine.cache_bytes() < 64 << 20, "{}", engine.cache_bytes());
}

#[test]
fn what_an_answer_holds_on_to_counts_towards_the_budget() {
    // every value there is, kept to bring the answer up to date
    const VALUES: usize = 5000;
    let model = model();
    let mut store = Store::new(Arc::clone(&model));
    let snapshot = append(&mut store, "orders", &orders(0, VALUES));
    for name in ["median_amount", "amounts"] {
        let engine = Engine::default();
        let query = Query {
            dimensions: Vec::new(),
            metrics: metric(&model, name),
            ..Query::default()
        };
        assert!(engine.run(&snapshot, &query).is_ok());
        assert!(
            engine.cache_bytes() >= VALUES * 8,
            "{name}: {}",
            engine.cache_bytes()
        );
    }
}
