//! A field's values and how many rows have each, under a selection: what
//! filter lists show (plan §5.3).

use std::sync::Arc;

use tidepool_expr::Scalar;
use tidepool_model::ir::{Direction, FieldRef};
use tidepool_store::Snapshot;
use tidepool_store::store::TableSnapshot;

use crate::cache::Caches;
use crate::query::{QueryError, Selection};
use crate::{assoc, exec, hierarchy, plan};

/// Each value with its rows, sorted by [`Scalar::sort_cmp`].
pub type Values = Vec<(Scalar, i64)>;

/// [`crate::Engine::values`]: the same answer while the tables it is
/// computed from stay as they are, whatever is written to others.
pub(crate) fn cached(
    snapshot: &Snapshot,
    field: &FieldRef,
    selection: &Selection,
    caches: &Caches,
) -> Result<Arc<Values>, QueryError> {
    let (selection, tables) = reads(snapshot, field, selection)?;
    let key = format!("{field:?} {selection:?}");
    if let Some(values) = caches.values(&key, &snapshot.model, &tables) {
        return Ok(values);
    }
    let values = Arc::new(compute(snapshot, field, &selection, Some(caches))?);
    caches.keep_values(key, &snapshot.model, &tables, &values);
    Ok(values)
}

/// The part of `selection` that can change `field`'s values, and every
/// table they are computed from.
fn reads<'a>(
    snapshot: &'a Snapshot,
    field: &FieldRef,
    selection: &Selection,
) -> Result<(Selection, Vec<&'a Arc<TableSnapshot>>), QueryError> {
    let model = &snapshot.model;
    let mut ids = vec![field.table];
    let selection = if model.direction == Direction::Both {
        // anything selected anywhere connected can matter, through any table
        ids.extend(model.tables.iter().map(|t| t.id));
        selection.clone()
    } else {
        // a hierarchy's tree is read from its field's own table, which is
        // on the path to it
        let plan = plan::values(model, field, selection)?;
        let anchor = &plan.anchors[0];
        ids.extend(anchor.accesses.iter().flat_map(|a| &a.path).map(|h| h.to));
        Selection(
            anchor
                .conditions
                .iter()
                .filter_map(|(access, _)| {
                    let field = &anchor.accesses[*access].field;
                    Some((field.clone(), selection.0.get(field)?.clone()))
                })
                .collect(),
        )
    };
    ids.sort_unstable();
    ids.dedup();
    let tables = ids
        .into_iter()
        .filter_map(|id| snapshot.tables.get(&id))
        .collect();
    Ok((selection, tables))
}

pub(crate) fn compute(
    snapshot: &Snapshot,
    field: &FieldRef,
    selection: &Selection,
    caches: Option<&Caches>,
) -> Result<Values, QueryError> {
    let selection = hierarchy::resolve(snapshot, caches, selection)?;
    let selection = assoc::Associations::new(snapshot, caches).expand(field.table, &selection)?;
    raw(snapshot, field, &selection, caches)
}

/// [`compute`] for a selection as given: one-directional, nothing added for
/// selections flowing both ways.
pub(crate) fn raw(
    snapshot: &Snapshot,
    field: &FieldRef,
    selection: &Selection,
    caches: Option<&Caches>,
) -> Result<Values, QueryError> {
    let plan = plan::values(&snapshot.model, field, selection)?;
    let mut rows: Values = exec::execute(&snapshot.model, snapshot, &plan, true, caches)
        .into_iter()
        .filter_map(|(mut dims, metrics)| match (dims.pop(), metrics.first()) {
            (Some(value), Some(Scalar::Int(n))) if *n > 0 => Some((value, *n)),
            _ => None,
        })
        .collect();
    rows.sort_by(|a, b| a.0.sort_cmp(&b.0));
    Ok(rows)
}
