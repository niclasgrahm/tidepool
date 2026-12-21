//! Query execution: plan a query against the model, scan the snapshot, and
//! return grouped, combined, sorted metric values.
//!
//! [`run`] is the whole surface. Correct before fast: results are checked
//! against DuckDB by `tidepool-oracle`, and every optimisation must keep that
//! green.

mod assoc;
mod cache;
mod compute;
mod derived;
mod exec;
mod fast;
mod flight;
pub mod hierarchy;
mod lru;
mod plan;
pub mod query;
mod rows;
mod stats;
mod text;
mod values;
mod window;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tidepool_expr::Scalar;
use tidepool_model::ir::FieldRef;
use tidepool_store::Snapshot;

pub use query::{
    Condition, Dim, Order, Query, QueryError, Relative, ResultColumn, ResultSet, Role, Selection,
    ValueSet,
};
pub use rows::{MAX_ROWS, RowsQuery, rows, rows_general};

/// [`relevant`] for a `rows` query.
pub use rows::relevant as rows_relevant;
pub use text::Needle;
pub use values::Values;

/// Answer `query` from `snapshot`.
///
/// # Errors
/// The query refers to something the model doesn't have, groups a metric by
/// a field its table can't reach, or uses something not supported yet.
pub fn run(snapshot: &Snapshot, query: &Query) -> Result<ResultSet, QueryError> {
    answer(snapshot, query, true, None)
}

/// [`run`] without the columnar fast path: every value is decoded and
/// evaluated the general way. For checking the two agree.
///
/// # Errors
/// As [`run`].
pub fn run_general(snapshot: &Snapshot, query: &Query) -> Result<ResultSet, QueryError> {
    answer(snapshot, query, false, None)
}

/// The engine with its caches (plan §6.5): what a server keeps for its
/// lifetime and every query goes through. Answers are always the same as
/// [`run`]'s; only how much is recomputed differs.
///
/// Shared by every thread that has a question: the same one asked by several
/// at once is computed by the first, and the others wait for its answer.
pub struct Engine {
    caches: cache::Caches,
    answering: flight::Flights<Arc<ResultSet>>,
    listing: flight::Flights<Arc<Values>>,
    counts: Counts,
}

#[derive(Default)]
struct Counts {
    cached: AtomicU64,
    shared: AtomicU64,
    computed: AtomicU64,
}

/// How an [`Engine`]'s answers were come by, since it was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Answers {
    /// Found in a cache.
    pub cached: u64,
    /// Being computed for someone else already.
    pub shared: u64,
    /// Computed, or brought up to date.
    pub computed: u64,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new(1 << 30)
    }
}

impl Engine {
    /// An engine whose join columns may hold up to `join_budget` bytes.
    #[must_use]
    pub fn new(join_budget: usize) -> Self {
        Self {
            caches: cache::Caches::new(join_budget),
            answering: flight::Flights::default(),
            listing: flight::Flights::default(),
            counts: Counts::default(),
        }
    }

    /// The answer `find` has kept, or the one being computed for `query` as
    /// of `epoch`, or `compute`'s, which it keeps where `find` looks.
    fn once<T: Clone>(
        &self,
        flights: &flight::Flights<T>,
        epoch: u64,
        query: &str,
        find: impl Fn() -> Option<T>,
        compute: impl FnOnce() -> Result<T, QueryError>,
    ) -> Result<T, QueryError> {
        let count = |n: &AtomicU64| n.fetch_add(1, Ordering::Relaxed);
        if let Some(answer) = find() {
            count(&self.counts.cached);
            return Ok(answer);
        }
        let lead = match flights.join(epoch, query) {
            flight::Turn::Landed(answer) => {
                count(&self.counts.shared);
                return Ok(answer);
            }
            flight::Turn::Lead(lead) => {
                // the one before may have landed since we looked
                if let Some(answer) = find() {
                    count(&self.counts.cached);
                    lead.land(answer.clone());
                    return Ok(answer);
                }
                Some(lead)
            }
            flight::Turn::Alone => None,
        };
        self.caches.sweep(epoch);
        let answer = compute()?;
        count(&self.counts.computed);
        if let Some(lead) = lead {
            lead.land(answer.clone());
        }
        Ok(answer)
    }

    /// How its answers were come by so far.
    #[must_use]
    pub fn answers(&self) -> Answers {
        let read = |n: &AtomicU64| n.load(Ordering::Relaxed);
        Answers {
            cached: read(&self.counts.cached),
            shared: read(&self.counts.shared),
            computed: read(&self.counts.computed),
        }
    }

    /// Answer `query` from `snapshot`, reusing what earlier queries built.
    ///
    /// # Errors
    /// As [`run`].
    pub fn run(&self, snapshot: &Snapshot, query: &Query) -> Result<Arc<ResultSet>, QueryError> {
        // `now` matters only to windows ending with the current period, which
        // move a minute at the finest: keyed by the minute, so a cached answer
        // is still found the next second
        let windowed = query.metrics.iter().any(|id| {
            snapshot
                .model
                .metric(*id)
                .is_some_and(|m| m.time_window.is_some())
        }) || snapshot
            .model
            .metrics
            .iter()
            .any(|m| m.time_window.is_some());
        let keyed = Query {
            now: query
                .now
                .filter(|_| windowed)
                .map(|now| now.div_euclid(60_000_000)),
            ..query.clone()
        };
        let key = format!("{:p} {keyed:?}", std::sync::Arc::as_ptr(&snapshot.model));
        let epoch = snapshot.epoch;
        self.once(
            &self.answering,
            epoch,
            &key,
            || self.caches.result(epoch, &key),
            || {
                let result = Arc::new(answer(snapshot, query, true, Some(&self.caches))?);
                self.caches.keep_result(epoch, &key, &result);
                Ok(result)
            },
        )
    }

    /// The newest rows passing a selection (plan §5.7), kept up to date
    /// like any answer.
    ///
    /// # Errors
    /// As [`rows`].
    pub fn rows(
        &self,
        snapshot: &Snapshot,
        query: &RowsQuery,
    ) -> Result<Arc<ResultSet>, QueryError> {
        let key = format!(
            "rows {:p} {query:?}",
            std::sync::Arc::as_ptr(&snapshot.model)
        );
        let epoch = snapshot.epoch;
        self.once(
            &self.answering,
            epoch,
            &key,
            || self.caches.result(epoch, &key),
            || {
                let result = Arc::new(rows::answer(snapshot, query, true, Some(&self.caches))?);
                self.caches.keep_result(epoch, &key, &result);
                Ok(result)
            },
        )
    }

    /// How many rows of `field`'s table have each value of `field`, under
    /// `selection`, sorted by [`Scalar::sort_cmp`]: a filter list's possible
    /// values. Kept while the tables they are computed from are unchanged,
    /// and brought up to date like any answer when they do change.
    ///
    /// # Errors
    /// The field doesn't exist.
    pub fn values(
        &self,
        snapshot: &Snapshot,
        field: &FieldRef,
        selection: &Selection,
    ) -> Result<Arc<Values>, QueryError> {
        let (selection, tables) = values::reads(snapshot, field, selection)?;
        let model = &snapshot.model;
        let key = format!("{:p} {field:?} {selection:?}", Arc::as_ptr(model));
        self.once(
            &self.listing,
            snapshot.epoch,
            &key,
            || self.caches.values(&key, model, &tables),
            || {
                let caches = Some(&self.caches);
                let values = Arc::new(values::compute(snapshot, field, &selection, caches)?);
                self.caches.keep_values(&key, model, &tables, &values);
                Ok(values)
            },
        )
    }

    /// The tree of a hierarchy field (plan §5.6), kept while its table is
    /// unchanged; `None` if `field` isn't one.
    ///
    /// # Errors
    /// The field's table isn't in the snapshot.
    pub fn hierarchy(
        &self,
        snapshot: &Snapshot,
        field: &FieldRef,
    ) -> Result<Option<Arc<hierarchy::Hierarchy>>, QueryError> {
        let Some(columns) = hierarchy::columns(&snapshot.model, field) else {
            return Ok(None);
        };
        hierarchy::get(snapshot, Some(&self.caches), field.table, &columns).map(Some)
    }

    /// Bytes held by the caches.
    #[must_use]
    pub fn cache_bytes(&self) -> usize {
        self.caches.bytes()
    }

    /// Bytes held by materialized join columns.
    #[must_use]
    pub fn join_bytes(&self) -> usize {
        self.caches.join_bytes()
    }
}

/// [`Engine::values`] without caches.
///
/// # Errors
/// The field doesn't exist.
pub fn values(
    snapshot: &Snapshot,
    field: &FieldRef,
    selection: &Selection,
) -> Result<Values, QueryError> {
    values::compute(snapshot, field, selection, None)
}

/// The part of `query`'s selection that can change its answer.
///
/// # Errors
/// As [`run`].
pub fn relevant(snapshot: &Snapshot, query: &Query) -> Result<Selection, QueryError> {
    // flowing both ways, anything selected anywhere connected can matter
    if snapshot.model.direction == tidepool_model::ir::Direction::Both {
        return Ok(query.selection.clone());
    }
    plan::relevant(&snapshot.model, query)
}

fn answer(
    snapshot: &Snapshot,
    query: &Query,
    fast: bool,
    caches: Option<&cache::Caches>,
) -> Result<ResultSet, QueryError> {
    let model = &snapshot.model;
    let associations = assoc::Associations::new(snapshot, caches);
    let plan = plan::plan(model, query, &|anchor, visible| {
        // after `ignore_selection`: a metric ignoring a hierarchy must not
        // see the subtrees it selects
        associations.expand(anchor, &hierarchy::resolve(snapshot, caches, visible)?)
    })?;
    let mut columns: Vec<ResultColumn> = query
        .dimensions
        .iter()
        .zip(&plan.dim_types)
        .map(|(dim, ty)| ResultColumn {
            name: match dim.grain {
                Some(grain) => format!(
                    "{}:{}",
                    plan::label(model, &dim.field),
                    format!("{grain:?}").to_lowercase()
                ),
                None => plan::label(model, &dim.field),
            },
            ty: *ty,
            role: Role::Dimension,
        })
        .collect();
    for id in &query.metrics {
        let metric = model
            .metric(*id)
            .ok_or_else(|| QueryError(format!("unknown metric {id}")))?;
        columns.push(ResultColumn {
            name: metric.name.clone(),
            ty: metric.ty,
            role: Role::Metric,
        });
    }

    let positions: Vec<usize> = query
        .metrics
        .iter()
        .filter_map(|id| plan.metrics.iter().position(|m| m == id))
        .collect();
    // without metrics, a group is a combination some row under the
    // selection has
    let counted = query.metrics.is_empty() && plan.metrics == [plan::ROWS];
    let mut rows: Vec<Vec<Scalar>> = exec::execute(model, snapshot, &plan, fast, caches)
        .into_iter()
        .filter(|(_, metrics)| {
            !counted || matches!(metrics.first(), Some(Scalar::Int(n)) if *n > 0)
        })
        .map(|(mut dims, metrics)| {
            dims.extend(positions.iter().map(|p| metrics[*p].clone()));
            dims
        })
        .collect();

    let order: Vec<Order> = if query.order.is_empty() {
        (0..query.dimensions.len())
            .map(|column| Order {
                column,
                desc: false,
            })
            .collect()
    } else {
        query.order.clone()
    };
    rows.sort_by(|a, b| {
        for o in &order {
            let ordering = a[o.column].sort_cmp(&b[o.column]);
            let ordering = if o.desc { ordering.reverse() } else { ordering };
            if ordering != std::cmp::Ordering::Equal {
                return ordering;
            }
        }
        std::cmp::Ordering::Equal
    });
    if let Some(limit) = query.limit {
        rows.truncate(limit);
    }
    Ok(ResultSet { columns, rows })
}
